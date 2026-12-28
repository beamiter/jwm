//! Two private compositors and the installed CLI programs. The host always
//! renders a single synthetic output and the viewer checks committed pixels.
use super::*;

pub(in super::super) struct Probe {
    screen: smithay::output::Output,
    pub(in super::super) blue: bool,
    reject: bool,
}

impl Probe {
    pub(in super::super) fn new(native: &mut Server) -> Self {
        use crate::backend::wayland_udev::{
            image_copy_capture::wire_test_client::test_output, remote_desktop,
        };
        remote_desktop::init(&native.display.handle());
        let output = test_output("test-desktop");
        output.change_current_state(
            Some(smithay::output::Mode {
                size: (640, 480).into(),
                refresh: 60000,
            }),
            None,
            None,
            None,
        );
        native.state.outputs.push(output.clone());

        Self {
            screen: output,
            blue: false,
            reject: false,
        }
    }

    pub(in super::super) fn tick(&mut self, server: &mut Server, gl: &mut HeadlessSmithayGles) {
        use smithay::reexports::wayland_protocols::ext::image_copy_capture::v1::server::ext_image_copy_capture_frame_v1::FailureReason;
        let state = &mut server.state;
        let pending = state.image_capture_pending.as_ref().unwrap();
        if self.reject
            && let Some(frame) = pending.lock().unwrap().pop()
        {
            // The compositor accepted the DMA-BUF, then rendering failed.
            // The helper must destroy this frame before creating a SHM retry.
            assert!(smithay::wayland::dmabuf::get_dmabuf(&frame.buffer).is_ok());
            frame.frame.failed(FailureReason::Unknown);
            self.reject = false;
        }
        let delivered = crate::backend::wayland_udev::backend::fulfill_test_desktop_capture(
            &mut gl.renderer,
            &self.screen,
            pending,
            self.blue,
        );
        state
            .remote_desktop
            .observe_output(&self.screen, delivered, || u64::from(self.blue));
    }
}

