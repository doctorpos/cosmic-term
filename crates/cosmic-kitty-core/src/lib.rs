#![forbid(unsafe_code)]
//! Pure-Rust Kitty Graphics Protocol stream splitter, command decoder, and
//! bounded image/placement store verified against `KittyGraphics.tla`.

pub mod parser;
pub mod protocol;
pub mod store;

pub use parser::{StreamItem, StreamSplitter};
pub use protocol::{KittyAction, KittyCommand, KittyDeleteTarget, KittyFormat, KittyMedium};
pub use store::{
    CursorAnchor, DEFAULT_MAX_IMAGE_BYTES, DEFAULT_MAX_STORE_BYTES, GraphicsStore, KittyResponse,
    Placement, StoredImage, VisiblePlacement,
};
