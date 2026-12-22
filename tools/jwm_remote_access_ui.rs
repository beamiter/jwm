//! Options used by both halves of a native desktop connection.
use crate::{ClipboardDirection, ClipboardMode, picker_ui};
use jwm::remote::{RemoteResult, profiles::Viewer};

#[derive(Clone, Copy)]
pub(crate) enum Side {
    Desktop,
    Viewer,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Clipboard {
    pub enabled: bool,
    pub mode: ClipboardMode,
    pub direction: ClipboardDirection,
}

impl Clipboard {
    pub const SEND_COPIES: Self = Self {
        enabled: true,
        mode: ClipboardMode::TextImages,
        direction: ClipboardDirection::FromHost,
    };

    pub fn viewer(viewer: &Viewer) -> Self {
        Self {
            enabled: viewer.clipboard,
            mode: if viewer.clipboard
                && viewer.clipboard_mode == ClipboardMode::All
                && viewer.clipboard_file_limit == 0
            {
                ClipboardMode::TextImages
            } else {
                viewer.clipboard_mode
            },
            direction: viewer.clipboard_direction,
        }
    }

    /// A one-session request does not enable inbound file staging for a
    /// profile that has not already requested it. Honor tighter text limits
    /// even if the user turned clipboard sharing off after setting them.
    pub fn receive_once(viewer: &Viewer) -> Self {
        let saved = Self::viewer(viewer);
        let mode = match saved.mode {
            ClipboardMode::All
                if !saved.enabled || saved.direction == ClipboardDirection::ToHost =>
            {
                ClipboardMode::TextImages
            }
            mode => mode,
        };
        Self {
            mode,
            ..Self::SEND_COPIES
        }
    }

    pub fn summary(self, side: Side) -> String {
        if self.enabled {
            let mode = match self.mode {
                ClipboardMode::Text => "Text",
                ClipboardMode::TextImages => "Text + images",
                ClipboardMode::All => "Text + images + files",
            };
            let direction = match (side, self.direction) {
                (_, ClipboardDirection::Both) => "Both ways",
                (Side::Desktop, ClipboardDirection::ToHost) => "Receive from viewer only",
                (Side::Desktop, ClipboardDirection::FromHost) => "Send to viewer only",
                (Side::Viewer, ClipboardDirection::ToHost) => "Send to desktop only",
                (Side::Viewer, ClipboardDirection::FromHost) => "Receive from desktop only",
            };
            format!("{mode} · {direction}")
        } else {
            "Clipboard off".into()
        }
    }

    pub fn choose(&mut self, side: Side, allow_files: bool) -> RemoteResult<bool> {
        let mut choices = vec![
            "Off  |  Never share clipboard contents".to_owned(),
            "Text only  |  Plain text".to_owned(),
            "Text and images  |  Exclude file copies".to_owned(),
        ];
        if allow_files {
            choices.push("Text, images and files  |  Include file manager copies".into());
        }
        let current = if !self.enabled {
            0
        } else {
            match self.mode {
                ClipboardMode::Text => 1,
                ClipboardMode::TextImages => 2,
                ClipboardMode::All if allow_files => 3,
                ClipboardMode::All => 2,
            }
        };
        let Some(index) = picker_ui::choose_at("Share clipboard", &choices, current)? else {
            return Ok(false);
        };
        let mode = match index {
            0 => {
                self.enabled = false;
                return Ok(true);
            }
            1 => ClipboardMode::Text,
            2 => ClipboardMode::TextImages,
            _ => ClipboardMode::All,
        };
        let directions = [
            ClipboardDirection::ToHost,
            ClipboardDirection::FromHost,
            ClipboardDirection::Both,
        ];
        let current = if self.enabled {
            directions
                .iter()
                .position(|dir| *dir == self.direction)
                .unwrap_or_default()
        } else {
            0
        };
        let (to, from) = match side {
            Side::Viewer => (
                "Send only  |  Copy here, paste on the remote desktop",
                "Receive only  |  Copy on the remote desktop, paste here",
            ),
            Side::Desktop => (
                "Receive only  |  Copy on the viewer, paste on this desktop",
                "Send only  |  Copy on this desktop, paste on the viewer",
            ),
        };
        let Some(chosen) = picker_ui::choose_at(
            "Clipboard direction",
            &[
                to.into(),
                from.into(),
                "Both ways  |  Allow copies in both directions".into(),
            ],
            current,
        )?
        else {
            return Ok(false);
        };
        *self = Self {
            enabled: true,
            mode,
            direction: directions[chosen],
        };
        Ok(true)
    }

    pub fn host_args(self, args: &mut Vec<String>) {
        if self.enabled {
            args.extend([
                "--allow-clipboard".into(),
                "--clipboard-mode".into(),
                self.mode.to_string(),
                "--clipboard-direction".into(),
                self.direction.to_string(),
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_send_preset_is_explicit_and_one_way() {
        let mut args = Vec::new();
        Clipboard::default().host_args(&mut args);
        assert!(args.is_empty());
        let copies = Clipboard::SEND_COPIES;
        copies.host_args(&mut args);
        assert_eq!(
            args,
            [
                "--allow-clipboard",
                "--clipboard-mode",
                "text-images",
                "--clipboard-direction",
                "from-host"
            ]
        );
        assert_eq!(
            copies.summary(Side::Desktop),
            "Text + images · Send to viewer only"
        );
        assert_eq!(
            copies.summary(Side::Viewer),
            "Text + images · Receive from desktop only"
        );
    }
}
