//! Native desktop clipboard transport. The remote protocol, content policy,
//! file staging, bounded mailboxes and receipt handling are shared with X11.
//! No PRIMARY selection, keystroke injection or external clipboard helper.
use super::{
    CaptureProfile, ClipboardReceiptGuard, CopiedClipboard, DEFERRED_REQUEST_TIMEOUT, OfferedData,
    PendingKind, RemoteServe, RuntimeClipboardPolicy, ServeSource, WatcherEndpoints,
    remote_mailbox,
};
use crate::{
    backend::{
        clipboard_offer::{
            GNOME_COPIED_FILES_MIME, MAX_TEXT_BYTES, PASSWORD_MANAGER_HINT, URI_LIST_MIME,
            image_offer_to_png_within, is_secret, parse_file_list, preferred_image_mime,
            preferred_text_mime,
        },
        update_notifier::AsyncUpdateNotifier,
    },
    remote::{RemoteResult, wayland_io::pump_wayland},
};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    unistd::pipe2,
};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{Receiver, Sender, TryRecvError},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    protocol::{wl_callback, wl_registry, wl_seat},
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
    ext_data_control_manager_v1::ExtDataControlManagerV1 as Manager,
    ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
    ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const PIPE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PASTES: usize = 16;
const MAX_MIMES: usize = 128;
const MARKER: &str = "application/x-jwm-remote-copy-";
const TEXT: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];
const FILES: &[&str] = &[
    GNOME_COPIED_FILES_MIME,
    URI_LIST_MIME,
    "text/plain;charset=utf-8",
    "text/plain",
];

pub(crate) fn nonblocking(fd: OwnedFd) -> io::Result<File> {
    let flags = OFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFL)?);
    fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(fd.into())
}

fn capture_type(
    profile: CaptureProfile,
    policy: &RuntimeClipboardPolicy,
    mimes: &[String],
) -> Option<(u8, String)> {
    if !profile.capture_enabled || is_secret(mimes) || mimes.iter().any(|m| m.starts_with(MARKER)) {
        return None;
    }
    if profile.files && policy.allows(4) {
        for mime in [GNOME_COPIED_FILES_MIME, URI_LIST_MIME] {
            if mimes.iter().any(|m| m == mime) {
                return Some((4, mime.into()));
            }
        }
    }
    text_or_image(profile, policy, mimes)
}

fn text_or_image(
    profile: CaptureProfile,
    policy: &RuntimeClipboardPolicy,
    mimes: &[String],
) -> Option<(u8, String)> {
    if policy.allows(1)
        && let Some(mime) = preferred_text_mime(mimes)
    {
        return Some((1, mime));
    }
    if profile.images && policy.allows(2) {
        return Some((2, preferred_image_mime(mimes)?));
    }
    None
}

// Keep the same browser offer alive until the URI list identifies a web link.
struct CopyOffer(Offer);

