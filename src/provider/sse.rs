//! SSE (Server-Sent Events) reader used by both streaming providers.
//!
//! Implements just enough of the WHATWG event-stream grammar to be safe:
//! `event:`/`data:` fields, multi-line `data` joining with `\n`, `:` comments
//! (used as heartbeats), CRLF or LF line endings, and a final unterminated
//! event at EOF.

use std::io::BufRead;

use crate::error::Result;

/// One dispatched SSE event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseMessage {
    /// Value of the last `event:` field, if any.
    pub event: Option<String>,
    /// `data:` payloads joined with `\n`.
    pub data: String,
}

/// Pull-based SSE parser over any buffered reader.
pub struct SseReader<R: BufRead> {
    inner: R,
    line: String,
}

impl<R: BufRead> SseReader<R> {
    pub fn new(inner: R) -> Self {
        SseReader {
            inner,
            line: String::new(),
        }
    }

    /// Return the next event, or `None` at end of stream.
    pub fn next_message(&mut self) -> Result<Option<SseMessage>> {
        let mut event: Option<String> = None;
        let mut data: Vec<String> = Vec::new();

        loop {
            self.line.clear();
            let read = self.inner.read_line(&mut self.line)?;
            if read == 0 {
                // EOF: flush a trailing event that was never blank-line terminated.
                let payload = data.join("\n");
                if payload.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(SseMessage {
                    event,
                    data: payload,
                }));
            }

            let line = self.line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                // Per the event-stream spec a blank line only dispatches when
                // the data buffer is non-empty; otherwise it is just noise.
                let payload = data.join("\n");
                if payload.is_empty() {
                    event = None;
                    data.clear();
                    continue;
                }
                return Ok(Some(SseMessage {
                    event,
                    data: payload,
                }));
            }

            if line.starts_with(':') {
                continue; // comment / heartbeat
            }

            if let Some(rest) = line.strip_prefix("data:") {
                data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                continue;
            }
            // A bare `data` line means an empty payload.
            if line == "data" {
                data.push(String::new());
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                event = Some(rest.strip_prefix(' ').unwrap_or(rest).trim().to_string());
                continue;
            }
            // `id:`, `retry:` and unknown fields carry no meaning here.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn collect(input: &str) -> Vec<SseMessage> {
        let mut reader = SseReader::new(Cursor::new(input.as_bytes().to_vec()));
        let mut out = Vec::new();
        while let Some(msg) = reader.next_message().unwrap() {
            out.push(msg);
        }
        out
    }

    #[test]
    fn parses_simple_events() {
        let events = collect("event: delta\ndata: {\"a\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("delta"));
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].event, None);
        assert_eq!(events[1].data, "[DONE]");
    }

    #[test]
    fn joins_multiline_data_and_handles_crlf() {
        let events = collect("data: line1\r\ndata: line2\r\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn ignores_comments_and_blank_line_noise() {
        let events = collect(": keep-alive\n\n\ndata: x\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn flushes_unterminated_trailing_event() {
        let events = collect("data: tail");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "tail");
    }

    #[test]
    fn empty_data_field_dispatches_nothing() {
        // Matches the WHATWG rule: no dispatch when the data buffer is empty.
        assert!(collect("data:\n\n").is_empty());
        assert!(collect("event: ping\n\n").is_empty());
    }
}
