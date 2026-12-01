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
    pub position_us: i64,
    pub volume: f64,
    pub can_play: bool,
    pub can_seek: bool,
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
pub struct Service {
    connection: gio::DBusConnection,
    registrations: Vec<gio::RegistrationId>,
    name: String,
    controls: Rc<dyn Controls>,
    previous: RefCell<HashMap<String, glib::Variant>>,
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
        let seek = Rc::new(RefCell::new(None));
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
                    match dispatch(method, &args, &state, method_controls.as_ref()) {
                        Ok(target) => {
                            if let Some(target) = target {
                                *pending.borrow_mut() = Some(PendingSeek {
                                    track: state.track_id,
                                    target,
                                    deadline: Instant::now() + Duration::from_secs(2),
                                });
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
                        player_properties(property_controls.as_ref())
                            .remove(property)
                            .unwrap_or_else(|| false.to_variant())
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
            previous: RefCell::new(HashMap::new()),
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
    /// Publish confirmed engine state after its bus/events have been drained.
    /// Position is queried on demand and intentionally excluded from changes.
    pub fn publish(&self) {
        if self.connection.is_closed() {
            return;
        }
        let state = self.controls.snapshot();
        let mut values = player_properties(self.controls.as_ref());
        values.remove("Position");
        let mut previous = self.previous.borrow_mut();
        let changed: HashMap<_, _> = values
            .iter()
            .filter(|(key, value)| previous.get(*key) != Some(*value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if !changed.is_empty() {
            let _ = self.connection.emit_signal(
                None,
                PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                Some(&(PLAYER, changed, Vec::<String>::new()).to_variant()),
            );
        }
        *previous = values;
        let mut pending = self.seek.borrow_mut();
        if let Some(seek) = pending.as_ref() {
            if state.track_id != seek.track || Instant::now() >= seek.deadline {
                *pending = None;
            } else if state.position_us.abs_diff(seek.target) <= 300_000 {
                let _ = self.connection.emit_signal(
                    None,
                    PATH,
                    PLAYER,
                    "Seeked",
                    Some(&(state.position_us,).to_variant()),
                );
                *pending = None;
            }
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
            let target = state.position_us.saturating_add(offset).max(0);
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

fn player_properties(controls: &dyn Controls) -> HashMap<String, glib::Variant> {
    let mut values = properties(&controls.snapshot());
    let (minimum, maximum) = controls.rate_limits();
    values.insert("Rate".into(), controls.rate().to_variant());
    values.insert("MinimumRate".into(), minimum.to_variant());
    values.insert("MaximumRate".into(), maximum.to_variant());
    values.insert("CanGoNext".into(), controls.can_go_next().to_variant());
    values.insert(
        "CanGoPrevious".into(),
        controls.can_go_previous().to_variant(),
    );
    values
}
fn properties(state: &Snapshot) -> HashMap<String, glib::Variant> {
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
    HashMap::from([
        ("PlaybackStatus".into(), state.status.to_variant()),
        ("Rate".into(), 1f64.to_variant()),
        ("MinimumRate".into(), 1f64.to_variant()),
        ("MaximumRate".into(), 1f64.to_variant()),
        ("Metadata".into(), metadata.to_variant()),
        ("Volume".into(), state.volume.to_variant()),
        ("Position".into(), state.position_us.max(0).to_variant()),
        ("CanGoNext".into(), false.to_variant()),
        ("CanGoPrevious".into(), false.to_variant()),
        ("CanPlay".into(), state.can_play.to_variant()),
        ("CanPause".into(), state.can_play.to_variant()),
        ("CanSeek".into(), state.can_seek.to_variant()),
        ("CanControl".into(), true.to_variant()),
    ])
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
        let values = player_properties(&rated);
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
                    &fake
                )
                .unwrap()
                .is_none()
            );
        }
        assert!(fake.commands.borrow().is_empty());
        assert_eq!(
            dispatch("Seek", &(-2_000_000i64,).to_variant(), &fake.state, &fake).unwrap(),
            Some(0)
        );
        assert!(matches!(fake.commands.borrow()[0], Command::SeekTo(0)));
        let track = glib::variant::ObjectPath::try_from("/track/current").unwrap();
        assert_eq!(
            dispatch(
                "SetPosition",
                &(track, 3_000_000i64).to_variant(),
                &fake.state,
                &fake
            )
            .unwrap(),
            Some(3_000_000)
        );
        let disabled = Snapshot {
            can_seek: false,
            ..fake.state.clone()
        };
        assert!(
            dispatch("Seek", &(1i64,).to_variant(), &disabled, &fake)
                .unwrap()
                .is_none()
        );
        assert_eq!(fake.commands.borrow().len(), 2);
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
        let values = properties(&state);
        for _ in 0..20 {
            assert_eq!(values["Metadata"], properties(&state)["Metadata"]);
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
        assert!(values["Position"].get::<i64>().unwrap() >= 0);
    }
}

#[cfg(test)]
mod next_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn private_bus_disconnect_leaves_a_live_service_safe_to_drop() {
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
            .with_thread_default(|| {
                let connection = gio::DBusConnection::for_address_sync(
                    address.trim(),
                    gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                    gio::Cancellable::NONE,
                )
                .unwrap();
                connection.set_exit_on_close(false);
                let service = Service::on_connection(
                    connection.clone(),
                    "org.mpris.MediaPlayer2.jwm_test",
                    "test",
                    "jwm_test",
                    Rc::new(QueueControls {
                        available: Cell::new(false),
                        calls: Cell::new(0),
                        previous_calls: Cell::new(0),
                    }),
                )
                .unwrap();
                bus.0.kill().unwrap();
                bus.0.wait().unwrap();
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
            })
            .unwrap();
    }
    struct QueueControls {
        available: Cell<bool>,
        calls: Cell<usize>,
        previous_calls: Cell<usize>,
    }
    impl Controls for QueueControls {
        fn snapshot(&self) -> Snapshot {
            Snapshot::default()
        }
        fn command(&self, _: Command) -> Result<(), String> {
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
    fn previous_is_dispatched_only_while_the_application_exposes_capability() {
        let controls = QueueControls {
            available: Cell::new(false),
            calls: Cell::new(0),
            previous_calls: Cell::new(0),
        };
        assert_eq!(
            player_properties(&controls)["CanGoPrevious"].get::<bool>(),
            Some(false)
        );
        dispatch(
            "Previous",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
        )
        .unwrap();
        assert_eq!(controls.previous_calls.get(), 0);
        controls.available.set(true);
        assert_eq!(
            player_properties(&controls)["CanGoPrevious"].get::<bool>(),
            Some(true)
        );
        dispatch(
            "Previous",
            &().to_variant(),
            &controls.snapshot(),
            &controls,
        )
        .unwrap();
        assert_eq!(controls.previous_calls.get(), 1);
    }
    #[test]
    fn next_is_dispatched_only_while_the_application_exposes_capability() {
        let controls = QueueControls {
            available: Cell::new(false),
            calls: Cell::new(0),
            previous_calls: Cell::new(0),
        };
        assert_eq!(
            player_properties(&controls)["CanGoNext"].get::<bool>(),
            Some(false)
        );
        dispatch("Next", &().to_variant(), &controls.snapshot(), &controls).unwrap();
        assert_eq!(controls.calls.get(), 0);
        controls.available.set(true);
        assert_eq!(
            player_properties(&controls)["CanGoNext"].get::<bool>(),
            Some(true)
        );
        dispatch("Next", &().to_variant(), &controls.snapshot(), &controls).unwrap();
        assert_eq!(controls.calls.get(), 1);
        controls.available.set(false);
        dispatch("Next", &().to_variant(), &controls.snapshot(), &controls).unwrap();
        assert_eq!(controls.calls.get(), 1);
    }
}