#[test]
#[ignore = "requires a selected render node, VA-API encoder and the actual CLI"]
fn native_cli_desktop_gpu_capture_and_fresh_shm_fallback() {
    // The capture probe runs without a desktop grant. A listening socket
    // lets doctor check its path while proving it never even connects.
    let binary = cli_binary();
    let directory = PrivateDir::new();
    let key = generate_key(&binary, &directory);
    let listener = UnixListener::bind(directory.0.join("metadata.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let result = cli(&binary, &directory.0)
        .args([
            "doctor",
            "--viewer-backend",
            "wayland-desktop",
            "--viewer-wayland-display",
            "metadata.sock",
            "--key-file",
        ])
        .arg(key)
        .arg("--probe-gpu-capture")
        .arg(std::env::var_os("JWM_TEST_WAYLAND_GPU_CAPTURE_NODE").unwrap())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = String::from_utf8(result.stdout).unwrap();
    assert!(report.contains("509x501 to 256x256, four colors matched"));
    assert!(matches!(listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock));

    use smithay::utils::Transform::{_90, Normal};
    run(
        Failure::WithdrawGlobal,
        Normal,
        1.25,
        [512, 384],
        [400, 300],
    );
    run(Failure::RejectFrame, Normal, 2.0, [320, 240], [320, 240]);
    run(Failure::RejectFrame, _90, 1.25, [384, 512], [225, 300]);
    run(Failure::WithdrawGlobal, Normal, 1.0, [640, 480], [400, 300]);
}

#[derive(Clone, Copy, Debug)]
enum Failure {
    WithdrawGlobal,
    RejectFrame,
}

fn run(
    failure: Failure,
    transform: smithay::utils::Transform,
    scale: f64,
    logical: [u16; 2],
    jpeg: [u16; 2],
) {
    use crate::backend::wayland::state::JwmWaylandState;
    use std::os::unix::fs::MetadataExt;
    let path = PathBuf::from(
        std::env::var_os("JWM_TEST_WAYLAND_GPU_CAPTURE_NODE").expect("GPU render node required"),
    );
    let mut gl = HeadlessSmithayGles::on_render_node(&path).expect("GLES on selected render node");
    let formats: Vec<_> = gl
        .renderer
        .egl_context()
        .dmabuf_render_formats()
        .iter()
        .copied()
        .collect();
    let mut fixture =
        CliFixture::start_with_host(false, 2, None, None, CliSource::Desktop, false, |cmd| {
            cmd.args(["--allow-h264", "--stats-json", "--fps", "20"])
                .env("JWM_REMOTE_GPU_CAPTURE", &path);
        });
    // Configure the physical 640x480 output before dispatching the first
    // desktop request. Both transports must report the same logical area.
    fixture
        .output
        .as_ref()
        .unwrap()
        .screen
        .change_current_state(
            None,
            Some(transform),
            Some(smithay::output::Scale::Fractional(scale)),
            None,
        );
    // NV12 needs even dimensions. A portrait picture fitted to 400x300
    // occupies 224 columns in H.264 and 225 in JPEG. Check every pixel
    // and both black bars against the expected size of each path.
    let h264 = jpeg.map(|axis| axis & !1);
    fixture.lossy_aspect = Some((usize::from(jpeg[0]), usize::from(jpeg[1])));
    fixture.dmabuf_aspect = Some((usize::from(h264[0]), usize::from(h264[1])));
    let device = path.metadata().unwrap().rdev();
    for server in [&mut fixture.native, &mut fixture.local] {
        server.state.ensure_dmabuf_global_with_feedback(
            &server.display.handle(),
            formats.iter().copied(),
            [],
            device,
        );
    }
    let mut command = fixture.viewer_command(&mut gl, "session");
    command
        .arg("--stats-json")
        .env("JWM_REMOTE_GPU_PRESENT", &path);
    let events = fixture.directory.0.join("events.jsonl");
    let output = File::create(&events).unwrap();
    fixture.viewer = Some(Process::spawn_with_stdout(&mut command, output.into()));
    let mut session = Session {
        fixture,
        events,
        control: false,
    };
    let f = &mut session.fixture;
    f.wait(
        &mut gl,
        "authorized desktop reaches H.264 through DMA-BUF",
        |f| {
            let Some(host) = latest_host_stats(f) else {
                return false;
            };
            f.presentations > 0
                && native_host_capture(&host)
                && host["mode"].as_str().is_some_and(|mode| {
                    mode.starts_with("wayland-desktop/vaapi-resize/wayland-dmabuf/damage/")
                        || mode.starts_with("wayland-desktop/gles-resize/wayland-dmabuf/damage/")
                })
                && host["damage_skipped"].as_u64().is_some_and(|n| n > 0)
                && f.last_dmabuf == Some(true)
                && viewer_stats(f.viewer.as_ref().unwrap())
                    .iter()
                    .any(|stats| {
                        stats["session_id"] == host["session_id"]
                            && stats["last_frame"]["geometry_epoch"]
                                == host["last_sent_frame"]["geometry_epoch"]
                            && stats["last_frame"]["source_epoch"]
                                == host["last_sent_frame"]["source_epoch"]
                            && stats["last_presentation_path"] == "wayland-vaapi-dmabuf"
                            && stats["native_presented"].as_u64().is_some_and(|n| n > 0)
                            && stats["native_presented"] == stats["drawn"]
                            && stats["acked"].as_u64().is_some_and(|n| n > 0)
                            && stats["stages"]["hardware_download_ms"]["observations"] == 0
                    })
        },
    );
    let first = latest_host_stats(f).unwrap();
    assert_eq!(first["source_dimensions"], json!(logical));
    let native_presentations = f.dmabuf_presentations;
    assert!(native_presentations > 0);
    let role = f.surface.clone().unwrap();
    let before = f.presentations;
    let red = f.readback_samples;
    assert!(red[1][2] > 240 && red[1][0] < 15);

    // Switching to blue makes stale probe or cached pixels observable.
    let probe = f.output.as_mut().unwrap();
    match failure {
        Failure::WithdrawGlobal => {
            let native = &mut f.native;
            let removed = native.state.dmabuf_global.take().unwrap();
            native
                .state
                .dmabuf_state
                .destroy_global::<JwmWaylandState>(&native.display.handle(), removed);
        }
        Failure::RejectFrame => probe.reject = true,
    }
    probe.blue = true;
    f.wait_with_budget(
        &mut gl,
        "same desktop presents new blue pixels after SHM fallback",
        FALLBACK_REPORT_BUDGET,
        |f| {
            f.presentations > before
                && f.last_dmabuf == Some(false)
                && f.readback_samples[1][0] > 240
                && f.readback_samples[1][2] < 15
                && latest_host_stats(f).is_some_and(|stats| {
                    stats["mode"].as_str().is_some_and(|mode| {
                        mode.starts_with("wayland-desktop/cpu-resize/shm/damage/")
                    }) && stats["last_sent_frame"]["codec"] == "JPEG"
                        && stats["h264_frames"] == 0
                        && stats["drawn_acks"].as_u64().is_some_and(|n| n > 0)
                        && stats["sent"] == stats["drawn_acks"]
                        && stats["outstanding"] == 0
                })
        },
    );
    assert!(!f.output.as_ref().unwrap().reject);
    let cpu = latest_host_stats(f).unwrap();
    assert_eq!(cpu["source_dimensions"], json!(logical));
    assert_eq!(first["session_id"], cpu["session_id"]);
    for key in ["source_epoch", "geometry_epoch"] {
        assert_eq!(first["last_sent_frame"][key], cpu["last_sent_frame"][key]);
    }
    assert!(
        cpu["last_sent_frame"]["sequence"].as_u64().unwrap()
            > first["last_sent_frame"]["sequence"].as_u64().unwrap()
    );
    assert_eq!(f.surface.as_ref(), Some(&role));
    assert!(
        f.host
            .text()
            .contains("GPU capture failed, switching to JPEG on the same source")
    );
    for (stats, samples, dmabuf) in [(&first, red, true), (&cpu, f.readback_samples, false)] {
        let encoded = if dmabuf { h264 } else { jpeg };
        assert_eq!(
            stats["last_sent_frame"]["encoded_dimensions"],
            json!(encoded)
        );
        println!(
            "{}",
            json!({
                "scale":scale, "rotation":transform.degrees(), "source_dimensions":stats["source_dimensions"],
                "encoded_dimensions":encoded,
                "failure":format!("{failure:?}"), "mode": stats["mode"], "codec": stats["last_sent_frame"]["codec"],
                "confirmed": stats["drawn_acks"], "damage_skipped": stats["damage_skipped"],
                "samples": samples, "viewer_dmabuf": dmabuf
            })
        );
    }
    session.send(json!({"command":"disconnect","request":1}));
    session
        .fixture
        .wait(&mut gl, "desktop GPU fixture exits", CliFixture::exited);
    assert!(session.fixture.host.status.unwrap().success());
    assert!(
        session
            .fixture
            .viewer
            .as_ref()
            .unwrap()
            .status
            .unwrap()
            .success()
    );
}

#[test]
#[ignore = "requires a selected render node, VA-API decoder and the actual CLI"]
fn native_cli_wayland_gpu_doctor_checks_import_without_mapping() {
    use std::os::unix::fs::MetadataExt;
    let binary = cli_binary();
    let directory = PrivateDir::new();
    let key = generate_key(&binary, &directory);
    let path = PathBuf::from(
        std::env::var_os("JWM_TEST_WAYLAND_GPU_CAPTURE_NODE").expect("GPU render node required"),
    );
    let gl = HeadlessSmithayGles::on_render_node(&path).expect("GLES on selected render node");
    let device = path.metadata().unwrap().rdev();
    let listener = UnixListener::bind(directory.0.join("doctor.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let check = |backend: &str, advertised: Option<u64>, reject: bool, error: Option<&str>| {
        let mut server = Server::new();
        register_test_presentation(&mut server);
        if let Some(device) = advertised {
            server.state.ensure_dmabuf_global_with_feedback(
                &server.display.handle(),
                gl.renderer
                    .egl_context()
                    .dmabuf_render_formats()
                    .iter()
                    .copied(),
                [],
                device,
            );
        }
        server.state.reject_test_dmabuf_import = reject;
        let mut command = cli(&binary, &directory.0);
        command
            .args([
                "doctor",
                "--viewer-backend",
                backend,
                "--viewer-wayland-display",
                "doctor.sock",
                "--key-file",
            ])
            .arg(&key)
            .arg("--probe-gpu-present")
            .arg(&path);
        let output = directory.0.join("gpu-doctor.out");
        let mut doctor =
            Process::spawn_with_stdout(&mut command, File::create(&output).unwrap().into());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !doctor.exited() {
            accept(&listener, &mut server);
            server.roundtrip();
            assert!(server.state.toplevels.is_empty());
            assert!(server.state.surface_to_window.is_empty());
            assert!(
                Instant::now() < deadline,
                "GPU doctor timed out: {}",
                doctor.text()
            );
            thread::sleep(Duration::from_millis(1));
        }
        let status = doctor.status.unwrap();
        doctor.reader.take().unwrap().join().unwrap();
        let summary = std::fs::read_to_string(&output).unwrap();
        assert!(summary.contains(&format!("selected viewer: {backend}")));
        if let Some(expected) = error {
            assert!(!status.success(), "{summary}");
            assert!(doctor.text().contains(expected), "{}", doctor.text());
            assert!(!summary.contains("GPU present:"));
        } else {
            assert!(status.success(), "{}", doctor.text());
            assert!(
                summary
                    .contains("251x247 crop scaled to 502x494, four CPU reference colors matched")
            );
            assert!(
                summary.contains(
                    "Wayland compositor accepted XRGB8888 DMA-BUF (off-screen import only)"
                )
            );
        }
    };
    check(
        "wayland-desktop",
        None,
        false,
        Some("no Wayland DMA-BUF v4 global"),
    );
    check(
        "wayland-desktop",
        Some(0),
        false,
        Some("lacks same-device linear XRGB8888"),
    );
    check(
        "wayland-desktop",
        Some(device),
        true,
        Some("rejected the native video buffer"),
    );
    check("wayland-desktop", Some(device), false, None);
    check("wayland", Some(device), false, None);
}
