//! Protocol-independent compositor helpers shared by Wayland and X11 backends.

#[cfg(feature = "x11-backends")]
pub(crate) mod animated_wallpaper;
pub mod annotation_overlay;
pub(crate) mod attention;
pub(crate) mod bar_wallpaper;
pub mod benchmark;
pub(crate) mod border_style;
pub mod capture;
pub(crate) mod capture_hint;
pub(crate) mod capture_veil;
pub(crate) mod celestial_catalog;
#[cfg(feature = "x11-backends")]
pub(crate) mod celestial_layout;
pub(crate) mod client_edges;
pub(crate) mod debug_hud;
#[cfg(feature = "x11-backends")]
pub(crate) mod deep_sky;
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) mod dock_group;
pub(crate) mod dynamic_island;
pub mod dynamic_wallpaper;
pub mod effects;
pub mod event_coalescer;
pub mod expose;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub mod frame_clock;
pub(crate) mod genie;
pub(crate) mod image_source;
#[cfg(feature = "x11-backends")]
pub(crate) mod kepler_ephemeris;
pub mod layout_strip;
pub mod math;
pub mod media;
pub(crate) mod pair_divider;
pub(crate) mod pair_palette;
pub(crate) mod snap_preview;
#[cfg(feature = "x11-backends")]
pub(crate) mod solar_ephemeris;
#[cfg(feature = "x11-backends")]
pub(crate) mod solar_system;
// Phase-one foundation: the cache is intentionally not connected to backend
// behaviour until both X11 and Wayland can honour its pinned-iconic contract.
pub(crate) mod eva_overlay;
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) mod layout_preview;
#[allow(dead_code)]
pub(crate) mod minimized_thumbnail;
pub(crate) mod osd;
pub mod page_curl;
#[cfg(any(feature = "x11-backends", feature = "wayland-backends"))]
pub(crate) mod panel_text;
#[cfg(feature = "x11-backends")]
pub(crate) mod panorama;
pub(crate) mod prism;
pub(crate) mod recording_indicator;
pub mod recording_nv12;
pub mod recording_sink;
pub(crate) mod row_icons;
pub mod rules;
pub mod screenshot;
pub mod screenshot_toolbar;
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
pub mod window_animation;
pub(crate) mod window_glow;
pub mod window_tabs;
pub mod wobbly;

pub(crate) mod jelly_geometry;

pub mod companion_scene;

pub(crate) mod companion_desktop;

pub(crate) mod companion_startup;

pub(crate) mod panel_scale;
