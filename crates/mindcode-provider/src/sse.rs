/// Incremental parser for `text/event-stream`. Only `data` fields matter to
/// the protocols spoken here; everything else is skipped.
#[derive(Default)]
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    data: Option<String>,
}

impl SseParser {
    /// Feeds raw bytes and returns the data of every event completed by them.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(offset) = self.buffer[start..].iter().position(|b| *b == b'\n') {
            let end = start + offset;
            let line = self.buffer[start..end]
                .strip_suffix(b"\r")
                .unwrap_or(&self.buffer[start..end]);
            // Lines are split at the byte level, so a complete line is complete UTF-8.
            let line = String::from_utf8_lossy(line).into_owned();
            start = end + 1;
            if line.is_empty() {
                events.extend(self.data.take());
            } else if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                match &mut self.data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => self.data = Some(value.to_string()),
                }
            }
        }
        self.buffer.drain(..start);
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_events_across_arbitrary_chunk_boundaries() {
        let stream = "event: x\ndata: {\"a\":\"你好\"}\r\n\r\n: comment\ndata: one\ndata: two\n\ndata:[DONE]\n\n";
        let expected = ["{\"a\":\"你好\"}", "one\ntwo", "[DONE]"];

        let mut parser = SseParser::default();
        assert_eq!(parser.feed(stream.as_bytes()), expected);

        for size in 1..8 {
            let mut parser = SseParser::default();
            let events: Vec<String> = stream
                .as_bytes()
                .chunks(size)
                .flat_map(|chunk| parser.feed(chunk))
                .collect();
            assert_eq!(events, expected, "chunk size {size}");
        }
    }

    #[test]
    fn incomplete_event_is_not_emitted() {
        let mut parser = SseParser::default();
        assert!(parser.feed(b"data: partial\n").is_empty());
        assert_eq!(parser.feed(b"\n"), ["partial"]);
    }
}
