//! Bounded GPU image and placement store implementing the invariants verified
//! in `KittyGraphics.tla`:
//! 1. `GpuMemoryStrictlyBounded`: `total_bytes <= max_store_bytes`
//! 2. `NoDanglingPlacements`: every placement references an existing stored image
//! 3. `PendingChunkBounded`: `pending.bytes.len() <= max_image_bytes`

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::protocol::{
    KittyAction, KittyCommand, KittyDeleteTarget, KittyMedium, decode_image_payload,
};

pub const DEFAULT_MAX_STORE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorAnchor {
    /// Logical line index counting from the start of scrollback (monotonic as lines scroll).
    pub abs_line: i64,
    /// Zero-based viewport column.
    pub col: usize,
    /// Zero-based viewport row.
    pub viewport_row: usize,
}

#[derive(Clone, Debug)]
pub struct StoredImage {
    pub id: u32,
    pub revision: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
    pub byte_len: usize,
    pub last_used: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub image_id: u32,
    pub placement_id: u32,
    pub anchor_abs_line: i64,
    pub col: usize,
    pub cols: u32,
    pub rows: u32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub z_index: i32,
}

#[derive(Clone, Debug)]
pub struct VisiblePlacement {
    pub image_id: u32,
    pub revision: u64,
    pub placement_id: u32,
    pub width_px: u32,
    pub height_px: u32,
    pub rgba: Arc<[u8]>,
    pub x: f32,
    pub y: f32,
    pub draw_w: f32,
    pub draw_h: f32,
    pub z_index: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyResponse {
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
struct PendingUpload {
    command: KittyCommand,
    anchor: CursorAnchor,
    payload: Vec<u8>,
}

#[derive(Debug)]
pub struct GraphicsStore {
    max_store_bytes: usize,
    max_image_bytes: usize,
    total_bytes: usize,
    clock: u64,
    next_auto_id: u32,
    images: HashMap<u32, StoredImage>,
    /// Keyed by `(image_id, placement_id)` for deterministic O(log n) updates/deletions.
    placements: BTreeMap<(u32, u32), Placement>,
    pending: Option<PendingUpload>,
}

impl Default for GraphicsStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_STORE_BYTES, DEFAULT_MAX_IMAGE_BYTES)
    }
}

