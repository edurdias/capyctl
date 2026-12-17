//! ADR 0046 P2: one private invalidation stream, cached projection reads only.
use crate::output::{OutputFormat, StructuredError};
use keystone_management::desktop::Status;
use reqwest::{Client, Response, StatusCode};
use serde::Serialize;
use serde_json::Value;
use std::{
    io,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

mod decoder;
mod output;

const MAX_STATUS: usize = 16 * 1024 * 1024;
const MAX_LINE: usize = MAX_STATUS + 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn supported_action(action: &str) -> bool {
    matches!(action, "start" | "park" | "stop" | "delete")
}

pub(crate) fn compatible(value: &Value, require_watch: bool) -> bool {
    value.get("api_version").and_then(Value::as_str) == Some("1")
        && value.get("schema_version").and_then(Value::as_u64) == Some(1)
        && value
            .pointer("/capabilities/projection_version")
            .and_then(Value::as_u64)
            == Some(1)
        && value
            .pointer("/capabilities/cached_only")
            .and_then(Value::as_bool)
            == Some(true)
        && value
            .pointer("/capabilities/watch")
            .and_then(Value::as_bool)
            .is_some_and(|watch| !require_watch || watch)
        && value
            .pointer("/capabilities/actions")
            .and_then(Value::as_array)
            .is_some_and(|actions| actions.iter().all(Value::is_string))
}

/// Bounds the encoded line during serialization, not after allocating it.
struct EncodedLine(Vec<u8>);
impl io::Write for EncodedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_LINE.saturating_sub(self.0.len()) {
            return Err(io::Error::other("Desktop status record exceeds its bound"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Clone, Copy)]
struct Options {
    coalesce: Duration,
    cached_poll: Duration,
    heartbeat: Duration,
    lifetime: Duration,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            coalesce: Duration::from_secs(1),
            cached_poll: Duration::from_secs(30),
            heartbeat: Duration::from_secs(15),
            lifetime: Duration::from_secs(300),
        }
    }
}

#[derive(Serialize)]
struct Record<'a> {
    schema_version: u32,
    cursor: Option<&'a str>,
    collected_at_ms: i64,
    #[serde(flatten)]
    body: Body<'a>,
}
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Body<'a> {
    Snapshot {
        status: &'a Status,
    },
    Status {
        status: &'a Status,
    },
    Resync {
        code: &'static str,
        reason: &'static str,
        action: &'static str,
    },
    Disconnected {
        code: &'static str,
        reason: &'static str,
        action: &'static str,
        retry_after_ms: u64,
    },
    Heartbeat,
}
impl<'a> Record<'a> {
    fn new(cursor: Option<&'a str>, collected_at_ms: i64, body: Body<'a>) -> Self {
        Self {
            schema_version: 1,
            cursor,
            collected_at_ms,
            body,
        }
    }
    fn projection(status: &'a Status, snapshot: bool) -> Self {
        Self::new(
            Some(&status.cursor),
            status.collected_at_ms,
            if snapshot {
                Body::Snapshot { status }
            } else {
                Body::Status { status }
            },
        )
    }
    fn encode(&self, format: OutputFormat) -> io::Result<Vec<u8>> {
        match format {
            OutputFormat::Json => {
                let mut line = EncodedLine(Vec::new());
                serde_json::to_writer(&mut line, self).map_err(io::Error::other)?;
                io::Write::write_all(&mut line, b"\n")?;
                Ok(line.0)
            }
            OutputFormat::Text => {
                let line = match &self.body {
                    Body::Snapshot { status } => text_line(
                        "snapshot",
                        self.cursor,
                        Some((status.hosts.len(), status.deployments.len())),
                        None,
                    ),
                    Body::Status { status } => text_line(
                        "status",
                        self.cursor,
                        Some((status.hosts.len(), status.deployments.len())),
                        None,
                    ),
                    Body::Resync {
                        code,
                        reason,
                        action,
                    } => text_line("resync", self.cursor, None, Some((code, reason, action))),
                    Body::Disconnected {
                        code,
                        reason,
                        action,
                        ..
                    } => text_line(
                        "disconnected",
                        self.cursor,
                        None,
                        Some((code, reason, action)),
                    ),
                    Body::Heartbeat => text_line("heartbeat", self.cursor, None, None),
                };
                Ok(line.into_bytes())
            }
        }
    }
}

