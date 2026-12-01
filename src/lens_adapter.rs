// SPDX-License-Identifier: GPL-3.0-only
//! Thin native GPU adapter connecting `cosmic-term` (`libcosmic` / `iced` / `wgpu`)
//! to `cosmic-lens-core` and the private `0600` Unix socket (`cosmic-lens-bridge`).

use std::any::TypeId;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use cosmic::{
    Element, Renderer, action,
    app::Task,
    iced::{
        self, Alignment, Background, Border, Color, Length, Padding, Point, Rectangle, Shadow,
        Size, Subscription, Vector,
        futures::SinkExt,
        mouse, stream,
        widget::{Stack, canvas},
    },
    style,
    theme::Theme,
    widget::{self, Canvas, button, image, mouse_area, scrollable, text_input},
};
use cosmic_lens_core::{
    CachedPayload, DecodedImage, DecodedPdfPage, DirEntryInfo, FileInspectResponse, FileKind,
    GraphLayout, HerdrLiveState, HoverCandidate, LensAction, LensEvent, LensMachine, LensMode,
    OntologyGraphResponse, RagSearchResponse, RequestKind, ResponsePayload, WireRequest,
    WireResponse,
    client::LensClient,
    media,
    protocol::{
        decode_response, default_client_socket_path, encode_request, read_frame, write_frame,
    },
    security,
};
use tokio::net::UnixStream;

const HOVER_DEBOUNCE_MS: u64 = 80;
const POPOVER_W: f32 = 520.0;
const POPOVER_H: f32 = 420.0;

#[derive(Clone, Debug)]
pub struct HoverEvent {
    pub candidate: HoverCandidate,
    pub anchor: Point,
    pub viewport: Size,
    pub local_cwd: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelTab {
    Preview,
    Rag,
    Graph,
    Herdr,
}

#[derive(Clone, Debug)]
pub enum LensMsg {
    Hover(Option<Box<HoverEvent>>),
    DebounceTick(u64),
    PopoverEnter,
    PopoverExit,
    TogglePanel,
    OpenPanelRag,
    CloseAll,
    SetTab(PanelTab),
    OpenTarget(String),
    Back,
    Forward,
    TogglePin,
    OpenExternalUrl(String),
    FetchExternalUrl(String),
    ExternalUrlReady {
        url: String,
        result: Result<Box<cosmic_lens_core::WebPreviewResponse>, String>,
    },
    FetchDone {
        req_id: u64,
        target: String,
        result: Result<Box<CachedPayload>, String>,
    },
    PdfPageDelta(isize),
    PdfPageReady {
        target: String,
        page: Box<DecodedPdfPage>,
    },
    VideoSeekDelta(i64),
    VideoFrameReady {
        target: String,
        timestamp_ms: u64,
        frame: Box<DecodedImage>,
    },
    RagInputChanged(String),
    RagSubmit,
    RagSearchDone(Result<Box<RagSearchResponse>, String>),
    RagGraphQuery(String),
    RagGraphDone(Result<Box<OntologyGraphResponse>, String>),
    BridgeStatus(bool),
    LiveEvent(Box<LensEvent>),
    StateLoaded(Result<Box<(HerdrLiveState, Vec<DirEntryInfo>)>, String>),
    RefreshState,
}

pub struct LensAdapter {
    client: LensClient,
    machine: LensMachine,
    panel_open: bool,
    panel_tab: PanelTab,
    pointer_in_popover: bool,
    anchor: Point,
    viewport: Size,
    last_local_cwd: Option<PathBuf>,
    rag_query: String,
    rag_input_id: widget::Id,
    rag_loading: bool,
    rag_results: Option<RagSearchResponse>,
    rag_error: Option<String>,
    graph_loading: bool,
    graph_layout: GraphLayout,
    graph_error: Option<String>,
    herdr_state: HerdrLiveState,
    captures: Vec<DirEntryInfo>,
    /// Cached GPU handle for the currently displayed image/PDF/video frame.
    cached_handle: Option<(String, usize, image::Handle)>,
}

impl Default for LensAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl LensAdapter {
    pub fn new() -> Self {
        Self {
            client: LensClient::default(),
            machine: LensMachine::default(),
            panel_open: false,
            panel_tab: PanelTab::Rag,
            pointer_in_popover: false,
            anchor: Point::new(80.0, 80.0),
            viewport: Size::new(1280.0, 800.0),
            last_local_cwd: None,
            rag_query: String::new(),
            rag_input_id: widget::Id::unique(),
            rag_loading: false,
            rag_results: None,
            rag_error: None,
            graph_loading: false,
            graph_layout: GraphLayout::default(),
            graph_error: None,
            herdr_state: HerdrLiveState::default(),
            captures: Vec::new(),
            cached_handle: None,
        }
    }

    pub fn is_panel_open(&self) -> bool {
        self.panel_open
    }

    pub fn is_overlay_active(&self) -> bool {
        self.panel_open || self.machine.mode() != LensMode::Idle
    }

    pub fn active_external_url(&self) -> Option<String> {
        match self.machine.shown_payload() {
            Some(CachedPayload::Web(w)) => Some(w.final_url.clone()),
            _ => None,
        }
    }

