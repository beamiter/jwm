//! Options used by both halves of a native desktop connection.
use crate::{ClipboardDirection, ClipboardMode, picker_ui};
use jwm::remote::RemoteResult;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Clipboard {
    pub enabled: bool,
    pub mode: ClipboardMode,
    pub direction: ClipboardDirection,
}

impl Clipboard {
    pub fn summary(self) -> String {
        if self.enabled {
            let mode = match self.mode {
                ClipboardMode::Text => "Text",
                ClipboardMode::TextImages => "Text + images",
                ClipboardMode::All => "Text + images + files",
            };
            let direction = match self.direction {
                ClipboardDirection::Both => "Both ways",
                ClipboardDirection::ToHost => "Viewer → desktop",
                ClipboardDirection::FromHost => "Desktop → viewer",
            };
            format!("{mode} · {direction}")
        } else {
            "Clipboard off".into()
        }
    }

    pub fn choose(&mut self, allow_files: bool) -> RemoteResult<bool> {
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
        let Some(chosen) = picker_ui::choose_at(
            "Clipboard direction",
            &[
                "Viewer → desktop  |  Send from the controlling computer".into(),
                "Desktop → viewer  |  Send from the shared desktop".into(),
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