impl Drop for CopyOffer {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

enum BrowserLink {
    Offered(CopyOffer, u8, String),
    Verify(Vec<u8>),
    Image,
}

fn web_link(bytes: &[u8]) -> Option<&str> {
    let link = std::str::from_utf8(bytes)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    let (scheme, rest) = link.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    ((scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !host.is_empty()
        && !host.contains('@')
        && !link.contains('\\')
        && !link.chars().any(|c| c.is_control() || c.is_whitespace()))
    .then_some(link)
}

struct ReadCopy {
    link: Option<BrowserLink>,
    bit: u8,
    mime: String,
    pipe: File,
    limit: usize,
    bytes: Vec<u8>,
    deadline: Instant,
}

impl ReadCopy {
    fn request(offer: &Offer, bit: u8, mime: String, image_bytes: usize) -> io::Result<Self> {
        let (read, write) = pipe2(OFlag::O_CLOEXEC)?;
        let pipe = nonblocking(read)?;
        offer.receive(mime.clone(), write.as_fd());
        Ok(Self {
            link: None,
            bit,
            mime,
            pipe,
            limit: if bit == 2 {
                image_bytes
            } else {
                MAX_TEXT_BYTES
            },
            bytes: Vec::new(),
            deadline: Instant::now() + PIPE_TIMEOUT,
        })
    }

    fn permissions(&self) -> u8 {
        // Both stages require the original file grant and the payload grant.
        match self.link {
            Some(BrowserLink::Offered(_, bit, _)) => 4 | bit,
            Some(_) => 4 | self.bit,
            None => self.bit,
        }
    }

    fn allowed(&self, policy: &RuntimeClipboardPolicy) -> bool {
        policy.allows(self.permissions())
    }

    fn finish(mut self) -> Option<CopiedClipboard> {
        if self.bytes.is_empty() {
            return None;
        }
        match self.bit {
            4 => Some(CopiedClipboard::Files(parse_file_list(
                &self.mime,
                &self.bytes,
            )?)),
            2 => Some(CopiedClipboard::Png(image_offer_to_png_within(
                &self.bytes,
                &self.mime,
                self.limit,
            )?)),
            1 => {
                self.bytes.shrink_to_fit();
                let text = if self.mime.eq_ignore_ascii_case("STRING") {
                    let len =
                        self.bytes.len() + self.bytes.iter().filter(|b| !b.is_ascii()).count();
                    if len > MAX_TEXT_BYTES {
                        return None;
                    }
                    let mut text = String::with_capacity(len);
                    text.extend(self.bytes.into_iter().map(char::from));
                    text
                } else {
                    String::from_utf8(self.bytes).ok()?
                };
                if let Some(BrowserLink::Verify(uri)) = self.link
                    && web_link(&uri)? != text.trim_end_matches(['\r', '\n'])
                {
                    return None;
                }
                Some(CopiedClipboard::Text(text))
            }
            _ => None,
        }
    }

    /// A stalled or oversized owner must not occupy the serving thread.
    /// Yield after a fixed budget even for an always-readable pipe.
    fn progress(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; 32 * 1024];
        for _ in 0..8 {
            match self.pipe.read(&mut chunk) {
                Ok(0) => return Ok(true),
                Ok(n) if n <= self.limit.saturating_sub(self.bytes.len()) => {
                    self.bytes.extend_from_slice(&chunk[..n]);
                }
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }
}

fn targets(data: &OfferedData) -> &'static [&'static str] {
    match data {
        OfferedData::Text(_) => TEXT,
        OfferedData::PrivateText(_) => &[
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            PASSWORD_MANAGER_HINT,
        ],
        OfferedData::Png(_)
        | OfferedData::Pending {
            kind: PendingKind::Png,
            ..
        } => &["image/png"],
        OfferedData::Files { .. }
        | OfferedData::Pending {
            kind: PendingKind::Files,
            ..
        } => FILES,
    }
}

fn payload<'a>(data: &'a OfferedData, mime: &str) -> Option<&'a [u8]> {
    if !targets(data).contains(&mime) {
        return None;
    }
    match data {
        OfferedData::PrivateText(_) if mime == PASSWORD_MANAGER_HINT => Some(b"secret"),
        OfferedData::Text(b) | OfferedData::PrivateText(b) | OfferedData::Png(b) => Some(b),
        OfferedData::Files {
            gnome,
            uri_list,
            text,
        } => Some(match mime {
            GNOME_COPIED_FILES_MIME => gnome,
            URI_LIST_MIME => uri_list,
            _ => text,
        }),
        OfferedData::Pending { .. } => None,
    }
}

struct Paste {
    mime: String,
    pipe: File,
    written: usize,
    deferred: bool,
    deadline: Instant,
}

impl Paste {
    fn new(mime: String, pipe: File, data: &OfferedData, now: Instant) -> Self {
        let deferred = data.pending_token().is_some();
        let timeout = if deferred {
            DEFERRED_REQUEST_TIMEOUT
        } else {
            PIPE_TIMEOUT
        };
        Self {
            mime,
            pipe,
            written: 0,
            deferred,
            deadline: now + timeout,
        }
    }

    fn pending(&mut self, data: &OfferedData, now: Instant) -> bool {
        if now >= self.deadline {
            return false;
        }
        let Some(bytes) = payload(data, &self.mime) else {
            return self.deferred && data.pending_token().is_some();
        };
        if self.deferred {
            // Wait for the same remote offer as X11, then start the local
            // pipe timeout once, even if the reader isn't ready yet.
            self.deferred = false;
            self.deadline = now + PIPE_TIMEOUT;
        }
        let end = bytes.len().min(self.written + 256 * 1024);
        match self.pipe.write(&bytes[self.written..end]) {
            Ok(0) => false,
            Ok(n) => {
                self.written += n;
                self.written < bytes.len()
            }
            Err(e) => e.kind() == io::ErrorKind::WouldBlock,
        }
    }
}

struct Selection {
    source: Source,
    marker: String,
    confirmed: bool,
    receipt: Option<ClipboardReceiptGuard>,
    data: OfferedData,
    pastes: Vec<Paste>,
}