/// A single plain line for the same watch record; no secondary management reads.
pub fn text_record(value: &Value) -> String {
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("status");
    let counts = value.get("status").map(|status| {
        (
            status
                .get("hosts")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            status
                .get("deployments")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        )
    });
    let failure = value.get("code").and_then(Value::as_str).map(|code| {
        (
            code,
            value.get("reason").and_then(Value::as_str).unwrap_or(""),
            value.get("action").and_then(Value::as_str).unwrap_or(""),
        )
    });
    text_line(
        kind,
        value.get("cursor").and_then(Value::as_str),
        counts,
        failure,
    )
}

fn text_line(
    kind: &str,
    cursor: Option<&str>,
    counts: Option<(usize, usize)>,
    failure: Option<(&str, &str, &str)>,
) -> String {
    let mut line = if let Some((hosts, deployments)) = counts {
        format!("{kind}: {hosts} hosts, {deployments} deployments")
    } else if let Some((code, reason, action)) = failure {
        format!("{kind} [{code}]: {reason} {action}")
    } else {
        kind.to_owned()
    };
    if let Some(cursor) = cursor {
        line.push_str(" · ");
        line.push_str(cursor);
    }
    line.retain(|c| !c.is_control());
    line.push('\n');
    line
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn unchanged(a: &Status, b: &Status) -> bool {
    // Only the collection timestamp is noise. Cursor, real sample age, source,
    // outside-use attribution and every other typed field remain significant.
    a.schema_version == b.schema_version
        && a.api_version == b.api_version
        && a.controller == b.controller
        && a.cursor == b.cursor
        && a.capabilities == b.capabilities
        && a.hosts == b.hosts
        && a.deployments == b.deployments
}

#[derive(Clone, Copy, Debug)]
struct Failure {
    code: &'static str,
    stop: bool,
    resnapshot: bool,
    retry_after: Duration,
}
impl Failure {
    fn unavailable() -> Self {
        Self::new("management_unavailable")
    }
    fn new(code: &'static str) -> Self {
        Self {
            code,
            stop: matches!(code, "unauthenticated" | "upgrade_needed"),
            resnapshot: matches!(code, "cursor_expired" | "invalid_cursor"),
            retry_after: Duration::ZERO,
        }
    }
    fn http(status: StatusCode, stream: bool, retry_after: Duration) -> Self {
        let code = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "unauthenticated",
            StatusCode::NOT_FOUND
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::UPGRADE_REQUIRED => "upgrade_needed",
            StatusCode::GONE if stream => "cursor_expired",
            StatusCode::BAD_REQUEST if stream => "invalid_cursor",
            StatusCode::TOO_MANY_REQUESTS => "queue_full",
            _ => "management_unavailable",
        };
        Self {
            retry_after,
            ..Self::new(code)
        }
    }
    fn terminal(code: &str, resnapshot: bool, retryable: bool) -> Self {
        let code = match code {
            "cursor_expired" => "cursor_expired",
            "invalid_cursor" => "invalid_cursor",
            "queue_full" => "queue_full",
            "internal" => "internal",
            "unauthenticated" | "origin_refused" | "desktop_scope_refused" => "unauthenticated",
            "unsupported_capability" | "upgrade_needed" => "upgrade_needed",
            _ => "management_unavailable",
        };
        let mut failure = Self::new(code);
        if !failure.stop {
            failure.resnapshot |= resnapshot;
            failure.stop = !failure.resnapshot && !retryable;
        }
        failure
    }
    /// The terminal refusal a stopped watch exits with, after its closed
    /// record was written. The record's own fixed words, never a raw body.
    fn into_error(self, grant: bool) -> StructuredError {
        let (reason, action) = self.words(grant);
        let code = match self.code {
            "upgrade_needed" => "unsupported_capability",
            code => code,
        };
        StructuredError {
            code,
            message: format!("{reason} {action}"),
            retry_after_ms: None,
        }
    }
    /// `grant` is true when the credential is a desktop grant: its
    /// `unauthenticated` words must not tell the user to sign in a browser.
    fn words(self, grant: bool) -> (&'static str, &'static str) {
        match self.code {
            "cursor_expired" => (
                "The live updates were away too long to catch up.",
                "Read the current desktop status and resume after its cursor.",
            ),
            "invalid_cursor" => (
                "The live update cursor was not accepted.",
                "Read the current desktop status and resume after its cursor.",
            ),
            "queue_full" => (
                "Keystone is busy with other requests.",
                "Wait a moment and try again.",
            ),
            "internal" => (
                "Keystone hit an internal error.",
                "Try again. If it keeps happening, check the role’s log on the box.",
            ),
            "unauthenticated" if grant => {
                let (_, reason, action) =
                    keystone_management::desktop::public_grant_refusal("unauthenticated")
                        .expect("unauthenticated has fixed grant vocabulary");
                (reason, action)
            }
            "unauthenticated" => (
                "This browser is not signed in.",
                "Run `keystone open ui` on the box and open the link it prints.",
            ),
            "upgrade_needed" => (
                "Upgrade needed.",
                "Upgrade Keystone and the desktop client, then retry.",
            ),
            _ => (
                "Keystone could not be reached.",
                "Check that the selected role is running, then retry.",
            ),
        }
    }
    fn record(
        self,
        cursor: Option<&str>,
        timestamp: i64,
        delay: Duration,
        grant: bool,
    ) -> Record<'_> {
        let (reason, action) =
            if self.resnapshot && !matches!(self.code, "cursor_expired" | "invalid_cursor") {
                (
                    "The live updates could not be continued.",
                    "Read the current desktop status and resume after its cursor.",
                )
            } else {
                self.words(grant)
            };
        let body = if self.resnapshot {
            Body::Resync {
                code: self.code,
                reason,
                action,
            }
        } else {
            Body::Disconnected {
                code: self.code,
                reason,
                action,
                retry_after_ms: delay.as_millis().min(u64::MAX as u128) as u64,
            }
        };
        Record::new(cursor, timestamp, body)
    }
}

