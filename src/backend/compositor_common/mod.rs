//! Protocol-independent compositor helpers shared by Wayland and X11 backends.

#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod animated_wallpaper;
pub mod annotation_overlay;
pub(crate) mod attention;
pub(crate) mod bar_wallpaper;
pub mod benchmark;
pub(crate) mod border_style;
pub mod capture;
pub(crate) mod capture_hint;
pub(crate) mod capture_veil;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod celestial;
pub(crate) mod celestial_catalog;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod celestial_layout;
pub(crate) mod client_edges;
pub(crate) mod debug_hud;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod deep_sky;
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) mod dock_group;
pub(crate) mod dynamic_island;
pub mod dynamic_wallpaper;
pub mod effects;
pub(crate) mod eva_overlay;
pub mod event_coalescer;
pub mod expose;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub mod frame_clock;
pub(crate) mod genie;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod gl_material;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub mod gl_pbo;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod gl_shader_cache;
pub(crate) mod image_source;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod kepler_ephemeris;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub mod latency;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod layout_preview;
pub mod layout_strip;
pub mod math;
pub mod media;
#[allow(dead_code)]
pub(crate) mod minimized_thumbnail;
pub(crate) mod osd;
pub mod page_curl;
pub(crate) mod pair_divider;
pub(crate) mod pair_palette;
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) mod panel_text;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod panorama;
pub(crate) mod prism;
pub(crate) mod recording_indicator;
pub mod recording_nv12;
pub mod recording_sink;
pub(crate) mod row_icons;
pub mod rules;
pub mod screenshot;
pub mod screenshot_toolbar;
pub(crate) mod sky_catalog;
pub(crate) mod snap_preview;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod solar_ephemeris;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod solar_system;
pub(crate) mod switcher_cards;
pub(crate) mod system_ui_panel;
pub mod tags_grid;
pub(crate) mod toast;
pub mod transitions;
pub(crate) mod ui_theme;
pub mod wallpaper;
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) mod wallpaper_decode;
pub mod waterlily;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub mod waterlily_gl;
pub mod window_animation;
pub(crate) mod window_glow;
pub mod window_tabs;
pub mod wobbly;

pub(crate) mod jelly_geometry;

pub mod companion_scene;

pub(crate) mod companion_desktop;

pub(crate) mod companion_startup;

pub(crate) mod panel_scale;
