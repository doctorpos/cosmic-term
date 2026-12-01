//! Deterministic state machine (`LensMachine`) implementing the exact actions
//! and invariants verified by `modelo/LensProtocol.tla`:
//! - `NeverBlocksTty`
//! - `CacheStrictlyBounded` (`cache_bytes <= max_cache_bytes`)
//! - `NoStaleResponseShown` (`showing`/`pinned` only displays `active_req_id` & `active_target`)
//! - `MonotonicReqIds` (`active_req_id < next_req_id`)

use std::collections::HashMap;
use std::sync::Arc;

use crate::media::{DecodedImage, DecodedPdfPage};
use crate::protocol::{FileInspectResponse, VideoMetaInfo, WebPreviewResponse};

pub const DEFAULT_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_HISTORY_ENTRIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LensMode {
    Idle,
    Debouncing,
    Loading,
    Showing,
    Pinned,
    Error,
}

#[derive(Clone, Debug)]
pub enum CachedPayload {
    Document(FileInspectResponse),
    Image {
        doc: FileInspectResponse,
        image: DecodedImage,
    },
    Pdf {
        doc: FileInspectResponse,
        page: DecodedPdfPage,
        raw_bytes: Arc<[u8]>,
    },
    Video {
        doc: FileInspectResponse,
        meta: VideoMetaInfo,
        frame: Option<DecodedImage>,
        timestamp_ms: u64,
    },
    Web(WebPreviewResponse),
}

impl CachedPayload {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Document(d) => d.text.as_ref().map_or(256, |t| t.len() + 256),
            Self::Image { image, .. } => image.byte_len.max(1),
            Self::Pdf {
                page, raw_bytes, ..
            } => page.image.byte_len.saturating_add(raw_bytes.len()).max(1),
            Self::Video { frame, .. } => frame.as_ref().map_or(512, |f| f.byte_len.max(1)),
            Self::Web(w) => {
                let blocks: usize = w.text_blocks.iter().map(String::len).sum();
                blocks + w.title.len() + w.excerpt.len() + 256
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct CachedEntry {
    pub target: String,
    pub payload: CachedPayload,
    pub byte_len: usize,
    pub last_used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LensAction {
    None,
    Fetch { req_id: u64, target: String },
    Cancel { req_id: u64 },
}

#[derive(Debug)]
pub struct LensMachine {
    mode: LensMode,
    tunnel_up: bool,
    active_req_id: u64,
    next_req_id: u64,
    active_target: Option<String>,
    shown_req_id: u64,
    shown_target: Option<String>,
    error_message: Option<String>,
    cache: HashMap<String, CachedEntry>,
    cache_bytes: usize,
    max_cache_bytes: usize,
    clock: u64,
    history: Vec<String>,
    history_idx: usize,
}

impl Default for LensMachine {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CACHE_BYTES)
    }
}

impl LensMachine {
    pub fn new(max_cache_bytes: usize) -> Self {
        Self {
            mode: LensMode::Idle,
            tunnel_up: false,
            active_req_id: 0,
            next_req_id: 1,
            active_target: None,
            shown_req_id: 0,
            shown_target: None,
            error_message: None,
            cache: HashMap::new(),
            cache_bytes: 0,
            max_cache_bytes: max_cache_bytes.max(1),
            clock: 0,
            history: Vec::new(),
            history_idx: 0,
        }
    }

    pub fn mode(&self) -> LensMode {
        self.mode
    }

    pub fn tunnel_up(&self) -> bool {
        self.tunnel_up
    }

    pub fn active_req_id(&self) -> u64 {
        self.active_req_id
    }

    pub fn active_target(&self) -> Option<&str> {
        self.active_target.as_deref()
    }

    pub fn shown_target(&self) -> Option<&str> {
        self.shown_target.as_deref()
    }

    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    pub fn cache_bytes(&self) -> usize {
        self.cache_bytes
    }