impl GraphicsStore {
    pub fn new(max_store_bytes: usize, max_image_bytes: usize) -> Self {
        let max_store_bytes = max_store_bytes.max(4);
        let max_image_bytes = max_image_bytes.min(max_store_bytes).max(4);
        Self {
            max_store_bytes,
            max_image_bytes,
            total_bytes: 0,
            clock: 0,
            next_auto_id: 1_000_000,
            images: HashMap::new(),
            placements: BTreeMap::new(),
            pending: None,
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending.as_ref().map_or(0, |p| p.payload.len())
    }

    /// Processes a single Kitty Graphics APC command at `anchor` and optionally
    /// returns bytes to write back to the PTY (e.g. `OK` / `EINVAL` response).
    pub fn handle_apc(
        &mut self,
        control: &str,
        payload: &[u8],
        anchor: CursorAnchor,
        cell_w: f32,
        cell_h: f32,
    ) -> Option<KittyResponse> {
        let cmd = match KittyCommand::parse(control) {
            Ok(c) => c,
            Err(err) => return format_response(0, 0, 0, Err(&err)),
        };

        // Continuation of an active chunked upload (`m=1` followed by `m=1` or `m=0`).
        if let Some(mut pending) = self.pending.take() {
            let is_continuation = !cmd.has_action_key
                && (cmd.image_id == 0 || cmd.image_id == pending.command.image_id);
            if is_continuation {
                if pending.payload.len().saturating_add(payload.len()) > self.max_image_bytes {
                    // Invariant PendingChunkBounded: drop incomplete upload cleanly.
                    return format_response(
                        pending.command.image_id,
                        pending.command.placement_id,
                        pending.command.quiet,
                        Err("ENOBUFS: chunked image exceeds max_image_bytes"),
                    );
                }
                pending.payload.extend_from_slice(payload);
                if cmd.more_chunks {
                    self.pending = Some(pending);
                    return None;
                }
                let final_cmd = pending.command;
                let final_anchor = pending.anchor;
                let final_payload = pending.payload;
                return self.commit_upload(
                    &final_cmd,
                    &final_payload,
                    final_anchor,
                    cell_w,
                    cell_h,
                );
            }
            // A brand-new command arrived before previous chunk finished: discard stale pending.
        }

        match cmd.action {
            KittyAction::Query => {
                // Only advertise direct (`t=d`) transmission; reject host file probes cleanly.
                if cmd.medium != KittyMedium::Direct {
                    return format_response(
                        cmd.image_id,
                        cmd.placement_id,
                        cmd.quiet,
                        Err("ENOTSUP: only direct transmission t=d is permitted"),
                    );
                }
                let ok_quiet = if cmd.quiet >= 2 { 0 } else { cmd.quiet };
                // For `a=q`, spec requires replying OK (unless q=2 suppresses even OK in non-query).
                if cmd.quiet == 2 {
                    None
                } else {
                    format_response(cmd.image_id, cmd.placement_id, ok_quiet, Ok(()))
                }
            }
            KittyAction::Delete => {
                let target = cmd
                    .delete
                    .unwrap_or(KittyDeleteTarget::AllVisible { free_data: false });
                self.handle_delete(&cmd, target, anchor);
                None
            }
            KittyAction::Put => {
                if !self.images.contains_key(&cmd.image_id) {
                    return format_response(
                        cmd.image_id,
                        cmd.placement_id,
                        cmd.quiet,
                        Err("ENOENT: image id not found"),
                    );
                }
                self.place_existing(&cmd, anchor, cell_w, cell_h);
                format_response(cmd.image_id, cmd.placement_id, cmd.quiet, Ok(()))
            }
            KittyAction::Transmit | KittyAction::TransmitAndDisplay => {
                if cmd.medium != KittyMedium::Direct {
                    return format_response(
                        cmd.image_id,
                        cmd.placement_id,
                        cmd.quiet,
                        Err("ENOTSUP: only direct transmission t=d is permitted"),
                    );
                }
                if cmd.more_chunks {
                    if payload.len() > self.max_image_bytes {
                        return format_response(
                            cmd.image_id,
                            cmd.placement_id,
                            cmd.quiet,
                            Err("ENOBUFS: chunk exceeds max_image_bytes"),
                        );
                    }
                    self.pending = Some(PendingUpload {
                        command: cmd,
                        anchor,
                        payload: payload.to_vec(),
                    });
                    return None;
                }
                self.commit_upload(&cmd, payload, anchor, cell_w, cell_h)
            }
            KittyAction::Frame | KittyAction::Animate | KittyAction::Compose => format_response(
                cmd.image_id,
                cmd.placement_id,
                cmd.quiet,
                Err("ENOTSUP: animation frames not yet supported"),
            ),
        }
    }

    fn commit_upload(
        &mut self,
        cmd: &KittyCommand,
        payload: &[u8],
        anchor: CursorAnchor,
        cell_w: f32,
        cell_h: f32,
    ) -> Option<KittyResponse> {
        let (width, height, rgba) = match decode_image_payload(
            payload,
            cmd.format,
            cmd.src_width,
            cmd.src_height,
            cmd.zlib_compressed,
            self.max_image_bytes,
        ) {
            Ok(decoded) => decoded,
            Err(err) => {
                return format_response(cmd.image_id, cmd.placement_id, cmd.quiet, Err(&err));
            }
        };

        let byte_len = rgba.len();
        if byte_len > self.max_store_bytes {
            return format_response(
                cmd.image_id,
                cmd.placement_id,
                cmd.quiet,
                Err("ENOBUFS: image exceeds max_store_bytes"),
            );
        }

        let image_id = if cmd.image_id != 0 {
            cmd.image_id
        } else {
            let id = self.next_auto_id;
            self.next_auto_id = self.next_auto_id.wrapping_add(1).max(1_000_000);
            id
        };

        // Remove previous image with the same ID first so byte accounting is exact.
        if let Some(prev) = self.images.remove(&image_id) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.byte_len);
        }

        // Invariant GpuMemoryStrictlyBounded + NoDanglingPlacements: evict LRU until `byte_len` fits.
        while self.total_bytes.saturating_add(byte_len) > self.max_store_bytes {
            let Some((&victim_id, _)) = self.images.iter().min_by_key(|(_, img)| img.last_used)
            else {
                break;
            };
            self.remove_image_and_placements(victim_id);
        }

