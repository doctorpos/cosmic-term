// SPDX-License-Identifier: GPL-3.0-only
//! Safe PTY stream interceptor and GPU texture bridge for Kitty Graphics Protocol
//! in `cosmic-term` (https://github.com/pop-os/cosmic-term/issues/438).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use alacritty_terminal::{
    Term,
    event::{Event, EventListener, Notify, OnResize, WindowSize},
    grid::Dimensions,
    sync::FairMutex,
    tty::Pty,
    vte::ansi::Processor,
};
use cosmic::{
    Renderer,
    iced::{
        Point, Rectangle, Size,
        core::image::{Handle, Image, Renderer as _},
    },
};
use cosmic_kitty_core::{
    CursorAnchor, GraphicsStore, StreamItem, StreamSplitter, VisiblePlacement,
};
use tokio::sync::mpsc;

pub type SharedGraphicsStore = Arc<Mutex<GraphicsStore>>;

#[derive(Clone, Debug)]
pub struct SharedCellMetrics {
    packed: Arc<AtomicU64>,
}

impl SharedCellMetrics {
    pub fn new(cell_w: f32, cell_h: f32) -> Self {
        let m = Self {
            packed: Arc::new(AtomicU64::new(0)),
        };
        m.set(cell_w, cell_h);
        m
    }

    pub fn set(&self, cell_w: f32, cell_h: f32) {
        let w = (cell_w.round().max(1.0) as u32) as u64;
        let h = (cell_h.round().max(1.0) as u32) as u64;
        self.packed.store((w << 32) | h, Ordering::Release);
    }

    pub fn get(&self) -> (u32, u32) {
        let v = self.packed.load(Ordering::Acquire);
        let w = ((v >> 32) as u32).max(1);
        let h = ((v & 0xFFFF_FFFF) as u32).max(1);
        (w, h)
    }
}

pub enum PtyControlMsg {
    Input(Cow<'static, [u8]>),
    Resize(WindowSize),
    Shutdown,
}

#[derive(Clone)]
pub struct KittyPtyNotifier {
    tx: mpsc::UnboundedSender<PtyControlMsg>,
}

impl KittyPtyNotifier {
    pub fn shutdown(&self) {
        let _ = self.tx.send(PtyControlMsg::Shutdown);
    }
}

impl Notify for KittyPtyNotifier {
    fn notify<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) {
        let _ = self.tx.send(PtyControlMsg::Input(bytes.into()));
    }
}

impl OnResize for KittyPtyNotifier {
    fn on_resize(&mut self, window_size: WindowSize) {
        let _ = self.tx.send(PtyControlMsg::Resize(window_size));
    }
}

/// Caches GPU `iced::core::image::Handle` instances keyed by `(image_id, revision)`
/// so static Kitty placements bind in O(1) without re-uploading pixels every frame.
#[derive(Default)]
pub struct KittyHandleCache {
    handles: HashMap<u32, (u64, Handle)>,
}

impl KittyHandleCache {
    pub fn draw_layer(
        &mut self,
        renderer: &mut Renderer,
        placements: &[VisiblePlacement],
        view_position: Point,
        clip_bounds: Rectangle,
        above_text: bool,
    ) {
        if placements.is_empty() {
            if !self.handles.is_empty() {
                self.handles.clear();
            }
            return;
        }

        let live_ids: HashSet<u32> = placements.iter().map(|p| p.image_id).collect();
        self.handles.retain(|id, _| live_ids.contains(id));

        for p in placements {
            let is_above = p.z_index >= 0;
            if is_above != above_text {
                continue;
            }
            let handle = match self.handles.get(&p.image_id) {
                Some((rev, h)) if *rev == p.revision => h.clone(),
                _ => {
                    let h = Handle::from_rgba(p.width_px, p.height_px, p.rgba.to_vec());
                    self.handles.insert(p.image_id, (p.revision, h.clone()));
                    h
                }
            };
            let bounds = Rectangle::new(
                Point::new(view_position.x + p.x, view_position.y + p.y),
                Size::new(p.draw_w, p.draw_h),
            );
            renderer.draw_image(Image::new(handle).snap(true), bounds, clip_bounds);
        }
    }
}