    pub fn shown_payload(&self) -> Option<&CachedPayload> {
        if !matches!(self.mode, LensMode::Showing | LensMode::Pinned) {
            return None;
        }
        let target = self.shown_target.as_deref()?;
        self.cache.get(target).map(|e| &e.payload)
    }

    pub fn set_tunnel_up(&mut self, up: bool) {
        if up {
            self.tunnel_up = true;
        } else {
            self.tunnel_up = false;
            if self.mode == LensMode::Loading {
                self.mode = LensMode::Error;
                self.error_message =
                    Some("Puente SSH desconectado (reintentando en segundo plano)".into());
            }
        }
    }

    /// Starts passive hover debouncing over `target` (no-op if currently `Pinned`).
    pub fn hover_start(&mut self, target: impl Into<String>) -> LensAction {
        if self.mode == LensMode::Pinned {
            return LensAction::None;
        }
        let target = target.into();
        if matches!(
            self.mode,
            LensMode::Debouncing | LensMode::Loading | LensMode::Showing
        ) && self.active_target.as_deref() == Some(target.as_str())
        {
            return LensAction::None;
        }
        let old_req = self.active_req_id;
        let was_loading = self.mode == LensMode::Loading;

        self.active_req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.saturating_add(1);
        self.active_target = Some(target);
        self.shown_req_id = 0;
        self.shown_target = None;
        self.error_message = None;
        self.mode = LensMode::Debouncing;

        if was_loading && old_req != 0 {
            LensAction::Cancel { req_id: old_req }
        } else {
            LensAction::None
        }
    }

    /// Fires when the 180 ms hover debounce expires (or immediately on explicit open).
    pub fn debounce_fire(&mut self, allow_local: bool) -> LensAction {
        if self.mode != LensMode::Debouncing {
            return LensAction::None;
        }
        let Some(target) = self.active_target.clone() else {
            self.mode = LensMode::Idle;
            return LensAction::None;
        };

        if let Some(entry) = self.cache.get_mut(&target) {
            self.clock = self.clock.saturating_add(1);
            entry.last_used = self.clock;
            self.mode = LensMode::Showing;
            self.shown_req_id = self.active_req_id;
            self.shown_target = Some(target.clone());
            self.record_history(&target);
            return LensAction::None;
        }

        if self.tunnel_up || allow_local {
            self.mode = LensMode::Loading;
            LensAction::Fetch {
                req_id: self.active_req_id,
                target,
            }
        } else {
            self.mode = LensMode::Error;
            self.error_message = Some("Puente SSH desconectado".into());
            LensAction::None
        }
    }

    /// Explicitly opens a target immediately (e.g. from panel click, `lens` push, or history).
    pub fn open_immediate(&mut self, target: impl Into<String>, allow_local: bool) -> LensAction {
        if self.mode == LensMode::Pinned {
            self.mode = LensMode::Showing;
        }
        let _ = self.hover_start(target);
        self.debounce_fire(allow_local)
    }

    /// Cancels current hover/loading or closes popover/panel cleanly (`Esc`).
    pub fn cancel_or_esc(&mut self) -> LensAction {
        if self.mode == LensMode::Idle {
            return LensAction::None;
        }
        let old_req = self.active_req_id;
        let was_loading = self.mode == LensMode::Loading;

        self.active_req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.saturating_add(1);
        self.active_target = None;
        self.shown_req_id = 0;
        self.shown_target = None;
        self.error_message = None;
        self.mode = LensMode::Idle;

        if was_loading && old_req != 0 {
            LensAction::Cancel { req_id: old_req }
        } else {
            LensAction::None
        }
    }

    pub fn pin(&mut self) {
        if self.mode == LensMode::Showing {
            self.mode = LensMode::Pinned;
        }
    }

    pub fn unpin(&mut self) {
        if self.mode == LensMode::Pinned {
            self.mode = LensMode::Showing;
        }
    }