impl Selection {
    fn confirm(&mut self) {
        if self.confirmed
            && let Some(receipt) = self.receipt.take()
        {
            receipt.owned();
        }
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        self.source.destroy();
    }
}

struct State {
    profile: CaptureProfile,
    policy: RuntimeClipboardPolicy,
    manager: Option<Manager>,
    seat: Option<wl_seat::WlSeat>,
    device: Option<Device>,
    synced: bool,
    started: bool,
    finished: bool,
    incoming: Option<(CopyOffer, Vec<String>)>,
    reading: Option<ReadCopy>,
    selection: Option<Selection>,
}

impl State {
    fn install(
        &mut self,
        data: OfferedData,
        receipt: Option<ClipboardReceiptGuard>,
        qh: &QueueHandle<Self>,
    ) {
        self.reading = None;
        let source = self.manager.as_ref().unwrap().create_data_source(qh, ());
        let marker = format!("{MARKER}{:032x}", rand::random::<u128>());
        source.offer(marker.clone());
        for &mime in targets(&data) {
            source.offer(mime.to_owned());
        }
        self.device.as_ref().unwrap().set_selection(Some(&source));
        self.selection = Some(Selection {
            data,
            marker,
            source,
            confirmed: false,
            receipt,
            pastes: Vec::new(),
        });
    }

    fn fulfil(
        &mut self,
        token: u64,
        data: OfferedData,
        ownership: Option<ClipboardReceiptGuard>,
    ) -> bool {
        if let Some(current) = &mut self.selection
            && current.data.pending_token() == Some(token)
            && current.data.content_bit() == data.content_bit()
        {
            current.data = data;
            current.receipt = ownership;
            current.confirm();
            return true;
        }
        false
    }

