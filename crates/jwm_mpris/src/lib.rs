//! Main-context MPRIS adapter. Applications supply observed engine state and
//! execute commands on their own main context. No GTK or decoder dependency.
use glib::variant::ToVariant;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const PATH: &str = "/org/mpris/MediaPlayer2";
pub const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const ROOT: &str = "org.mpris.MediaPlayer2";
const DBUS: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";
const NAME_TIMEOUT_MS: i32 = 1000;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub status: &'static str,
    pub track_id: Option<String>,
    pub uri: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub length_us: Option<i64>,
    /// A current engine observation. Use `UNKNOWN_POSITION` when a flush
    /// temporarily prevents a query. Only observed positions confirm seeks.
    pub position_us: i64,
    pub volume: f64,
    pub can_play: bool,
    pub can_seek: bool,
}
impl Snapshot {
    pub const UNKNOWN_POSITION: i64 = -1;

    fn observed_position(&self) -> Option<i64> {
        (self.position_us >= 0).then_some(self.position_us)
    }
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            status: "Stopped",
            track_id: None,
            uri: String::new(),
            title: String::new(),
            artists: Vec::new(),
            album: String::new(),
            length_us: None,
            position_us: 0,
            volume: 1.,
            can_play: false,
            can_seek: false,
        }
    }
}
#[derive(Clone, Debug)]
pub enum Command {
    Play,
    Pause,
    Toggle,
    Stop,
    SeekTo(i64),
    Volume(f64),
    Raise,
    Quit,
}
pub trait Controls {
    fn snapshot(&self) -> Snapshot;
    fn command(&self, command: Command) -> Result<(), String>;
    /// Read the public Position property. During a transient failure a
    /// player can return the last confirmed position of the same track.
    fn position_us(&self) -> Option<i64> {
        self.snapshot().observed_position()
    }
    fn rate(&self) -> f64 {
        1.
    }
    fn rate_limits(&self) -> (f64, f64) {
        (1., 1.)
    }
    fn set_rate(&self, rate: f64) -> Result<(), String> {
        if rate == 1. {
            Ok(())
        } else {
            Err("Playback rate is unavailable for this player".into())
        }
    }
    fn can_go_previous(&self) -> bool {
        false
    }
    fn previous(&self) -> Result<(), String> {
        Ok(())
    }
    fn can_go_next(&self) -> bool {
        false
    }
    fn next(&self) -> Result<(), String> {
        Ok(())
    }
}
struct PendingSeek {
    track: Option<String>,
    target: i64,
    deadline: Instant,
}
impl PendingSeek {
    // During a flush, chain relative requests from the accepted destination.
    // This is never a public position or evidence that the seek completed.
    fn relative_origin(&self, state: &Snapshot) -> Option<i64> {
        (state.status != "Stopped"
            && self.track.as_ref().is_some_and(|id| !id.is_empty())
            && self.track == state.track_id
            && self.target >= 0
            && Instant::now() < self.deadline)
            .then_some(self.target)
    }
}
pub struct Service {
    connection: gio::DBusConnection,
    registrations: Vec<gio::RegistrationId>,
    name: String,
    controls: Rc<dyn Controls>,
    previous: RefCell<Option<Publication>>,
    seek: Rc<RefCell<Option<PendingSeek>>>,
}
impl Service {
    pub fn new(
        name: &str,
        identity: &str,
        desktop_entry: &str,
        controls: Rc<dyn Controls>,
    ) -> Result<Self, glib::Error> {
        let connection = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        Self::on_connection(connection, name, identity, desktop_entry, controls)
    }