    pub fn subscription(&self) -> Subscription<LensMsg> {
        struct BridgeSubscription;

        Subscription::run_with(TypeId::of::<BridgeSubscription>(), |_| {
            stream::channel(
                64,
                |mut output: iced::futures::channel::mpsc::Sender<LensMsg>| async move {
                    let socket_path = default_client_socket_path();
                    let mut backoff = Duration::from_secs(1);

                    loop {
                        match UnixStream::connect(&socket_path).await {
                            Ok(mut stream) => {
                                backoff = Duration::from_secs(1);
                                let _ = output.send(LensMsg::BridgeStatus(true)).await;
                                let sub = WireRequest {
                                    id: 1,
                                    kind: RequestKind::Subscribe,
                                };
                                if let Ok(bytes) = encode_request(&sub)
                                    && write_frame(&mut stream, &bytes).await.is_ok()
                                {
                                    while let Ok(Some(raw)) = read_frame(&mut stream).await {
                                        if let Ok(WireResponse {
                                            payload: ResponsePayload::Event { event },
                                            ..
                                        }) = decode_response(&raw)
                                        {
                                            let _ = output
                                                .send(LensMsg::LiveEvent(Box::new(event)))
                                                .await;
                                        }
                                    }
                                }
                                let _ = output.send(LensMsg::BridgeStatus(false)).await;
                            }
                            Err(_) => {
                                let _ = output.send(LensMsg::BridgeStatus(false)).await;
                            }
                        }
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_secs(8));
                    }
                },
            )
        })
    }

