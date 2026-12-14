//! Incremental Server-Sent Events framing for provider streams.

/// Feed raw bytes and return complete SSE frames as `(event, data)` pairs.
pub struct SseParser {
    buffer: Vec<u8>,
    event: Option<String>,
    data_lines: Vec<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            event: None,
            data_lines: Vec::new(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<(Option<String>, String)> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        loop {
            let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') else {
                break;
            };
            let mut line_bytes: Vec<u8> = self.buffer.drain(..=pos).collect();
            line_bytes.pop(); // newline
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).to_string();
            if line.is_empty() {
                if !self.data_lines.is_empty() || self.event.is_some() {
                    let data = self.data_lines.join("\n");
                    frames.push((self.event.take(), data));
                    self.data_lines.clear();
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("event:") {
                self.event = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                self.data_lines.push(rest.to_string());
            }
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_across_chunks() {
        let mut p = SseParser::new();
        let mut out = p.push(b"event: message_start\ndata: {\"a\":1}\n\n");
        assert_eq!(out.len(), 1);
        out = p.push(b"data: {\"ty");
        assert!(out.is_empty());
        out = p.push(b"pe\":\"x\"}\r\n\r\n");
        assert_eq!(out[0].1, "{\"type\":\"x\"}");
    }
}
