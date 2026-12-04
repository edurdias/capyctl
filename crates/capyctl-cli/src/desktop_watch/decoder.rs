//! T60 / ADR 0046: bounded incremental SSE, discarding all ordinary payloads.
use serde::Deserialize;

const MAX_FRAME: usize = 256 * 1024;
const MAX_FIELD: usize = 128;
const MAX_TERMINAL: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    Changed(String),
    Heartbeat,
    Terminal {
        code: String,
        resnapshot: bool,
        retryable: bool,
    },
}

#[derive(Default)]
pub(super) struct Decoder {
    field: Vec<u8>,
    value: Vec<u8>,
    in_value: bool,
    skip_space: bool,
    line_bytes: usize,
    frame_bytes: usize,
    terminal: bool,
    id: Option<String>,
    data: Vec<u8>,
    data_oversized: bool,
    value_oversized: bool,
    comment: bool,
    cr: bool,
}

impl Decoder {
    pub(super) fn push(&mut self, byte: u8) -> Result<Option<Event>, ()> {
        // A CR ends a line; a following LF belongs to that same delimiter.
        if self.cr && byte == b'\n' {
            self.cr = false;
            return Ok(None);
        }
        self.cr = byte == b'\r';
        self.frame_bytes += if byte == b'\r' { 2 } else { 1 };
        if self.frame_bytes > MAX_FRAME {
            return Err(());
        }
        if matches!(byte, b'\r' | b'\n') {
            return self.end_line();
        }
        self.line_bytes += 1;
        if !self.in_value {
            if byte == b':' {
                self.in_value = true;
                self.skip_space = true;
                if self.field.is_empty() {
                    self.comment = true;
                }
            } else if self.field.len() < MAX_FIELD {
                self.field.push(byte);
            }
        } else {
            if self.skip_space {
                self.skip_space = false;
                if byte == b' ' {
                    return Ok(None);
                }
            }
            let limit = match self.field.as_slice() {
                b"id" | b"event" => MAX_FIELD,
                b"data" => MAX_TERMINAL,
                _ => return Ok(None),
            };
            if self.value.len() >= limit {
                if self.field == b"data" && !self.terminal {
                    self.value_oversized = true;
                    return Ok(None);
                }
                return Err(());
            }
            self.value.push(byte);
        }
        Ok(None)
    }

    fn end_line(&mut self) -> Result<Option<Event>, ()> {
        if self.line_bytes == 0 {
            let result = if self.terminal {
                if self.data_oversized {
                    return Err(());
                }
                #[derive(Deserialize)]
                struct Terminal {
                    error: Details,
                }
                #[derive(Deserialize)]
                struct Details {
                    code: String,
                    resnapshot_required: bool,
                    retryable: bool,
                }
                let terminal: Terminal = serde_json::from_slice(&self.data).map_err(|_| ())?;
                Some(Event::Terminal {
                    code: terminal.error.code,
                    resnapshot: terminal.error.resnapshot_required,
                    retryable: terminal.error.retryable,
                })
            } else if let Some(id) = self.id.take() {
                let (incarnation, sequence) = id.split_once(':').ok_or(())?;
                if incarnation.parse::<ulid::Ulid>().is_err()
                    || sequence.is_empty()
                    || !sequence.bytes().all(|b| b.is_ascii_digit())
                    || sequence.parse::<i64>().is_err()
                {
                    return Err(());
                }
                Some(Event::Changed(id))
            } else if self.comment {
                Some(Event::Heartbeat)
            } else {
                None
            };
            self.terminal = false;
            self.id = None;
            self.data.clear();
            self.data_oversized = false;
            self.comment = false;
            self.frame_bytes = 0;
            return Ok(result);
        }
        match self.field.as_slice() {
            b"event" => self.terminal = self.value == b"management_stream_error",
            b"id" => {
                self.id = Some(String::from_utf8(std::mem::take(&mut self.value)).map_err(|_| ())?)
            }
            b"data" => {
                if self.value_oversized
                    || self.data.len() + self.value.len() + usize::from(!self.data.is_empty())
                        > MAX_TERMINAL
                {
                    self.data.clear();
                    self.data_oversized = true;
                } else if !self.data_oversized {
                    if !self.data.is_empty() {
                        self.data.push(b'\n');
                    }
                    self.data.extend_from_slice(&self.value);
                }
            }
            _ => {}
        }
        self.field.clear();
        self.value.clear();
        self.value_oversized = false;
        self.in_value = false;
        self.skip_space = false;
        self.line_bytes = 0;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "01M5E0M1C4VQT1DXDZNMJ75NRN:12";

    #[test]
    fn fragmented_crlf_and_private_payload() {
        let wire = format!("event: deployment_changed\r\nid: {ID}\r\ndata: secret engine payload\r\n\r\n: heartbeat\r\n\r\n");
        for fragment in 1..=wire.len() {
            let mut decoder = Decoder::default();
            let mut events = Vec::new();
            for chunk in wire.as_bytes().chunks(fragment) {
                for &byte in chunk {
                    if let Some(event) = decoder.push(byte).unwrap() {
                        events.push(event);
                    }
                }
            }
            assert_eq!(events, [Event::Changed(ID.into()), Event::Heartbeat]);
            assert!(decoder.data.is_empty());
            assert!(decoder.value.is_empty());
        }
    }

    #[test]
    fn ordinary_payload_staging_and_frames_are_bounded() {
        let mut decoder = Decoder::default();
        for &byte in b"data: " {
            decoder.push(byte).unwrap();
        }
        for _ in 0..MAX_FRAME - 6 {
            decoder.push(b'x').unwrap();
        }
        assert!(decoder.value.len() <= MAX_TERMINAL);
        assert!(decoder.data.is_empty());
        assert!(decoder.push(b'x').is_err());
    }

    #[test]
    fn terminal_allowlist_and_bound() {
        let wire = b"event: management_stream_error\ndata: {\"error\":{\"code\":\"cursor_expired\",\"resnapshot_required\":true,\"retryable\":false,\"secret\":\"discard\"}}\n\n";
        let mut decoder = Decoder::default();
        let mut event = None;
        for &byte in wire {
            event = decoder.push(byte).unwrap().or(event);
        }
        assert_eq!(
            event,
            Some(Event::Terminal {
                code: "cursor_expired".into(),
                resnapshot: true,
                retryable: false
            })
        );
        let mut decoder = Decoder::default();
        for &byte in b"event: management_stream_error\ndata: " {
            decoder.push(byte).unwrap();
        }
        for _ in 0..MAX_TERMINAL {
            decoder.push(b'x').unwrap();
        }
        assert!(decoder.push(b'x').is_err());
    }

    #[test]
    fn terminal_fields_can_follow_data() {
        let wire = b"data: {\"error\":{\"code\":\"cursor_expired\",\"resnapshot_required\":true,\"retryable\":false}}\r\nevent: management_stream_error\r\n\r\n";
        let mut decoder = Decoder::default();
        let mut event = None;
        for &byte in wire {
            event = decoder.push(byte).unwrap().or(event);
        }
        assert_eq!(
            event,
            Some(Event::Terminal {
                code: "cursor_expired".into(),
                resnapshot: true,
                retryable: false
            })
        );
    }
}