    pub fn toggle_pin(&mut self) {
        match self.mode {
            LensMode::Showing => self.pin(),
            LensMode::Pinned => self.unpin(),
            _ => {}
        }
    }

    /// Delivers an asynchronous fetch result. Strictly enforces `NoStaleResponseShown`
    /// and `CacheStrictlyBounded`.
    pub fn deliver_response(
        &mut self,
        req_id: u64,
        target: &str,
        result: Result<CachedPayload, String>,
    ) -> bool {
        if self.mode != LensMode::Loading
            || req_id != self.active_req_id
            || self.active_target.as_deref() != Some(target)
        {
            return false;
        }

        match result {
            Ok(payload) => {
                let sz = payload.byte_len();
                if sz > self.max_cache_bytes {
                    self.mode = LensMode::Error;
                    self.error_message = Some(format!(
                        "Recurso excede el tope de caché ({} > {} bytes)",
                        sz, self.max_cache_bytes
                    ));
                    return true;
                }
                self.insert_cached(target.to_owned(), payload, sz);
                self.mode = LensMode::Showing;
                self.shown_req_id = req_id;
                self.shown_target = Some(target.to_owned());
                self.error_message = None;
                self.record_history(target);
                true
            }
            Err(err) => {
                self.mode = LensMode::Error;
                self.error_message = Some(err);
                true
            }
        }
    }

    /// Updates an already-visible cached payload in-place (e.g. next PDF page or video frame)
    /// while preserving `CacheStrictlyBounded`.
    pub fn update_active_payload(&mut self, target: &str, payload: CachedPayload) -> bool {
        if !matches!(self.mode, LensMode::Showing | LensMode::Pinned)
            || self.shown_target.as_deref() != Some(target)
        {
            return false;
        }
        let sz = payload.byte_len();
        if sz > self.max_cache_bytes {
            return false;
        }
        self.insert_cached(target.to_owned(), payload, sz);
        true
    }

    pub fn history_back(&mut self, allow_local: bool) -> LensAction {
        if self.history_idx == 0 || self.history.is_empty() {
            return LensAction::None;
        }
        self.history_idx -= 1;
        let target = self.history[self.history_idx].clone();
        self.open_without_push(target, allow_local)
    }

    pub fn history_forward(&mut self, allow_local: bool) -> LensAction {
        if self.history_idx + 1 >= self.history.len() {
            return LensAction::None;
        }
        self.history_idx += 1;
        let target = self.history[self.history_idx].clone();
        self.open_without_push(target, allow_local)
    }

    fn open_without_push(&mut self, target: String, allow_local: bool) -> LensAction {
        let was_pinned = self.mode == LensMode::Pinned;
        if was_pinned {
            self.mode = LensMode::Showing;
        }
        let _ = self.hover_start(target);
        let action = self.debounce_fire(allow_local);
        if was_pinned && self.mode == LensMode::Showing {
            self.mode = LensMode::Pinned;
        }
        action
    }

    fn record_history(&mut self, target: &str) {
        if self.history.get(self.history_idx).map(String::as_str) == Some(target) {
            return;
        }
        if !self.history.is_empty() && self.history_idx + 1 < self.history.len() {
            self.history.truncate(self.history_idx + 1);
        }
        self.history.push(target.to_owned());
        if self.history.len() > MAX_HISTORY_ENTRIES {
            let drop_n = self.history.len() - MAX_HISTORY_ENTRIES;
            self.history.drain(0..drop_n);
        }
        self.history_idx = self.history.len().saturating_sub(1);
    }

