//! Run with cargo test -p xbar_core --features provider-alsa --test audio_routes -- --ignored
#![cfg(feature = "provider-alsa")]

use std::process::Command;
use xbar_core::{BarRuntime, UserAction};

fn pactl(args: &[&str]) -> String {
    let output = Command::new("pactl").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires PulseAudio, pactl and the ALSA pulse plugin"]
fn panels_follow_default_sink() {
    if let Ok(socket) = std::env::var("JWM_AUDIO_TEST_SOCKET") {
        assert_eq!(
            std::env::var("PULSE_SERVER").unwrap(),
            format!("unix:{socket}")
        );
        return check_private_sinks();
    }
    // Isolate the daemon, ALSA config and environment before opening any mixers.
    // No hardware modules, no default ALSA fallback and no live session socket.
    let status = Command::new("sh")
        .args([
            "-ec",
            r#"
            dir=$(mktemp -d)
            trap 'rm -rf "$dir"' EXIT
            export HOME=$dir XDG_RUNTIME_DIR=$dir PULSE_RUNTIME_PATH=$dir/pulse
            export PULSE_SERVER=unix:$dir/native ALSA_CONFIG_PATH=$dir/asound.conf LC_ALL=C
            unset DBUS_SESSION_BUS_ADDRESS DISPLAY
            echo 'ctl.default { type pulse }' > "$ALSA_CONFIG_PATH"
            pulseaudio -n --log-level=error --daemonize=no --use-pid-file=no --exit-idle-time=-1 \
                --load="module-native-protocol-unix socket=$dir/native" \
                --load="module-null-sink sink_name=screen" \
                --load="module-null-sink sink_name=headphones" &
            pid=$!
            trap 'kill "$pid" 2>/dev/null || :; wait "$pid" || :; rm -rf "$dir"' EXIT
            for i in $(seq 1 100); do
                if pactl info >/dev/null 2>&1; then break; fi
                sleep .05
            done
            pactl info >/dev/null
            JWM_AUDIO_TEST_SOCKET=$dir/native "$1" --ignored --exact panels_follow_default_sink --nocapture
        "#,
            "audio-routes",
        ])
        .arg(std::env::current_exe().unwrap())
        .status()
        .unwrap();
    assert!(status.success());
}

fn check_private_sinks() {
    pactl(&["set-default-sink", "screen"]);
    pactl(&["set-sink-volume", "screen", "80%"]);
    pactl(&["set-sink-volume", "headphones", "25%"]);
    let mut bar = BarRuntime::default();
    let mut sidebar = BarRuntime::default();
    bar.tick();
    sidebar.tick();

    // A scroll can arrive immediately after the switch, before either panel polls.
    pactl(&["set-default-sink", "headphones"]);
    assert!(bar.dispatch(UserAction::AdjustVolume(5)).issues.is_empty());
    assert!(pactl(&["get-sink-volume", "headphones"]).contains("30%"));
    assert!(pactl(&["get-sink-volume", "screen"]).contains("80%"));
    assert!(sidebar.dispatch(UserAction::ToggleMute).issues.is_empty());
    assert!(pactl(&["get-sink-mute", "headphones"]).contains("yes"));
    assert!(pactl(&["get-sink-mute", "screen"]).contains("no"));
    assert!(pactl(&["get-sink-volume", "headphones"]).contains("30%"));

    // A slider sets the requested level even if another client changed the volume.
    pactl(&["set-sink-volume", "headphones", "12%"]);
    assert!(sidebar.set_master_volume(42).issues.is_empty());
    assert!(pactl(&["get-sink-volume", "headphones"]).contains("42%"));
    assert!(pactl(&["get-sink-mute", "headphones"]).contains("no"));
    assert!(pactl(&["get-sink-volume", "screen"]).contains("80%"));

    // After switching back, idle polling alone must update both panels.
    pactl(&["set-default-sink", "screen"]);
    std::thread::sleep(std::time::Duration::from_millis(550));
    for panel in [&mut bar, &mut sidebar] {
        panel.tick();
        assert_eq!(panel.snapshot().audio.volume_percent.unwrap().rounded(), 80);
    }
    assert!(bar.dispatch(UserAction::VolumeDown).issues.is_empty());
    assert!(pactl(&["get-sink-volume", "screen"]).contains("75%"));
    assert!(pactl(&["get-sink-volume", "headphones"]).contains("42%"));
}
