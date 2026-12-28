//! Local compositor contract for explicit desktop sharing on JWM Wayland.
//! The network peer never selects a local Wayland object or a seat.
pub const INPUT: u32 = 1;
pub const CLIPBOARD: u32 = 2;
pub const AUDIO: u32 = 4;
pub const FILE_DROP: u32 = 8;
pub const FILE_SEND: u32 = 16;
pub const CONFIRM_VIEW: u32 = 32;
pub const DESKTOP_VERSION: u32 = 9;
pub const SELECTED_PIXELS_VERSION: u32 = 9;
pub const PIXEL_LAYOUT_VERSION: u32 = 8;
pub const WATCH_VERSION: u32 = 7;
pub const CURSOR_VERSION: u32 = 6;
pub const CURSOR_SIDE: u16 = 256;
pub const MAX_OUTPUTS: usize = 32;
pub const CONFIRM_SECONDS: u64 = 30;
pub const CONFIRM_KEY: &str = "Ctrl+Shift+F12";
pub const MAX_TEXT_CHARS: usize = 128;

/// Match the phone text contract on both sides of the local connection.
pub fn valid_text(text: &str) -> bool {
    (1..=MAX_TEXT_CHARS).contains(&text.chars().count())
        && text.chars().all(|ch| {
            !ch.is_control()
                && !matches!(ch,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
            '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fffd}')
        })
}
#[cfg(feature = "remote-wayland")]
#[allow(
    dead_code,
    non_camel_case_types,
    unused_unsafe,
    unused_variables,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    missing_docs,
    clippy::all
)]
pub mod client {
    use wayland_client;
    use wayland_protocols::ext::image_capture_source::v1::client::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_protocols::ext::image_capture_source::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/jwm-remote-desktop-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/jwm-remote-desktop-v1.xml");
}
#[cfg(feature = "backend-wayland-udev")]
#[allow(
    dead_code,
    non_camel_case_types,
    unused_unsafe,
    unused_variables,
    non_upper_case_globals,
    non_snake_case,
    unused_imports,
    missing_docs,
    clippy::all
)]
pub mod server {
    use smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::*;
    use smithay::reexports::wayland_server;
    pub mod __interfaces {
        use smithay::reexports::wayland_server::backend as wayland_backend;
        use smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/jwm-remote-desktop-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("protocols/jwm-remote-desktop-v1.xml");
}
