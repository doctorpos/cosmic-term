//! Async client talking to the local `0600` Unix socket (`cosmic-lens-bridge`),
//! with optional local PC file inspection (subject to the same security policy)
//! and isolated out-of-process `ffmpeg` frame extraction for local videos.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use tokio::net::UnixStream;
use tokio::process::Command;

use crate::media::{self, DecodedImage};
use crate::protocol::{
    self, DirEntryInfo, FileInspectResponse, FileKind, OntologyGraphResponse, RagSearchResponse,
    RequestKind, ResponsePayload, VideoMetaInfo, WireRequest, WireResponse,
    default_client_socket_path,
};
use crate::security;
use crate::state::CachedPayload;

const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LOCAL_TEXT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LOCAL_MEDIA_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct LensClient {
    socket_path: PathBuf,
}

impl Default for LensClient {
    fn default() -> Self {
        Self::new(default_client_socket_path())
    }
}

impl LensClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn request(&self, id: u64, kind: RequestKind) -> Result<ResponsePayload, String> {
        let req = WireRequest { id, kind };
        let payload = serde_json::to_vec(&req).map_err(|e| format!("encode error: {e}"))?;
        let sock = self.socket_path.clone();

        tokio::time::timeout(SOCKET_TIMEOUT, async move {
            let mut stream = UnixStream::connect(&sock)
                .await
                .map_err(|e| format!("bridge offline ({}): {e}", sock.display()))?;
            protocol::write_frame(&mut stream, &payload).await?;
            let resp_bytes = protocol::read_frame(&mut stream)
                .await?
                .ok_or_else(|| "bridge closed connection".to_owned())?;
            let resp: WireResponse =
                serde_json::from_slice(&resp_bytes).map_err(|e| format!("decode error: {e}"))?;
            Ok::<ResponsePayload, String>(resp.payload)
        })
        .await
        .map_err(|_| "bridge request timed out".to_owned())?
    }

    pub async fn ping(&self) -> bool {
        matches!(
            self.request(1, RequestKind::Ping).await,
            Ok(ResponsePayload::Pong { .. })
        )
    }

    pub async fn fetch_state(
        &self,
    ) -> Result<(crate::protocol::HerdrLiveState, Vec<DirEntryInfo>), String> {
        match self.request(2, RequestKind::State).await? {
            ResponsePayload::State {
                herdr, captures, ..
            } => Ok((herdr, captures)),
            ResponsePayload::Error { message, .. } => Err(message),
            _ => Err("unexpected state response".into()),
        }
    }

    pub async fn rag_search(
        &self,
        req_id: u64,
        query: String,
        semantic: bool,
    ) -> Result<RagSearchResponse, String> {
        match self
            .request(req_id, RequestKind::RagSearch { query, semantic })
            .await?
        {
            ResponsePayload::RagSearch { result } => Ok(result),
            ResponsePayload::Error { message, .. } => Err(message),
            _ => Err("unexpected rag search response".into()),
        }
    }

    pub async fn rag_graph(
        &self,
        req_id: u64,
        query: String,
    ) -> Result<OntologyGraphResponse, String> {
        match self
            .request(req_id, RequestKind::RagGraph { query })
            .await?
        {
            ResponsePayload::RagGraph { graph } => Ok(graph),
            ResponsePayload::Error { message, .. } => Err(message),
            _ => Err("unexpected rag graph response".into()),
        }
    }

    pub async fn fetch_video_frame(
        &self,
        req_id: u64,
        path: &str,
        timestamp_ms: u64,
        local_only: bool,
    ) -> Result<DecodedImage, String> {
        if local_only {
            return extract_local_video_frame(path, timestamp_ms, 960).await;
        }
        match self
            .request(
                req_id,
                RequestKind::VideoFrame {
                    path: path.to_owned(),
                    timestamp_ms,
                    max_width: 960,
                },
            )
            .await?
        {
            ResponsePayload::VideoFrame { data_b64, .. } => {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(data_b64.as_bytes())
                    .map_err(|e| format!("video frame b64 error: {e}"))?;
                tokio::task::spawn_blocking(move || media::decode_image_bytes(&raw, "image/jpeg"))
                    .await
                    .map_err(|e| format!("decode task error: {e}"))?
            }
            ResponsePayload::Error { message, .. } => Err(message),
            _ => Err("unexpected video frame response".into()),
        }
    }

    pub async fn fetch_web_preview(
        &self,
        req_id: u64,
        raw_url: &str,
    ) -> Result<crate::protocol::WebPreviewResponse, String> {
        let trimmed = raw_url.trim();
        let _ = security::validate_external_url(trimmed)?;
        match self
            .request(
                req_id,
                RequestKind::WebRead {
                    url: trimmed.to_owned(),
                },
            )
            .await?
        {
            ResponsePayload::WebRead { preview } => Ok(preview),
            ResponsePayload::Error { message, .. } => Err(message),
            _ => Err("unexpected web response".into()),
        }
    }

    /// Resolves a target (URL, VPS path via bridge, or local PC path when outside SSH).
    pub async fn resolve_target(
        &self,
        req_id: u64,
        target: &str,
        local_cwd: Option<&Path>,
        prefer_remote: bool,
    ) -> Result<CachedPayload, String> {
        self.resolve_target_with_policy(req_id, target, local_cwd, prefer_remote, true)
            .await
    }

    /// Resolves a target with explicit control over whether external `http(s)://` URLs
    /// may be fetched automatically (disabled on passive mouse hover to prevent accidental
    /// outbound requests or IP disclosure).
    pub async fn resolve_target_with_policy(
        &self,
        req_id: u64,
        target: &str,
        local_cwd: Option<&Path>,
        prefer_remote: bool,
        allow_external_http: bool,
    ) -> Result<CachedPayload, String> {
        let trimmed = target.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let _ = security::validate_external_url(trimmed)?;
            if !allow_external_http {
                return Ok(CachedPayload::Web(crate::protocol::WebPreviewResponse {
                    url: trimmed.to_owned(),
                    final_url: trimmed.to_owned(),
                    status: 0,
                    content_type: "text/plain".into(),
                    title: "Enlace externo (sin conexión automática)".into(),
                    excerpt: "Vista segura bajo demanda".into(),
                    text_blocks: vec![
                        "Por seguridad, pasar el puntero sobre una URL no consulta el servidor remoto.".into(),
                        "Pulsa «Cargar vista segura» para traer solo texto limpio desde el VPS, o «o» para abrirlo en tu navegador.".into(),
                    ],
                    links: Vec::new(),
                    iframe_allowed: false,
                }));
            }
            let preview = self.fetch_web_preview(req_id, trimmed).await?;
            return Ok(CachedPayload::Web(preview));
        }

        if prefer_remote {
            match self.fetch_remote_path(req_id, trimmed).await {
                Ok(remote) => return Ok(remote),
                Err(remote_err) => {
                    if let Ok(local) = inspect_local_target(trimmed, local_cwd).await {
                        return Ok(local);
                    }
                    return Err(remote_err);
                }
            }
        }

        match inspect_local_target(trimmed, local_cwd).await {
            Ok(local) => Ok(local),
            Err(local_err) => self
                .fetch_remote_path(req_id, trimmed)
                .await
                .map_err(|_| local_err),
        }
    }

    async fn fetch_remote_path(&self, req_id: u64, path: &str) -> Result<CachedPayload, String> {
        let doc = match self
            .request(
                req_id,
                RequestKind::Inspect {
                    path: path.to_owned(),
                    cwd: None,
                },
            )
            .await?
        {
            ResponsePayload::Inspect { doc } => doc,
            ResponsePayload::Error { message, .. } => return Err(message),
            _ => return Err("unexpected inspect response".into()),
        };

        match doc.kind {
            FileKind::Image => {
                let raw = self
                    .read_remote_all_bytes(req_id, &doc.path, 8 * 1024 * 1024)
                    .await?;
                let mime = doc.mime.clone();
                let image =
                    tokio::task::spawn_blocking(move || media::decode_image_bytes(&raw, &mime))
                        .await
                        .map_err(|e| format!("image decode join error: {e}"))??;
                Ok(CachedPayload::Image { doc, image })
            }
            FileKind::Pdf => {
                let raw = self
                    .read_remote_all_bytes(req_id, &doc.path, 12 * 1024 * 1024)
                    .await?;
                let arc_bytes: Arc<[u8]> = Arc::from(raw);
                let clone_bytes = Arc::clone(&arc_bytes);
                let page = tokio::task::spawn_blocking(move || {
                    media::decode_pdf_page(clone_bytes, 0, 1.5)
                })
                .await
                .map_err(|e| format!("pdf decode join error: {e}"))??;
                Ok(CachedPayload::Pdf {
                    doc,
                    page,
                    raw_bytes: arc_bytes,
                })
            }
            FileKind::Video => {
                let meta = match self
                    .request(
                        req_id,
                        RequestKind::VideoMeta {
                            path: doc.path.clone(),
                        },
                    )
                    .await
                {
                    Ok(ResponsePayload::VideoMeta { meta }) => meta,
                    _ => VideoMetaInfo {
                        path: doc.path.clone(),
                        width: 0,
                        height: 0,
                        duration_ms: 0,
                        fps: 24.0,
                        codec: "unknown".into(),
                    },
                };
                let frame = self
                    .fetch_video_frame(req_id, &doc.path, 0, false)
                    .await
                    .ok();
                Ok(CachedPayload::Video {
                    doc,
                    meta,
                    frame,
                    timestamp_ms: 0,
                })
            }
            _ => Ok(CachedPayload::Document(doc)),
        }
    }

    async fn read_remote_all_bytes(
        &self,
        req_id: u64,
        path: &str,
        cap: usize,
    ) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        while out.len() < cap {
            let remain = (cap - out.len()).min(4 * 1024 * 1024);
            match self
                .request(
                    req_id,
                    RequestKind::ReadBytes {
                        path: path.to_owned(),
                        offset,
                        max_bytes: remain,
                    },
                )
                .await?
            {
                ResponsePayload::Bytes { data_b64, eof, .. } => {
                    let chunk = base64::engine::general_purpose::STANDARD
                        .decode(data_b64.as_bytes())
                        .map_err(|e| format!("base64 error: {e}"))?;
                    if chunk.is_empty() {
                        break;
                    }
                    offset = offset.saturating_add(chunk.len() as u64);
                    out.extend_from_slice(&chunk);
                    if eof {
                        break;
                    }
                }
                ResponsePayload::Error { message, .. } => return Err(message),
                _ => return Err("unexpected bytes response".into()),
            }
        }
        Ok(out)
    }
}