    fn apply(&mut self, request: RemoteServe, qh: &QueueHandle<Self>) {
        if !self.policy.allows(request.content_bit()) {
            request.reject_unpublished();
            return;
        }
        match request {
            RemoteServe::Text(text) => {
                self.install(OfferedData::Text(text.into_bytes().into()), None, qh)
            }
            RemoteServe::TrackedText {
                text,
                private,
                receipt,
            } => {
                let bytes = text.into_bytes().into();
                let data = if private {
                    OfferedData::PrivateText(bytes)
                } else {
                    OfferedData::Text(bytes)
                };
                self.install(data, Some(receipt), qh);
            }
            RemoteServe::Announce { token, kind } => {
                self.install(OfferedData::Pending { token, kind }, None, qh)
            }
            RemoteServe::FulfilPng {
                token,
                png,
                ownership,
            } => {
                self.fulfil(token, OfferedData::Png(png.into()), ownership);
            }
            RemoteServe::FulfilFiles {
                token,
                paths,
                ownership,
                receipt,
            } => {
                if self.fulfil(token, OfferedData::files(&paths), ownership) {
                    receipt.accepted_or_may_publish();
                } else {
                    receipt.reject_unpublished();
                }
            }
            RemoteServe::Abandon { token } => {
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|s| s.data.pending_token() == Some(token))
                {
                    self.selection = None;
                }
            }
        }
    }

    fn restrict(&mut self) {
        if self
            .selection
            .as_ref()
            .is_some_and(|s| !self.policy.allows(s.data.content_bit()))
        {
            // Destroy only our source, never clear a concurrent local copy.
            self.selection = None;
        }
        if self
            .reading
            .as_ref()
            .is_some_and(|r| !r.allowed(&self.policy))
        {
            self.reading = None;
        }
    }

    fn read_copy(&mut self) -> Option<CopiedClipboard> {
        let mut copy = self.reading.take()?;
        if Instant::now() >= copy.deadline || !copy.allowed(&self.policy) {
            return None;
        }
        if copy.progress().ok()? {
            // A restriction or timeout can race the last bytes on the pipe.
            if Instant::now() >= copy.deadline || !copy.allowed(&self.policy) {
                return None;
            }
            if let Some(BrowserLink::Offered(offer, bit, mime)) = &copy.link
                && web_link(&copy.bytes).is_some()
            {
                // One same-offer read. An advertised text target always wins,
                // even if its contents fail verification.
                let mut next =
                    ReadCopy::request(&offer.0, *bit, mime.clone(), self.profile.image_bytes)
                        .ok()?;
                next.deadline = copy.deadline;
                next.link = Some(if *bit == 2 {
                    BrowserLink::Image
                } else {
                    BrowserLink::Verify(copy.bytes)
                });
                self.reading = Some(next);
                return None;
            }
            let permissions = copy.permissions();
            let result = copy.finish()?;
            // Decoding a browser image can overlap a policy change.
            return self.policy.allows(permissions).then_some(result);
        }
        self.reading = Some(copy);
        None
    }

    fn selection_changed(&mut self, offer: CopyOffer, mimes: &[String]) {
        self.reading = None;
        if let Some(s) = &mut self.selection
            && mimes.contains(&s.marker)
        {
            s.confirmed = true;
            s.confirm();
            return;
        }
        if (self.started || self.profile.capture_existing())
            && let Some((bit, mime)) = capture_type(self.profile, &self.policy, mimes)
            && let Ok(mut copy) = ReadCopy::request(&offer.0, bit, mime, self.profile.image_bytes)
        {
            if bit == 4
                && copy.mime == URI_LIST_MIME
                && let Some((bit, mime)) = text_or_image(self.profile, &self.policy, mimes)
            {
                copy.link = Some(BrowserLink::Offered(offer, bit, mime));
            }
            self.reading = Some(copy);
        }
    }

    fn sync(
        &mut self,
        conn: &Connection,
        queue: &mut EventQueue<Self>,
        deadline: Instant,
    ) -> RemoteResult<()> {
        self.synced = false;
        conn.display().sync(&queue.handle(), ());
        while !self.synced {
            if self.finished
                || Instant::now() >= deadline
                || !pump_wayland(conn, queue, self, deadline, None)?
            {
                return Err("Wayland clipboard did not respond".into());
            }
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind(name, 1, qh, ()))
                }
                "ext_data_control_manager_v1" if state.manager.is_none() => {
                    state.manager = Some(registry.bind(name, 1, qh, ()))
                }
                _ => {}
            }
        }
    }
}
wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(State: ignore Manager);
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}
impl Dispatch<Device, ()> for State {
    wayland_client::event_created_child!(State, Device, [0 => (Offer, ())]);
    fn event(
        state: &mut Self,
        _: &Device,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            device::Event::DataOffer { id } => {
                state.incoming = Some((CopyOffer(id), Vec::new()));
            }
            device::Event::Selection { id } => {
                state.reading = None;
                if let Some((offer, mimes)) = state.incoming.take()
                    && Some(&offer.0) == id.as_ref()
                {
                    state.selection_changed(offer, &mimes);
                }
            }
            device::Event::PrimarySelection { .. } => state.incoming = None,
            device::Event::Finished => state.finished = true,
            _ => {}
        }
    }
}
impl Dispatch<Offer, ()> for State {
    fn event(
        state: &mut Self,
        offer: &Offer,
        event: offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let offer::Event::Offer { mime_type } = event
            && let Some((current, mimes)) = &mut state.incoming
            && &current.0 == offer
        {
            // A secret marker can be last. Discard the entire offer on overflow.
            if mimes.len() == MAX_MIMES || mime_type.len() > 512 {
                state.incoming = None;
            } else {
                mimes.push(mime_type);
            }
        }
    }
}
impl Dispatch<Source, ()> for State {
    fn event(
        state: &mut Self,
        source: &Source,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(s) = state.selection.as_mut().filter(|s| s.source == *source) else {
            return;
        };
        match event {
            source::Event::Cancelled => state.selection = None,
            source::Event::Send { mime_type, fd }
                if s.pastes.len() < MAX_PASTES
                    && state.policy.allows(s.data.content_bit())
                    && targets(&s.data).contains(&mime_type.as_str()) =>
            {
                if let Ok(pipe) = nonblocking(fd) {
                    s.pastes
                        .push(Paste::new(mime_type, pipe, &s.data, Instant::now()));
                }
            }
            _ => {}
        }
    }
}

fn connect(
    socket: UnixStream,
    profile: CaptureProfile,
    policy: RuntimeClipboardPolicy,
) -> RemoteResult<(Connection, EventQueue<State>, State)> {
    socket.set_nonblocking(true)?;
    let conn = Connection::from_socket(socket)?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State {
        profile,
        policy,
        seat: None,
        manager: None,
        device: None,
        synced: false,
        started: false,
        finished: false,
        incoming: None,
        selection: None,
        reading: None,
    };
    let deadline = Instant::now() + START_TIMEOUT;
    state.sync(&conn, &mut queue, deadline)?;
    let seat = state.seat.as_ref().ok_or("no Wayland seat for clipboard")?;
    let manager = state
        .manager
        .as_ref()
        .ok_or("Wayland clipboard requires ext-data-control-v1")?;
    state.device = Some(manager.get_data_device(seat, &qh, ()));
    // Initial selection delivery precedes this barrier, including a null
    // selection. Only the viewer can opt in to sending an existing copy.
    state.sync(&conn, &mut queue, deadline)?;
    if state.finished {
        return Err("Wayland clipboard device unavailable".into());
    }
    state.started = true;
    Ok((conn, queue, state))
}

