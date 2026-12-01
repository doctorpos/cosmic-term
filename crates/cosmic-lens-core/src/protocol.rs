//! Bounded length-prefixed wire protocol (`u32 BE len + UTF-8 JSON`) shared
//! between `herdr-lens`, `cosmic-lens-bridge`, and `cosmic-term`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Pdf,
    Html,
    Markdown,
    Diff,
    Csv,
    Json,
    Code,
    Text,
    Directory,
    Binary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DirEntryInfo {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub kind: FileKind,
    pub size: u64,
    pub modified_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtractedRef {
    pub label: String,
    pub path: String,
    pub line: Option<usize>,
    pub kind: FileKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocalSearchHit {
    pub path: String,
    pub name: String,
    pub kind: FileKind,
    pub modified_ms: u64,
    pub size: u64,
    pub snippet: Option<String>,
    pub line: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileInspectResponse {
    pub path: String,
    pub name: String,
    pub parent: Option<String>,
    pub kind: FileKind,
    pub mime: String,
    pub size: u64,
    pub modified_ms: u64,
    pub language: Option<String>,
    pub text: Option<String>,
    pub truncated: bool,
    pub entries: Option<Vec<DirEntryInfo>>,
    pub media_url: Option<String>,
    pub related_links: Vec<ExtractedRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HerdrPaneSummary {
    pub pane_id: String,
    pub workspace_id: String,
    pub workspace_label: String,
    pub tab_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub agent_status: String,
    pub focused: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrayEntry {
    pub path: String,
    pub title: Option<String>,
    pub note: Option<String>,
    pub line: Option<usize>,
    pub kind: FileKind,
    pub added_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct HerdrLiveState {
    pub connected: bool,
    pub focused_pane_id: Option<String>,
    pub focused_cwd: Option<String>,
    pub panes: Vec<HerdrPaneSummary>,
    pub pane_refs: Vec<ExtractedRef>,
    pub pane_urls: Vec<String>,
    pub tray_items: Vec<TrayEntry>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LensEvent {
    State(HerdrLiveState),
    Open {
        path: Option<String>,
        url: Option<String>,
        title: Option<String>,
        note: Option<String>,
        line: Option<usize>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct RagSearchResponse {
    pub query: String,
    pub available: bool,
    pub error: Option<String>,
    pub documents: Vec<Value>,
    pub code: Vec<Value>,
    pub symbols: Vec<Value>,
    pub semantic: Vec<Value>,
    pub local_files: Vec<LocalSearchHit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub repo: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub center: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub relation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct OntologyGraphResponse {
    pub query: String,
    pub available: bool,
    pub center_symbol: Option<Value>,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebLink {
    pub label: String,
    pub href: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebPreviewResponse {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub title: String,
    pub excerpt: String,
    pub text_blocks: Vec<String>,
    pub links: Vec<WebLink>,
    pub iframe_allowed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoMetaInfo {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub fps: f32,
    pub codec: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireRequest {
    pub id: u64,
    #[serde(flatten)]
    pub kind: RequestKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RequestKind {
    Ping,
    State,
    Inspect {
        path: String,
        #[serde(default)]
        cwd: Option<String>,
    },
    ReadBytes {
        path: String,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_chunk_bytes")]
        max_bytes: usize,
    },
    VideoMeta {
        path: String,
    },
    VideoFrame {
        path: String,
        #[serde(default)]
        timestamp_ms: u64,
        #[serde(default = "default_video_width")]
        max_width: u32,
    },
    RagStatus,
    RagSearch {
        query: String,
        #[serde(default = "default_true")]
        semantic: bool,
    },
    RagGraph {
        query: String,
    },
    RagSource {
        repo: String,
        path: String,
        #[serde(default = "default_one")]
        start: usize,
        #[serde(default = "default_lines")]
        lines: usize,
    },
    WebRead {
        url: String,
    },
    Open {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        note: Option<String>,
        #[serde(default)]
        line: Option<usize>,
    },
    Subscribe,
    Cancel {
        target_id: u64,
    },
}

fn default_chunk_bytes() -> usize {
    4 * 1024 * 1024
}

fn default_video_width() -> u32 {
    960
}

fn default_true() -> bool {
    true
}

fn default_one() -> usize {
    1
}

fn default_lines() -> usize {
    120
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireResponse {
    pub id: u64,
    #[serde(flatten)]
    pub payload: ResponsePayload,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponsePayload {
    Pong {
        version: String,
        uptime_seconds: u64,
        rss_kb: Option<u64>,
    },
    State {
        herdr: HerdrLiveState,
        captures: Vec<DirEntryInfo>,
        home: Option<String>,
        rss_kb: Option<u64>,
    },
    Inspect {
        doc: FileInspectResponse,
    },
    Bytes {
        path: String,
        mime: String,
        total_size: u64,
        offset: u64,
        data_b64: String,
        eof: bool,
    },
    VideoMeta {
        meta: VideoMetaInfo,
    },
    VideoFrame {
        path: String,
        timestamp_ms: u64,
        format: String,
        data_b64: String,
    },
    RagStatus {
        status: Value,
    },
    RagSearch {
        result: RagSearchResponse,
    },
    RagGraph {
        graph: OntologyGraphResponse,
    },
    RagSource {
        source: Value,
    },
    WebRead {
        preview: WebPreviewResponse,
    },
    Opened {
        path: Option<String>,
        receivers: usize,
    },
    Subscribed,
    Cancelled {
        target_id: u64,
    },
    Event {
        event: LensEvent,
    },
    Error {
        code: String,
        message: String,
    },
}

pub fn default_client_socket_path() -> PathBuf {
    if let Ok(custom) = std::env::var("COSMIC_LENS_SOCKET") {
        let t = custom.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/state/herdr-lens/lens.sock");
    }
    PathBuf::from("/tmp/herdr-lens.sock")
}

pub fn encode_request(req: &WireRequest) -> Result<Vec<u8>, String> {
    serde_json::to_vec(req).map_err(|e| format!("encode request failed: {e}"))
}

pub fn decode_response(raw: &[u8]) -> Result<WireResponse, String> {
    serde_json::from_slice(raw).map_err(|e| format!("decode response failed: {e}"))
}

pub fn encode_frame(payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.is_empty() {
        return Err("empty frame payload".into());
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(format!(
            "frame payload {} exceeds limit {}",
            payload.len(),
            MAX_FRAME_BYTES
        ));
    }
    let len = u32::try_from(payload.len()).map_err(|_| "frame length overflow".to_owned())?;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(format!("read frame length failed: {e}")),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(format!(
            "invalid frame length {len} (limit {MAX_FRAME_BYTES})"
        ));
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|e| format!("read frame body failed: {e}"))?;
    Ok(Some(buf))
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), String> {
    let framed = encode_frame(payload)?;
    writer
        .write_all(&framed)
        .await
        .map_err(|e| format!("write frame failed: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush frame failed: {e}"))?;
    Ok(())
}