    fn insert_cached(&mut self, target: String, payload: CachedPayload, byte_len: usize) {
        if let Some(prev) = self.cache.remove(&target) {
            self.cache_bytes = self.cache_bytes.saturating_sub(prev.byte_len);
        }
        while self.cache_bytes.saturating_add(byte_len) > self.max_cache_bytes {
            let victim = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(removed) = self.cache.remove(&victim_key) {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed.byte_len);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.cache.insert(
            target.clone(),
            CachedEntry {
                target,
                payload,
                byte_len,
                last_used: self.clock,
            },
        );
        self.cache_bytes = self.cache_bytes.saturating_add(byte_len);
    }

    #[cfg(test)]
    pub fn assert_invariants(&self) {
        assert!(
            self.active_req_id < self.next_req_id,
            "MonotonicReqIds violated"
        );
        let computed: usize = self.cache.values().map(|e| e.byte_len).sum();
        assert_eq!(computed, self.cache_bytes, "cache_bytes accounting drift");
        assert!(
            self.cache_bytes <= self.max_cache_bytes,
            "CacheStrictlyBounded violated: {} > {}",
            self.cache_bytes,
            self.max_cache_bytes
        );
        if matches!(self.mode, LensMode::Showing | LensMode::Pinned) {
            assert_eq!(
                self.shown_req_id, self.active_req_id,
                "NoStaleResponseShown violated (req_id mismatch)"
            );
            assert_eq!(
                self.shown_target, self.active_target,
                "NoStaleResponseShown violated (target mismatch)"
            );
            assert!(self.shown_target.is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FileKind;
    use proptest::prelude::*;

    fn dummy_payload(name: &str, text_len: usize) -> CachedPayload {
        CachedPayload::Document(FileInspectResponse {
            path: name.into(),
            name: name.into(),
            parent: None,
            kind: FileKind::Text,
            mime: "text/plain".into(),
            size: text_len as u64,
            modified_ms: 0,
            language: None,
            text: Some("x".repeat(text_len)),
            truncated: false,
            entries: None,
            media_url: None,
            related_links: Vec::new(),
        })
    }

    #[test]
    fn discards_stale_hover_response_matching_tlaplus_counterexample() {
        let mut m = LensMachine::new(2048);
        m.set_tunnel_up(true);
        assert_eq!(m.hover_start("a"), LensAction::None);
        let LensAction::Fetch { req_id: id1, .. } = m.debounce_fire(false) else {
            panic!("expected fetch for a");
        };
        assert_eq!(m.hover_start("b"), LensAction::Cancel { req_id: id1 });
        // Late response for "a" arrives while user moved to "b": MUST be ignored.
        assert!(!m.deliver_response(id1, "a", Ok(dummy_payload("a", 32))));
        assert_eq!(m.mode(), LensMode::Debouncing);
        assert_eq!(m.shown_target(), None);
        m.assert_invariants();
    }

    proptest! {
        #[test]
        fn random_interleavings_preserve_all_tlaplus_invariants(
            ops in proptest::collection::vec((0u8..9u8, 0u8..3u8, any::<bool>()), 1..120)
        ) {
            let names = ["a", "b", "c"];
            let mut m = LensMachine::new(700);
            let mut inflight: Vec<(u64, String)> = Vec::new();
            for (op, target_idx, flag) in ops {
                let target = names[target_idx as usize];
                match op {
                    0 => { let _ = m.hover_start(target); }
                    1 => {
                        if let LensAction::Fetch { req_id, target } = m.debounce_fire(false) {
                            inflight.push((req_id, target));
                        }
                    }
                    2 => { let _ = m.cancel_or_esc(); }
                    3 => m.pin(),
                    4 => m.unpin(),
                    5 => m.set_tunnel_up(flag),
                    6 => {
                        if !inflight.is_empty() {
                            let idx = (target_idx as usize) % inflight.len();
                            let (id, tgt) = inflight.remove(idx);
                            let res = if flag {
                                Ok(dummy_payload(&tgt, 200))
                            } else {
                                Err("boom".into())
                            };
                            m.deliver_response(id, &tgt, res);
                        }
                    }
                    7 => { let _ = m.history_back(false); }
                    _ => { let _ = m.history_forward(false); }
                }
                m.assert_invariants();
            }
        }
    }
}