#[derive(Default)]
struct Backoff {
    attempt: usize,
}
impl Backoff {
    fn reset(&mut self) {
        self.attempt = 0;
    }
    fn next(&mut self, retry_after: Duration) -> Duration {
        const SECONDS: [u64; 5] = [1, 2, 5, 15, 60];
        let delay = Duration::from_secs(SECONDS[self.attempt.min(4)]).max(retry_after);
        self.attempt = (self.attempt + 1).min(4);
        delay
    }
}

struct Schedule {
    dirty: bool,
    next_event_read: Instant,
    next_cached_read: Instant,
    options: Options,
}
impl Schedule {
    fn new(now: Instant, options: Options) -> Self {
        Self {
            dirty: false,
            next_event_read: now + options.coalesce,
            next_cached_read: now + options.cached_poll,
            options,
        }
    }
    fn deadline(&self) -> Instant {
        if self.dirty {
            self.next_event_read.min(self.next_cached_read)
        } else {
            self.next_cached_read
        }
    }
    fn read_started(&mut self, now: Instant) {
        self.dirty = false;
        self.next_event_read = now + self.options.coalesce;
        self.next_cached_read = now + self.options.cached_poll;
    }
}

struct Management {
    client: Client,
    endpoint: String,
    token: String,
    /// The credential is a desktop grant, not an administrator or session.
    grant: bool,
}
struct Connection {
    response: Response,
    started: Instant,
}
impl Management {
    async fn snapshot(&self) -> Result<Status, Failure> {
        let mut response = self
            .client
            .get(format!("{}/desktop/status", self.endpoint))
            .bearer_auth(&self.token)
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|_| Failure::unavailable())?;
        if !response.status().is_success() {
            return Err(Failure::http(
                response.status(),
                false,
                retry_after(&response),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::unavailable())? {
            if bytes.len().saturating_add(chunk.len()) > MAX_STATUS {
                return Err(Failure::new("upgrade_needed"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let status: Status =
            serde_json::from_slice(&bytes).map_err(|_| Failure::new("upgrade_needed"))?;
        if status.api_version != "1"
            || status.schema_version != 1
            || status.capabilities.projection_version != 1
            || !status.capabilities.cached_only
            || !status.capabilities.watch
        {
            return Err(Failure::new("upgrade_needed"));
        }
        Ok(status)
    }
    async fn subscribe(&self, cursor: Option<&str>) -> Result<Connection, Failure> {
        let started = Instant::now();
        let mut request = self
            .client
            .get(format!("{}/events", self.endpoint))
            .bearer_auth(&self.token)
            .query(&[("view", "desktop")])
            .header("accept", "text/event-stream");
        if let Some(cursor) = cursor {
            request = request.query(&[("after", cursor)]);
        }
        let response = tokio::time::timeout(REQUEST_TIMEOUT, request.send())
            .await
            .map_err(|_| Failure::unavailable())?
            .map_err(|_| Failure::unavailable())?;
        if !response.status().is_success() {
            return Err(Failure::http(
                response.status(),
                true,
                retry_after(&response),
            ));
        }
        if response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_none_or(|v| !v.trim().eq_ignore_ascii_case("text/event-stream"))
        {
            return Err(Failure::new("upgrade_needed"));
        }
        Ok(Connection { response, started })
    }
}

fn retry_after(response: &Response) -> Duration {
    retry_after_header(response.headers()).unwrap_or_default()
}

/// RFC 9110 `Retry-After` as a delay: seconds or an HTTP date. `None` when the
/// header is absent, not UTF-8 or not either form. No raw header crosses the
/// boundary.
pub(crate) fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let value = std::ffi::CString::new(value).ok()?;
    let mut time = std::mem::MaybeUninit::<libc::tm>::zeroed();
    let end = unsafe {
        libc::strptime(
            value.as_ptr(),
            c"%a, %d %b %Y %H:%M:%S GMT".as_ptr(),
            time.as_mut_ptr(),
        )
    };
    if end.is_null() || unsafe { *end } != 0 {
        return None;
    }
    let mut time = unsafe { time.assume_init() };
    let seconds = unsafe { libc::timegm(&mut time) };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Some(Duration::from_secs(
        u64::try_from(seconds).unwrap_or(0).saturating_sub(now),
    ))
}

async fn emit(
    output: &mut output::Output,
    format: OutputFormat,
    record: Record<'_>,
) -> io::Result<()> {
    output.line(record.encode(format)?).await
}

/// Owns the response, so returning OR dropping this future closes the stream.
async fn connected(
    management: &Management,
    connection: Connection,
    cursor: &mut Option<String>,
    previous: &mut Status,
    output: &mut output::Output,
    format: OutputFormat,
    schedule: &mut Schedule,
) -> io::Result<Result<(), Failure>> {
    let Connection {
        mut response,
        started,
    } = connection;
    let options = schedule.options;
    let mut heartbeat = started + options.heartbeat;
    let mut heartbeat_pending = false;
    let mut decoder = decoder::Decoder::default();
    loop {
        tokio::select! {
            // Timer first bounds refresh latency even under a continuously ready stream.
            biased;
            _ = tokio::time::sleep_until(heartbeat), if heartbeat_pending => {
                emit(output, format, Record::new(cursor.as_deref(), now_ms(), Body::Heartbeat)).await?;
                heartbeat = Instant::now() + options.heartbeat;
                heartbeat_pending = false;
            }
            _ = tokio::time::sleep_until(schedule.deadline()) => {
                schedule.read_started(Instant::now());
                let status = match management.snapshot().await {
                    Ok(status) => status,
                    Err(failure) => { schedule.dirty = true; return Ok(Err(failure)); }
                };
                if !unchanged(previous, &status) {
                    emit(output, format, Record::projection(&status, false)).await?;
                    *previous = status;
                }
            }
            chunk = response.chunk() => {
                let chunk = match chunk {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) if started.elapsed() >= options.lifetime.saturating_sub(Duration::from_millis(250).min(options.lifetime / 10)) => return Ok(Ok(())),
                    _ => return Ok(Err(Failure::unavailable())),
                };
                for &byte in &chunk {
                    match decoder.push(byte) {
                        Ok(Some(decoder::Event::Changed(id))) => { *cursor = Some(id); schedule.dirty = true; }
                        Ok(Some(decoder::Event::Heartbeat)) => heartbeat_pending = true,
                        Ok(Some(decoder::Event::Terminal { code, resnapshot, retryable })) => return Ok(Err(Failure::terminal(&code, resnapshot, retryable))),
                        Err(()) => return Ok(Err(Failure::unavailable())),
                        _ => {},
                    }
                }
            }
        }
    }
}

/// Only a terminal refusal ends the broker: its closed record is already
/// written, and the caller exits nonzero with the returned error. Cancellation
/// and stdout closure drop this future instead.
async fn broker(
    management: &Management,
    after: Option<&str>,
    output: &mut output::Output,
    format: OutputFormat,
    options: Options,
) -> io::Result<StructuredError> {
    let mut previous: Option<Status> = None;
    let mut cursor: Option<String> = None;
    let mut initial_after = after;
    let mut backoff = Backoff::default();
    let mut need_snapshot = true;
    let mut schedule = Schedule::new(Instant::now(), options);
    loop {
        let failure = if need_snapshot {
            schedule.read_started(Instant::now());
            match management.snapshot().await {
                Ok(status) => {
                    emit(output, format, Record::projection(&status, true)).await?;
                    cursor = Some(status.cursor.clone());
                    previous = Some(status);
                    need_snapshot = false;
                    continue;
                }
                Err(failure) => failure,
            }
        } else {
            match management
                .subscribe(initial_after.or(cursor.as_deref()))
                .await
            {
                Ok(response) => {
                    initial_after = None;
                    backoff.reset();
                    // previous is established by the authoritative snapshot above.
                    let Some(previous) = previous.as_mut() else {
                        return Err(io::Error::other("desktop snapshot missing"));
                    };
                    match connected(
                        management,
                        response,
                        &mut cursor,
                        previous,
                        output,
                        format,
                        &mut schedule,
                    )
                    .await?
                    {
                        Ok(()) => continue,
                        Err(failure) => failure,
                    }
                }
                Err(failure) => failure,
            }
        };
        let delay = if failure.stop || failure.resnapshot {
            Duration::ZERO
        } else {
            backoff.next(failure.retry_after)
        };
        emit(
            output,
            format,
            failure.record(cursor.as_deref(), now_ms(), delay, management.grant),
        )
        .await?;
        if failure.stop {
            return Ok(failure.into_error(management.grant));
        }
        if failure.resnapshot {
            // Keep the last processed cursor for diagnostic records until a fresh
            // read succeeds, but never submit it again. No raw event is retained.
            initial_after = None;
            need_snapshot = true;
        } else {
            // Sleeping in finite slices also safely accepts arbitrarily long
            // numeric Retry-After values without overflowing Tokio's Instant.
            let mut remaining = delay;
            while !remaining.is_zero() {
                let slice = remaining.min(Duration::from_secs(86_400));
                tokio::time::sleep(slice).await;
                remaining -= slice;
            }
        }
    }
}

/// One SSE connection per invocation; no engine, sampler, inventory or metric calls.
pub async fn run(
    state_dir: &Path,
    config: Option<&Path>,
    after: Option<&str>,
    format: OutputFormat,
) -> Result<(), StructuredError> {
    let (endpoint, token, _) = crate::client::management_context(state_dir, config)?;
    run_authenticated(endpoint, token, false, after, format).await
}

/// The caller has already opened a private credential; no admin/state lookup.
/// `grant` marks a desktop grant, whose refusals use grant wording.
pub(crate) async fn run_authenticated(
    endpoint: String,
    token: String,
    grant: bool,
    after: Option<&str>,
    format: OutputFormat,
) -> Result<(), StructuredError> {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| internal("Could not create the desktop management client"))?;
    let management = Management {
        client,
        endpoint,
        token,
        grant,
    };
    let mut output =
        output::Output::stdout().map_err(|_| internal("Could not open desktop status output"))?;
    let fd = output.fd();
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| internal("Could not install desktop cancellation handler"))?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| internal("Could not install desktop cancellation handler"))?;
    let result = {
        // All branches drop broker's future before finalizing any pending line.
        // This includes connection/header waits, reads and a blocked stdout write.
        tokio::select! {
            biased;
            _ = interrupt.recv() => None,
            _ = terminate.recv() => None,
            _ = output::closed(fd) => Some(Ok(None)),
            result = broker(&management, after, &mut output, format, Options::default()) => Some(result.map(Some)),
        }
    };
    let result = match result {
        Some(result) => result,
        None => output.finish_started().await.map(|()| None),
    };
    match result {
        // Intentional cancellation and a closed stdout are not failures.
        Ok(None) => Ok(()),
        // The terminal record is complete on stdout; the refusal sets the exit.
        Ok(Some(refusal)) => Err(refusal),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        Err(_) => Err(internal("Could not write desktop status output")),
    }
}
fn internal(message: &str) -> StructuredError {
    StructuredError {
        code: "internal",
        message: message.into(),
        retry_after_ms: None,
    }
}

#[cfg(test)]
mod tests;