pub async fn inspect_local_target(
    raw_path: &str,
    local_cwd: Option<&Path>,
) -> Result<CachedPayload, String> {
    let canonical = security::resolve_safe_local_path(raw_path, local_cwd)?;
    let meta = tokio::fs::metadata(&canonical)
        .await
        .map_err(|e| format!("stat failed: {e}"))?;
    let kind = classify_local(&canonical, meta.is_dir());
    let name = canonical
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| canonical.display().to_string());
    let parent = canonical.parent().map(|p| p.display().to_string());
    let modified_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);

    if meta.is_dir() {
        let mut entries = Vec::new();
        let mut rd = tokio::fs::read_dir(&canonical)
            .await
            .map_err(|e| format!("read_dir failed: {e}"))?;
        while let Ok(Some(ent)) = rd.next_entry().await {
            let p = ent.path();
            if security::is_blocked_path(&p) {
                continue;
            }
            let Ok(m) = ent.metadata().await else {
                continue;
            };
            entries.push(DirEntryInfo {
                name: ent.file_name().to_string_lossy().into_owned(),
                path: p.display().to_string(),
                is_dir: m.is_dir(),
                kind: classify_local(&p, m.is_dir()),
                size: m.len(),
                modified_ms: m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as u64),
            });
            if entries.len() >= 400 {
                break;
            }
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        return Ok(CachedPayload::Document(FileInspectResponse {
            path: canonical.display().to_string(),
            name,
            parent,
            kind: FileKind::Directory,
            mime: "inode/directory".into(),
            size: entries.len() as u64,
            modified_ms,
            language: None,
            text: None,
            truncated: false,
            entries: Some(entries),
            media_url: None,
            related_links: Vec::new(),
        }));
    }

    let doc_base = FileInspectResponse {
        path: canonical.display().to_string(),
        name: name.clone(),
        parent,
        kind: kind.clone(),
        mime: guess_local_mime(&canonical).into(),
        size: meta.len(),
        modified_ms,
        language: canonical
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_owned),
        text: None,
        truncated: false,
        entries: None,
        media_url: None,
        related_links: Vec::new(),
    };

    match kind {
        FileKind::Image => {
            if meta.len() > MAX_LOCAL_MEDIA_BYTES {
                return Err("imagen local excede el tope de 16 MiB".into());
            }
            let raw = tokio::fs::read(&canonical)
                .await
                .map_err(|e| format!("read failed: {e}"))?;
            let mime = doc_base.mime.clone();
            let image = tokio::task::spawn_blocking(move || media::decode_image_bytes(&raw, &mime))
                .await
                .map_err(|e| format!("image decode join error: {e}"))??;
            Ok(CachedPayload::Image {
                doc: doc_base,
                image,
            })
        }
        FileKind::Pdf => {
            if meta.len() > MAX_LOCAL_MEDIA_BYTES {
                return Err("PDF local excede el tope de 16 MiB".into());
            }
            let raw = tokio::fs::read(&canonical)
                .await
                .map_err(|e| format!("read failed: {e}"))?;
            let arc: Arc<[u8]> = Arc::from(raw);
            let clone_arc = Arc::clone(&arc);
            let page =
                tokio::task::spawn_blocking(move || media::decode_pdf_page(clone_arc, 0, 1.5))
                    .await
                    .map_err(|e| format!("pdf decode join error: {e}"))??;
            Ok(CachedPayload::Pdf {
                doc: doc_base,
                page,
                raw_bytes: arc,
            })
        }
        FileKind::Video => {
            let frame = extract_local_video_frame(&doc_base.path, 0, 960).await.ok();
            Ok(CachedPayload::Video {
                meta: VideoMetaInfo {
                    path: doc_base.path.clone(),
                    width: frame.as_ref().map_or(0, |f| f.width),
                    height: frame.as_ref().map_or(0, |f| f.height),
                    duration_ms: 0,
                    fps: 24.0,
                    codec: "local".into(),
                },
                doc: doc_base,
                frame,
                timestamp_ms: 0,
            })
        }
        _ => {
            let bytes = tokio::fs::read(&canonical)
                .await
                .map_err(|e| format!("read failed: {e}"))?;
            let truncated = (bytes.len() as u64) > MAX_LOCAL_TEXT_BYTES;
            let slice = &bytes[..bytes.len().min(MAX_LOCAL_TEXT_BYTES as usize)];
            let mut doc = doc_base;
            doc.text = Some(String::from_utf8_lossy(slice).into_owned());
            doc.truncated = truncated;
            Ok(CachedPayload::Document(doc))
        }
    }
}

