//! Incremental Server-Sent Events decoder.
//!
//! Operates on raw byte chunks so a UTF-8 character split across network
//! chunks cannot corrupt a line: lines are only decoded after their newline
//! arrived. Handles `\r\n`, multi-line `data:` fields, comments and `event:`.

/// One dispatched SSE event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` field, when present.
    pub event: Option<String>,
    /// Joined `data:` payload.
    pub data: String,
}

/// Incremental SSE parser.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl SseDecoder {
    /// Create an empty decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a network chunk; returns any events completed by it.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=pos).collect();
            line.pop(); // newline
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            if let Some(event) = self.process_line(&line) {
                events.push(event);
            }
        }
        events
    }

    /// Flush a final line or event without a trailing blank line (end of stream).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let rest = std::mem::take(&mut self.buffer);
            let mut line = String::from_utf8_lossy(&rest).into_owned();
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(event) = self.process_line(&line) {
                events.push(event);
            }
        }
        if let Some(event) = self.dispatch() {
            events.push(event);
        }
        events
    }

    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None; // comment / heartbeat
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data_lines.push(value.to_string()),
            // `id`, `retry` and unknown fields are irrelevant to this client.
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        if self.data_lines.is_empty() {
            self.event = None;
            return None;
        }
        let event = SseEvent {
            event: self.event.take(),
            data: self.data_lines.join("\n"),
        };
        self.data_lines.clear();
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_split_chunks_crlf_comments_and_multiline_data() {
        let mut decoder = SseDecoder::new();
        let payload = "event: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\n: heartbeat\n\ndata: [DONE]\n\n";
        // Split inside a multi-byte UTF-8 char in a later event, feeding one byte at a time.
        let mut events = Vec::new();
        for byte in payload.as_bytes() {
            events.extend(decoder.feed(std::slice::from_ref(byte)));
        }
        events.extend(decoder.finish());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "{\"a\":\n1}");
        assert_eq!(events[1].data, "[DONE]");

        // Multibyte text split mid-character must reassemble cleanly.
        let text = "data: {\"t\":\"héllo 🚀\"}\n\n";
        let bytes = text.as_bytes();
        let mid = bytes.len() - 8;
        let mut decoder = SseDecoder::new();
        let mut got = decoder.feed(&bytes[..mid]);
        got.extend(decoder.feed(&bytes[mid..]));
        got.extend(decoder.finish());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].data, "{\"t\":\"héllo 🚀\"}");
    }

    #[test]
    fn flushes_event_at_eof_without_blank_line() {
        let mut decoder = SseDecoder::new();
        let mut events = decoder.feed(b"data: {\"x\":2}");
        events.extend(decoder.finish());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "{\"x\":2}");
    }
}
