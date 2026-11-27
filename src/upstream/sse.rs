//! Incremental Server-Sent Events (SSE) byte-stream parser tailored to Mistral Vibe.
//!
//! Splits lines strictly on `\r\n`, `\n`, or `\r` (never Unicode line separators such
//! as U+2028 or U+0085) and buffers raw bytes across chunk boundaries so multi-byte
//! UTF-8 sequences split across TCP reads are decoded without corruption.

/// A single dispatched frame from an upstream Mistral SSE stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFrame {
    /// Joined `data:` payload for one SSE event.
    Data(String),
    /// Terminal `[DONE]` sentinel frame.
    Done,
}

/// Spec-compliant incremental SSE byte parser.
#[derive(Debug, Default)]
pub struct SseParser {
    line_buf: Vec<u8>,
    data_lines: Vec<String>,
    skip_leading_lf: bool,
    bom_checked: bool,
}

impl SseParser {
    /// Create a new empty SSE parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of raw bytes from the HTTP response body and return any
    /// completed SSE frames.
    pub fn push_bytes(&mut self, mut bytes: &[u8]) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if bytes.is_empty() {
            return frames;
        }

        if self.skip_leading_lf {
            self.skip_leading_lf = false;
            if bytes[0] == b'\n' {
                bytes = &bytes[1..];
            }
        }

        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\r' => {
                    if i > start {
                        self.line_buf.extend_from_slice(&bytes[start..i]);
                    }
                    self.process_buffered_line(&mut frames);
                    if i + 1 < bytes.len() {
                        if bytes[i + 1] == b'\n' {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    } else {
                        self.skip_leading_lf = true;
                        i += 1;
                    }
                    start = i;
                }
                b'\n' => {
                    if i > start {
                        self.line_buf.extend_from_slice(&bytes[start..i]);
                    }
                    self.process_buffered_line(&mut frames);
                    i += 1;
                    start = i;
                }
                _ => {
                    i += 1;
                }
            }
        }

        if start < bytes.len() {
            self.line_buf.extend_from_slice(&bytes[start..]);
        }

        frames
    }

    /// Flush any trailing buffered line or event when the underlying stream reaches EOF
    /// without a final blank line.
    pub fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        self.skip_leading_lf = false;
        if !self.line_buf.is_empty() {
            self.process_buffered_line(&mut frames);
        }
        if let Some(frame) = self.dispatch_event() {
            frames.push(frame);
        }
        frames
    }

    fn process_buffered_line(&mut self, frames: &mut Vec<SseFrame>) {
        let raw_bytes = std::mem::take(&mut self.line_buf);
        let slice = if !self.bom_checked {
            self.bom_checked = true;
            raw_bytes
                .strip_prefix(&[0xEF, 0xBB, 0xBF])
                .unwrap_or(&raw_bytes)
        } else {
            &raw_bytes
        };

        if slice.is_empty() {
            if let Some(frame) = self.dispatch_event() {
                frames.push(frame);
            }
            return;
        }

        let line = match std::str::from_utf8(slice) {
            Ok(s) => std::borrow::Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(slice),
        };

        // Ignore comment lines starting with ':'.
        if line.starts_with(':') {
            return;
        }

        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_ref(), ""),
        };

        if field == "data" {
            self.data_lines.push(value.to_owned());
        }
    }

    fn dispatch_event(&mut self) -> Option<SseFrame> {
        if self.data_lines.is_empty() {
            return None;
        }
        let joined = self.data_lines.join("\n");
        self.data_lines.clear();
        if joined.trim() == "[DONE]" {
            Some(SseFrame::Done)
        } else {
            Some(SseFrame::Data(joined))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_events_and_done() {
        let mut parser = SseParser::new();
        let input = b"data: {\"id\":1}\n\ndata: {\"id\":2}\n\ndata: [DONE]\n\n";
        let frames = parser.push_bytes(input);
        assert_eq!(
            frames,
            vec![
                SseFrame::Data("{\"id\":1}".to_owned()),
                SseFrame::Data("{\"id\":2}".to_owned()),
                SseFrame::Done,
            ]
        );
        assert!(parser.finish().is_empty());
    }

    #[test]
    fn preserves_split_multibyte_utf8_across_chunks() {
        let mut parser = SseParser::new();
        // Emoji 🦀 is 4 bytes: F0 9F A6 80; Vietnamese 'ế' is 3 bytes: E1 BA BF.
        let full = "data: {\"text\":\"🦀ế\"}\n\n".as_bytes();
        let mut collected = Vec::new();
        for chunk in full.chunks(1) {
            collected.extend(parser.push_bytes(chunk));
        }
        collected.extend(parser.finish());
        assert_eq!(
            collected,
            vec![SseFrame::Data("{\"text\":\"🦀ế\"}".to_owned())]
        );
    }

    #[test]
    fn handles_crlf_lf_and_cr_including_split_crlf() {
        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        frames.extend(parser.push_bytes(b"data: one\r"));
        frames.extend(parser.push_bytes(b"\n\r"));
        frames.extend(parser.push_bytes(b"\ndata: two\r\rdata: three\n\n"));
        frames.extend(parser.finish());
        assert_eq!(
            frames,
            vec![
                SseFrame::Data("one".to_owned()),
                SseFrame::Data("two".to_owned()),
                SseFrame::Data("three".to_owned()),
            ]
        );
    }

    #[test]
    fn does_not_split_on_unicode_line_separators() {
        let mut parser = SseParser::new();
        let payload = "{\"text\":\"a\u{2028}b\u{0085}c\u{2029}d\"}";
        let wire = format!("data: {payload}\n\n");
        let frames = parser.push_bytes(wire.as_bytes());
        assert_eq!(frames, vec![SseFrame::Data(payload.to_owned())]);
    }

    #[test]
    fn joins_multiline_data_and_strips_single_leading_space() {
        let mut parser = SseParser::new();
        let input = b"data: line1\ndata:  line2\ndata:line3\n\n";
        let frames = parser.push_bytes(input);
        assert_eq!(
            frames,
            vec![SseFrame::Data("line1\n line2\nline3".to_owned())]
        );
    }

    #[test]
    fn ignores_comments_and_other_fields() {
        let mut parser = SseParser::new();
        let input = b": keep-alive\nevent: message\nid: 42\nretry: 1000\n: another comment\ndata: ok\n\n: trailing\n\n";
        let frames = parser.push_bytes(input);
        assert_eq!(frames, vec![SseFrame::Data("ok".to_owned())]);
        assert!(parser.finish().is_empty());
    }

    #[test]
    fn flushes_trailing_event_at_eof_without_blank_line() {
        let mut parser = SseParser::new();
        assert!(parser.push_bytes(b"data: partial-eof").is_empty());
        assert_eq!(
            parser.finish(),
            vec![SseFrame::Data("partial-eof".to_owned())]
        );

        let mut parser2 = SseParser::new();
        assert!(parser2.push_bytes(b"data: [DONE]").is_empty());
        assert_eq!(parser2.finish(), vec![SseFrame::Done]);
    }

    #[test]
    fn strips_leading_utf8_bom() {
        let mut parser = SseParser::new();
        let mut wire = vec![0xEF, 0xBB, 0xBF];
        wire.extend_from_slice(b"data: bom-ok\n\n");
        let frames = parser.push_bytes(&wire);
        assert_eq!(frames, vec![SseFrame::Data("bom-ok".to_owned())]);
    }
}
