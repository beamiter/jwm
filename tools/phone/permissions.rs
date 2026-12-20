//! Optional services are local decisions for one browser key. Adding a
//! browser, even on an always-on route, grants none of them.
use super::device::{Browser, SavedPhone};
use crate::picker_ui;
use jwm::remote::RemoteResult;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::Args)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Permissions {
    /// Share text only on explicit clipboard actions.
    #[arg(long = "allow-clipboard")]
    pub clipboard: bool,
    /// Exchange files only in Downloads/JWM Remote/Inbox and Outbox.
    #[arg(long = "allow-files")]
    pub files: bool,
    /// Allow listening to system output, never a microphone.
    #[arg(long = "allow-audio")]
    pub audio: bool,
    /// Allow Wake-on-LAN for locally registered targets.
    #[arg(long = "allow-wake")]
    pub wake: bool,
    /// Offer an encrypted local video path on this private IPv4 interface.
    #[arg(long = "direct-ip", value_parser = direct_address)]
    pub direct: Option<Ipv4Addr>,
}

fn direct_address(value: &str) -> Result<Ipv4Addr, String> {
    let ip = value.parse::<Ipv4Addr>().map_err(|e| e.to_string())?;
    if ip.is_private() || ip.is_loopback() {
        Ok(ip)
    } else {
        Err("Select one private IPv4 address for direct connections.".into())
    }
}

impl Permissions {
    pub fn valid(self, control: bool) -> bool {
        (control || self.empty())
            && self
                .direct
                .is_none_or(|ip| ip.is_private() || ip.is_loopback())
    }

    pub fn empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn summary(self) -> String {
        let mut list = Vec::new();
        if self.clipboard {
            list.push("Text");
        }
        if self.files {
            list.push("Files");
        }
        if self.audio {
            list.push("Sound");
        }
        if self.wake {
            list.push("Wake");
        }
        if self.direct.is_some() {
            list.push("Direct");
        }
        if list.is_empty() {
            "No extras".into()
        } else {
            list.join(" · ")
        }
    }

    pub fn advertised(self) -> serde_json::Value {
        serde_json::json!({
            "clipboard": self.clipboard,
            "files": self.files,
            "audio": self.audio,
            "wake": self.wake,
            "direct": cfg!(feature = "remote-direct") && self.direct.is_some(),
        })
    }

    pub fn check(self) -> RemoteResult<()> {
        if self.files {
            super::files::root()?;
        }
        if let Some(ip) = self.direct {
            if !cfg!(feature = "remote-direct") {
                return Err("Direct video requires a build with remote-direct.".into());
            }
            if !ip.is_loopback() && !super::lan_addresses()?.contains(&ip) {
                return Err("The selected private network is unavailable.".into());
            }
        }
        Ok(())
    }
}

pub(super) fn edit(phone: &SavedPhone, member: &Browser) -> RemoteResult<()> {
    if !member.control {
        return picker_ui::notice(
            "View only",
            "Extra permissions require a browser paired for control.",
        );
    }
    let id = member.id();
    let mut extra = member.permissions;
    let mut selected = 0;
    let on = |yes| if yes { "ON" } else { "Off" };
    loop {
        let mut rows = vec![
            format!(
                "Clipboard · {}  |  Send or read plain text on request",
                on(extra.clipboard)
            ),
            format!(
                "Files · {}  |  Downloads/JWM Remote · Inbox and Outbox only",
                on(extra.files)
            ),
            format!(
                "Sound · {}  |  System output including calls · Never the microphone",
                on(extra.audio)
            ),
            format!(
                "Wake · {}  |  Send Wake-on-LAN to registered computers",
                on(extra.wake)
            ),
        ];
        if cfg!(feature = "remote-direct") {
            rows.push(format!(
                "Direct video · {}  |  Allow local WebRTC on one private network",
                extra
                    .direct
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "Off".into())
            ));
        }
        let save = rows.len();
        rows.push(format!("Save changes…  |  {} · {id}", phone.target.id()));
        rows.push("Turn off all extras…  |  Keep pairing and desktop control".into());
        let Some(index) = picker_ui::choose_at("Browser permissions", &rows, selected)? else {
            return Ok(());
        };
        selected = index;
        match index {
            0 => extra.clipboard = !extra.clipboard,
            1 => extra.files = !extra.files,
            2 => extra.audio = !extra.audio,
            3 => extra.wake = !extra.wake,
            4 if index < save => {
                if extra.direct.take().is_none() {
                    let addresses = super::lan_addresses()?;
                    if addresses.is_empty() {
                        picker_ui::notice(
                            "No private network",
                            "Connect this desktop to a private LAN first.",
                        )?;
                    } else {
                        let options = addresses
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>();
                        if let Some(ip) = picker_ui::choose("Direct video network", &options)? {
                            extra.direct = Some(addresses[ip]);
                        }
                    }
                }
            }
            _ => {
                if index > save {
                    extra = Permissions::default();
                }
                if extra == member.permissions {
                    return Ok(());
                }
                if picker_ui::confirm_action(
                    "Change browser permissions?",
                    &format!(
                        "{} · {id}\n{}\nApplies to this browser whenever control is allowed. Reconnect after saving. Other browsers keep their permissions.",
                        phone.target.id(),
                        extra.summary()
                    ),
                    "Save",
                )? {
                    phone.set_permissions(&id, extra, Some(member))?;
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extras_require_control_and_direct_requires_a_specific_private_address() {
        assert!(Permissions::default().valid(false));
        for json in [
            r#"{"clipboard":true}"#,
            r#"{"files":true}"#,
            r#"{"audio":true}"#,
            r#"{"wake":true}"#,
            r#"{"direct":"10.0.0.2"}"#,
        ] {
            let grants: Permissions = serde_json::from_str(json).unwrap();
            assert!(grants.valid(true));
            assert!(!grants.valid(false));
        }
        for address in [
            "0.0.0.0",
            "224.1.1.1",
            "1.1.1.1",
            "10.0.0.1:42",
            "localhost",
        ] {
            assert!(direct_address(address).is_err());
        }
    }
}
