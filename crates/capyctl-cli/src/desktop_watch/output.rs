//! T60 / ADR 0046: nonblocking output, without Tokio stdout's shutdown trap.
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    time::Duration,
};
use tokio::io::unix::AsyncFd;

pub(super) const CLOSE_POLL: Duration = Duration::from_millis(50);

enum Descriptor {
    Pollable(AsyncFd<OwnedFd>),
    Regular {
        fd: OwnedFd,
        sender: std::sync::mpsc::SyncSender<RegularJob>,
    },
}
impl Descriptor {
    fn fd(&self) -> RawFd {
        match self {
            Self::Pollable(fd) => fd.get_ref().as_raw_fd(),
            Self::Regular { fd, .. } => fd.as_raw_fd(),
        }
    }
}

struct RegularJob {
    bytes: Vec<u8>,
    finished: tokio::sync::oneshot::Sender<io::Result<()>>,
}

// O_NONBLOCK does not make regular-file writes nonblocking. A single bounded
// writer keeps even a slow filesystem out of the reactor and Tokio's shutdown
// blocking pool. Only one committed line may exist; no statuses are queued.
fn regular_writer(fd: &OwnedFd) -> io::Result<std::sync::mpsc::SyncSender<RegularJob>> {
    let mut file = std::fs::File::from(fd.try_clone()?);
    let (sender, receiver) = std::sync::mpsc::sync_channel::<RegularJob>(1);
    std::thread::Builder::new()
        .name("desktop-output".into())
        .spawn(move || {
            use std::io::Write;
            while let Ok(RegularJob { bytes, finished }) = receiver.recv() {
                let result = file.write_all(&bytes);
                drop(bytes);
                let _ = finished.send(result);
            }
        })?;
    Ok(sender)
}

