//! Foreground sharing owns this non-modal surface. Never put the invitation
//! in a window property or pass it through a command line or a file.
use super::*;
use jwm::backend::compositor_font::render_ui_text_to_rgba;
use jwm::remote::relay::ShareProgress;
use qrcode::{Color, QrCode};
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConfigureWindowAux};

pub struct PhoneWindow {
    dialog: Dialog<'static>,
    invitation: Option<Invitation>,
    previous_focus: u32,
    network: &'static str,
    machine: Option<String>,
    permission: &'static str,
    desktop: Option<ShareProgress>,
    phones: usize,
    pressed: bool,
    last: Option<(u64, u8)>,
}

pub enum PhoneCode<'a> {
    Temporary(&'a str),
    Browser(&'a str),
    Terminals(&'a str),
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
    ) -> RemoteResult<Self> {
        validate_line(url)?;
        if !url.is_ascii()
            || !url.starts_with("https://")
            || pin.len() != 8
            || !pin.bytes().all(|b| b.is_ascii_digit())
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
            pin: Zeroizing::new(format!("{} {}", &pin[..4], &pin[4..])),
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

    fn draw_tile(&self, canvas: &mut Canvas<'_>, p: ShellPalette, pad: usize, y: usize) {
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
                "For Wi-Fi,\nrestart with",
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
        self.draw_tile(canvas, p, pad, y);
        let url = &self.address;
        let sha = &self.digest;
        let adding = d.title == "Add browser";
        let disabled = adding && attempts == 0;
        if self.compact {
            let offset = self.side.saturating_sub(128) / 2;
            canvas.text(
                x,
                41 + offset,
                if adding {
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
            if disabled {
                canvas.text(x, 57 + offset, "QR only", 18., p.ink, right);
            } else {
                canvas.text(x, 57 + offset, &self.pin, 28., p.ink, right);
            }
            canvas.text(x, 89 + offset, "Verify SHA-256", 13., p.muted_ink, right);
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
                let instruction = if adding {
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
                "Verify the certificate · SHA-256",
                18.,
                p.muted_ink,
                right,
            );
            canvas.text(x, y + 104, &sha.text, sha.size, p.ink, right);
            canvas.text(
                x,
                y + 164,
                if disabled {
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
            if disabled {
                canvas.text(x, y + 191, "Scan the QR or start again.", 16., p.ink, right);
            } else {
                canvas.text(x, y + 191, &self.pin, 46., p.ink, right);
            }
        }
    }
}

const BUTTON: (usize, usize) = (124, 36);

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
        let (title, pin) = match code {
            PhoneCode::Temporary(pin) => ("Share with phone", pin),
            PhoneCode::Browser(pin) => ("Add browser", pin),
            PhoneCode::Terminals(pin) => ("JTerm Remote", pin),
        };
        let dialog = Dialog::new(title, Mode::Phone)?;
        let invitation = Invitation::new(&dialog, url, pin, fingerprint, loopback && !relayed)?;
        let previous_focus = dialog.conn.get_input_focus()?.reply()?.focus;
        dialog
            .conn
            .set_input_focus(InputFocus::PARENT, dialog.window, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(Self {
            dialog,
            invitation: Some(invitation),
            previous_focus,
            machine: relay_id.map(str::to_owned),
            network: if relayed {
                "Relay"
            } else if loopback {
                "Local only"
            } else {
                "LAN"
            },
            permission: if allow_input { "Control" } else { "View only" },
            desktop: None,
            phones: 0,
            pressed: false,
            last: None,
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

    pub fn terminal_standby(id: &str, allow_input: bool) -> RemoteResult<Self> {
        Self::indicator(id, allow_input, None, "JTerm Remote")
    }

    fn indicator(
        id: &str,
        allow_input: bool,
        desktop: Option<ShareProgress>,
        title: &'static str,
    ) -> RemoteResult<Self> {
        let dialog = Dialog::new(title, Mode::Phone)?;
        let previous_focus = dialog.conn.get_input_focus()?.reply()?.focus;
        let mut window = Self {
            dialog,
            invitation: None,
            previous_focus,
            machine: Some(id.to_owned()),
            network: "Relay",
            permission: if allow_input { "Control" } else { "View only" },
            desktop,
            phones: 0,
            pressed: false,
            last: None,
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
        set_window_title(&self.dialog.conn, self.dialog.window, &title)?;
        self.desktop = Some(phase);
        self.last = None;
        Ok(())
    }

    // Erase the invitation before any capture can be requested. Keep only a
    // small status strip near the corner and let keyboard input return to X11.
    fn connected(&mut self) -> RemoteResult<()> {
        self.invitation = None;
        self.pressed = false;
        self.last = None;
        let d = &mut self.dialog;
        let c = &d.conn;
        c.change_window_attributes(
            d.window,
            &ChangeWindowAttributesAux::new().background_pixel(0),
        )?;
        c.clear_area(false, d.window, 0, 0, 0, 0)?.check()?;
        if c.get_input_focus()?.reply()?.focus == d.window {
            let restore =
                c.set_input_focus(InputFocus::PARENT, self.previous_focus, x11rb::CURRENT_TIME)?;
            if restore.check().is_err() {
                // The previous window may have closed while waiting.
                c.set_input_focus(
                    InputFocus::PARENT,
                    u32::from(InputFocus::POINTER_ROOT),
                    x11rb::CURRENT_TIME,
                )?
                .check()?;
            }
        }
        d.width = d.width.min(386);
        d.height = 62;
        let (x, y, w, _) = d.monitor;
        let gap = (usize::from(w) - d.width).min(16);
        let bounds = ConfigureWindowAux::new()
            .x(i32::from(x) + i32::from(w) - (d.width + gap) as i32)
            .y(i32::from(y) + 40)
            .width(d.width as u32)
            .height(d.height as u32);
        c.configure_window(d.window, &bounds)?.check()?;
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
        // Synchronize erasure with the X server before capture can resume.
        let d = &self.dialog;
        if d.conn.get_input_focus()?.reply()?.focus == d.window {
            let _ = d
                .conn
                .set_input_focus(InputFocus::PARENT, self.previous_focus, x11rb::CURRENT_TIME)?
                .check();
        }
        let _ = d.conn.unmap_window(d.window)?.check();
        Ok(())
    }

    pub fn poll(
        &mut self,
        paired: bool,
        seconds_left: u64,
        attempts_left: u8,
    ) -> RemoteResult<bool> {
        let d = &self.dialog;
        // Bound input work so a flood of events cannot starve lock checks.
        for _ in 0..64 {
            let Some(event) = d.conn.poll_for_event()? else {
                break;
            };
            match event {
                Event::DestroyNotify(_) | Event::UnmapNotify(_) => return Ok(false),
                Event::ClientMessage(event) if event.data.as_data32()[0] == d.wm_delete => {
                    return Ok(false);
                }
                Event::KeyPress(event) => {
                    let offset = usize::from(event.detail.saturating_sub(d.min_keycode))
                        * d.keysyms_per_keycode;
                    if d.mapping.get(offset) == Some(&0xff1b) {
                        return Ok(false);
                    }
                }
                Event::ButtonPress(event) if event.detail == 1 => {
                    self.pressed = stop_at(d.width, d.height, event.event_x, event.event_y);
                    self.last = None;
                }
                Event::ButtonRelease(event) if event.detail == 1 && self.pressed => {
                    if stop_at(d.width, d.height, event.event_x, event.event_y) {
                        return Ok(false);
                    }
                    self.pressed = false;
                    self.last = None;
                }
                Event::Expose(event) if event.count == 0 => self.last = None,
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

    fn draw(&self, time: u64, attempts: u8) -> RemoteResult<()> {
        let d = &self.dialog;
        let (w, h) = (d.width, d.height);
        let p = d.palette;
        let mut canvas = Canvas::new(w, h, p.panel, &d.font);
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
            let unit = if attempts == 1 { "attempt" } else { "attempts" };
            let mut status = format!("{}:{:02} left · {attempts} {unit}", time / 60, time % 60);
            if !compact {
                status.push_str(match (invitation.remember, w) {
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
            } else if d.title == "JTerm Remote" {
                if time == 0 {
                    (
                        "JTerm · Waiting for phone",
                        format!(
                            "{} · {}",
                            self.permission,
                            self.machine.as_deref().unwrap_or_default()
                        ),
                    )
                } else {
                    ("JTerm · Phone connected", format!("{mode} · {time} min"))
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
        let action = if self.dialog.title == "Add browser" {
            "Cancel"
        } else if self.dialog.title == "Automatic phone access" {
            "Turn off"
        } else {
            "Stop sharing"
        };
        canvas.text(x + 13, y + 9, action, 16., style.ink, bw - 16);
        canvas.upload(&d.conn, d.window, d.gc, d.depth, d.masks)?;
        d.conn.flush()?;
        Ok(())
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
