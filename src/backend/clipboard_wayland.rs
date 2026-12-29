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
            GNOME_COPIED_FILES_MIME, MAX_TEXT_BYTES, PASSWORD_MANAGER_HINT, TEXT_MIME_PREFERENCE,
            URI_LIST_MIME, image_offer_to_png_within, is_secret, preferred_image_mime,
            preferred_text_mime,
        },
        update_notifier::AsyncUpdateNotifier,
    },
    remote::{
        RemoteResult,
        wayland_io::{TransferPipes, pump_wayland, pump_wayland_with_transfers},
    },
};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    unistd::pipe2,
};
use std::{
    collections::VecDeque,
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

// Limit retries to one distinct spelling per recognized text target.
// A mixed offer must retain its original file, URI or image selection rules.
fn text_aliases(mimes: &[String], first: &str) -> Option<VecDeque<String>> {
    if mimes.len() < 2 || first.eq_ignore_ascii_case("STRING") {
        return None;
    }
    let mut aliases = [None; TEXT_MIME_PREFERENCE.len()];
    for mime in mimes {
        let rank = TEXT_MIME_PREFERENCE
            .iter()
            .position(|known| mime.eq_ignore_ascii_case(known))?;
        if mime != first {
            // Preserve the primary choice. For retries prefer X11's exact
            // atom names over other case variants in the same slot.
            let saved = aliases[rank].get_or_insert(mime);
            let canonical = TEXT_MIME_PREFERENCE[rank];
            if mime == canonical || (mime == "text/plain;charset=UTF-8" && *saved != canonical) {
                *saved = mime;
            }
        }
    }
    let aliases: VecDeque<_> = aliases.into_iter().flatten().cloned().collect();
    (!aliases.is_empty()).then_some(aliases)
}

// Keep the same offer alive only while another conversion is possible.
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
    text_aliases: Option<(CopyOffer, VecDeque<String>)>,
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
            text_aliases: None,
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
            4 => CopiedClipboard::file_selection(&self.mime, &self.bytes),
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
                    if len > self.limit {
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
            let remaining = self.limit.saturating_sub(self.bytes.len());
            let size = chunk.len().min(remaining.saturating_add(1));
            match self.pipe.read(&mut chunk[..size]) {
                Ok(0) => return Ok(true),
                Ok(n) if n <= remaining => {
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

// A client can cancel a paste while the remote file is still arriving.
// There is no write to discover EPIPE until fulfilment. Reclaim cancelled
// requests at admission so they cannot exclude a live reader for 25 s.
fn paste_slot_available(pastes: &mut Vec<Paste>, now: Instant) -> bool {
    if pastes.len() >= MAX_PASTES {
        pastes.retain(|paste| {
            let fd = PollFd::new(paste.pipe.as_fd(), PollFlags::empty());
            now < paste.deadline && !matches!(poll(&mut [fd], PollTimeout::ZERO), Ok(1))
        });
    }
    pastes.len() < MAX_PASTES
}

fn transfer_pipes<'a>(read: Option<&'a ReadCopy>, pastes: &'a [Paste]) -> TransferPipes<'a> {
    let mut pipes = TransferPipes::new();
    if let Some(copy) = read {
        pipes.push(PollFd::new(copy.pipe.as_fd(), PollFlags::POLLIN));
    }
    for paste in pastes {
        // A deferred pipe can be writable before there is anything to
        // send. The command wakeup signals fulfilment or cancellation.
        if !paste.deferred {
            pipes.push(PollFd::new(paste.pipe.as_fd(), PollFlags::POLLOUT));
        }
    }
    pipes
}

// Give each pipe one turn. Only a partial, successful write merits an
// immediate retry. Waiting for the transfer or a blocked reader can sleep.
fn advance_pastes(data: &OfferedData, pastes: &mut Vec<Paste>) -> bool {
    let mut retry = false;
    pastes.retain_mut(|paste| {
        let written = paste.written;
        let pending = paste.pending(data, Instant::now());
        retry |= pending && paste.written > written;
        pending
    });
    retry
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
            let deadline = copy.deadline;
            let remaining = copy.limit.checked_sub(copy.bytes.len())?;
            let aliases = copy.text_aliases.take().filter(|_| !copy.bytes.is_empty());
            let result = copy.finish();
            // Decoding a browser image can overlap a policy change.
            if !self.policy.allows(permissions) || (permissions == 1 && Instant::now() >= deadline)
            {
                return None;
            }
            // A nonempty, in-budget UTF-8 text target can fail only on its
            // encoding. All aliases share the original time and byte budgets.
            if result.is_none()
                && let Some((offer, mut aliases)) = aliases
                && remaining != 0
            {
                let mime = aliases.pop_front()?;
                let mut next =
                    ReadCopy::request(&offer.0, 1, mime, self.profile.image_bytes).ok()?;
                next.limit = remaining;
                next.deadline = deadline;
                if !aliases.is_empty() {
                    next.text_aliases = Some((offer, aliases));
                }
                self.reading = Some(next);
            }
            return result;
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
            } else if bit == 1
                && let Some(aliases) = text_aliases(mimes, &copy.mime)
            {
                copy.text_aliases = Some((offer, aliases));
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
                if state.policy.allows(s.data.content_bit())
                    && targets(&s.data).contains(&mime_type.as_str())
                    && paste_slot_available(&mut s.pastes, Instant::now()) =>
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
        let mut deadline = Instant::now() + Duration::from_millis(500);
        if let Some(copy) = &state.reading {
            deadline = deadline.min(copy.deadline);
        }
        if let Some(s) = &mut state.selection {
            if advance_pastes(&s.data, &mut s.pastes) {
                deadline = Instant::now();
            }
            for paste in &s.pastes {
                deadline = deadline.min(paste.deadline);
            }
        }
        if commands.has_backlog() {
            deadline = Instant::now();
        }
        if pump_wayland_with_transfers(
            &conn,
            &mut queue,
            &mut state,
            deadline,
            Some(wake.as_fd()),
            |state| {
                let pastes = state.selection.as_ref().map_or(&[][..], |s| &s.pastes);
                transfer_pipes(state.reading.as_ref(), pastes)
            },
        )
        .is_err()
        {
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

    #[cfg(target_os = "linux")]
    #[test]
    fn only_partial_paste_writes_need_an_immediate_retry() {
        let waiting = OfferedData::Pending {
            token: 7,
            kind: PendingKind::Png,
        };
        let (slow, mut stalled) = paste_pipe(&waiting, "image/png", Instant::now());
        let (fast, mut reader) = paste_pipe(&waiting, "image/png", Instant::now());
        let small_pipe = |pipe: &File| fcntl(pipe, FcntlArg::F_SETPIPE_SZ(4096)).unwrap() as usize;
        // Linux rounds the requested capacity up to its page size.
        let capacity = small_pipe(&stalled);
        assert_eq!(small_pipe(&reader), capacity);
        let ready = OfferedData::Png(vec![42; 3 * capacity].into());
        let mut pastes = vec![slow, fast];
        assert!(!advance_pastes(&waiting, &mut pastes));
        assert!(advance_pastes(&ready, &mut pastes));
        assert!(!advance_pastes(&ready, &mut pastes));
        let mut chunk = vec![0; capacity];
        reader.read_exact(&mut chunk).unwrap();
        assert!(chunk.iter().all(|&b| b == 42));
        assert!(advance_pastes(&ready, &mut pastes));
        assert!(!advance_pastes(&ready, &mut pastes));
        reader.read_exact(&mut chunk).unwrap();
        // The last successful write closes the fast pipe without polling again.
        assert!(!advance_pastes(&ready, &mut pastes));
        reader.read_exact(&mut chunk).unwrap();
        assert_eq!(reader.read(&mut chunk).unwrap(), 0);
        assert_eq!(pastes.len(), 1);
        assert_eq!(pastes[0].written, capacity);
        pastes[0].deadline = Instant::now();
        assert!(!advance_pastes(&ready, &mut pastes));
        assert!(pastes.is_empty());
        stalled.read_exact(&mut chunk).unwrap();
        assert_eq!(stalled.read(&mut chunk).unwrap(), 0);
    }

    #[test]
    fn cancelled_deferred_pastes_leave_room_for_a_live_file_request() {
        let pending = OfferedData::Pending {
            token: 7,
            kind: PendingKind::Files,
        };
        let now = Instant::now();
        let (mut pastes, mut readers): (Vec<_>, Vec<_>) = (0..MAX_PASTES)
            .map(|_| paste_pipe(&pending, URI_LIST_MIME, now))
            .unzip();
        assert!(!paste_slot_available(&mut pastes, now));
        // Writable but still waiting for the file. Do not spin on POLLOUT.
        assert!(transfer_pipes(None, &pastes).is_empty());
        drop(readers.remove(1));
        assert!(paste_slot_available(&mut pastes, now));
        assert_eq!(pastes.len(), MAX_PASTES - 1);
        let (new, reader) = paste_pipe(&pending, URI_LIST_MIME, now);
        pastes.push(new);
        readers.push(reader);
        let ready = OfferedData::files(&["/copy/a b".into()]);
        assert!(!advance_pastes(&ready, &mut pastes));
        assert!(pastes.is_empty());
        for mut reader in readers {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, payload(&ready, URI_LIST_MIME).unwrap());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn either_paste_can_wake_a_stalled_wayland_pump() {
        let (client, _peer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let mut queue = conn.new_event_queue::<Vec<Paste>>();
        let data = OfferedData::Png(vec![1; 512 * 1024].into());
        let (first, stalled) = paste_pipe(&data, "image/png", Instant::now());
        let (second, mut reader) = paste_pipe(&data, "image/png", Instant::now());
        for pipe in [&stalled, &reader] {
            fcntl(pipe, FcntlArg::F_SETPIPE_SZ(4096)).unwrap();
        }
        let mut pastes = vec![first, second];
        let mut awake = |pastes: &mut Vec<Paste>| {
            pump_wayland_with_transfers(&conn, &mut queue, pastes, Instant::now(), None, |pastes| {
                transfer_pipes(None, pastes)
            })
            .unwrap()
        };
        assert!(advance_pastes(&data, &mut pastes));
        assert!(!awake(&mut pastes));
        let mut bytes = vec![0; pastes[1].written];
        reader.read_exact(&mut bytes).unwrap();
        assert!(awake(&mut pastes));
        assert!(advance_pastes(&data, &mut pastes));
        assert!(!awake(&mut pastes));
        // A closed paste wakes the writer without ending the session.
        drop(stalled);
        assert!(awake(&mut pastes));
        assert!(!advance_pastes(&data, &mut pastes));
        assert_eq!(pastes.len(), 1);
        assert!(!awake(&mut pastes));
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
            text_aliases: None,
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
            text_aliases: None,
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
            text_aliases: None,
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

#[cfg(test)]
mod text_alias_tests {
    use super::*;

    #[test]
    fn only_declared_text_aliases_can_follow_an_invalid_utf8_copy() {
        let first = "text/plain;charset=utf-8";
        let upper = "text/plain;charset=UTF-8";
        let mut offered: Vec<_> = [
            first,
            "STRING",
            "text/plain",
            "UTF8_STRING",
            first,
            upper,
            "TEXT/PLAIN",
            "utf8_string",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            text_aliases(&offered, first).unwrap(),
            [upper, "UTF8_STRING", "text/plain", "STRING"]
        );
        assert!(text_aliases(&[first.into(), first.into()], first).is_none());
        for extra in [
            PASSWORD_MANAGER_HINT,
            GNOME_COPIED_FILES_MIME,
            URI_LIST_MIME,
            "image/png",
            "text/html",
        ] {
            offered.push(extra.into());
            assert!(text_aliases(&offered, first).is_none());
            offered.pop();
        }
    }

    #[test]
    fn exact_text_targets_win_over_equivalent_spellings_only_in_retry_slots() {
        let lower = "text/plain;charset=utf-8";
        let upper = "text/plain;charset=UTF-8";
        let other = "Text/Plain;Charset=UTF-8";
        for (first, expected) in [(lower, upper), (upper, lower), (other, lower)] {
            let mut mimes: Vec<_> = [
                first,
                other,
                upper,
                lower,
                "utf8_string",
                "UTF8_STRING",
                "Text/Plain",
                "text/plain",
                "string",
                "STRING",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            assert_eq!(preferred_text_mime(&mimes).as_deref(), Some(first));
            assert_eq!(
                text_aliases(&mimes, first).unwrap(),
                [expected, "UTF8_STRING", "text/plain", "STRING"]
            );
            mimes.push("TEXT".into());
            assert!(text_aliases(&mimes, first).is_none());
        }
        assert_eq!(
            text_aliases(&[lower.into(), "Utf8_String".into()], lower).unwrap(),
            ["Utf8_String"]
        );
    }

    #[test]
    fn latin1_alias_must_fit_the_remaining_budget_after_utf8_conversion() {
        let read = |limit| ReadCopy {
            link: None,
            text_aliases: None,
            bit: 1,
            mime: "STRING".into(),
            pipe: pipe2(OFlag::O_CLOEXEC).unwrap().0.into(),
            limit,
            bytes: vec![0xe9],
            deadline: Instant::now() + PIPE_TIMEOUT,
        };
        assert_eq!(read(1).finish(), None);
        assert_eq!(read(2).finish(), Some(CopiedClipboard::Text("é".into())));
    }
}