pub(super) struct Output {
    descriptor: Descriptor,
    original_flags: i32,
    pending: Vec<u8>,
    written: usize,
    regular_pending: Option<tokio::sync::oneshot::Receiver<io::Result<()>>>,
}
impl Output {
    pub(super) fn stdout() -> io::Result<Self> {
        // dup shares status flags. Restore them on drop; never close the caller's fd.
        let fd = unsafe { libc::fcntl(libc::STDOUT_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Self::new(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn new(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        let original_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        if original_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(raw, libc::F_SETFL, original_flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstat(raw, stat.as_mut_ptr()) } < 0 {
            let error = io::Error::last_os_error();
            unsafe {
                libc::fcntl(raw, libc::F_SETFL, original_flags);
            }
            return Err(error);
        }
        let regular = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFREG;
        let descriptor = if regular {
            let sender = match regular_writer(&fd) {
                Ok(sender) => sender,
                Err(error) => {
                    unsafe {
                        libc::fcntl(raw, libc::F_SETFL, original_flags);
                    }
                    return Err(error);
                }
            };
            Descriptor::Regular { fd, sender }
        } else {
            // AsyncFd consumes fd even on error, so restore before it is dropped by
            // registering a duplicate and retaining the original until success.
            let duplicate = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 3) };
            if duplicate < 0 {
                let error = io::Error::last_os_error();
                unsafe {
                    libc::fcntl(raw, libc::F_SETFL, original_flags);
                }
                return Err(error);
            }
            let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
            match AsyncFd::new(duplicate) {
                Ok(pollable) => Descriptor::Pollable(pollable),
                Err(error) => {
                    unsafe {
                        libc::fcntl(raw, libc::F_SETFL, original_flags);
                    }
                    return Err(error);
                }
            }
        };
        Ok(Self {
            descriptor,
            original_flags,
            pending: Vec::new(),
            written: 0,
            regular_pending: None,
        })
    }

    pub(super) fn fd(&self) -> RawFd {
        self.descriptor.fd()
    }

    pub(super) async fn line(&mut self, bytes: Vec<u8>) -> io::Result<()> {
        debug_assert!(self.pending.is_empty());
        debug_assert_eq!(bytes.last(), Some(&b'\n'));
        self.pending = bytes;
        self.written = 0;
        if let Descriptor::Regular { sender, .. } = &self.descriptor {
            let (finished, receiver) = tokio::sync::oneshot::channel();
            let bytes = std::mem::take(&mut self.pending);
            sender
                .try_send(RegularJob { bytes, finished })
                .map_err(|_| io::Error::other("Desktop output writer unavailable"))?;
            self.regular_pending = Some(receiver);
        }
        self.flush().await
    }

    async fn flush(&mut self) -> io::Result<()> {
        if let Some(receiver) = self.regular_pending.as_mut() {
            let result = receiver
                .await
                .map_err(|_| io::Error::other("Desktop output writer stopped"))?;
            self.regular_pending = None;
            return result;
        }
        while self.written < self.pending.len() {
            let result = match &self.descriptor {
                Descriptor::Regular { .. } => {
                    return Err(io::Error::other("Desktop output has no committed write"))
                }
                Descriptor::Pollable(fd) => {
                    let mut ready = fd.writable().await?;
                    match ready
                        .try_io(|fd| write(fd.get_ref().as_raw_fd(), &self.pending[self.written..]))
                    {
                        Ok(result) => result,
                        Err(_) => continue,
                    }
                }
            };
            match result {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => self.written += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        self.pending.clear();
        self.written = 0;
        Ok(())
    }

    /// The broker future (including its HTTP response/request) must be dropped
    /// first. An untouched line can be discarded. Once any byte escaped, finish
    /// that ONE line, without accepting another record. This can await a slow
    /// reader indefinitely; prompt exit and complete lines cannot both be
    /// guaranteed after a partial pipe write. Closing the reader always exits.
    /// A regular-file line handed to the bounded writer is committed as a whole;
    /// cancellation awaits that one write, never starts a subsequent record.
    pub(super) async fn finish_started(&mut self) -> io::Result<()> {
        if self.regular_pending.is_some() {
            return self.flush().await;
        }
        if self.written == 0 {
            self.pending.clear();
            return Ok(());
        }
        self.flush().await
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        unsafe {
            libc::fcntl(self.fd(), libc::F_SETFL, self.original_flags);
        }
    }
}

fn write(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    let count = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    if count < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(count as usize)
    }
}

pub(super) async fn closed(fd: RawFd) {
    loop {
        let mut item = libc::pollfd {
            fd,
            events: 0,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut item, 1, 0) };
        if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
        if item.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return;
        }
        tokio::time::sleep(CLOSE_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn pipe() -> (Output, OwnedFd) {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert!(unsafe { libc::fcntl(fds[1], libc::F_SETPIPE_SZ, 4096) } > 0);
        let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        (Output::new(writer).unwrap(), reader)
    }

    #[tokio::test]
    async fn slow_reader_receives_exactly_one_complete_pending_line() {
        let (mut output, reader) = pipe();
        let line = [vec![b'x'; 128 * 1024], vec![b'\n']].concat();
        {
            let send = output.line(line.clone());
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => panic!("large pipe write unexpectedly finished: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
        }
        assert!(output.written > 0 && output.written < line.len());
        let file = std::fs::File::from(reader);
        let mut reader = tokio::fs::File::from_std(file);
        let expected_len = line.len();
        let read = async {
            let mut bytes = vec![0; expected_len];
            reader.read_exact(&mut bytes).await.unwrap();
            bytes
        };
        let (result, bytes) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(output.finish_started(), read)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(bytes, line);
        assert!(output.pending.is_empty());
    }

    #[tokio::test]
    async fn cancellation_discards_only_a_not_started_line() {
        let (mut output, reader) = pipe();
        let first = [vec![b'x'; 4095], vec![b'\n']].concat();
        output.line(first.clone()).await.unwrap();
        {
            let send = output.line(b"not started\n".to_vec());
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => panic!("full pipe unexpectedly accepted output: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
        }
        assert_eq!(output.written, 0);
        output.finish_started().await.unwrap();
        assert!(output.pending.is_empty());
        use std::io::Read;
        let mut file = std::fs::File::from(reader);
        let mut bytes = vec![0; first.len()];
        file.read_exact(&mut bytes).unwrap();
        assert_eq!(bytes, first);
    }

    #[tokio::test]
    async fn closed_pipe_is_detected_while_idle_and_broken_pipe_is_an_error() {
        let (mut output, reader) = pipe();
        drop(reader);
        tokio::time::timeout(CLOSE_POLL * 2, closed(output.fd()))
            .await
            .unwrap();
        let result = output.line(b"heartbeat\n".to_vec()).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test]
    async fn inherited_file_status_flags_are_restored() {
        let file = tempfile::tempfile().unwrap();
        let original = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert!(original >= 0);
        {
            let mut output = Output::new(file.try_clone().unwrap().into()).unwrap();
            assert_ne!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK,
                0
            );
            output.line(b"heartbeat\n".to_vec()).await.unwrap();
        }
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) },
            original
        );
    }
}