pub(super) fn run(
    socket: UnixStream,
    profile: CaptureProfile,
    endpoints: &WatcherEndpoints,
    wake: &AsyncUpdateNotifier,
    shutdown: &Receiver<()>,
    ready: Sender<Result<(), String>>,
) {
    let ServeSource::Remote(commands) = &endpoints.source else {
        return;
    };
    let commands = &commands.0;
    let (conn, mut queue, mut state) = match connect(socket, profile, commands.policy()) {
        Ok(values) => values,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    let qh = queue.handle();
    while !state.finished && !commands.aborted() && wake.drain().is_ok() {
        if !matches!(shutdown.try_recv(), Err(TryRecvError::Empty)) {
            commands.close_normally();
            break;
        }
        if let Some((_, ack)) = commands.take_restriction() {
            state.restrict();
            let _ = ack.try_send(());
        }
        for _ in 0..remote_mailbox::SERVE_BUDGET {
            let Some(command) = commands.pop() else {
                break;
            };
            state.apply(command, &qh);
        }
        state.restrict();
        if let Some(copy) = state.read_copy()
            && !endpoints.sink.send(copy)
        {
            break;
        }
        let mut transfer = state.reading.is_some();
        if let Some(s) = &mut state.selection {
            s.pastes.retain_mut(|p| p.pending(&s.data, Instant::now()));
            transfer |= !s.pastes.is_empty();
        }
        // Pipe progress is budgeted. Stop and restriction notifications
        // interrupt even the idle wait. A refused paste closes its fd.
        let millis = if commands.has_backlog() {
            0
        } else if transfer {
            2
        } else {
            500
        };
        let deadline = Instant::now() + Duration::from_millis(millis);
        if pump_wayland(&conn, &mut queue, &mut state, deadline, Some(wake.as_fd())).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paste_pipe(data: &OfferedData, mime: &str, now: Instant) -> (Paste, File) {
        let (read, write) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK).unwrap();
        (
            Paste::new(mime.into(), write.into(), data, now),
            read.into(),
        )
    }

    #[test]
    fn early_file_paste_waits_for_the_remote_copy_but_never_revives_after_expiry() {
        let pending = OfferedData::Pending {
            token: 7,
            kind: PendingKind::Files,
        };
        let ready = OfferedData::files(&["/copy/a b".into()]);
        let start = Instant::now();
        for &mime in targets(&pending) {
            let (mut paste, mut reader) = paste_pipe(&pending, mime, start);
            assert!(paste.pending(&pending, start + Duration::from_secs(20)));
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(!paste.pending(&ready, start + Duration::from_secs(24)));
            drop(paste);
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, payload(&ready, mime).unwrap());

            let (mut late, mut reader) = paste_pipe(&pending, mime, start);
            assert!(!late.pending(&ready, start + Duration::from_secs(25)));
            drop(late);
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn early_png_paste_starts_one_bounded_write_when_data_arrives() {
        let pending = OfferedData::Pending {
            token: 8,
            kind: PendingKind::Png,
        };
        let ready = OfferedData::Png(vec![0; 768 * 1024].into());
        let start = Instant::now();
        let arrival = start + Duration::from_secs(24);
        let (mut early, _reader) = paste_pipe(&pending, "image/png", start);
        assert!(early.pending(&ready, arrival));
        assert!(early.pending(&ready, arrival + PIPE_TIMEOUT - Duration::from_millis(1)));
        assert!(!early.pending(&ready, arrival + PIPE_TIMEOUT));

        let (mut immediate, _reader) = paste_pipe(&ready, "image/png", start);
        assert!(!immediate.pending(&ready, start + PIPE_TIMEOUT));
        assert_eq!(immediate.written, 0);
    }

    #[test]
    fn native_desktop_clipboard_respects_secret_markers_and_tighter_policy() {
        let profile = CaptureProfile {
            files: true,
            ..CaptureProfile::HISTORY
        };
        let policy = RuntimeClipboardPolicy::new(7);
        let select = |types: &[&str]| {
            let mimes = types.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            capture_type(profile, &policy, &mimes)
        };
        assert_eq!(
            select(&["text/plain", URI_LIST_MIME]),
            Some((4, URI_LIST_MIME.into()))
        );
        assert_eq!(select(&[PASSWORD_MANAGER_HINT, "text/plain"]), None);
        assert_eq!(select(&["text/plain", &format!("{MARKER}session")]), None);
        policy.narrow(3).unwrap();
        assert_eq!(select(&[URI_LIST_MIME]), None);
        assert_eq!(select(&["image/png"]), Some((2, "image/png".into())));
        policy.narrow(1).unwrap();
        assert_eq!(select(&["image/png"]), None);
        policy.narrow(0).unwrap();
        assert_eq!(select(&["text/plain"]), None);
        assert!(policy.narrow(7).is_err());
    }

    #[test]
    fn uri_list_fallback_requires_the_same_single_web_link_and_both_permissions() {
        let uri = b"https://example.invalid/page\r\n";
        assert_eq!(web_link(uri), Some("https://example.invalid/page"));
        for invalid in [
            "file:///local",
            "https://example.invalid/page\r\nfile:///local",
            "https://example.invalid/one\nhttps://example.invalid/two",
            "https://user@example.invalid/page",
            "https://example.invalid\\page",
            "https:///page",
        ] {
            assert_eq!(web_link(invalid.as_bytes()), None);
        }
        let read = |text: &str| ReadCopy {
            link: Some(BrowserLink::Verify(uri.to_vec())),
            bit: 1,
            mime: "text/plain".into(),
            pipe: pipe2(OFlag::O_CLOEXEC).unwrap().0.into(),
            limit: MAX_TEXT_BYTES,
            bytes: text.as_bytes().to_vec(),
            deadline: Instant::now() + PIPE_TIMEOUT,
        };
        let link = "https://example.invalid/page";
        let policy = RuntimeClipboardPolicy::new(7);
        assert!(read(link).allowed(&policy));
        assert_eq!(
            read(link).finish(),
            Some(CopiedClipboard::Text(link.into()))
        );
        assert_eq!(read("file:///local").finish(), None);
        assert_eq!(read("https://example.invalid/other").finish(), None);
        policy.narrow(3).unwrap();
        assert!(!read(link).allowed(&policy));
    }

    #[test]
    fn browser_image_is_second_to_text_and_keeps_the_uri_grant() {
        let profile = CaptureProfile {
            files: true,
            ..CaptureProfile::HISTORY
        };
        let policy = RuntimeClipboardPolicy::new(7);
        let mut types = vec![URI_LIST_MIME.into(), "text/html".into(), "image/png".into()];
        assert_eq!(
            capture_type(profile, &policy, &types),
            Some((4, URI_LIST_MIME.into()))
        );
        assert_eq!(
            text_or_image(profile, &policy, &types),
            Some((2, "image/png".into()))
        );
        assert_eq!(
            text_or_image(
                CaptureProfile {
                    images: false,
                    ..profile
                },
                &policy,
                &types
            ),
            None
        );
        types.push("text/plain".into());
        assert_eq!(
            text_or_image(profile, &policy, &types),
            Some((1, "text/plain".into()))
        );

        let image = ReadCopy {
            link: Some(BrowserLink::Image),
            bit: 2,
            mime: "image/png".into(),
            pipe: pipe2(OFlag::O_CLOEXEC).unwrap().0.into(),
            limit: profile.image_bytes,
            bytes: Vec::new(),
            deadline: Instant::now() + PIPE_TIMEOUT,
        };
        assert!(image.allowed(&policy));
        policy.narrow(3).unwrap();
        assert!(!image.allowed(&policy));
    }

    #[test]
    fn native_desktop_clipboard_pipe_never_truncates_or_waits_for_a_stalled_source() {
        let (read, write) = pipe2(OFlag::O_CLOEXEC).unwrap();
        let mut writer = File::from(write);
        let mut copy = ReadCopy {
            link: None,
            bit: 1,
            mime: "text/plain".into(),
            pipe: nonblocking(read).unwrap(),
            limit: 4,
            bytes: Vec::new(),
            deadline: Instant::now() + PIPE_TIMEOUT,
        };
        assert!(!copy.progress().unwrap());
        writer.write_all(b"abcd").unwrap();
        assert!(!copy.progress().unwrap());
        writer.write_all(b"e").unwrap();
        assert_eq!(
            copy.progress().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(copy.bytes, b"abcd");
    }
}
