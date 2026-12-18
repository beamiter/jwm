//! JWM's shared knowledge formats and source anchors.

pub mod anchors;
pub mod blocks;
pub mod code_anchors;
pub mod image_anchors;
pub mod markdown;
pub mod media_anchors;
pub mod notes_member;
pub mod notes_sync;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod ordered_evidence;
pub mod pdf_anchors;
pub mod ssh_profile;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod training_evidence;

#[cfg(all(target_os = "linux", feature = "semantic-index"))]
pub mod answer;
#[cfg(all(target_os = "linux", feature = "local"))]
pub mod code_workspace;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod comparison_evidence;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod count_evidence;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod enumeration;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod evaluation_criterion;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod fact_evidence;
#[cfg(all(target_os = "linux", feature = "local"))]
pub mod graph;
#[cfg(all(target_os = "linux", feature = "image-reader"))]
pub mod image_workspace;
#[cfg(all(target_os = "linux", feature = "local"))]
pub mod local_source;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
mod measurement_pair;
#[cfg(all(target_os = "linux", feature = "media-reader"))]
pub mod media_workspace;
#[cfg(all(target_os = "linux", feature = "pdf-reader"))]
pub mod pdf_workspace;
#[cfg(all(target_os = "linux", feature = "semantic-index"))]
pub use text_index::semantic as semantic_index;
#[cfg(all(target_os = "linux", feature = "local"))]
pub mod store;
#[cfg(all(target_os = "linux", feature = "text-index"))]
pub mod text_index;
#[cfg(all(target_os = "linux", feature = "local"))]
pub mod text_workspace;
