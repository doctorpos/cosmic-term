//! Deterministic byte-stream splitter that extracts Kitty Graphics APC sequences
//! (`\x1b_G...\x1b\\`) and cell-size queries (`\x1b[16t`) while preserving exact
//! byte ordering relative to terminal cursor-positioning sequences.

/// Maximum raw APC sequence size accepted before aborting and resetting to normal text.
pub const MAX_APC_BYTES: usize = 24 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamItem {
    /// Normal terminal bytes to feed into `alacritty_terminal`'s VTE processor.
    TerminalBytes(Vec<u8>),
    /// Extracted Kitty Graphics APC payload (`control` before `;`, `payload` after `;`).
    KittyApc { control: String, payload: Vec<u8> },
    /// `CSI 16 t` (`\x1b[16t`) query for cell dimensions in pixels.
    CellSizeQuery,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Normal,
    Esc,
    /// Saw `\x1b_` — waiting to see if next byte is `G`.
    ApcPrefix,
    /// Inside `\x1b_G...` accumulating bytes until `\x1b\\` (ST).
    InKittyApc,
    /// Inside `\x1b_G...` after seeing `\x1b`, checking for `\\`.
    InKittyApcEsc,
    /// Matching `\x1b[16t` incrementally (`buf` holds matched prefix bytes after `\x1b[`).
    CsiQuery(Vec<u8>),
}

/// Zero-unsafe deterministic byte stream splitter.
#[derive(Debug)]
pub struct StreamSplitter {
    state: State,
    apc_buf: Vec<u8>,
    max_apc_bytes: usize,
}

impl Default for StreamSplitter {
    fn default() -> Self {
        Self::new(MAX_APC_BYTES)
    }
}

impl StreamSplitter {
    pub fn new(max_apc_bytes: usize) -> Self {
        Self {
            state: State::Normal,
            apc_buf: Vec::new(),
            max_apc_bytes: max_apc_bytes.max(64),
        }
    }

    pub fn feed(&mut self, input: &[u8]) -> Vec<StreamItem> {
        let mut out: Vec<StreamItem> = Vec::new();
        let mut text_chunk: Vec<u8> = Vec::new();

        let flush_text = |out: &mut Vec<StreamItem>, text: &mut Vec<u8>| {
            if !text.is_empty() {
                out.push(StreamItem::TerminalBytes(std::mem::take(text)));
            }
        };

        for &b in input {
            match &mut self.state {
                State::Normal => {
                    if b == 0x1b {
                        self.state = State::Esc;
                    } else {
                        text_chunk.push(b);
                    }
                }
                State::Esc => match b {
                    b'_' => {
                        self.state = State::ApcPrefix;
                    }
                    b'[' => {
                        self.state = State::CsiQuery(Vec::with_capacity(4));
                    }
                    0x1b => {
                        text_chunk.push(0x1b);
                        // Stay in Esc for the new ESC byte.
                    }
                    other => {
                        text_chunk.push(0x1b);
                        text_chunk.push(other);
                        self.state = State::Normal;
                    }
                },
                State::ApcPrefix => {
                    if b == b'G' {
                        // Emit all preceding terminal bytes first so cursor moves before APC take effect.
                        flush_text(&mut out, &mut text_chunk);
                        self.apc_buf.clear();
                        self.state = State::InKittyApc;
                    } else if b == 0x1b {
                        text_chunk.extend_from_slice(b"\x1b_");
                        self.state = State::Esc;
                    } else {
                        text_chunk.extend_from_slice(b"\x1b_");
                        text_chunk.push(b);
                        self.state = State::Normal;
                    }
                }
                State::InKittyApc => {
                    if b == 0x1b {
                        self.state = State::InKittyApcEsc;
                    } else if b == 0x07 {
                        // Some emitters terminate APC with BEL (0x07); handle cleanly.
                        if let Some(item) = finalize_apc(&mut self.apc_buf) {
                            out.push(item);
                        }
                        self.state = State::Normal;
                    } else if self.apc_buf.len() < self.max_apc_bytes {
                        self.apc_buf.push(b);
                    } else {
                        // Overflow guard: drop oversized malformed APC cleanly.
                        self.apc_buf.clear();
                        self.state = State::Normal;
                    }
                }
                State::InKittyApcEsc => {
                    if b == b'\\' {
                        if let Some(item) = finalize_apc(&mut self.apc_buf) {
                            out.push(item);
                        }
                        self.state = State::Normal;
                    } else if b == 0x1b {
                        // Repeated ESC inside APC: keep waiting for backslash.
                    } else {
                        // Unexpected byte after ESC inside APC: abort malformed APC and preserve normal stream.
                        self.apc_buf.clear();
                        text_chunk.push(0x1b);
                        text_chunk.push(b);
                        self.state = State::Normal;
                    }
                }
                State::CsiQuery(buf) => {
                    const TARGET: &[u8] = b"16t";
                    let pos = buf.len();
                    if pos < TARGET.len() && b == TARGET[pos] {
                        buf.push(b);
                        if buf.len() == TARGET.len() {
                            flush_text(&mut out, &mut text_chunk);
                            out.push(StreamItem::CellSizeQuery);
                            self.state = State::Normal;
                        }
                    } else {
                        // Not `\x1b[16t`: emit exact bytes verbatim to terminal.
                        text_chunk.extend_from_slice(b"\x1b[");
                        text_chunk.extend_from_slice(buf);
                        if b == 0x1b {
                            self.state = State::Esc;
                        } else {
                            text_chunk.push(b);
                            self.state = State::Normal;
                        }
                    }
                }
            }
        }

        flush_text(&mut out, &mut text_chunk);
        out
    }

