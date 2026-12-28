// src/core/mod.rs
pub mod animation;
pub mod controller;
pub(crate) mod directional_focus;
pub mod layout;
pub mod master_resize;
#[cfg(test)]
mod master_resize_tests;
pub mod maximize;
pub mod models;
pub mod state;
pub mod types;
pub mod workspace;
