#![forbid(unsafe_code)]
//! Decoupled core for the native GPU inspector, Wikipedia hover popover,
//! HD media/PDF/video viewer, and ontological+vector RAG inside `cosmic-term`.

pub mod client;
pub mod detect;
pub mod graph;
pub mod media;
pub mod protocol;
pub mod security;
pub mod state;

pub use detect::{HoverCandidate, HoverKind};
pub use graph::{GraphLayout, PositionedEdge, PositionedNode};
pub use media::{DecodedImage, DecodedPdfPage};
pub use protocol::{
    DirEntryInfo, ExtractedRef, FileInspectResponse, FileKind, GraphEdge, GraphNode,
    HerdrLiveState, HerdrPaneSummary, LensEvent, LocalSearchHit, MAX_FRAME_BYTES,
    OntologyGraphResponse, RagSearchResponse, RequestKind, ResponsePayload, TrayEntry,
    VideoMetaInfo, WebLink, WebPreviewResponse, WireRequest, WireResponse,
};
pub use state::{
    CachedEntry, CachedPayload, DEFAULT_MAX_CACHE_BYTES, LensAction, LensMachine, LensMode,
};
