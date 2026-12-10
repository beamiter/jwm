//! Session image quality. The requested stream size is independent of local
//! window geometry and is still bounded by the host and both frame budgets.
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamQuality {
    #[default]
    Auto,
    Economy,
    Balanced,
    High,
    Native,
}

#[derive(Clone, Copy)]
pub(crate) struct EncoderSettings {
    pub bitrate_kbps: u32,
    pub jpeg_floor: u8,
    pub jpeg_ceiling: u8,
}

impl StreamQuality {
    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto · fit viewer",
            Self::Economy => "Economy · 720p",
            Self::Balanced => "Balanced · 1080p",
            Self::High => "High · 1440p",
            Self::Native => "Native · source resolution",
        }
    }

    pub(crate) fn viewport(self, local_size: (u16, u16)) -> (u16, u16) {
        match self {
            Self::Auto => local_size,
            Self::Economy => (1280, 720),
            Self::Balanced => (1920, 1080),
            Self::High => (2560, 1440),
            Self::Native => (super::frame::MAX_DIMENSION, super::frame::MAX_DIMENSION),
        }
    }

    /// Hardware target (kbit/s) and the adaptive JPEG floor and ceiling used
    /// when starting a host over SSH. Auto preserves the saved codec settings.
    pub(crate) fn encoder_settings(self) -> Option<EncoderSettings> {
        let (bitrate_kbps, jpeg_floor, jpeg_ceiling) = match self {
            Self::Auto => return None,
            Self::Economy => (3800, 40, 72),
            Self::Balanced => (8000, 55, 85),
            Self::High => (14000, 72, 93),
            Self::Native => (20000, 82, 97),
        };
        Some(EncoderSettings {
            bitrate_kbps,
            jpeg_floor,
            jpeg_ceiling,
        })
    }
}
