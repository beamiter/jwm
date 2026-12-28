pub mod backend;
pub mod batch;
pub mod clipboard;
pub mod compositor_protocol;
mod focus;
mod interaction_start;
pub mod present;

pub mod event_coalescer {
    pub use crate::backend::x11::compositor_common::event_coalescer::*;
}