/// Spawns a safe Unix PTY I/O thread that splits Kitty Graphics APC sequences and
/// `CSI 16 t` cell-size queries strictly in stream order under the same `Term` lock
/// so cursor coordinates for every placement are exact and deadlock-free.
#[cfg(unix)]
pub fn spawn_kitty_pty_loop<U>(
    term: Arc<FairMutex<Term<U>>>,
    event_proxy: U,
    mut pty: Pty,
    graphics: SharedGraphicsStore,
    cell_metrics: SharedCellMetrics,
) -> io::Result<KittyPtyNotifier>
where
    U: EventListener + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<PtyControlMsg>();
    let io_file = pty.file().try_clone()?;

    std::thread::Builder::new()
        .name("cosmic-kitty-pty".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
            else {
                log::error!("failed to build kitty pty tokio runtime");
                return;
            };

            rt.block_on(async move {
                // SAFETY: `io_file` is an owned `std::fs::File` cloned from the PTY master fd;
                // its file descriptor remains valid and exclusively owned by `async_fd` until drop.
                let Ok(async_fd) = (unsafe { tokio::io::unix::AsyncFd::register(io_file) }) else {
                    log::error!("failed to register pty fd with AsyncFd");
                    return;
                };

                let mut processor: Processor = Processor::new();
                let mut splitter = StreamSplitter::default();
                let mut read_buf = [0u8; 65_536];
                let mut write_queue: VecDeque<Vec<u8>> = VecDeque::new();
                let mut current_write: Option<(Vec<u8>, usize)> = None;

                loop {
                    let has_writes = current_write.is_some() || !write_queue.is_empty();

                    tokio::select! {
                        msg = rx.recv() => {
                            match msg {
                                Some(PtyControlMsg::Input(bytes)) => {
                                    if !bytes.is_empty() {
                                        write_queue.push_back(bytes.into_owned());
                                    }
                                }
                                Some(PtyControlMsg::Resize(ws)) => {
                                    pty.on_resize(ws);
                                }
                                Some(PtyControlMsg::Shutdown) | None => {
                                    break;
                                }
                            }
                        }
                        readable = async_fd.readable() => {
                            const MAX_LOCKED_READ: usize = 0x10_0000;
                            let Ok(mut guard) = readable else {
                                break;
                            };
                            let mut dirty = false;
                            let mut exited = false;
                            let mut processed_bytes = 0usize;
                            {
                                let mut term_guard = term.lock_unfair();
                                while processed_bytes < MAX_LOCKED_READ {
                                    let read_res = guard.try_io(|inner| inner.get_ref().read(&mut read_buf));
                                    match read_res {
                                        Ok(Ok(0)) => {
                                            exited = true;
                                            break;
                                        }
                                        Ok(Ok(n)) => {
                                            processed_bytes += n;
                                            let items = splitter.feed(&read_buf[..n]);
                                            for item in items {
                                                match item {
                                                    StreamItem::TerminalBytes(bytes) => {
                                                        processor.advance(&mut *term_guard, &bytes);
                                                        dirty = true;
                                                    }
                                                    StreamItem::CellSizeQuery => {
                                                        let (cw, ch) = cell_metrics.get();
                                                        let reply = format!("\x1b[6;{ch};{cw}t");
                                                        write_queue.push_back(reply.into_bytes());
                                                    }
                                                    StreamItem::KittyApc { control, payload } => {
                                                        let grid = term_guard.grid();
                                                        let cursor = grid.cursor.point;
                                                        let history = grid.history_size() as i64;
                                                        let abs_line = history + i64::from(cursor.line.0);
                                                        let anchor = CursorAnchor {
                                                            abs_line,
                                                            col: cursor.column.0,
                                                            viewport_row: cursor.line.0.max(0) as usize,
                                                        };
                                                        let (cw, ch) = cell_metrics.get();
                                                        if let Ok(mut store) = graphics.lock()
                                                            && let Some(resp) = store.handle_apc(
                                                                &control,
                                                                &payload,
                                                                anchor,
                                                                cw as f32,
                                                                ch as f32,
                                                            )
                                                        {
                                                            write_queue.push_back(resp.bytes);
                                                        }
                                                        dirty = true;
                                                    }
                                                }
                                            }
                                        }
                                        Ok(Err(err)) => {
                                            if err.kind() == io::ErrorKind::Interrupted {
                                                continue;
                                            }
                                            if err.kind() == io::ErrorKind::WouldBlock {
                                                break;
                                            }
                                            // EIO on Linux PTY master indicates child exit.
                                            exited = true;
                                            break;
                                        }
                                        Err(_would_block) => {
                                            break;
                                        }
                                    }
                                }
                            }
                            if exited {
                                event_proxy.send_event(Event::Exit);
                                break;
                            }
                            if dirty {
                                event_proxy.send_event(Event::Wakeup);
                            }
                        }
                        writable = async_fd.writable(), if has_writes => {
                            let Ok(mut guard) = writable else {
                                break;
                            };
                            if current_write.is_none() {
                                current_write = write_queue.pop_front().map(|b| (b, 0));
                            }
                            if let Some((buf, off)) = current_write.as_mut() {
                                if *off >= buf.len() {
                                    current_write = None;
                                    continue;
                                }
                                let write_res = guard.try_io(|inner| inner.get_ref().write(&buf[*off..]));
                                match write_res {
                                    Ok(Ok(0)) => {
                                        log::warn!("cosmic-kitty-pty: write returned 0 bytes");
                                        break;
                                    }
                                    Ok(Ok(n)) => {
                                        *off += n;
                                        if *off >= buf.len() {
                                            current_write = None;
                                        }
                                    }
                                    Ok(Err(err))
                                        if err.kind() == io::ErrorKind::WouldBlock
                                            || err.kind() == io::ErrorKind::Interrupted => {}
                                    Ok(Err(err)) => {
                                        log::warn!("cosmic-kitty-pty: write error: {err}");
                                        break;
                                    }
                                    Err(_would_block) => {}
                                }
                            }
                        }
                    }
                }
            });
        })?;

    Ok(KittyPtyNotifier { tx })
}