    pub fn update<M: 'static + Send>(&mut self, msg: LensMsg, map: fn(LensMsg) -> M) -> Task<M> {
        match msg {
            LensMsg::BridgeStatus(up) => {
                self.machine.set_tunnel_up(up);
                if up {
                    let client = self.client.clone();
                    return Task::perform(async move { client.fetch_state().await }, move |res| {
                        action::app(map(LensMsg::StateLoaded(res.map(Box::new))))
                    });
                }
            }
            LensMsg::StateLoaded(Ok(boxed)) => {
                let (herdr, captures) = *boxed;
                self.herdr_state = herdr;
                self.captures = captures;
            }
            LensMsg::StateLoaded(Err(_)) => {}
            LensMsg::RefreshState => {
                let client = self.client.clone();
                return Task::perform(async move { client.fetch_state().await }, move |res| {
                    action::app(map(LensMsg::StateLoaded(res.map(Box::new))))
                });
            }
            LensMsg::LiveEvent(event) => match *event {
                LensEvent::State(st) => {
                    self.herdr_state = st;
                }
                LensEvent::Open { path, url, .. } => {
                    if let Some(target) = path.or(url) {
                        self.panel_open = true;
                        self.panel_tab = PanelTab::Preview;
                        return self.start_immediate_open(target, map);
                    }
                }
            },
            LensMsg::Hover(Some(ev)) => {
                if self.panel_open
                    || self.pointer_in_popover
                    || self.machine.mode() == LensMode::Pinned
                {
                    return Task::none();
                }
                self.anchor = ev.anchor;
                self.viewport = ev.viewport;
                self.last_local_cwd = ev.local_cwd;
                let prev_id = self.machine.active_req_id();
                let action_res = self.machine.hover_start(ev.candidate.target);
                let new_id = self.machine.active_req_id();
                let mut tasks = Vec::new();
                if let LensAction::Cancel { req_id } = action_res {
                    tasks.push(self.cancel_remote(req_id, map));
                }
                if new_id != prev_id && self.machine.mode() == LensMode::Debouncing {
                    tasks.push(Task::perform(
                        async move {
                            tokio::time::sleep(Duration::from_millis(HOVER_DEBOUNCE_MS)).await;
                            new_id
                        },
                        move |id| action::app(map(LensMsg::DebounceTick(id))),
                    ));
                }
                return Task::batch(tasks);
            }
            LensMsg::Hover(None) => {
                if !self.panel_open
                    && !self.pointer_in_popover
                    && self.machine.mode() != LensMode::Pinned
                    && let LensAction::Cancel { req_id } = self.machine.cancel_or_esc()
                {
                    return self.cancel_remote(req_id, map);
                }
            }
            LensMsg::DebounceTick(req_id) => {
                if req_id != self.machine.active_req_id()
                    || self.machine.mode() != LensMode::Debouncing
                {
                    return Task::none();
                }
                let act = self.machine.debounce_fire(true);
                return self.execute_action(act, false, map);
            }
            LensMsg::PopoverEnter => {
                self.pointer_in_popover = true;
            }
            LensMsg::PopoverExit => {
                self.pointer_in_popover = false;
                if !self.panel_open
                    && self.machine.mode() != LensMode::Pinned
                    && let LensAction::Cancel { req_id } = self.machine.cancel_or_esc()
                {
                    return self.cancel_remote(req_id, map);
                }
            }
            LensMsg::TogglePanel => {
                self.panel_open = !self.panel_open;
                if self.panel_open {
                    let client = self.client.clone();
                    return Task::batch([
                        text_input::focus(self.rag_input_id.clone()),
                        Task::perform(async move { client.fetch_state().await }, move |res| {
                            action::app(map(LensMsg::StateLoaded(res.map(Box::new))))
                        }),
                    ]);
                }
            }
            LensMsg::OpenPanelRag => {
                self.panel_open = true;
                self.panel_tab = PanelTab::Rag;
                return text_input::focus(self.rag_input_id.clone());
            }
            LensMsg::CloseAll => {
                self.panel_open = false;
                self.pointer_in_popover = false;
                if let LensAction::Cancel { req_id } = self.machine.cancel_or_esc() {
                    return self.cancel_remote(req_id, map);
                }
            }
            LensMsg::SetTab(tab) => {
                self.panel_tab = tab;
                if tab == PanelTab::Rag {
                    return text_input::focus(self.rag_input_id.clone());
                }
            }
            LensMsg::OpenTarget(target) => {
                if self.panel_open {
                    self.panel_tab = PanelTab::Preview;
                }
                return self.start_immediate_open(target, map);
            }
            LensMsg::Back => {
                let act = self.machine.history_back(true);
                self.sync_cached_handle();
                return self.execute_action(act, true, map);
            }
            LensMsg::Forward => {
                let act = self.machine.history_forward(true);
                self.sync_cached_handle();
                return self.execute_action(act, true, map);
            }
            LensMsg::TogglePin => {
                self.machine.toggle_pin();
            }
            LensMsg::OpenExternalUrl(url) => {
                if security::validate_external_url(&url).is_ok() {
                    let _ = open::that_detached(url);
                }
            }
            LensMsg::FetchExternalUrl(url) => {
                let client = self.client.clone();
                let req_id = self.machine.active_req_id().saturating_add(30_000);
                let u = url.clone();
                return Task::perform(
                    async move { client.fetch_web_preview(req_id, &u).await },
                    move |res| {
                        action::app(map(LensMsg::ExternalUrlReady {
                            url,
                            result: res.map(Box::new),
                        }))
                    },
                );
            }
            LensMsg::ExternalUrlReady { url, result } => match result {
                Ok(preview) => {
                    self.machine
                        .update_active_payload(&url, CachedPayload::Web(*preview));
                }
                Err(err) => {
                    let target_key = url.clone();
                    self.machine.update_active_payload(
                        &target_key,
                        CachedPayload::Web(cosmic_lens_core::WebPreviewResponse {
                            url: url.clone(),
                            final_url: url,
                            status: 0,
                            content_type: "text/plain".into(),
                            title: "No se pudo cargar la URL".into(),
                            excerpt: err.clone(),
                            text_blocks: vec![err],
                            links: Vec::new(),
                            iframe_allowed: false,
                        }),
                    );
                }
            },
            LensMsg::FetchDone {
                req_id,
                target,
                result,
            } => {
                if self
                    .machine
                    .deliver_response(req_id, &target, result.map(|b| *b))
                {
                    self.sync_cached_handle();
                }
            }
            LensMsg::PdfPageDelta(delta) => {
                if let Some(CachedPayload::Pdf {
                    doc,
                    page,
                    raw_bytes,
                }) = self.machine.shown_payload()
                {
                    let next_idx = if delta < 0 {
                        page.page_index.saturating_sub(delta.unsigned_abs())
                    } else {
                        (page.page_index + (delta as usize)).min(page.page_count.saturating_sub(1))
                    };
                    if next_idx != page.page_index {
                        let target = doc.path.clone();
                        let bytes = Arc::clone(raw_bytes);
                        return Task::perform(
                            async move {
                                tokio::task::spawn_blocking(move || {
                                    media::decode_pdf_page(bytes, next_idx, 1.5)
                                })
                                .await
                                .ok()
                                .and_then(Result::ok)
                            },
                            move |opt| {
                                if let Some(page) = opt {
                                    action::app(map(LensMsg::PdfPageReady {
                                        target,
                                        page: Box::new(page),
                                    }))
                                } else {
                                    action::none()
                                }
                            },
                        );
                    }
                }
            }
            LensMsg::PdfPageReady { target, page } => {
                if let Some(CachedPayload::Pdf { doc, raw_bytes, .. }) =
                    self.machine.shown_payload().cloned()
                {
                    let updated = CachedPayload::Pdf {
                        doc,
                        page: *page,
                        raw_bytes,
                    };
                    self.machine.update_active_payload(&target, updated);
                    self.sync_cached_handle();
                }
            }
            LensMsg::VideoSeekDelta(delta_ms) => {
                if let Some(CachedPayload::Video {
                    doc,
                    meta,
                    timestamp_ms,
                    ..
                }) = self.machine.shown_payload()
                {
                    let next_ts = if delta_ms < 0 {
                        timestamp_ms.saturating_sub(delta_ms.unsigned_abs())
                    } else {
                        let sum = timestamp_ms.saturating_add(delta_ms as u64);
                        if meta.duration_ms > 0 {
                            sum.min(meta.duration_ms.saturating_sub(500))
                        } else {
                            sum
                        }
                    };
                    let target = doc.path.clone();
                    let client = self.client.clone();
                    let local_only = !self.machine.tunnel_up();
                    let req_id = self.machine.active_req_id();
                    return Task::perform(
                        async move {
                            client
                                .fetch_video_frame(req_id, &target, next_ts, local_only)
                                .await
                                .ok()
                                .map(|frame| (target, next_ts, frame))
                        },
                        move |opt| {
                            if let Some((target, timestamp_ms, frame)) = opt {
                                action::app(map(LensMsg::VideoFrameReady {
                                    target,
                                    timestamp_ms,
                                    frame: Box::new(frame),
                                }))
                            } else {
                                action::none()
                            }
                        },
                    );
                }
            }
            LensMsg::VideoFrameReady {
                target,
                timestamp_ms,
                frame,
            } => {
                if let Some(CachedPayload::Video { doc, meta, .. }) =
                    self.machine.shown_payload().cloned()
                {
                    let updated = CachedPayload::Video {
                        doc,
                        meta,
                        frame: Some(*frame),
                        timestamp_ms,
                    };
                    self.machine.update_active_payload(&target, updated);
                    self.sync_cached_handle();
                }
            }
            LensMsg::RagInputChanged(q) => {
                self.rag_query = q;
            }
            LensMsg::RagSubmit => {
                let q = self.rag_query.trim().to_owned();
                if q.is_empty() {
                    return Task::none();
                }
                self.rag_loading = true;
                self.rag_error = None;
                self.graph_loading = true;
                self.graph_error = None;
                let client1 = self.client.clone();
                let client2 = self.client.clone();
                let q2 = q.clone();
                let req_id = self.machine.active_req_id().saturating_add(10_000);
                return Task::batch([
                    Task::perform(
                        async move { client1.rag_search(req_id, q, true).await },
                        move |res| action::app(map(LensMsg::RagSearchDone(res.map(Box::new)))),
                    ),
                    Task::perform(
                        async move { client2.rag_graph(req_id + 1, q2).await },
                        move |res| action::app(map(LensMsg::RagGraphDone(res.map(Box::new)))),
                    ),
                ]);
            }
            LensMsg::RagSearchDone(res) => {
                self.rag_loading = false;
                match res {
                    Ok(r) => {
                        self.rag_results = Some(*r);
                        self.rag_error = None;
                    }
                    Err(e) => {
                        self.rag_error = Some(e);
                    }
                }
            }
            LensMsg::RagGraphQuery(q) => {
                self.panel_tab = PanelTab::Graph;
                self.rag_query = q.clone();
                self.graph_loading = true;
                self.graph_error = None;
                let client = self.client.clone();
                let req_id = self.machine.active_req_id().saturating_add(20_000);
                return Task::perform(
                    async move { client.rag_graph(req_id, q).await },
                    move |res| action::app(map(LensMsg::RagGraphDone(res.map(Box::new)))),
                );
            }
            LensMsg::RagGraphDone(res) => {
                self.graph_loading = false;
                match res {
                    Ok(g) => {
                        self.graph_layout = GraphLayout::from_response(&g);
                        self.graph_error = g.error;
                    }
                    Err(e) => {
                        self.graph_error = Some(e);
                    }
                }
            }
        }
        Task::none()
    }

    fn start_immediate_open<M: 'static + Send>(
        &mut self,
        target: String,
        map: fn(LensMsg) -> M,
    ) -> Task<M> {
        let act = self.machine.open_immediate(target, true);
        self.sync_cached_handle();
        self.execute_action(act, true, map)
    }

    fn execute_action<M: 'static + Send>(
        &mut self,
        act: LensAction,
        allow_external_http: bool,
        map: fn(LensMsg) -> M,
    ) -> Task<M> {
        match act {
            LensAction::None => {
                self.sync_cached_handle();
                Task::none()
            }
            LensAction::Cancel { req_id } => self.cancel_remote(req_id, map),
            LensAction::Fetch { req_id, target } => {
                let client = self.client.clone();
                let local_cwd = self.last_local_cwd.clone();
                let prefer_remote = self.machine.tunnel_up();
                let target_clone = target.clone();
                Task::perform(
                    async move {
                        client
                            .resolve_target_with_policy(
                                req_id,
                                &target_clone,
                                local_cwd.as_deref(),
                                prefer_remote,
                                allow_external_http,
                            )
                            .await
                    },
                    move |result| {
                        action::app(map(LensMsg::FetchDone {
                            req_id,
                            target,
                            result: result.map(Box::new),
                        }))
                    },
                )
            }
        }
    }

    fn cancel_remote<M: 'static + Send>(&self, req_id: u64, _map: fn(LensMsg) -> M) -> Task<M> {
        if !self.machine.tunnel_up() {
            return Task::none();
        }
        let client = self.client.clone();
        Task::perform(
            async move {
                let _ = client
                    .request(req_id + 100_000, RequestKind::Cancel { target_id: req_id })
                    .await;
            },
            |_| action::none(),
        )
    }

    fn sync_cached_handle(&mut self) {
        let next = match self.machine.shown_payload() {
            Some(CachedPayload::Image { doc, image: img }) => {
                Some((doc.path.clone(), img.byte_len, img))
            }
            Some(CachedPayload::Pdf { doc, page, .. }) => Some((
                format!("{}#p{}", doc.path, page.page_index),
                page.image.byte_len,
                &page.image,
            )),
            Some(CachedPayload::Video {
                doc,
                frame: Some(img),
                timestamp_ms,
                ..
            }) => Some((format!("{}#t{}", doc.path, timestamp_ms), img.byte_len, img)),
            _ => None,
        };
        match next {
            Some((key, sz, img)) => {
                let already = self
                    .cached_handle
                    .as_ref()
                    .is_some_and(|(k, s, _)| *k == key && *s == sz);
                if !already {
                    let handle = image::Handle::from_rgba(img.width, img.height, img.rgba.to_vec());
                    self.cached_handle = Some((key, sz, handle));
                }
            }
            None => {
                self.cached_handle = None;
            }
        }
    }

    /// Keeps a stable `iced::widget::Stack` root so opening/closing the floating
    /// popover or GPU panel never resets `TerminalBox` widget tree state.
    pub fn wrap_view<'a, M: 'static + Clone>(
        &'a self,
        base: Element<'a, M>,
        map: fn(LensMsg) -> M,
    ) -> Element<'a, M> {
        let mut stack = Stack::new().push(base);

        if self.panel_open {
            let panel = self.view_panel(map);
            let overlay = widget::container(panel)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::End)
                .padding(14)
                .class(style::Container::Custom(Box::new(|_| {
                    iced::widget::container::Style {
                        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.28))),
                        ..Default::default()
                    }
                })));
            stack = stack.push(overlay);
        } else if matches!(
            self.machine.mode(),
            LensMode::Loading | LensMode::Showing | LensMode::Pinned | LensMode::Error
        ) {
            let popover = self.view_popover(map);
            let vw = if self.viewport.width.is_finite() {
                self.viewport.width
            } else {
                1280.0
            };
            let vh = if self.viewport.height.is_finite() {
                self.viewport.height
            } else {
                800.0
            };
            let ax = if self.anchor.x.is_finite() {
                self.anchor.x
            } else {
                80.0
            };
            let ay = if self.anchor.y.is_finite() {
                self.anchor.y
            } else {
                80.0
            };
            let max_left = (vw - POPOVER_W - 16.0).max(12.0);
            let left = (ax + 12.0).clamp(12.0, max_left);
            let top = if ay + POPOVER_H + 28.0 <= vh {
                ay + 18.0
            } else {
                (ay - POPOVER_H - 12.0).max(12.0)
            };

            let positioned = widget::container(popover)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(Padding {
                    top,
                    right: 0.0,
                    bottom: 0.0,
                    left,
                });
            stack = stack.push(positioned);
        }

        stack.into()
    }

    fn view_popover<'a, M: 'static + Clone>(&'a self, map: fn(LensMsg) -> M) -> Element<'a, M> {
        let mode_label = match self.machine.mode() {
            LensMode::Loading => "Cargando",
            LensMode::Pinned => "Fijado",
            LensMode::Error => "Aviso",
            _ => "Vista rápida",
        };
        let title_str = self
            .machine
            .active_target()
            .unwrap_or("Sin recurso")
            .rsplit('/')
            .next()
            .unwrap_or("Recurso");

        let header = widget::row::with_children(vec![
            widget::text::heading(title_str).size(15).into(),
            widget::text::caption(mode_label).into(),
            widget::space::horizontal().into(),
            button::text("Atrás").on_press(map(LensMsg::Back)).into(),
            button::text(if self.machine.mode() == LensMode::Pinned {
                "Soltar"
            } else {
                "Fijar"
            })
            .on_press(map(LensMsg::TogglePin))
            .into(),
            button::text("Panel")
                .on_press(map(LensMsg::TogglePanel))
                .into(),
            button::text("Cerrar")
                .on_press(map(LensMsg::CloseAll))
                .into(),
        ])
        .spacing(6)
        .align_y(Alignment::Center);

        let body: Element<'a, M> = self.view_active_payload(map, true);

        let card = widget::container(
            widget::column::with_children(vec![header.into(), body])
                .spacing(8)
                .padding(12),
        )
        .width(Length::Fixed(POPOVER_W))
        .max_height(POPOVER_H)
        .class(card_surface_style());

        mouse_area(card)
            .on_enter(map(LensMsg::PopoverEnter))
            .on_exit(map(LensMsg::PopoverExit))
            .into()
    }

    fn view_panel<'a, M: 'static + Clone>(&'a self, map: fn(LensMsg) -> M) -> Element<'a, M> {
        let status_text = if self.machine.tunnel_up() {
            format!(
                "Puente SSH conectado · {} paneles Herdr · caché {} KB",
                self.herdr_state.panes.len(),
                self.machine.cache_bytes() / 1024
            )
        } else {
            format!(
                "Puente SSH fuera de línea (modo local activo) · caché {} KB",
                self.machine.cache_bytes() / 1024
            )
        };

        let tabs = widget::row::with_children(vec![
            tab_btn(
                "Vista previa",
                self.panel_tab == PanelTab::Preview,
                map(LensMsg::SetTab(PanelTab::Preview)),
            ),
            tab_btn(
                "RAG híbrido",
                self.panel_tab == PanelTab::Rag,
                map(LensMsg::SetTab(PanelTab::Rag)),
            ),
            tab_btn(
                "Grafo ontológico",
                self.panel_tab == PanelTab::Graph,
                map(LensMsg::SetTab(PanelTab::Graph)),
            ),
            tab_btn(
                "Herdr y capturas",
                self.panel_tab == PanelTab::Herdr,
                map(LensMsg::SetTab(PanelTab::Herdr)),
            ),
            widget::space::horizontal().into(),
            button::text("Cerrar (Esc)")
                .on_press(map(LensMsg::CloseAll))
                .into(),
        ])
        .spacing(6)
        .align_y(Alignment::Center);

        let content: Element<'a, M> = match self.panel_tab {
            PanelTab::Preview => self.view_active_payload(map, false),
            PanelTab::Rag => self.view_rag_tab(map),
            PanelTab::Graph => self.view_graph_tab(map),
            PanelTab::Herdr => self.view_herdr_tab(map),
        };

        widget::container(
            widget::column::with_children(vec![
                tabs.into(),
                widget::text::caption(status_text).into(),
                content,
            ])
            .spacing(10)
            .padding(14),
        )
        .width(Length::FillPortion(2))
        .max_width(820.0)
        .height(Length::Fill)
        .class(card_surface_style())
        .into()
    }

    fn view_active_payload<'a, M: 'static + Clone>(
        &'a self,
        map: fn(LensMsg) -> M,
        compact: bool,
    ) -> Element<'a, M> {
        match self.machine.mode() {
            LensMode::Loading => {
                widget::text::body("Cargando recurso desde caché o puente SSH...").into()
            }
            LensMode::Error => widget::text::body(
                self.machine
                    .error_message()
                    .unwrap_or("No se pudo cargar el recurso."),
            )
            .into(),
            LensMode::Showing | LensMode::Pinned => match self.machine.shown_payload() {
                Some(CachedPayload::Image { doc, image: img }) => {
                    let mut col = widget::column::with_children(vec![
                        widget::text::caption(format!(
                            "{} · {} · {} KB",
                            doc.path,
                            img.label,
                            doc.size / 1024
                        ))
                        .into(),
                    ])
                    .spacing(6);
                    if let Some((_, _, handle)) = &self.cached_handle {
                        col = col.push(image(handle.clone()).width(Length::Fill).height(
                            if compact {
                                Length::Fixed(300.0)
                            } else {
                                Length::FillPortion(1)
                            },
                        ));
                    }
                    col.into()
                }
                Some(CachedPayload::Pdf { doc, page, .. }) => {
                    let nav = widget::row::with_children(vec![
                        widget::text::caption(format!("{} · {}", doc.name, page.image.label))
                            .into(),
                        widget::space::horizontal().into(),
                        button::text("Anterior")
                            .on_press(map(LensMsg::PdfPageDelta(-1)))
                            .into(),
                        button::text("Siguiente")
                            .on_press(map(LensMsg::PdfPageDelta(1)))
                            .into(),
                    ])
                    .spacing(6)
                    .align_y(Alignment::Center);

                    let mut col = widget::column::with_children(vec![nav.into()]).spacing(6);
                    if let Some((_, _, handle)) = &self.cached_handle {
                        col = col.push(
                            scrollable(image(handle.clone()).width(Length::Fill))
                                .height(Length::Fill),
                        );
                    }
                    col.into()
                }
                Some(CachedPayload::Video {
                    doc,
                    meta,
                    timestamp_ms,
                    ..
                }) => {
                    let secs = (*timestamp_ms as f64) / 1000.0;
                    let total_secs = (meta.duration_ms as f64) / 1000.0;
                    let controls = widget::row::with_children(vec![
                        widget::text::caption(format!(
                            "{} · {}x{} · {:.1}s / {:.1}s",
                            doc.name, meta.width, meta.height, secs, total_secs
                        ))
                        .into(),
                        widget::space::horizontal().into(),
                        button::text("-5 s")
                            .on_press(map(LensMsg::VideoSeekDelta(-5_000)))
                            .into(),
                        button::text("+5 s")
                            .on_press(map(LensMsg::VideoSeekDelta(5_000)))
                            .into(),
                        button::text("+15 s")
                            .on_press(map(LensMsg::VideoSeekDelta(15_000)))
                            .into(),
                    ])
                    .spacing(6)
                    .align_y(Alignment::Center);

                    let mut col = widget::column::with_children(vec![controls.into()]).spacing(6);
                    if let Some((_, _, handle)) = &self.cached_handle {
                        col = col.push(image(handle.clone()).width(Length::Fill));
                    } else {
                        col = col.push(widget::text::body(
                            "Cuadro de video no disponible (revisa si ffmpeg está instalado).",
                        ));
                    }
                    col.into()
                }
                Some(CachedPayload::Web(web)) => {
                    let mut header_items: Vec<Element<'a, M>> = vec![
                        widget::text::heading(&web.title).size(15).into(),
                        widget::space::horizontal().into(),
                    ];
                    if web.status == 0 {
                        header_items.push(
                            button::text("Cargar vista segura")
                                .on_press(map(LensMsg::FetchExternalUrl(web.final_url.clone())))
                                .into(),
                        );
                    }
                    header_items.push(
                        button::text("Abrir en navegador (o)")
                            .on_press(map(LensMsg::OpenExternalUrl(web.final_url.clone())))
                            .into(),
                    );
                    let header = widget::row::with_children(header_items)
                        .spacing(6)
                        .align_y(Alignment::Center);

                    let meta_line = if web.status == 0 {
                        web.final_url.clone()
                    } else {
                        format!("{} · HTTP {}", web.final_url, web.status)
                    };
                    let mut blocks = widget::column::with_children(vec![
                        widget::text::caption(meta_line).into(),
                    ])
                    .spacing(6);
                    for blk in web.text_blocks.iter().take(if compact { 12 } else { 40 }) {
                        blocks = blocks.push(widget::text::body(blk));
                    }
                    for lnk in web.links.iter().take(if compact { 5 } else { 15 }) {
                        blocks = blocks.push(
                            button::text(format!("Enlace: {}", lnk.label))
                                .on_press(map(LensMsg::OpenTarget(lnk.href.clone()))),
                        );
                    }
                    widget::column::with_children(vec![
                        header.into(),
                        scrollable(blocks).height(Length::Fill).into(),
                    ])
                    .spacing(6)
                    .into()
                }
                Some(CachedPayload::Document(doc)) => self.view_document(doc, map, compact),
                None => widget::text::body("Sin contenido cargado.").into(),
            },
            _ => widget::text::body(
                "Pasa el puntero por cualquier ruta o enlace en la terminal, o busca en el RAG.",
            )
            .into(),
        }
    }

    fn view_document<'a, M: 'static + Clone>(
        &'a self,
        doc: &'a FileInspectResponse,
        map: fn(LensMsg) -> M,
        compact: bool,
    ) -> Element<'a, M> {
        let mut col = widget::column::with_children(vec![
            widget::text::caption(format!("{} · {:?} · {} B", doc.path, doc.kind, doc.size)).into(),
        ])
        .spacing(6);

        if doc.kind == FileKind::Directory {
            let mut list = widget::column::with_capacity(0).spacing(4);
            if let Some(parent) = &doc.parent {
                list = list.push(
                    button::text("Subir a carpeta padre")
                        .on_press(map(LensMsg::OpenTarget(parent.clone()))),
                );
            }
            if let Some(entries) = &doc.entries {
                for ent in entries.iter().take(if compact { 40 } else { 200 }) {
                    let prefix = if ent.is_dir { "[DIR] " } else { "" };
                    list = list.push(
                        button::text(format!("{prefix}{}", ent.name))
                            .on_press(map(LensMsg::OpenTarget(ent.path.clone()))),
                    );
                }
            }
            col = col.push(scrollable(list).height(Length::Fill));
            return col.into();
        }

        if let Some(text) = &doc.text {
            let max_lines = if compact { 60 } else { 400 };
            let numbered: String = text
                .lines()
                .take(max_lines)
                .enumerate()
                .map(|(i, line)| format!("{:>4} │ {line}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            col = col.push(
                scrollable(
                    widget::text::body(numbered)
                        .font(cosmic::font::mono())
                        .size(12.5),
                )
                .height(Length::Fill),
            );
        } else {
            col = col.push(widget::text::body("Archivo binario sin vista de texto."));
        }

        if !doc.related_links.is_empty() {
            let mut links = widget::row::with_capacity(0).spacing(6);
            for rel in doc.related_links.iter().take(4) {
                links = links.push(
                    button::text(rel.label.clone())
                        .on_press(map(LensMsg::OpenTarget(rel.path.clone()))),
                );
            }
            col = col.push(links);
        }

        col.into()
    }

    fn view_rag_tab<'a, M: 'static + Clone>(&'a self, map: fn(LensMsg) -> M) -> Element<'a, M> {
        let search_row = widget::row::with_children(vec![
            text_input::text_input(
                "Buscar en RAG ontológico + vectorial y archivos del workspace...",
                &self.rag_query,
            )
            .id(self.rag_input_id.clone())
            .on_input(move |s| map(LensMsg::RagInputChanged(s)))
            .on_submit(move |_| map(LensMsg::RagSubmit))
            .width(Length::Fill)
            .into(),
            button::suggested("Buscar")
                .on_press(map(LensMsg::RagSubmit))
                .into(),
        ])
        .spacing(8)
        .align_y(Alignment::Center);

        let mut list = widget::column::with_capacity(0).spacing(8);
        if self.rag_loading {
            list = list.push(widget::text::body(
                "Consultando RAG ontológico y vectorial...",
            ));
        }
        if let Some(err) = &self.rag_error {
            list = list.push(widget::text::body(format!("Error RAG: {err}")));
        }

        if let Some(res) = &self.rag_results {
            if !res.symbols.is_empty() {
                list = list.push(widget::text::heading("Símbolos (ontología)").size(14));
                for sym in res.symbols.iter().take(12) {
                    let name = sym
                        .get("name")
                        .or_else(|| sym.get("symbol"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("símbolo");
                    let repo = sym.get("repo").and_then(|v| v.as_str()).unwrap_or("");
                    let path = sym.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let row = widget::row::with_children(vec![
                        widget::text::body(format!("{name} ({repo}) · {path}")).into(),
                        widget::space::horizontal().into(),
                        button::text("Grafo")
                            .on_press(map(LensMsg::RagGraphQuery(name.to_owned())))
                            .into(),
                    ])
                    .spacing(6)
                    .align_y(Alignment::Center);
                    list = list.push(row);
                }
            }

            if !res.documents.is_empty() {
                list = list.push(widget::text::heading("Documentos").size(14));
                for doc in res.documents.iter().take(10) {
                    let repo = doc.get("repo").and_then(|v| v.as_str()).unwrap_or("");
                    let path = doc.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let heading = doc.get("heading").and_then(|v| v.as_str()).unwrap_or(path);
                    list = list.push(widget::text::body(format!("[{repo}] {heading} — {path}")));
                }
            }

            if !res.code.is_empty() {
                list = list.push(widget::text::heading("Código").size(14));
                for item in res.code.iter().take(10) {
                    let repo = item.get("repo").and_then(|v| v.as_str()).unwrap_or("");
                    let path = item.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let line = item.get("line").and_then(|v| v.as_u64()).unwrap_or(1);
                    list = list.push(
                        widget::text::body(format!("{repo}:{path}:{line}"))
                            .font(cosmic::font::mono())
                            .size(12.0),
                    );
                }
            }

            if !res.local_files.is_empty() {
                list = list.push(widget::text::heading("Archivos del workspace").size(14));
                for hit in res.local_files.iter().take(12) {
                    list = list.push(
                        button::text(format!("{} — {}", hit.name, hit.path))
                            .on_press(map(LensMsg::OpenTarget(hit.path.clone()))),
                    );
                }
            }
        }

        widget::column::with_children(vec![
            search_row.into(),
            scrollable(list).height(Length::Fill).into(),
        ])
        .spacing(10)
        .into()
    }

    fn view_graph_tab<'a, M: 'static + Clone>(&'a self, map: fn(LensMsg) -> M) -> Element<'a, M> {
        let search_row = widget::row::with_children(vec![
            text_input::text_input("Símbolo central para grafo ontológico...", &self.rag_query)
                .on_input(move |s| map(LensMsg::RagInputChanged(s)))
                .on_submit(move |_| map(LensMsg::RagSubmit))
                .width(Length::Fill)
                .into(),
            button::suggested("Graficar")
                .on_press(map(LensMsg::RagSubmit))
                .into(),
        ])
        .spacing(8)
        .align_y(Alignment::Center);

        let mut col = widget::column::with_children(vec![search_row.into()]).spacing(8);

        if self.graph_loading {
            col = col.push(widget::text::body("Calculando vecindario ontológico..."));
        } else if let Some(err) = &self.graph_error {
            col = col.push(widget::text::body(format!("Aviso grafo: {err}")));
        }

        if !self.graph_layout.nodes.is_empty() {
            let canvas_el: Element<'a, M> = Canvas::new(OntologyCanvas {
                layout: &self.graph_layout,
                map,
            })
            .width(Length::Fill)
            .height(Length::Fixed(340.0))
            .into();
            col = col.push(canvas_el);

            let mut node_list = widget::column::with_capacity(0).spacing(4);
            for node in &self.graph_layout.nodes {
                let mut r = widget::row::with_children(vec![
                    widget::text::caption(format!(
                        "{} ({} · {})",
                        node.label, node.kind, node.repo
                    ))
                    .into(),
                    widget::space::horizontal().into(),
                    button::text("Centrar")
                        .on_press(map(LensMsg::RagGraphQuery(node.label.clone())))
                        .into(),
                ])
                .spacing(6)
                .align_y(Alignment::Center);
                if let Some(p) = &node.path {
                    r = r.push(button::text("Abrir").on_press(map(LensMsg::OpenTarget(p.clone()))));
                }
                node_list = node_list.push(r);
            }
            col = col.push(scrollable(node_list).height(Length::Fill));
        } else {
            col = col.push(widget::text::body(
                "Escribe un símbolo (por ejemplo FleetConsole) y pulsa Graficar.",
            ));
        }

        col.into()
    }

    fn view_herdr_tab<'a, M: 'static + Clone>(&'a self, map: fn(LensMsg) -> M) -> Element<'a, M> {
        let top = widget::row::with_children(vec![
            widget::text::heading(format!(
                "Paneles Herdr ({}) · Capturas ({})",
                self.herdr_state.panes.len(),
                self.captures.len()
            ))
            .size(14)
            .into(),
            widget::space::horizontal().into(),
            button::text("Actualizar")
                .on_press(map(LensMsg::RefreshState))
                .into(),
        ])
        .align_y(Alignment::Center);

        let mut list = widget::column::with_capacity(0).spacing(6);

        if !self.herdr_state.tray_items.is_empty() {
            list = list.push(widget::text::heading("Bandeja de vista previa").size(13));
            for item in &self.herdr_state.tray_items {
                let label = item.title.as_deref().unwrap_or(&item.path);
                list = list.push(
                    button::text(label.to_owned())
                        .on_press(map(LensMsg::OpenTarget(item.path.clone()))),
                );
            }
        }

        if !self.herdr_state.pane_refs.is_empty() {
            list = list.push(widget::text::heading("Rutas detectadas en el panel activo").size(13));
            for rf in self.herdr_state.pane_refs.iter().take(15) {
                list = list.push(
                    button::text(format!("{} — {}", rf.label, rf.path))
                        .on_press(map(LensMsg::OpenTarget(rf.path.clone()))),
                );
            }
        }

        if !self.captures.is_empty() {
            list = list.push(widget::text::heading("Capturas recientes (~/capturas)").size(13));
            for cap in self.captures.iter().take(12) {
                list = list.push(
                    button::text(cap.name.clone())
                        .on_press(map(LensMsg::OpenTarget(cap.path.clone()))),
                );
            }
        }

        if !self.herdr_state.panes.is_empty() {
            list = list.push(widget::text::heading("Sesiones Herdr activas").size(13));
            for pane in self.herdr_state.panes.iter().take(24) {
                let focus_tag = if pane.focused { " [ACTIVO]" } else { "" };
                let label = format!(
                    "{} · {} ({}){}",
                    pane.workspace_label, pane.title, pane.agent_status, focus_tag
                );
                if let Some(cwd) = &pane.cwd {
                    list = list
                        .push(button::text(label).on_press(map(LensMsg::OpenTarget(cwd.clone()))));
                } else {
                    list = list.push(widget::text::caption(label));
                }
            }
        }

        widget::column::with_children(vec![
            top.into(),
            scrollable(list).height(Length::Fill).into(),
        ])
        .spacing(8)
        .into()
    }
}

struct OntologyCanvas<'a, M> {
    layout: &'a GraphLayout,
    map: fn(LensMsg) -> M,
}

impl<M: Clone> canvas::Program<M, Theme, Renderer> for OntologyCanvas<'_, M> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Action<M>> {
        if let canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) = event
            && let Some(pos) = cursor.position_in(bounds)
        {
            for node in &self.layout.nodes {
                let nx = node.x * bounds.width;
                let ny = node.y * bounds.height;
                let dx = pos.x - nx;
                let dy = pos.y - ny;
                if dx * dx + dy * dy <= 20.0 * 20.0 {
                    return Some(
                        canvas::Action::publish((self.map)(LensMsg::RagGraphQuery(
                            node.label.clone(),
                        )))
                        .and_capture(),
                    );
                }
            }
        }
        None
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry<Renderer>> {
        let cosmic = theme.cosmic();
        let bg: Color = cosmic.primary_container_color().into();
        let accent: Color = cosmic.accent_color().into();
        let on_bg: Color = cosmic.on_bg_color().into();
        let edge_color = Color::from_rgba(on_bg.r, on_bg.g, on_bg.b, 0.35);

        let mut frame = canvas::Frame::new(renderer, bounds.size());
        frame.fill_rectangle(Point::ORIGIN, bounds.size(), bg);

        for edge in &self.layout.edges {
            let (Some(a), Some(b)) = (
                self.layout.nodes.get(edge.from_idx),
                self.layout.nodes.get(edge.to_idx),
            ) else {
                continue;
            };
            let p1 = Point::new(a.x * bounds.width, a.y * bounds.height);
            let p2 = Point::new(b.x * bounds.width, b.y * bounds.height);
            let path = canvas::Path::line(p1, p2);
            frame.stroke(
                &path,
                canvas::Stroke::default()
                    .with_width(1.25)
                    .with_color(edge_color),
            );
        }

        for node in &self.layout.nodes {
            let p = Point::new(node.x * bounds.width, node.y * bounds.height);
            let r = if node.center { 11.0 } else { 7.5 };
            let circle = canvas::Path::circle(p, r);
            frame.fill(
                &circle,
                if node.center {
                    accent
                } else {
                    Color::from_rgba(on_bg.r, on_bg.g, on_bg.b, 0.72)
                },
            );
            frame.fill_text(canvas::Text {
                content: node.label.clone(),
                position: Point::new(p.x + r + 5.0, p.y - 7.0),
                color: on_bg,
                size: 11.5.into(),
                ..canvas::Text::default()
            });
        }

        vec![frame.into_geometry()]
    }
}

fn tab_btn<'a, M: 'static + Clone>(label: &'static str, active: bool, msg: M) -> Element<'a, M> {
    if active {
        button::suggested(label).on_press(msg).into()
    } else {
        button::text(label).on_press(msg).into()
    }
}

fn card_surface_style() -> style::Container<'static> {
    style::Container::Custom(Box::new(|theme| {
        let cosmic = theme.cosmic();
        let bg: Color = cosmic.background(false).base.into();
        let on: Color = cosmic.background(false).on.into();
        let divider: Color = cosmic.background(false).divider.into();
        iced::widget::container::Style {
            icon_color: Some(on),
            text_color: Some(on),
            background: Some(Background::Color(Color::from_rgba(bg.r, bg.g, bg.b, 0.97))),
            border: Border {
                color: divider,
                width: 1.0,
                radius: 8.0.into(),
            },
            shadow: Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.36),
                offset: Vector::new(0.0, 6.0),
                blur_radius: 18.0,
            },
            snap: true,
        }
    }))
}