        self.clock = self.clock.saturating_add(1);
        let revision = self.clock;
        self.images.insert(
            image_id,
            StoredImage {
                id: image_id,
                revision,
                width,
                height,
                rgba: Arc::from(rgba),
                byte_len,
                last_used: self.clock,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(byte_len);

        if cmd.action == KittyAction::TransmitAndDisplay {
            let mut place_cmd = cmd.clone();
            place_cmd.image_id = image_id;
            self.place_existing(&place_cmd, anchor, cell_w, cell_h);
        }

        format_response(image_id, cmd.placement_id, cmd.quiet, Ok(()))
    }

    fn place_existing(
        &mut self,
        cmd: &KittyCommand,
        anchor: CursorAnchor,
        cell_w: f32,
        cell_h: f32,
    ) {
        let Some(img) = self.images.get_mut(&cmd.image_id) else {
            return;
        };
        self.clock = self.clock.saturating_add(1);
        img.last_used = self.clock;
        let cw = cell_w.max(1.0);
        let ch = cell_h.max(1.0);
        let cols = if cmd.cols > 0 {
            cmd.cols
        } else {
            ((img.width as f32) / cw).ceil().max(1.0) as u32
        };
        let rows = if cmd.rows > 0 {
            cmd.rows
        } else {
            ((img.height as f32) / ch).ceil().max(1.0) as u32
        };

        let placement = Placement {
            image_id: cmd.image_id,
            placement_id: cmd.placement_id,
            anchor_abs_line: anchor.abs_line,
            col: anchor.col,
            cols,
            rows,
            offset_x: cmd.offset_x,
            offset_y: cmd.offset_y,
            z_index: cmd.z_index,
        };
        self.placements
            .insert((cmd.image_id, cmd.placement_id), placement);
    }

    fn handle_delete(
        &mut self,
        cmd: &KittyCommand,
        target: KittyDeleteTarget,
        anchor: CursorAnchor,
    ) {
        match target {
            KittyDeleteTarget::AllVisible { free_data } => {
                self.placements.clear();
                if free_data {
                    self.images.clear();
                    self.total_bytes = 0;
                    self.pending = None;
                }
            }
            KittyDeleteTarget::ById { free_data } => {
                if cmd.placement_id != 0 {
                    self.placements.remove(&(cmd.image_id, cmd.placement_id));
                    if free_data
                        && !self
                            .placements
                            .keys()
                            .any(|(img_id, _)| *img_id == cmd.image_id)
                    {
                        self.remove_image_and_placements(cmd.image_id);
                    }
                } else if free_data {
                    self.remove_image_and_placements(cmd.image_id);
                } else {
                    self.placements
                        .retain(|(img_id, _), _| *img_id != cmd.image_id);
                }
            }
            KittyDeleteTarget::AtCursor { free_data } => {
                let mut touched = Vec::new();
                self.placements.retain(|_, p| {
                    let hit = anchor.abs_line >= p.anchor_abs_line
                        && anchor.abs_line < p.anchor_abs_line + i64::from(p.rows)
                        && anchor.col >= p.col
                        && anchor.col < p.col + (p.cols as usize);
                    if hit {
                        touched.push(p.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.gc_unreferenced(&touched);
                }
            }
            KittyDeleteTarget::AtCell { free_data } => {
                let x = cmd.crop_x.saturating_sub(1) as usize;
                let y = cmd.crop_y.saturating_sub(1) as i64;
                let mut touched = Vec::new();
                self.placements.retain(|_, p| {
                    let hit = p.col == x && p.anchor_abs_line == y;
                    if hit {
                        touched.push(p.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.gc_unreferenced(&touched);
                }
            }
            KittyDeleteTarget::ByColumn { free_data } => {
                let col = cmd.crop_x.saturating_sub(1) as usize;
                let mut touched = Vec::new();
                self.placements.retain(|_, p| {
                    let hit = col >= p.col && col < p.col + (p.cols as usize);
                    if hit {
                        touched.push(p.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.gc_unreferenced(&touched);
                }
            }
            KittyDeleteTarget::ByRow { free_data } => {
                let row = cmd.crop_y.saturating_sub(1) as i64;
                let mut touched = Vec::new();
                self.placements.retain(|_, p| {
                    let hit =
                        row >= p.anchor_abs_line && row < p.anchor_abs_line + i64::from(p.rows);
                    if hit {
                        touched.push(p.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.gc_unreferenced(&touched);
                }
            }
            KittyDeleteTarget::ByZIndex { free_data } => {
                let mut touched = Vec::new();
                self.placements.retain(|_, p| {
                    let hit = p.z_index == cmd.z_index;
                    if hit {
                        touched.push(p.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.gc_unreferenced(&touched);
                }
            }
        }
    }

    fn gc_unreferenced(&mut self, candidates: &[u32]) {
        for &id in candidates {
            if !self.placements.keys().any(|(img_id, _)| *img_id == id) {
                self.remove_image_and_placements(id);
            }
        }
    }

    fn remove_image_and_placements(&mut self, image_id: u32) {
        if let Some(removed) = self.images.remove(&image_id) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.byte_len);
        }
        self.placements.retain(|(img_id, _), _| *img_id != image_id);
    }

    /// Computes all currently visible placements sorted by `(z_index, image_id, placement_id)`.
    pub fn visible_placements(
        &self,
        viewport_top_abs_line: i64,
        screen_lines: usize,
        cell_w: f32,
        cell_h: f32,
    ) -> Vec<VisiblePlacement> {
        let viewport_bottom = viewport_top_abs_line + screen_lines as i64;
        let mut out = Vec::new();
        for p in self.placements.values() {
            let p_bottom = p.anchor_abs_line + i64::from(p.rows);
            if p_bottom <= viewport_top_abs_line || p.anchor_abs_line >= viewport_bottom {
                continue;
            }
            let Some(img) = self.images.get(&p.image_id) else {
                continue;
            };
            let rel_row = (p.anchor_abs_line - viewport_top_abs_line) as f32;
            let x = (p.col as f32) * cell_w + (p.offset_x as f32);
            let y = rel_row * cell_h + (p.offset_y as f32);
            let box_w = (p.cols as f32) * cell_w;
            let box_h = (p.rows as f32) * cell_h;
            // Preserve aspect ratio within requested cell box.
            let scale = (box_w / (img.width.max(1) as f32)).min(box_h / (img.height.max(1) as f32));
            let draw_w = (img.width as f32 * scale).max(1.0);
            let draw_h = (img.height as f32 * scale).max(1.0);

            out.push(VisiblePlacement {
                image_id: p.image_id,
                revision: img.revision,
                placement_id: p.placement_id,
                width_px: img.width,
                height_px: img.height,
                rgba: Arc::clone(&img.rgba),
                x,
                y,
                draw_w,
                draw_h,
                z_index: p.z_index,
            });
        }
        out.sort_by_key(|v| (v.z_index, v.image_id, v.placement_id));
        out
    }

    #[cfg(test)]
    pub fn assert_invariants(&self) {
        let computed: usize = self.images.values().map(|i| i.byte_len).sum();
        assert_eq!(computed, self.total_bytes, "total_bytes accounting drift");
        assert!(
            self.total_bytes <= self.max_store_bytes,
            "GpuMemoryStrictlyBounded violated: {} > {}",
            self.total_bytes,
            self.max_store_bytes
        );
        for (img_id, _) in self.placements.keys() {
            assert!(
                self.images.contains_key(img_id),
                "NoDanglingPlacements violated: missing image_id {img_id}"
            );
        }
        assert!(
            self.pending_bytes() <= self.max_image_bytes,
            "PendingChunkBounded violated"
        );
    }
}

fn format_response(
    image_id: u32,
    placement_id: u32,
    quiet: u8,
    result: Result<(), &str>,
) -> Option<KittyResponse> {
    match result {
        Ok(()) if quiet >= 1 => None,
        Err(_) if quiet >= 2 => None,
        Ok(()) => {
            let mut ctrl = String::new();
            if image_id != 0 {
                ctrl.push_str(&format!("i={image_id}"));
            }
            if placement_id != 0 {
                if !ctrl.is_empty() {
                    ctrl.push(',');
                }
                ctrl.push_str(&format!("p={placement_id}"));
            }
            Some(KittyResponse {
                bytes: format!("\x1b_G{ctrl};OK\x1b\\").into_bytes(),
            })
        }
        Err(msg) => {
            let mut ctrl = String::new();
            if image_id != 0 {
                ctrl.push_str(&format!("i={image_id}"));
            }
            if placement_id != 0 {
                if !ctrl.is_empty() {
                    ctrl.push(',');
                }
                ctrl.push_str(&format!("p={placement_id}"));
            }
            Some(KittyResponse {
                bytes: format!("\x1b_G{ctrl};{msg}\x1b\\").into_bytes(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use proptest::prelude::*;

    fn rgba_b64(pixels: usize) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .encode(vec![200u8; pixels * 4])
            .into_bytes()
    }

    #[test]
    fn query_accepts_direct_and_rejects_host_file_probe() {
        let mut store = GraphicsStore::default();
        let ok = store
            .handle_apc(
                "a=q,t=d,f=32,s=1,v=1,i=31",
                &rgba_b64(1),
                CursorAnchor::default(),
                8.0,
                16.0,
            )
            .expect("query response");
        assert_eq!(ok.bytes, b"\x1b_Gi=31;OK\x1b\\");

        let denied = store
            .handle_apc(
                "a=q,t=f,f=32,s=1,v=1,i=32",
                b"L2V0Yy9wYXNzd2Q=",
                CursorAnchor::default(),
                8.0,
                16.0,
            )
            .expect("denied response");
        assert!(String::from_utf8_lossy(&denied.bytes).contains("ENOTSUP"));
        store.assert_invariants();
    }

    #[test]
    fn transmit_place_chunked_and_delete_preserve_all_invariants() {
        let mut store = GraphicsStore::new(16, 16); // max 4 RGBA pixels total
        let b64 = rgba_b64(3); // 12 bytes
        let mid = b64.len() / 2;
        assert!(
            store
                .handle_apc(
                    "a=t,t=d,f=32,s=3,v=1,i=7,m=1,q=2",
                    &b64[..mid],
                    CursorAnchor {
                        abs_line: 2,
                        col: 4,
                        viewport_row: 2,
                    },
                    8.0,
                    16.0,
                )
                .is_none()
        );
        assert!(
            store
                .handle_apc("m=0", &b64[mid..], CursorAnchor::default(), 8.0, 16.0,)
                .is_none()
        );
        store.assert_invariants();
        assert_eq!(store.image_count(), 1);
        assert_eq!(store.total_bytes(), 12);

        // Place image 7.
        store.handle_apc(
            "a=p,i=7,p=1,c=3,r=1,z=0,C=1,q=2",
            b"",
            CursorAnchor {
                abs_line: 2,
                col: 4,
                viewport_row: 2,
            },
            8.0,
            16.0,
        );
        assert_eq!(store.placement_count(), 1);

        // Upload second 12-byte image: must evict image 7 AND its placement atomically.
        store.handle_apc(
            "a=T,t=d,f=32,s=3,v=1,i=8,p=1,q=2",
            &rgba_b64(3),
            CursorAnchor {
                abs_line: 5,
                col: 0,
                viewport_row: 5,
            },
            8.0,
            16.0,
        );
        store.assert_invariants();
        assert_eq!(store.image_count(), 1);
        assert_eq!(store.placement_count(), 1);
        let vis = store.visible_placements(0, 24, 8.0, 16.0);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].image_id, 8);
    }

    #[test]
    fn decodes_real_png_image() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 2, 2);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ])
            .unwrap();
        }
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(&png_bytes)
            .into_bytes();
        let mut store = GraphicsStore::default();
        store.handle_apc(
            "a=T,t=d,f=100,i=99,p=1,c=4,r=2,q=2",
            &b64,
            CursorAnchor {
                abs_line: 1,
                col: 2,
                viewport_row: 1,
            },
            8.0,
            16.0,
        );
        store.assert_invariants();
        let vis = store.visible_placements(0, 24, 8.0, 16.0);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].width_px, 2);
        assert_eq!(vis[0].height_px, 2);
    }

    proptest! {
        #[test]
        fn arbitrary_sequence_of_ops_never_violates_store_invariants(
            ops in proptest::collection::vec((0u8..5u8, 1u32..5u32, 0u32..3u32, 1usize..5usize), 1..60)
        ) {
            let mut store = GraphicsStore::new(24, 16);
            for (op, id, pid, pixels) in ops {
                let anchor = CursorAnchor { abs_line: 1, col: 0, viewport_row: 1 };
                match op {
                    0 => {
                        let ctrl = format!("a=t,t=d,f=32,s={pixels},v=1,i={id},q=2");
                        store.handle_apc(&ctrl, &rgba_b64(pixels), anchor, 8.0, 16.0);
                    }
                    1 => {
                        let ctrl = format!("a=T,t=d,f=32,s={pixels},v=1,i={id},p={pid},q=2");
                        store.handle_apc(&ctrl, &rgba_b64(pixels), anchor, 8.0, 16.0);
                    }
                    2 => {
                        let ctrl = format!("a=p,i={id},p={pid},c=2,r=1,q=2");
                        store.handle_apc(&ctrl, b"", anchor, 8.0, 16.0);
                    }
                    3 => {
                        let ctrl = format!("a=d,d=I,i={id},q=2");
                        store.handle_apc(&ctrl, b"", anchor, 8.0, 16.0);
                    }
                    _ => {
                        store.handle_apc("a=d,d=A,q=2", b"", anchor, 8.0, 16.0);
                    }
                }
                store.assert_invariants();
            }
        }
    }
}
