//! Foreground sharing owns this non-modal surface. Never put the invitation
//! in a window property or pass it through a command line or a file.
use super::*;
use jwm::backend::compositor_font::render_ui_text_to_rgba;
use jwm::remote::relay::ShareProgress;
use jwm::remote::x11_capture::CaptureReservation;
use qrcode::{Color, QrCode};

const TERMINAL_TITLE: &str = "JTerm Remote";

pub struct PhoneWindow {
    dialog: Dialog<'static>,
    invitation: Option<Invitation>,
    network: &'static str,
    machine: Option<String>,
    permission: &'static str,
    desktop: Option<ShareProgress>,
    phones: usize,
    pressed: bool,
    last: Option<(u64, u8)>,
    capture_reservation: Option<CaptureReservation>,
}

pub enum PhoneCode<'a> {
    Temporary(&'a str),
    Browser(&'a str),
    Terminals(&'a str),
    SharedTerminals(&'a str),
}

struct Invitation {
    qr: Option<QrCode>,
    remember: bool,
    pin: Zeroizing<String>,
    address: Lines,
    digest: Lines,
    compact: bool,
    side: usize,
}

fn address_top(side: usize) -> usize {
    172.max(43 + side + 6)
}

// Account for the configured font, including unusually wide glyphs. Never
// silently clip a host name or leave off the end of a fingerprint.
struct Lines {
    text: String,
    size: f32,
}

impl Lines {
    fn fit(
        ascii: &str,
        font: &str,
        width: usize,
        height: usize,
        digest: bool,
    ) -> RemoteResult<Self> {
        for size in (10..=17).rev() {
            let size = size as f32;
            let columns = if digest {
                if width >= 300 { 32 } else { 16 }
            } else {
                ((width - 4) as f32 / (size * 0.68)) as usize
            };
            let text = ascii
                .as_bytes()
                .chunks(columns.max(1))
                .map(|line| {
                    if digest {
                        line.chunks(8)
                            .map(|chunk| std::str::from_utf8(chunk).unwrap())
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        std::str::from_utf8(line).unwrap().to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let (_, w, h) = render_ui_text_to_rgba(&text, font, size, [255; 4]);
            if w > 0 && w as usize <= width && h as usize <= height {
                return Ok(Self { text, size });
            }
        }
        Err(invalid("Use a larger display to show the full phone invitation").into())
    }
}

impl Invitation {
    fn new(
        d: &Dialog<'_>,
        url: &str,
        pin: &str,
        fingerprint: &str,
        local: bool,
        qr_only: bool,
    ) -> RemoteResult<Self> {
        validate_line(url)?;
        let valid_code = if qr_only {
            !local
                && pin.is_empty()
                && url.split_once("#pair=").is_some_and(|(_, ticket)| {
                    ticket.len() == 64 && ticket.bytes().all(|b| b.is_ascii_hexdigit())
                })
        } else {
            pin.len() == 8 && pin.bytes().all(|b| b.is_ascii_digit())
        };
        if !url.is_ascii()
            || !url.starts_with("https://")
            || !valid_code
            || fingerprint.len() != 64
            || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid("Invalid phone invitation").into());
        }
        let compact = d.width < 584 || d.height < 382;
        let side = if compact {
            (d.width * 2 / 5).min(d.height - 126).min(212)
        } else {
            (d.width / 3).min(240).min(d.height - 160)
        };
        let right = d.width - side - if compact { 36 } else { 76 };
        let (width, height) = if compact {
            (d.width - 24, d.height - address_top(side) - 51)
        } else {
            (right, 74)
        };
        let qr = (!local).then(|| QrCode::new(url.as_bytes())).transpose()?;
        let (url, remember) = url
            .split_once('#')
            .map_or((url, false), |(base, _)| (base, true));
        if qr.as_ref().is_some_and(|code| code.width() + 8 > side) {
            return Err(invalid("Use a larger display to show the phone QR code").into());
        }
        Ok(Self {
            qr,
            remember,
            pin: Zeroizing::new(if qr_only {
                String::new()
            } else {
                format!("{} {}", &pin[..4], &pin[4..])
            }),
            address: Lines::fit(url, &d.font, width, height, false)?,
            digest: Lines::fit(
                fingerprint,
                &d.font,
                right,
                if compact { 66 } else { 56 },
                true,
            )?,
            compact,
            side,
        })
    }

    fn draw_tile(&self, canvas: &mut Canvas<'_>, d: &Dialog<'_>, pad: usize, y: usize) {
        let p = d.palette;
        let Some(qr) = &self.qr else {
            // Scanning a loopback address would open the phone's own server.
            let small = self.side < 176;
            let size = if small { 13. } else { 18. };
            let x = pad + if small { 9 } else { 18 };
            let top = y + self.side / 2;
            canvas.rect(
                pad,
                y,
                self.side,
                self.side,
                Canvas::wash(p.panel, Some(p.hover)),
            );
            canvas.text(
                x,
                top - 38,
                if d.title == TERMINAL_TITLE {
                    "同一 Wi-Fi\n启动时加"
                } else {
                    "For Wi-Fi,\nrestart with"
                },
                size,
                p.ink,
                self.side - 12,
            );
            canvas.text(x, top + 14, "--allow-lan", size + 1., p.ink, self.side - 12);
            return;
        };
        // The four-module quiet zone and integer pixels are part of the
        // scannable symbol. Its contrast must not depend on the shell theme.
        let modules = qr.width();
        let scale = self.side / (modules + 8);
        let inset = (self.side - modules * scale) / 2;
        canvas.rect(pad, y, self.side, self.side, [1.; 4]);
        for row in 0..modules {
            for col in 0..modules {
                if qr[(col, row)] == Color::Dark {
                    canvas.rect(
                        pad + inset + col * scale,
                        y + inset + row * scale,
                        scale,
                        scale,
                        [0., 0., 0., 1.],
                    );
                }
            }
        }
    }

    fn draw(&self, canvas: &mut Canvas<'_>, d: &Dialog<'_>, attempts: u8) {
        let (w, h) = (d.width, d.height);
        let p = d.palette;
        let (x, y, pad) = if self.compact {
            (self.side + 24, 43, 12)
        } else {
            (self.side + 52, (h - self.side) / 2 - 14, 24)
        };
        let right = w - pad - x;
        self.draw_tile(canvas, d, pad, y);
        let url = &self.address;
        let sha = &self.digest;
        let adding = d.title == "Add browser";
        let terminal = d.title == TERMINAL_TITLE;
        let disabled = adding && attempts == 0;
        if self.compact {
            let offset = self.side.saturating_sub(128) / 2;
            canvas.text(
                x,
                41 + offset,
                if self.pin.is_empty() {
                    "用手机扫码配对"
                } else if terminal {
                    "临时配对码"
                } else if adding {
                    "Browser code"
                } else if self.remember {
                    "One-time PIN"
                } else {
                    "Pairing code"
                },
                13.,
                p.muted_ink,
                right,
            );
            if self.pin.is_empty() {
                canvas.text(x, 58 + offset, "请勿分享二维码", 14., p.ink, right);
            } else if disabled {
                canvas.text(x, 57 + offset, "QR only", 18., p.ink, right);
            } else {
                canvas.text(x, 57 + offset, &self.pin, 28., p.ink, right);
            }
            let verify = if terminal {
                "核对 SHA-256"
            } else {
                "Verify SHA-256"
            };
            canvas.text(x, 89 + offset, verify, 13., p.muted_ink, right);
            canvas.text(x, 105 + offset, &sha.text, sha.size, p.ink, right);
            canvas.text(
                pad,
                address_top(self.side),
                &url.text,
                url.size,
                p.ink,
                w - pad * 2,
            );
        } else {
            let address_y = if url.text.lines().count() <= 2 {
                let instruction = if self.pin.is_empty() {
                    "用手机扫码，在常用浏览器中打开"
                } else if terminal {
                    if self.qr.is_none() {
                        "只能在本机浏览器打开"
                    } else if self.remember {
                        "扫码配对，记住常用浏览器"
                    } else {
                        "手机扫码或打开下方地址"
                    }
                } else if adding {
                    "Scan or open this link"
                } else if self.remember {
                    "Scan with your phone camera"
                } else if self.qr.is_some() {
                    "Scan with your camera or visit"
                } else {
                    "Open on this computer only"
                };
                canvas.text(x, y, instruction, 18., p.muted_ink, right);
                y + 24
            } else {
                y
            };
            canvas.text(x, address_y, &url.text, url.size, p.ink, right);
            canvas.text(
                x,
                y + 78,
                if terminal {
                    "核对证书指纹 · SHA-256"
                } else {
                    "Verify the certificate · SHA-256"
                },
                18.,
                p.muted_ink,
                right,
            );
            canvas.text(x, y + 104, &sha.text, sha.size, p.ink, right);
            canvas.text(
                x,
                y + 164,
                if self.pin.is_empty() {
                    "配对后请收藏上面的固定地址"
                } else if terminal && self.remember {
                    "仅连接一次可用临时配对码"
                } else if terminal {
                    "在浏览器中输入配对码"
                } else if disabled {
                    "Code disabled"
                } else if adding {
                    "Browser code · Enter on first use"
                } else if self.remember {
                    "Or use a one-time PIN"
                } else {
                    "Enter the pairing code"
                },
                18.,
                p.muted_ink,
                right,
            );
            if self.pin.is_empty() {
                canvas.text(
                    x,
                    y + 191,
                    "请勿分享二维码或使用无痕窗口",
                    16.,
                    p.ink,
                    right,
                );
            } else if disabled {
                canvas.text(x, y + 191, "Scan the QR or start again.", 16., p.ink, right);
            } else {
                canvas.text(x, y + 191, &self.pin, 46., p.ink, right);
            }
        }
    }
}

const BUTTON: (usize, usize) = (124, 36);

fn permission_label(terminal: bool, input: bool) -> &'static str {
    match (terminal, input) {
        (true, true) => "允许输入",
        (true, false) => "仅查看",
        (false, true) => "Control",
        (false, false) => "View only",
    }
}

fn stop_at(w: usize, h: usize, x: i16, y: i16) -> bool {
    (w - BUTTON.0 - 12..w - 12).contains(&(x as usize))
        && (h - BUTTON.1 - 12..h - 12).contains(&(y as usize))
}

fn desktop_labels(phase: ShareProgress, permission: &str) -> (&'static str, String) {
    use crate::ClipboardDirection;
    let title = match phase {
        ShareProgress::Connecting => "Connecting…",
        ShareProgress::Reconnecting => "Reconnecting…",
        ShareProgress::Waiting => "Waiting for viewer",
        ShareProgress::Verifying => "Verifying viewer…",
        ShareProgress::Connected {
            pointer,
            keyboard,
            clipboard,
        } => {
            let input = match (pointer, keyboard) {
                (true, true) => "Control",
                (true, false) => "Pointer only",
                (false, true) => "Keyboard only",
                (false, false) if clipboard.is_some() => "No input",
                (false, false) => "View only",
            };
            let copies = match clipboard {
                Some(ClipboardDirection::FromHost) => " · Send copies",
                Some(ClipboardDirection::ToHost) => " · Receive copies",
                Some(ClipboardDirection::Both) => " · Copies both ways",
                None => "",
            };
            return ("Viewer connected", format!("{input}{copies}"));
        }
    };
    (title, permission.to_owned())
}

impl Drop for PhoneWindow {
    fn drop(&mut self) {
        // Wait for X11 to unmap the invitation before releasing exclusion,
        // including cancellation or a failed pairing.
        if self.capture_reservation.is_some() {
            let _ = self.dialog.surface.dismiss();
        }
    }
}

impl PhoneWindow {
    pub fn new(
        url: &str,
        code: PhoneCode<'_>,
        fingerprint: &str,
        allow_input: bool,
        relay_id: Option<&str>,
        loopback: bool,
    ) -> RemoteResult<Self> {
        let relayed = relay_id.is_some();
        let capture_reservation = if matches!(code, PhoneCode::SharedTerminals(_)) {
            if crate::wayland_session() {
                return Err("Open the shared terminal invitation on the JWM X11 desktop.".into());
            }
            Some(CaptureReservation::acquire()?)
        } else {
            None
        };
        let qr_only = matches!(code, PhoneCode::SharedTerminals(""));
        let (title, pin) = match code {
            PhoneCode::Temporary(pin) => ("Share with phone", pin),
            PhoneCode::Browser(pin) => ("Add browser", pin),
            PhoneCode::Terminals(pin) | PhoneCode::SharedTerminals(pin) => (TERMINAL_TITLE, pin),
        };
        let mut dialog = Dialog::new(title, Mode::Phone)?;
        let invitation = Invitation::new(
            &dialog,
            url,
            pin,
            fingerprint,
            loopback && !relayed,
            qr_only,
        )?;
        dialog.surface.focus_invitation()?;
        Ok(Self {
            dialog,
            invitation: Some(invitation),
            machine: relay_id.map(str::to_owned),
            network: if title == TERMINAL_TITLE {
                if relayed {
                    "公网中继"
                } else if loopback {
                    "仅本机"
                } else {
                    "局域网"
                }
            } else if relayed {
                "Relay"
            } else if loopback {
                "Local only"
            } else {
                "LAN"
            },
            permission: permission_label(title == TERMINAL_TITLE, allow_input),
            desktop: None,
            phones: 0,
            pressed: false,
            last: None,
            capture_reservation,
        })
    }

    /// Reuse the same non-modal stop control for a foreground desktop host.
    /// Do not take focus, even briefly, while waiting for the viewer.
    pub fn desktop(id: &str, allow_input: bool) -> RemoteResult<Self> {
        Self::indicator(
            id,
            allow_input,
            Some(ShareProgress::Connecting),
            "Desktop sharing",
        )
    }

    pub fn automatic_phone(id: &str, allow_input: bool) -> RemoteResult<Self> {
        Self::indicator(id, allow_input, None, "Automatic phone access")
    }

    /// Display the additional permission in both the invitation and stop strip.
    pub fn show_terminal_open_permission(&mut self) {
        self.permission = "可输入和新建";
        self.last = None;
    }

    pub fn terminal_standby(id: &str, allow_input: bool) -> RemoteResult<Self> {
        Self::indicator(id, allow_input, None, TERMINAL_TITLE)
    }

    fn indicator(
        id: &str,
        allow_input: bool,
        desktop: Option<ShareProgress>,
        title: &'static str,
    ) -> RemoteResult<Self> {
        let dialog = Dialog::new(title, Mode::Phone)?;
        let mut window = Self {
            dialog,
            invitation: None,
            machine: Some(id.to_owned()),
            network: if title == TERMINAL_TITLE {
                "公网中继"
            } else {
                "Relay"
            },
            permission: permission_label(title == TERMINAL_TITLE, allow_input),
            desktop,
            phones: 0,
            pressed: false,
            last: None,
            capture_reservation: None,
        };
        window.connected()?;
        Ok(window)
    }

    pub fn update_desktop(&mut self, phase: ShareProgress) -> RemoteResult<()> {
        if self.desktop == Some(phase) {
            return Ok(());
        }
        let (label, permission) = desktop_labels(phase, self.permission);
        let title = format!("Desktop sharing - {label} - {permission}");
        self.dialog.surface.title(&title)?;
        self.desktop = Some(phase);
        self.last = None;
        Ok(())
    }

    // Erase the invitation before any capture can be requested. Keep only a
    // small status strip near the corner and let keyboard input return to the previous application.
    fn connected(&mut self) -> RemoteResult<()> {
        self.invitation = None;
        self.pressed = false;
        self.last = None;
        let d = &mut self.dialog;
        d.width = d.width.min(386);
        d.height = 62;
        d.surface.status_strip((d.width, d.height))?;
        self.capture_reservation = None;
        Ok(())
    }

    pub fn phone_clients(&mut self, count: usize, control: bool) {
        let permission = if control { "Control" } else { "View only" };
        if self.phones != count || self.permission != permission {
            self.phones = count;
            self.permission = permission;
            self.last = None;
        }
    }

    pub fn dismiss_invitation(&mut self) -> RemoteResult<()> {
        self.dialog.surface.dismiss()
    }

    pub fn poll(
        &mut self,
        paired: bool,
        seconds_left: u64,
        attempts_left: u8,
    ) -> RemoteResult<bool> {
        let d = &mut self.dialog;
        // Bound input work so a flood of events cannot starve lock checks.
        for _ in 0..64 {
            let Some(event) = d.surface.next_event(Some(0))? else {
                break;
            };
            match event {
                Event::Close | Event::Key { base: 0xff1b, .. } => return Ok(false),
                Event::Button {
                    detail: 1,
                    pressed: true,
                    x,
                    y,
                    ..
                } => {
                    self.pressed = stop_at(d.width, d.height, x, y);
                    self.last = None;
                }
                Event::Button {
                    detail: 1,
                    pressed: false,
                    x,
                    y,
                    ..
                } if self.pressed => {
                    if stop_at(d.width, d.height, x, y) {
                        return Ok(false);
                    }
                    self.pressed = false;
                    self.last = None;
                }
                Event::Redraw => self.last = None,
                _ => {}
            }
        }
        if paired && self.invitation.is_some() {
            self.connected()?;
        }
        // A per-second status change on a shared desktop would wake capture
        // and send a full JPEG every second, even on a completely idle screen.
        let stamp = if self.invitation.is_some() {
            (seconds_left, attempts_left)
        } else {
            (seconds_left.div_ceil(60), 0)
        };
        if self.last != Some(stamp) {
            self.draw(stamp.0, stamp.1)?;
            self.last = Some(stamp);
        }
        Ok(true)
    }

    fn draw(&mut self, time: u64, attempts: u8) -> RemoteResult<()> {
        let d = &self.dialog;
        let (w, h) = (d.width, d.height);
        let p = d.palette;
        let mut canvas = self.dialog.surface.canvas(w, h, p.panel, &self.dialog.font);
        canvas.rect(0, 0, w, 4, p.accent);
        let mode = format!("{} · {}", self.network, self.permission);
        if let Some(invitation) = &self.invitation {
            let compact = invitation.compact;
            let (pad, top, size, detail) = if w < 360 {
                (12, 10, 15., 12.)
            } else if compact {
                (12, 10, 17., 14.)
            } else {
                (24, 19, 26., 18.)
            };
            let (_, label_width, _) = render_ui_text_to_rgba(&mode, &d.font, detail, [255; 4]);
            let left = w.saturating_sub(pad + label_width as usize).max(pad * 2);
            let title = self
                .machine
                .as_ref()
                .map(|name| format!("{} · {name}", d.title));
            canvas.text(
                pad,
                top,
                title.as_deref().unwrap_or(d.title),
                size,
                p.ink,
                left - pad * 2,
            );
            canvas.text(left, top + 2, &mode, detail, p.muted_ink, w - left - pad);
            invitation.draw(&mut canvas, d, attempts);
            let terminal = d.title == TERMINAL_TITLE;
            let mut status = if terminal {
                format!("剩余 {}:{:02}", time / 60, time % 60)
            } else {
                format!("{}:{:02} left", time / 60, time % 60)
            };
            if terminal && !invitation.pin.is_empty() {
                status.push_str(&format!(" · 可尝试 {attempts} 次"));
            } else if !invitation.pin.is_empty() {
                let unit = if attempts == 1 { "attempt" } else { "attempts" };
                status.push_str(&format!(" · {attempts} {unit}"));
            }
            if !compact {
                status.push_str(match (invitation.remember, w) {
                    (true, _) if invitation.pin.is_empty() => "   ·   扫码成功后自动关闭",
                    (_, _) if terminal => "   ·   本次共享随窗口关闭而停止",
                    (true, 720..) if d.title == "Add browser" => {
                        "   ·   Keep both private · Sharing paused"
                    }
                    (true, 720..) => "   ·   Keep QR private · Bookmark after pairing",
                    (true, _) => "   ·   Keep QR private",
                    (false, _) => "   ·   Esc to stop",
                });
                canvas.rect(
                    pad,
                    h - 66,
                    w - pad * 2,
                    1,
                    Canvas::wash(p.panel, Some(p.divider)),
                );
            }
            canvas.text(
                pad,
                h - 39,
                &status,
                if compact { 13. } else { 16. },
                p.muted_ink,
                w - pad - 145,
            );
        } else {
            let (title, status) = if let Some(phase) = self.desktop {
                let (title, permission) = desktop_labels(phase, self.permission);
                (
                    title,
                    format!(
                        "{} · {}",
                        permission,
                        self.machine.as_deref().unwrap_or_default()
                    ),
                )
            } else if d.title == TERMINAL_TITLE {
                if time == 0 {
                    (
                        "五终端 · 等待手机",
                        format!(
                            "{} · {}",
                            self.permission,
                            self.machine.as_deref().unwrap_or_default()
                        ),
                    )
                } else {
                    ("五终端 · 手机已连接", format!("{mode} · 剩余 {time} 分钟"))
                }
            } else if time == 0 {
                let status = match self.machine.as_deref() {
                    Some(name) => format!("{} · {name}", self.permission),
                    None => mode,
                };
                ("Waiting for phone", status)
            } else if self.phones > 1 {
                (
                    "Sharing with phones",
                    format!("{} browsers · {}", self.phones, self.permission),
                )
            } else if w < 360 {
                (
                    "Phone connected",
                    format!("{} · {time} min", self.permission),
                )
            } else {
                ("Sharing with phone", format!("{mode} · {time} min"))
            };
            canvas.text(14, 10, title, 17., p.ink, w - 160);
            canvas.text(14, 34, &status, 14., p.muted_ink, w - 155);
        }
        let style = p.button(true, Interaction::resolve(true, false, self.pressed));
        let (bw, bh) = BUTTON;
        let (x, y) = (w - bw - 12, h - bh - 12);
        canvas.rect(x, y, bw, bh, Canvas::wash(style.top, style.wash));
        let action = if self.invitation.as_ref().is_some_and(|i| i.pin.is_empty()) {
            "取消配对"
        } else if self.dialog.title == TERMINAL_TITLE {
            "停止共享"
        } else if self.dialog.title == "Add browser" {
            "Cancel"
        } else if self.dialog.title == "Automatic phone access" {
            "Turn off"
        } else {
            "Stop sharing"
        };
        canvas.text(x + 13, y + 9, action, 16., style.ink, bw - 16);
        self.dialog.surface.draw(&canvas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_shows_negotiated_desktop_direction_and_clears_it_when_off() {
        use crate::ClipboardDirection::*;
        let legacy = r#"{"connected":{"pointer":false,"keyboard":false}}"#;
        let old: ShareProgress = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), legacy);
        for (direction, label) in [
            (Some(FromHost), "No input · Send copies"),
            (Some(ToHost), "No input · Receive copies"),
            (Some(Both), "No input · Copies both ways"),
            (None, "View only"),
        ] {
            let phase = ShareProgress::Connected {
                pointer: false,
                keyboard: false,
                clipboard: direction,
            };
            let bytes = serde_json::to_vec(&phase).unwrap();
            assert!(bytes.len() < 128);
            let decoded = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(desktop_labels(decoded, "Control").1, label);
        }
    }

    #[test]
    fn stop_target_matches_button_in_both_states() {
        for (w, h) in [(320, 240), (760, 424), (386, 62)] {
            assert!(stop_at(w, h, w as i16 - 65, h as i16 - 31));
            assert!(!stop_at(w, h, w as i16 - 11, h as i16 - 31));
            assert!(!stop_at(w, h, -1, -1));
            assert!(!stop_at(w, h, 0, 0));
        }
    }

    #[test]
    fn full_fingerprint_is_kept_on_compact_and_normal_displays() {
        let sha = "fd5a0123456789bc".repeat(4);
        for width in [156, 444] {
            let lines = Lines::fit(&sha, "monospace", width, 66, true).unwrap();
            assert_eq!(lines.text.split_whitespace().collect::<String>(), sha);
        }
    }
}