    fn on_connection(
        connection: gio::DBusConnection,
        name: &str,
        identity: &str,
        desktop_entry: &str,
        controls: Rc<dyn Controls>,
    ) -> Result<Self, glib::Error> {
        let node = gio::DBusNodeInfo::for_xml(include_str!("interfaces.xml"))?;
        let mut registrations = Vec::new();
        let seek = Rc::new(RefCell::new(None::<PendingSeek>));
        for interface in [ROOT, PLAYER] {
            let method_controls = Rc::clone(&controls);
            let property_controls = Rc::clone(&controls);
            let setter_controls = Rc::clone(&controls);
            let pending = Rc::clone(&seek);
            let identity = identity.to_owned();
            let desktop_entry = desktop_entry.to_owned();
            let result = connection
                .register_object(
                    PATH,
                    &node
                        .lookup_interface(interface)
                        .expect("embedded interface"),
                )
                .method_call(move |_, _, _, _, method, args, invocation| {
                    let state = method_controls.snapshot();
                    let origin = if method == "Seek" && state.observed_position().is_none() {
                        pending
                            .borrow()
                            .as_ref()
                            .and_then(|s| s.relative_origin(&state))
                    } else {
                        None
                    };
                    match dispatch(method, &args, &state, method_controls.as_ref(), origin) {
                        Ok(target) => {
                            if let Some(target) = target {
                                *pending.borrow_mut() = Some(PendingSeek {
                                    track: state.track_id,
                                    target,
                                    deadline: Instant::now() + Duration::from_secs(2),
                                });
                            } else if method == "Stop" {
                                // A restart can keep the same track ID and
                                // naturally pass an abandoned seek target.
                                pending.take();
                            }
                            invocation.return_value(Some(&().to_variant()));
                        }
                        Err(error) => invocation
                            .return_dbus_error("org.freedesktop.DBus.Error.NotSupported", &error),
                    }
                })
                .property(move |_, _, _, interface, property| {
                    if interface == ROOT {
                        match property {
                            "CanQuit" | "CanRaise" => true.to_variant(),
                            "HasTrackList" => false.to_variant(),
                            "Identity" => identity.to_variant(),
                            "DesktopEntry" => desktop_entry.to_variant(),
                            _ => Vec::<String>::new().to_variant(),
                        }
                    } else {
                        player_property(property_controls.as_ref(), property)
                    }
                })
                .set_property(move |_, _, _, _, property, value| match property {
                    "Volume" => value
                        .get::<f64>()
                        .filter(|n| n.is_finite())
                        .is_some_and(|n| {
                            setter_controls
                                .command(Command::Volume(n.clamp(0., 1.)))
                                .is_ok()
                        }),
                    "Rate" => value.get::<f64>().is_some_and(|rate| {
                        set_player_rate(setter_controls.as_ref(), rate).is_ok()
                    }),
                    _ => false,
                })
                .build();
            match result {
                Ok(registration) => registrations.push(registration),
                Err(error) => {
                    for registration in registrations {
                        let _ = connection.unregister_object(registration);
                    }
                    return Err(error);
                }
            }
        }
        // Own the name on the same connection as the object registrations.
        // RequestName with DO_NOT_QUEUE does not install a name-lost callback
        // and dropping a closed connection needs no ReleaseName.
        let request = connection
            .call_sync(
                Some(DBUS),
                DBUS_PATH,
                DBUS,
                "RequestName",
                Some(&(name, 4_u32).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                NAME_TIMEOUT_MS,
                gio::Cancellable::NONE,
            )
            .and_then(|reply| {
                if reply.get::<(u32,)>() == Some((1,)) {
                    Ok(())
                } else {
                    Err(glib::Error::new(
                        gio::IOErrorEnum::Busy,
                        &format!("MPRIS name unavailable: {name}"),
                    ))
                }
            });
        if let Err(error) = request {
            for registration in registrations {
                let _ = connection.unregister_object(registration);
            }
            return Err(error);
        }
        Ok(Self {
            connection,
            registrations,
            name: name.to_owned(),
            controls,
            previous: RefCell::new(None),
            seek,
        })
    }
    /// Track a successful local seek so its observed result can emit Seeked.
    pub fn expect_seek(&self, target_us: i64) {
        let state = self.controls.snapshot();
        *self.seek.borrow_mut() = Some(PendingSeek {
            track: state.track_id,
            target: target_us,
            deadline: Instant::now() + Duration::from_secs(2),
        });
    }

    /// A local Stop can abandon a seek while retaining the track ID.
    /// Cancel before a quick restart can pass the old target naturally.
    pub fn cancel_expected_seek(&self) {
        self.seek.take();
    }

    /// Publish confirmed engine state after its bus/events have been drained.
    /// Position is queried on demand and intentionally excluded from changes.
    pub fn publish(&self) {
        if self.connection.is_closed() {
            return;
        }
        // The track advertised in Metadata and the position used for
        // Seeked must come from the same engine observation.
        let publication = Publication::observe(self.controls.as_ref());
        let changed = publication.changes(self.previous.borrow().as_ref());
        let seeked = observe_seek(
            &mut self.seek.borrow_mut(),
            &publication.state,
            Instant::now(),
        );
        self.previous.replace(Some(publication));
        if !changed.is_empty() {
            let _ = self.connection.emit_signal(
                None,
                PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                Some(&(PLAYER, changed, Vec::<String>::new()).to_variant()),
            );
        }
        if let Some(position) = seeked {
            let _ = self.connection.emit_signal(
                None,
                PATH,
                PLAYER,
                "Seeked",
                Some(&(position,).to_variant()),
            );
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            let _ = self.connection.unregister_object(registration);
        }
        if !self.connection.is_closed() {
            let _ = self.connection.call_sync(
                Some(DBUS),
                DBUS_PATH,
                DBUS,
                "ReleaseName",
                Some(&(&self.name,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                NAME_TIMEOUT_MS,
                gio::Cancellable::NONE,
            );
        }
    }
}
fn dispatch(
    method: &str,
    args: &glib::Variant,
    state: &Snapshot,
    controls: &dyn Controls,
    pending_origin: Option<i64>,
) -> Result<Option<i64>, String> {
    let command = match method {
        "Raise" => Command::Raise,
        "Quit" => Command::Quit,
        "Play" if state.can_play => Command::Play,
        "Pause" if state.can_play => Command::Pause,
        "PlayPause" if state.can_play => Command::Toggle,
        "Stop" => Command::Stop,
        "Previous" if controls.can_go_previous() => {
            controls.previous()?;
            return Ok(None);
        }
        "Next" if controls.can_go_next() => {
            controls.next()?;
            return Ok(None);
        }
        "Play" | "Pause" | "PlayPause" | "Next" | "Previous" => return Ok(None),
        "Seek" if state.can_seek => {
            let (offset,) = args.get::<(i64,)>().ok_or("Invalid seek offset")?;
            let Some(current) = state
                .observed_position()
                .or(pending_origin)
                .or_else(|| controls.position_us().filter(|p| *p >= 0))
            else {
                return Ok(None);
            };
            let target = current.saturating_add(offset).max(0);
            if state.length_us.is_some_and(|length| target > length) {
                return Ok(None);
            }
            controls.command(Command::SeekTo(target))?;
            return Ok(Some(target));
        }
        "SetPosition" if state.can_seek => {
            let (track, target) = args
                .get::<(glib::variant::ObjectPath, i64)>()
                .ok_or("Invalid track position")?;
            if state.track_id.as_deref() != Some(track.as_str())
                || target < 0
                || state.length_us.is_some_and(|length| target > length)
            {
                return Ok(None);
            }
            controls.command(Command::SeekTo(target))?;
            return Ok(Some(target));
        }
        "Seek" | "SetPosition" => return Ok(None),
        _ => return Err("Operation is unavailable for this player".into()),
    };
    controls.command(command)?;
    Ok(None)
}
fn set_player_rate(controls: &dyn Controls, rate: f64) -> Result<(), String> {
    if !rate.is_finite() {
        return Err("Playback rate must be finite".into());
    }
    if rate == 0. {
        return controls.command(Command::Pause);
    }
    let (minimum, maximum) = controls.rate_limits();
    if !(minimum..=maximum).contains(&rate) {
        return Err("Playback rate is outside the player's supported range".into());
    }
    controls.set_rate(rate)
}

fn observe_seek(pending: &mut Option<PendingSeek>, state: &Snapshot, now: Instant) -> Option<i64> {
    let seek = pending.as_ref()?;
    if state.track_id != seek.track || now >= seek.deadline {
        *pending = None;
    } else if let Some(position) = state.observed_position()
        && position.abs_diff(seek.target) <= 300_000
    {
        *pending = None;
        return Some(position);
    }
    None
}

// GIO calls the property handler separately for each requested key. Never
// reuse a prior publication for a live read, particularly for Position.
fn player_property(controls: &dyn Controls, property: &str) -> glib::Variant {
    match property {
        "CanControl" => true.to_variant(),
        "Rate" => controls.rate().to_variant(),
        "MinimumRate" => controls.rate_limits().0.to_variant(),
        "MaximumRate" => controls.rate_limits().1.to_variant(),
        "CanGoNext" => controls.can_go_next().to_variant(),
        "CanGoPrevious" => controls.can_go_previous().to_variant(),
        "PlaybackStatus" => controls.snapshot().status.to_variant(),
        "Metadata" => metadata(&controls.snapshot()),
        "Volume" => controls.snapshot().volume.to_variant(),
        "Position" => controls
            .position_us()
            .unwrap_or_default()
            .max(0)
            .to_variant(),
        "CanPlay" | "CanPause" => controls.snapshot().can_play.to_variant(),
        "CanSeek" => controls.snapshot().can_seek.to_variant(),
        _ => false.to_variant(),
    }
}

fn metadata(state: &Snapshot) -> glib::Variant {
    let mut metadata = BTreeMap::<String, glib::Variant>::new();
    if let Some(track) = &state.track_id {
        if let Ok(track) = glib::variant::ObjectPath::try_from(track.as_str()) {
            metadata.insert("mpris:trackid".into(), track.to_variant());
        }
        if let Some(length) = state.length_us.filter(|length| *length >= 0) {
            metadata.insert("mpris:length".into(), length.to_variant());
        }
        metadata.insert("xesam:url".into(), state.uri.to_variant());
        metadata.insert("xesam:title".into(), state.title.to_variant());
        metadata.insert("xesam:artist".into(), state.artists.to_variant());
        metadata.insert("xesam:album".into(), state.album.to_variant());
    }
    metadata.to_variant()
}

struct Publication {
    state: Snapshot,
    rate: f64,
    limits: (f64, f64),
    next: bool,
    previous: bool,
}

impl Publication {
    fn observe(controls: &dyn Controls) -> Self {
        Self {
            state: controls.snapshot(),
            rate: controls.rate(),
            limits: controls.rate_limits(),
            next: controls.can_go_next(),
            previous: controls.can_go_previous(),
        }
    }

    // Compare the native values first. Normal playback only advances the
    // position, which needs no PropertiesChanged dictionary or variants.
    fn changes(&self, last: Option<&Self>) -> HashMap<&'static str, glib::Variant> {
        let mut changed = HashMap::new();
        let state = &self.state;
        let old = last.map(|last| &last.state);
        if last.is_none() {
            changed.insert("CanControl", true.to_variant());
        }
        if old.is_none_or(|old| state.status != old.status) {
            changed.insert("PlaybackStatus", state.status.to_variant());
        }
        for (key, value, prior) in [
            ("Rate", self.rate, last.map(|p| p.rate)),
            ("MinimumRate", self.limits.0, last.map(|p| p.limits.0)),
            ("MaximumRate", self.limits.1, last.map(|p| p.limits.1)),
            ("Volume", state.volume, old.map(|s| s.volume)),
        ] {
            if prior.is_none_or(|previous| value.to_bits() != previous.to_bits()) {
                changed.insert(key, value.to_variant());
            }
        }
        for (key, value, prior) in [
            ("CanGoNext", self.next, last.map(|p| p.next)),
            ("CanGoPrevious", self.previous, last.map(|p| p.previous)),
            ("CanPlay", state.can_play, old.map(|s| s.can_play)),
            ("CanPause", state.can_play, old.map(|s| s.can_play)),
            ("CanSeek", state.can_seek, old.map(|s| s.can_seek)),
        ] {
            if prior != Some(value) {
                changed.insert(key, value.to_variant());
            }
        }
        if old.is_none_or(|old| {
            state.track_id != old.track_id
                || state.uri != old.uri
                || state.title != old.title
                || state.artists != old.artists
                || state.album != old.album
                || state.length_us != old.length_us
        }) {
            // Missing tracks, malformed object paths and negative lengths
            // can produce identical public metadata from different inputs.
            let current = metadata(state);
            if old.is_none_or(|old| metadata(old) != current) {
                changed.insert("Metadata", current);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake {
        state: Snapshot,
        commands: RefCell<Vec<Command>>,
    }
    impl Controls for Fake {
        fn snapshot(&self) -> Snapshot {
            self.state.clone()
        }
        fn command(&self, command: Command) -> Result<(), String> {
            self.commands.borrow_mut().push(command);
            Ok(())
        }
    }
    #[test]
    fn rate_defaults_do_not_force_music_state_and_opt_in_players_publish_rates() {
        use std::cell::Cell;
        let fake = Fake {
            state: Snapshot::default(),
            commands: RefCell::new(Vec::new()),
        };
        assert_eq!(fake.rate_limits(), (1., 1.));
        assert!(set_player_rate(&fake, 1.).is_ok());
        assert!(set_player_rate(&fake, 2.).is_err());
        assert!(set_player_rate(&fake, f64::NAN).is_err());
        assert!(fake.commands.borrow().is_empty());
        struct Rated(Cell<f64>);
        impl Controls for Rated {
            fn snapshot(&self) -> Snapshot {
                Snapshot::default()
            }
            fn command(&self, _command: Command) -> Result<(), String> {
                Ok(())
            }
            fn rate(&self) -> f64 {
                self.0.get()
            }
            fn rate_limits(&self) -> (f64, f64) {
                (0.25, 4.)
            }
            fn set_rate(&self, rate: f64) -> Result<(), String> {
                self.0.set(rate);
                Ok(())
            }
        }
        let rated = Rated(Cell::new(1.));
        set_player_rate(&rated, 2.).unwrap();
        let values = Publication::observe(&rated).changes(None);
        assert_eq!(values["Rate"].get::<f64>(), Some(2.));
        assert_eq!(values["MinimumRate"].get::<f64>(), Some(0.25));
        assert_eq!(values["MaximumRate"].get::<f64>(), Some(4.));
        assert!(set_player_rate(&rated, 8.).is_err());
        assert_eq!(rated.rate(), 2.);
    }

    #[test]
    fn stale_invalid_and_unseekable_positions_never_reach_engine() {
        let fake = Fake {
            state: Snapshot {
                track_id: Some("/track/current".into()),
                can_seek: true,
                can_play: true,
                length_us: Some(10_000_000),
                position_us: 1_000_000,
                ..Default::default()
            },
            commands: RefCell::new(Vec::new()),
        };
        for (track, position) in [
            ("/track/old", 2_000_000i64),
            ("/track/current", -1),
            ("/track/current", 11_000_000),
        ] {
            let track = glib::variant::ObjectPath::try_from(track).unwrap();
            assert!(
                dispatch(
                    "SetPosition",
                    &(track, position).to_variant(),
                    &fake.state,
                    &fake,
                    None
                )
                .unwrap()
                .is_none()
            );
        }
        assert!(fake.commands.borrow().is_empty());
        assert_eq!(
            dispatch(
                "Seek",
                &(-2_000_000i64,).to_variant(),
                &fake.state,
                &fake,
                None
            )
            .unwrap(),
            Some(0)
        );
        assert!(matches!(fake.commands.borrow()[0], Command::SeekTo(0)));
        let track = glib::variant::ObjectPath::try_from("/track/current").unwrap();
        assert_eq!(
            dispatch(
                "SetPosition",
                &(track, 3_000_000i64).to_variant(),
                &fake.state,
                &fake,
                None
            )
            .unwrap(),
            Some(3_000_000)
        );
        let disabled = Snapshot {
            can_seek: false,
            ..fake.state.clone()
        };
        assert!(
            dispatch("Seek", &(1i64,).to_variant(), &disabled, &fake, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(fake.commands.borrow().len(), 2);
    }

    #[test]
    fn a_missing_position_is_not_a_relative_seek_origin_or_a_confirmed_zero() {
        let fake = Fake {
            state: Snapshot {
                can_seek: true,
                track_id: Some("/current".into()),
                position_us: Snapshot::UNKNOWN_POSITION,
                ..Default::default()
            },
            commands: RefCell::new(Vec::new()),
        };
        assert_eq!(fake.position_us(), None);
        assert_eq!(player_property(&fake, "Position"), 0_i64.to_variant());
        assert_eq!(
            dispatch(
                "Seek",
                &(100_000_i64,).to_variant(),
                &fake.state,
                &fake,
                None
            )
            .unwrap(),
            None
        );
        assert!(fake.commands.borrow().is_empty());
        let now = Instant::now();
        let mut pending = Some(PendingSeek {
            track: fake.state.track_id.clone(),
            target: 0,
            deadline: now + Duration::from_secs(2),
        });
        assert_eq!(observe_seek(&mut pending, &fake.state, now), None);
        assert!(pending.is_some());
        let other = Snapshot {
            track_id: Some("/next".into()),
            ..fake.state
        };
        assert_eq!(observe_seek(&mut pending, &other, now), None);
        assert!(pending.is_none());
    }
    #[test]
    fn metadata_has_object_path_track_and_microsecond_duration() {
        let state = Snapshot {
            track_id: Some("/track/one".into()),
            title: "A song".into(),
            artists: vec!["An artist".into()],
            length_us: Some(2_500_000),
            ..Default::default()
        };
        let fake = Fake {
            state,
            commands: RefCell::new(Vec::new()),
        };
        let values = Publication::observe(&fake).changes(None);
        for _ in 0..20 {
            assert_eq!(values["Metadata"], player_property(&fake, "Metadata"));
        }
        let metadata = &values["Metadata"];
        assert_eq!(metadata.type_().as_str(), "a{sv}");
        let metadata = metadata.get::<HashMap<String, glib::Variant>>().unwrap();
        assert_eq!(metadata["mpris:trackid"].type_().as_str(), "o");
        assert_eq!(metadata["mpris:length"].get::<i64>(), Some(2_500_000));
        assert_eq!(
            metadata["xesam:artist"].get::<Vec<String>>(),
            Some(vec!["An artist".into()])
        );
        assert!(player_property(&fake, "Position").get::<i64>().unwrap() >= 0);
    }

    #[test]
    fn changes_match_public_values_including_omitted_metadata() {
        let mut fake = Fake {
            state: Snapshot::default(),
            commands: RefCell::new(Vec::new()),
        };
        let mut previous = Publication::observe(&fake);
        let mut check = |update: fn(&mut Snapshot), keys: &[&str]| {
            update(&mut fake.state);
            let current = Publication::observe(&fake);
            let changed = current.changes(Some(&previous));
            assert_eq!(changed.len(), keys.len(), "{changed:?}");
            for &key in keys {
                assert_eq!(changed[key], player_property(&fake, key));
            }
            previous = current;
        };
        check(|s| s.position_us = 4_000_000, &[]);
        check(|s| s.title = "hidden".into(), &[]);
        check(|s| s.track_id = Some("/a".into()), &["Metadata"]);
        check(|s| s.title = "Track".into(), &["Metadata"]);
        check(|s| s.album = "Album".into(), &["Metadata"]);
        check(|s| s.artists.push("Artist".into()), &["Metadata"]);
        check(|s| s.uri = "file:///track".into(), &["Metadata"]);
        check(|s| s.length_us = Some(0), &["Metadata"]);
        check(|s| s.length_us = Some(-1), &["Metadata"]);
        check(|s| s.length_us = None, &[]);
        check(|s| s.track_id = Some("invalid".into()), &["Metadata"]);
        check(|s| s.track_id = Some("still invalid".into()), &[]);
        check(|s| s.track_id = None, &["Metadata"]);
        check(|s| s.can_play = true, &["CanPlay", "CanPause"]);
        check(|s| s.can_seek = true, &["CanSeek"]);
        check(|s| s.volume = 0., &["Volume"]);
        check(|s| s.volume = -0., &["Volume"]);
        check(|s| s.volume = f64::NAN, &["Volume"]);
        check(|s| s.volume = f64::NAN, &[]);
    }

    #[test]
    fn seek_needs_a_matching_observation_before_its_deadline() {
        let now = Instant::now();
        let mut state = Snapshot {
            track_id: Some("/a".into()),
            position_us: 1_300_001,
            ..Default::default()
        };
        let seek = || {
            Some(PendingSeek {
                track: Some("/a".into()),
                target: 1_000_000,
                deadline: now + Duration::from_secs(2),
            })
        };
        let mut pending = seek();
        assert_eq!(observe_seek(&mut pending, &state, now), None);
        state.position_us -= 1;
        assert_eq!(observe_seek(&mut pending, &state, now), Some(1_300_000));
        assert_eq!(observe_seek(&mut pending, &state, now), None);
        pending = seek();
        assert_eq!(
            observe_seek(&mut pending, &state, now + Duration::from_secs(2)),
            None
        );
        assert!(pending.is_none());
        pending = seek();
        state.track_id = Some("/b".into());
        assert_eq!(observe_seek(&mut pending, &state, now), None);
        assert!(pending.is_none());
    }
}

#[cfg(test)]
mod next_tests {
    use super::*;
    use std::cell::Cell;

    const NAME: &str = "org.mpris.MediaPlayer2.jwm_test";

    fn on_private_bus(test: impl FnOnce(&glib::MainContext, &mut std::process::Child, &str)) {
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command as ProcessCommand, Stdio},
        };
        struct Bus(Child);
        impl Drop for Bus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut bus = Bus(ProcessCommand::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("dbus-daemon is required for the private session test"));
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        assert!(!address.is_empty());
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| test(&context, &mut bus.0, address.trim()))
            .unwrap();
    }

    fn connect(address: &str) -> gio::DBusConnection {
        let connection = gio::DBusConnection::for_address_sync(
            address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None,
            gio::Cancellable::NONE,
        )
        .unwrap();
        connection.set_exit_on_close(false);
        connection
    }

    #[test]
    fn private_bus_disconnect_leaves_a_live_service_safe_to_drop() {
        on_private_bus(|context, bus, address| {
            let connection = connect(address);
            let service = Service::on_connection(
                connection.clone(),
                NAME,
                "test",
                "jwm_test",
                Rc::new(QueueControls::default()),
            )
            .unwrap();
            bus.kill().unwrap();
            bus.wait().unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !connection.is_closed() {
                while context.pending() {
                    context.iteration(false);
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            while context.pending() {
                context.iteration(false);
            }
            service.publish();
            drop(service);
        });
    }

    #[derive(Default)]
    struct QueueControls {
        available: Cell<bool>,
        calls: Cell<usize>,
        previous_calls: Cell<usize>,
        state: RefCell<Snapshot>,
        snapshots: Cell<usize>,
        last_position: Cell<Option<i64>>,
        position_reads: Cell<usize>,
        last_seek: Cell<Option<i64>>,
        reject_seek: Cell<bool>,
    }
    impl Controls for QueueControls {
        fn snapshot(&self) -> Snapshot {
            self.snapshots.set(self.snapshots.get() + 1);
            self.state.borrow().clone()
        }
        fn position_us(&self) -> Option<i64> {
            self.position_reads.set(self.position_reads.get() + 1);
            self.state
                .borrow()
                .observed_position()
                .or(self.last_position.get())
        }
        fn command(&self, command: Command) -> Result<(), String> {
            if let Command::SeekTo(target) = command {
                if self.reject_seek.get() {
                    return Err("seek rejected".into());
                }
                self.last_seek.set(Some(target));
            }
            Ok(())
        }
        fn can_go_previous(&self) -> bool {
            self.available.get()
        }
        fn previous(&self) -> Result<(), String> {
            self.previous_calls.set(self.previous_calls.get() + 1);
            Ok(())
        }
        fn can_go_next(&self) -> bool {
            self.available.get()
        }
        fn next(&self) -> Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            Ok(())
        }
    }

    #[test]
    fn private_bus_relative_seeks_during_flush_follow_the_latest_accepted_target() {
        on_private_bus(|context, _, address| {
            let controls = Rc::new(QueueControls::default());
            controls.state.replace(Snapshot {
                status: "Paused",
                track_id: Some("/a".into()),
                can_seek: true,
                length_us: Some(12_000_000),
                position_us: Snapshot::UNKNOWN_POSITION,
                ..Default::default()
            });
            controls.last_position.set(Some(5_000_000));
            let service = Service::on_connection(
                connect(address),
                NAME,
                "test",
                "jwm_test",
                controls.clone(),
            )
            .unwrap();
            let client = connect(address);
            let call = |method, args: glib::Variant| {
                context.block_on(client.call_future(
                    Some(NAME),
                    PATH,
                    PLAYER,
                    method,
                    Some(&args),
                    None,
                    gio::DBusCallFlags::NONE,
                    2000,
                ))
            };
            let seek = |delta: i64| {
                call("Seek", (delta,).to_variant()).unwrap();
                controls.last_seek.take()
            };
            assert_eq!(seek(1_000_000), Some(6_000_000));
            assert_eq!(seek(1_000_000), Some(7_000_000));
            assert_eq!(seek(-2_000_000), Some(5_000_000));
            assert_eq!(controls.position_reads.get(), 1);
            assert_eq!(controls.snapshots.get(), 3);
            let track = glib::variant::ObjectPath::try_from("/a").unwrap();
            call("SetPosition", (track, 8_000_000_i64).to_variant()).unwrap();
            assert_eq!(controls.last_seek.take(), Some(8_000_000));
            controls.reject_seek.set(true);
            assert!(call("Seek", (-1_000_000_i64,).to_variant()).is_err());
            controls.reject_seek.set(false);
            assert_eq!(seek(5_000_000), None);
            assert_eq!(seek(1_000_000), Some(9_000_000));
            assert_eq!(
                player_property(controls.as_ref(), "Position"),
                5_000_000_i64.to_variant()
            );

            // A fresh observation wins. Neither an expired nor an abandoned
            // intent can move the starting point for a later command.
            controls.state.borrow_mut().position_us = 6_000_000;
            assert_eq!(seek(-1_000_000), Some(5_000_000));
            controls.state.borrow_mut().position_us = Snapshot::UNKNOWN_POSITION;
            service.expect_seek(8_000_000);
            service.seek.borrow_mut().as_mut().unwrap().deadline = Instant::now();
            assert_eq!(seek(1_000_000), Some(6_000_000));
            call("Stop", ().to_variant()).unwrap();
            assert_eq!(seek(1_000_000), Some(6_000_000));
            controls.state.borrow_mut().track_id = Some("/b".into());
            controls.last_position.set(Some(2_000_000));
            assert_eq!(seek(1_000_000), Some(3_000_000));
            controls.state.borrow_mut().status = "Stopped";
            service.expect_seek(8_000_000);
            assert_eq!(seek(1_000_000), Some(3_000_000));
            controls.state.borrow_mut().status = "Playing";
            service.expect_seek(-1);
            assert_eq!(seek(1_000_000), Some(3_000_000));
            controls.state.borrow_mut().track_id = None;
            service.expect_seek(8_000_000);
            controls.last_position.set(None);
            assert_eq!(seek(1_000_000), None);
        });
    }

    #[test]
    fn private_bus_publishes_one_snapshot_and_only_confirmed_seeks() {
        const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
        type Properties = HashMap<String, glib::Variant>;
        on_private_bus(|context, _, address| {
            let controls = Rc::new(QueueControls::default());
            controls.state.replace(Snapshot {
                track_id: Some("/a".into()),
                can_seek: true,
                can_play: true,
                ..Default::default()
            });
            let service = Service::on_connection(
                connect(address),
                NAME,
                "test",
                "jwm_test",
                controls.clone(),
            )
            .unwrap();
            let client = connect(address);
            let events = Rc::new(RefCell::new(Vec::new()));
            let received = events.clone();
            let _subscription = client.subscribe_to_signal(
                service.connection.unique_name().as_deref(),
                None,
                None,
                Some(PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    received
                        .borrow_mut()
                        .push((signal.signal_name.to_owned(), signal.parameters.clone()));
                },
            );
            let call = |interface, method, args: glib::Variant| {
                context
                    .block_on(client.call_future(
                        Some(NAME),
                        PATH,
                        interface,
                        method,
                        Some(&args),
                        None,
                        gio::DBusCallFlags::NONE,
                        2000,
                    ))
                    .unwrap()
            };
            // A reply on the same connection also drains earlier signals.
            let get = |key: &str| {
                call(PROPERTIES, "Get", (PLAYER, key).to_variant())
                    .get::<(glib::Variant,)>()
                    .unwrap()
                    .0
            };
            let changed = |event: &(String, glib::Variant)| {
                assert_eq!(event.0, "PropertiesChanged");
                let (interface, changed, invalidated) =
                    event.1.get::<(String, Properties, Vec<String>)>().unwrap();
                assert_eq!(interface, PLAYER);
                assert!(invalidated.is_empty());
                changed
            };
            assert_eq!(get("CanControl"), true.to_variant());
            assert_eq!(get("Rate"), 1_f64.to_variant());
            assert_eq!(get("CanGoNext"), false.to_variant());
            assert_eq!(controls.snapshots.get(), 0);
            service.publish();
            assert_eq!(controls.snapshots.get(), 1);
            let (mut all,) = call(PROPERTIES, "GetAll", (PLAYER,).to_variant())
                .get::<(Properties,)>()
                .unwrap();
            assert_eq!(all.remove("Position"), Some(0_i64.to_variant()));
            assert_eq!(all.len(), 12);
            let initial = events.take();
            assert_eq!(initial.len(), 1);
            assert_eq!(changed(&initial[0]), all);

            controls.state.borrow_mut().position_us = 800_000;
            service.publish();
            controls.state.borrow_mut().position_us = 900_000;
            assert_eq!(get("Position"), 900_000_i64.to_variant());
            assert!(events.borrow().is_empty());

            service.expect_seek(900_000);
            controls.state.borrow_mut().track_id = Some("/b".into());
            service.publish();
            service.publish();
            let new_track = get("Metadata");
            let switched = events.take();
            assert_eq!(switched.len(), 1);
            assert_eq!(
                changed(&switched[0]),
                Properties::from([("Metadata".into(), new_track)])
            );

            service.expect_seek(2_000_000);
            controls.state.borrow_mut().position_us = 2_100_000;
            controls.state.borrow_mut().status = "Playing";
            controls.snapshots.set(0);
            service.publish();
            service.publish();
            assert_eq!(controls.snapshots.get(), 2);
            assert_eq!(get("PlaybackStatus"), "Playing".to_variant());
            let confirmed = events.take();
            assert_eq!(confirmed.len(), 2);
            assert_eq!(
                changed(&confirmed[0]),
                Properties::from([("PlaybackStatus".into(), "Playing".to_variant())])
            );
            assert_eq!(
                confirmed[1],
                ("Seeked".into(), (2_100_000_i64,).to_variant())
            );

            let track = glib::variant::ObjectPath::try_from("/b").unwrap();
            call(PLAYER, "SetPosition", (track, 1_200_000_i64).to_variant());
            assert!(service.seek.borrow().is_some());
            call(PLAYER, "Stop", ().to_variant());
            call(PLAYER, "Play", ().to_variant());
            controls.state.borrow_mut().position_us = 950_000;
            service.publish();
            assert_eq!(get("Position"), 950_000_i64.to_variant());
            assert!(events.borrow().is_empty());

            // The player can also stop locally and resume between two
            // publications. A later seek on this same track still works.
            service.expect_seek(1_400_000);
            service.cancel_expected_seek();
            controls.state.borrow_mut().position_us = 1_150_000;
            service.publish();
            assert_eq!(get("Position"), 1_150_000_i64.to_variant());
            assert!(events.borrow().is_empty());
            service.expect_seek(2_500_000);
            controls.state.borrow_mut().position_us = 2_500_000;
            service.publish();
            assert_eq!(get("Position"), 2_500_000_i64.to_variant());
            assert_eq!(
                events.take(),
                [("Seeked".into(), (2_500_000_i64,).to_variant())]
            );

            // Position remains readable during a flush but the old value
            // cannot confirm an intended jump to the beginning.
            controls.last_position.set(Some(150_000));
            controls.state.borrow_mut().position_us = Snapshot::UNKNOWN_POSITION;
            service.expect_seek(0);
            controls.snapshots.set(0);
            controls.position_reads.set(0);
            service.publish();
            assert_eq!(controls.snapshots.get(), 1);
            assert_eq!(controls.position_reads.get(), 0);
            assert_eq!(get("Position"), 150_000_i64.to_variant());
            let (all,) = call(PROPERTIES, "GetAll", (PLAYER,).to_variant())
                .get::<(Properties,)>()
                .unwrap();
            assert_eq!(all["Position"], 150_000_i64.to_variant());
            assert!(events.borrow().is_empty());
            assert!(service.seek.borrow().is_some());
            controls.state.borrow_mut().position_us = 0;
            service.publish();
            service.publish();
            assert_eq!(get("Position"), 0_i64.to_variant());
            assert_eq!(events.take(), [("Seeked".into(), (0_i64,).to_variant())]);
        });
    }

    #[test]
    fn previous_is_dispatched_only_while_the_application_exposes_capability() {
        let controls = QueueControls::default();
        assert_eq!(
            player_property(&controls, "CanGoPrevious").get::<bool>(),
            Some(false)
        );
        dispatch(
            "Previous",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
            None,
        )
        .unwrap();
        assert_eq!(controls.previous_calls.get(), 0);
        controls.available.set(true);
        assert_eq!(
            player_property(&controls, "CanGoPrevious").get::<bool>(),
            Some(true)
        );
        dispatch(
            "Previous",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
            None,
        )
        .unwrap();
        assert_eq!(controls.previous_calls.get(), 1);
    }
    #[test]
    fn next_is_dispatched_only_while_the_application_exposes_capability() {
        let controls = QueueControls::default();
        assert_eq!(
            player_property(&controls, "CanGoNext").get::<bool>(),
            Some(false)
        );
        dispatch(
            "Next",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
            None,
        )
        .unwrap();
        assert_eq!(controls.calls.get(), 0);
        controls.available.set(true);
        assert_eq!(
            player_property(&controls, "CanGoNext").get::<bool>(),
            Some(true)
        );
        dispatch(
            "Next",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
            None,
        )
        .unwrap();
        assert_eq!(controls.calls.get(), 1);
        controls.available.set(false);
        dispatch(
            "Next",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
            None,
        )
        .unwrap();
        assert_eq!(controls.calls.get(), 1);
    }
}