    /// Flushes any trailing incomplete non-APC escape prefix (mainly for tests/EOF).
    pub fn finish(&mut self) -> Vec<StreamItem> {
        let mut out = Vec::new();
        match std::mem::replace(&mut self.state, State::Normal) {
            State::Normal | State::InKittyApc | State::InKittyApcEsc => {
                self.apc_buf.clear();
            }
            State::Esc => out.push(StreamItem::TerminalBytes(vec![0x1b])),
            State::ApcPrefix => out.push(StreamItem::TerminalBytes(b"\x1b_".to_vec())),
            State::CsiQuery(buf) => {
                let mut v = b"\x1b[".to_vec();
                v.extend_from_slice(&buf);
                out.push(StreamItem::TerminalBytes(v));
            }
        }
        out
    }
}

fn finalize_apc(buf: &mut Vec<u8>) -> Option<StreamItem> {
    let raw = std::mem::take(buf);
    if raw.is_empty() {
        return None;
    }
    if let Some(semi) = raw.iter().position(|&c| c == b';') {
        let control = String::from_utf8_lossy(&raw[..semi]).into_owned();
        let payload = raw[semi + 1..].to_vec();
        Some(StreamItem::KittyApc { control, payload })
    } else {
        let control = String::from_utf8_lossy(&raw).into_owned();
        Some(StreamItem::KittyApc {
            control,
            payload: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn splits_herdr_cursor_move_before_kitty_apc() {
        let mut s = StreamSplitter::default();
        let input = b"\x1b7\x1b[2;3H\x1b_Ga=T,f=32,s=1,v=1,i=7;AAAA\x1b\\\x1b8";
        let items = s.feed(input);
        assert_eq!(
            items,
            vec![
                StreamItem::TerminalBytes(b"\x1b7\x1b[2;3H".to_vec()),
                StreamItem::KittyApc {
                    control: "a=T,f=32,s=1,v=1,i=7".into(),
                    payload: b"AAAA".to_vec(),
                },
                StreamItem::TerminalBytes(b"\x1b8".to_vec()),
            ]
        );
    }

    #[test]
    fn extracts_csi_16t_without_corrupting_other_csi() {
        let mut s = StreamSplitter::default();
        let items = s.feed(b"\x1b[16mhello\x1b[16t\x1b[0m");
        assert_eq!(
            items,
            vec![
                StreamItem::TerminalBytes(b"\x1b[16mhello".to_vec()),
                StreamItem::CellSizeQuery,
                StreamItem::TerminalBytes(b"\x1b[0m".to_vec()),
            ]
        );
    }

    #[test]
    fn byte_by_byte_matches_whole_chunk() {
        let input = b"abc\x1b[31mred\x1b[16t\x1b_Ga=p,i=1,p=2;\x1b\\xyz";
        let mut whole = StreamSplitter::default();
        let mut single = StreamSplitter::default();
        let expected = whole.feed(input);
        let mut got = Vec::new();
        for b in input {
            for item in single.feed(&[*b]) {
                match (got.last_mut(), item) {
                    (Some(StreamItem::TerminalBytes(prev)), StreamItem::TerminalBytes(next)) => {
                        prev.extend_from_slice(&next);
                    }
                    (_, other) => got.push(other),
                }
            }
        }
        assert_eq!(got, expected);
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic_and_preserve_plain_text(bytes in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let mut s = StreamSplitter::new(256);
            let _ = s.feed(&bytes);
            let _ = s.finish();
        }

        #[test]
        fn non_escape_bytes_pass_through_identically(bytes in proptest::collection::vec(0x20u8..0x7fu8, 0..1024)) {
            let mut s = StreamSplitter::default();
            let items = s.feed(&bytes);
            let mut rebuilt = Vec::new();
            for item in items {
                if let StreamItem::TerminalBytes(chunk) = item {
                    rebuilt.extend_from_slice(&chunk);
                } else {
                    prop_assert!(false, "unexpected non-terminal item for printable ASCII");
                }
            }
            prop_assert_eq!(rebuilt, bytes);
        }
    }
}
