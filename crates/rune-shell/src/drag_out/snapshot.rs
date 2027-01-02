//! Offscreen GPU drag-image snapshot readback/conversion.

#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub use crate::render::offscreen::{
    drag_snapshot as snapshot, drag_snapshot_crop as crop,
    drag_snapshot_to_straight_rgba as to_straight_rgba,
};