async fn extract_local_video_frame(
    raw_path: &str,
    timestamp_ms: u64,
    max_width: u32,
) -> Result<DecodedImage, String> {
    let canonical = security::resolve_safe_local_path(raw_path, None)?;
    let clamped_w = max_width.clamp(160, 1920);
    let ts_sec = format!("{:.3}", (timestamp_ms as f64) / 1000.0);
    let scale = format!("scale='min({clamped_w},iw)':-2");

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-ss")
        .arg(&ts_sec)
        .arg("-i")
        .arg(&canonical)
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg(&scale)
        .arg("-q:v")
        .arg("4")
        .arg("-f")
        .arg("image2pipe")
        .arg("-vcodec")
        .arg("mjpeg")
        .arg("pipe:1")
        .kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_secs(6), cmd.output())
        .await
        .map_err(|_| "ffmpeg timed out".to_owned())?
        .map_err(|e| format!("ffmpeg error: {e}"))?;
    if !out.status.success() || out.stdout.is_empty() {
        return Err("ffmpeg failed to extract frame".into());
    }
    let bytes = out.stdout;
    tokio::task::spawn_blocking(move || media::decode_image_bytes(&bytes, "image/jpeg"))
        .await
        .map_err(|e| format!("decode task error: {e}"))?
}

fn classify_local(path: &Path, is_dir: bool) -> FileKind {
    if is_dir {
        return FileKind::Directory;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "bmp" | "ico" => FileKind::Image,
        "mp4" | "webm" | "mov" | "mkv" => FileKind::Video,
        "mp3" | "wav" | "ogg" | "flac" => FileKind::Audio,
        "pdf" => FileKind::Pdf,
        "html" | "htm" => FileKind::Html,
        "md" | "markdown" => FileKind::Markdown,
        "diff" | "patch" => FileKind::Diff,
        "csv" | "tsv" => FileKind::Csv,
        "json" => FileKind::Json,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "kt" | "sh" | "toml" | "yaml"
        | "yml" | "sql" | "tla" | "c" | "h" | "cpp" | "css" => FileKind::Code,
        "txt" | "log" => FileKind::Text,
        _ => FileKind::Binary,
    }
}

fn guess_local_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("md") => "text/markdown",
        Some("json") => "application/json",
        _ => "text/plain",
    }
}
