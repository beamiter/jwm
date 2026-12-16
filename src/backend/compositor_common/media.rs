//! Shared recording encoder selection for all compositor backends.

use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const ENCODER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Output bound for the ffmpeg ALSA-demuxer probe, the only capability
/// probe that exists (and only when audio capture is compiled in).
#[cfg(feature = "media-audio")]
const MAX_CAPABILITY_PROBE_OUTPUT_BYTES: usize = 1024 * 1024;

/// Return whether both the local ALSA device and ffmpeg's ALSA input are
/// available. Screen recording falls back to video-only when this is false.
#[cfg(feature = "media-audio")]
pub fn recording_audio_available(device: &str) -> bool {
    let alsa_available = alsa::pcm::PCM::new(device, alsa::Direction::Capture, true).is_ok();
    if !alsa_available {
        return false;
    }
    ffmpeg_has_alsa_demuxer()
}

/// Whether this ffmpeg build can read from ALSA. The answer cannot change while
/// jwm runs, and the probe costs a full ffmpeg process spawn on the compositor
/// thread, so it is resolved once. Before this was cached, every recording
/// start paid it as a visible hitch at the moment the hotkey was pressed.
#[cfg(feature = "media-audio")]
fn ffmpeg_has_alsa_demuxer() -> bool {
    static HAS_ALSA: OnceLock<bool> = OnceLock::new();
    *HAS_ALSA.get_or_init(|| {
        crate::external_command::output_with_limits(
            "ffmpeg",
            &["-hide_banner", "-demuxers"],
            ENCODER_PROBE_TIMEOUT,
            MAX_CAPABILITY_PROBE_OUTPUT_BYTES,
        )
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.split_whitespace().any(|field| field == "alsa"))
        })
    })
}

/// Audio capture is not compiled in; screen recording stays video-only.
#[cfg(not(feature = "media-audio"))]
pub fn recording_audio_available(_device: &str) -> bool {
    false
}

// FFmpeg timestamps raw packets as it reads them. With a second live input
// the encoder can wait for audio for well over a second. Its default eight
// video packets cover only 267 ms at 30 fps, after which stdin stops draining
// and the compositor has to drop frames. Buffer *after* timestamping, without
// making the compositor's pre-timestamp queue deeper. Limit queued payload
// even for high frame rates, 4K and the more expensive RGBA fallback.
const VIDEO_QUEUE_BYTE_BUDGET: usize = 384 * 1024 * 1024;

fn video_queue_packets(fps: u32, frame_bytes: usize, with_audio: bool) -> usize {
    let target = if with_audio { fps as usize * 2 } else { 8 };
    target
        .min(VIDEO_QUEUE_BYTE_BUDGET / frame_bytes.max(1))
        .max(1)
}

/// Input options belong before the corresponding `-i`. Keep the rawvideo
/// time base at the configured capture rate (FFmpeg otherwise assumes 25 Hz).
/// The output `-r` still fills gaps when the desktop is idle.
pub fn append_recording_inputs(
    args: &mut Vec<String>,
    size: &str,
    nv12: bool,
    frame_bytes: usize,
    fps: u32,
    audio_device: Option<&str>,
) {
    let packets = video_queue_packets(fps, frame_bytes, audio_device.is_some());
    args.extend(
        [
            "-thread_queue_size",
            &packets.to_string(),
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "rawvideo",
            "-framerate",
            &fps.to_string(),
            "-pix_fmt",
            if nv12 { "nv12" } else { "rgba" },
            "-s",
            size,
            "-i",
            "pipe:0",
        ]
        .map(str::to_string),
    );
    if let Some(device) = audio_device {
        append_recording_audio_input(args, device);
    }
}

/// ALSA already supplies the PCM format and capture timestamps. Probing it
/// synchronously would stall the video reader until the first audio burst.
/// Restamping a whole burst at its arrival time also loses the sample spacing.
pub fn append_recording_audio_input(args: &mut Vec<String>, device: &str) {
    args.extend(
        [
            "-nofind_stream_info",
            "-thread_queue_size",
            "1024",
            "-f",
            "alsa",
            "-i",
            device,
        ]
        .into_iter()
        .map(str::to_string),
    );
}

/// With probing disabled, explicitly rebase ALSA's clock to the first
/// captured sample before compensating drift against the video clock.
pub fn append_recording_audio_output(args: &mut Vec<String>, bitrate: &str) {
    args.extend(
        [
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:a",
            "aac",
            "-b:a",
            bitrate,
            "-af",
            "asetpts=PTS-STARTPTS,aresample=async=1:first_pts=0",
            "-shortest",
        ]
        .into_iter()
        .map(str::to_string),
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingEncoder {
    Nvenc,
    Vaapi,
    Software,
}

impl RecordingEncoder {
    pub fn codec_name(self, software_codec: &'static str) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Vaapi => "h264_vaapi",
            Self::Software => software_codec,
        }
    }
}

/// Honor an explicit encoder choice, or probe NVENC → VAAPI → software for
/// `auto`. Probing is deliberately backend-agnostic: all compositors feed
/// ffmpeg the same CPU-side RGBA frames.
///
/// The `auto` probe runs up to two real encodes in child ffmpeg processes,
/// which initialize the NVENC/VAAPI driver and take a few hundred milliseconds
/// each — on the compositor thread, at the instant the recording hotkey is
/// pressed. Hardware does not appear or vanish mid-session, so the answer is
/// memoized per configured value and only the first recording pays for it.
pub fn select_recording_encoder(configured: &str) -> RecordingEncoder {
    static CACHE: OnceLock<Mutex<Option<(String, RecordingEncoder)>>> = OnceLock::new();
    let configured = canonical_encoder_choice(configured);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((cached_for, encoder)) = guard.as_ref()
        && cached_for == configured
    {
        return *encoder;
    }
    let encoder = probe_recording_encoder(configured);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((configured.to_string(), encoder));
    }
    encoder
}

fn canonical_encoder_choice(configured: &str) -> &str {
    match configured {
        "nvenc" | "vaapi" | "software" => configured,
        _ => "auto",
    }
}

/// A probe frame large enough for every hardware encoder to accept.
///
/// This is not cosmetic. NVENC refuses anything below its minimum frame size —
/// the old 64x64 probe failed with "Frame Dimension less than the minimum
/// supported value" on hardware that encodes 4K perfectly well, so `auto`
/// rejected NVENC on every machine that had it and silently fell back to
/// libx264. 256x256 clears the minimum for NVENC, VAAPI and QSV alike.
const ENCODER_PROBE_SIZE: &str = "nullsrc=s=256x256";

/// The render node VAAPI encodes on. Kept in one place so the probe and the
/// real command can never disagree about which device was tested.
pub const VAAPI_DEVICE: &str = "/dev/dri/renderD128";

fn probe_recording_encoder(configured: &str) -> RecordingEncoder {
    match configured {
        "nvenc" => RecordingEncoder::Nvenc,
        "vaapi" => RecordingEncoder::Vaapi,
        "software" => RecordingEncoder::Software,
        // `-pix_fmt yuv420p` because `nullsrc` alone leaves the format
        // unspecified, which the encoder then rejects for its own reasons.
        _ if probe(&[
            "-f",
            "lavfi",
            "-i",
            ENCODER_PROBE_SIZE,
            "-frames:v",
            "1",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "h264_nvenc",
            "-f",
            "null",
            "-",
        ]) =>
        {
            RecordingEncoder::Nvenc
        }
        // The probe has to build the same hardware frame the real command does.
        // Feeding h264_vaapi a software frame fails with "Function not
        // implemented" no matter how capable the device is, which is why this
        // arm never selected VAAPI either.
        _ if std::path::Path::new(VAAPI_DEVICE).exists()
            && probe(&[
                "-vaapi_device",
                VAAPI_DEVICE,
                "-f",
                "lavfi",
                "-i",
                ENCODER_PROBE_SIZE,
                "-frames:v",
                "1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
                "-f",
                "null",
                "-",
            ]) =>
        {
            RecordingEncoder::Vaapi
        }
        _ => RecordingEncoder::Software,
    }
}

fn probe(args: &[&str]) -> bool {
    crate::external_command::status_with_timeout("ffmpeg", args, ENCODER_PROBE_TIMEOUT)
        .is_ok_and(|status| status.success())
}

/// Quiet ffmpeg down before anything else. By default it prints a progress line
/// per encoded frame to stderr, and both backends point stderr at a log file in
/// `/tmp` — which is tmpfs, i.e. RAM — so an hour of recording silently spends
/// tens of megabytes of memory on a line nobody reads. Warnings and errors are
/// kept, because they are the only diagnostic when a recording comes out empty.
pub fn append_recording_log_args(args: &mut Vec<String>) {
    args.extend(["-hide_banner", "-loglevel", "warning", "-nostats"].map(str::to_string));
}

/// Threads the software encoder may use. libx264 defaults to one thread per
/// core plus change, so at 1080p30 it can saturate the machine and leave the
/// compositor — which needs only a few milliseconds per frame — waiting on the
/// run queue behind it. Recording is a background job by definition; capping it
/// at half the cores keeps the desktop responsive and still comfortably encodes
/// 1080p30 in real time.
pub fn recording_encoder_threads() -> usize {
    std::thread::available_parallelism()
        .map(|cores| (cores.get() / 2).max(1))
        .unwrap_or(1)
}

/// Encoder-side pacing for the software path: a fast preset so a CPU encode can
/// keep up with the capture rate in the first place, plus the thread cap above.
/// Hardware encoders do the work on the GPU and need neither.
pub fn append_software_encoder_pacing(args: &mut Vec<String>) {
    args.extend(
        [
            "-preset".to_string(),
            "veryfast".to_string(),
            "-threads".to_string(),
            recording_encoder_threads().to_string(),
        ]
        .into_iter(),
    );
}

/// Start ffmpeg one nice level below the desktop so the kernel prefers the
/// compositor whenever both are runnable, with `SIGCHLD` unblocked.
///
/// Both `pre_exec` hooks run in the forked child before `execvp`, in the
/// order they are registered, so they only ever change the encoder's
/// priority and signal mask. std hands the child the spawning thread's
/// signal mask, and the X11 compositor starts ffmpeg from the event thread,
/// which keeps `SIGCHLD` blocked for the run loop's signalfd; the shared
/// hook [`crate::external_command::unblock_sigchld_in_child`] unblocks it,
/// so ffmpeg and anything it forks can take the signal. The Wayland
/// compositor's spawning thread already has `SIGCHLD` unblocked, so there
/// the hook changes nothing.
///
/// # Safety
/// `libc::nice` is async-signal-safe and touches no allocator state, which
/// is the requirement `pre_exec` imposes on its closure.
pub fn deprioritize_encoder(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            // A failed nice() is not a reason to abandon the recording.
            libc::nice(10);
            Ok(())
        });
    }
    // The nice hook already takes std off posix_spawn, so this second hook
    // adds no fork of its own.
    crate::external_command::unblock_sigchld_in_child(command);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::external_command::test_support::{
        SigchldBlockedOnThisThread, status_blocks_sigchld,
    };
    use std::process::Stdio;

    /// Regression: the X11 compositor starts ffmpeg from a thread that
    /// blocks SIGCHLD, and std inherits that mask into the child. Spawned
    /// from such a thread, `cat` (exec'd straight from the encoder pre-exec)
    /// must report SIGCHLD unblocked, like every app JWM launches.
    #[test]
    fn deprioritized_encoders_start_with_sigchld_unblocked() {
        let _blocked = SigchldBlockedOnThisThread::new();

        let mut command = Command::new("cat");
        command.arg("/proc/self/status").stdin(Stdio::null());
        deprioritize_encoder(&mut command);
        let output = command.output().expect("run cat");
        assert!(output.status.success());
        let status = String::from_utf8_lossy(&output.stdout);
        assert!(
            !status_blocks_sigchld(&status),
            "the encoder child still blocks SIGCHLD:\n{status}"
        );
    }

    /// The SIGCHLD hook is registered beside the nice hook, not in place of
    /// it: the encoder still runs ten nice levels below a plain child of the
    /// same thread (clamped at the kernel's 19).
    #[test]
    fn deprioritized_encoders_keep_their_lower_priority() {
        fn child_nice(prepare: fn(&mut Command)) -> i32 {
            let mut command = Command::new("cat");
            command.arg("/proc/self/stat").stdin(Stdio::null());
            prepare(&mut command);
            let output = command.output().expect("run cat");
            assert!(output.status.success());
            // `/proc/<pid>/stat`: "pid (comm) state ... priority nice ...";
            // nice is field 19, the 17th after the command name.
            String::from_utf8_lossy(&output.stdout)
                .rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().nth(16))
                .and_then(|field| field.parse().ok())
                .expect("a nice field")
        }

        let plain = child_nice(|_| {});
        let encoder = child_nice(deprioritize_encoder);
        assert_eq!(encoder, (plain + 10).min(19));
    }

    #[test]
    fn log_args_silence_the_per_frame_progress_line() {
        // ffmpeg's default stats write one line per encoded frame into the log
        // file both backends open under /tmp, which is tmpfs.
        let mut args = Vec::new();
        append_recording_log_args(&mut args);
        assert!(args.iter().any(|arg| arg == "-nostats"));
        assert!(args.windows(2).any(|pair| pair == ["-loglevel", "warning"]));
    }

    #[test]
    fn software_encoding_is_capped_so_it_cannot_starve_the_compositor() {
        let mut args = Vec::new();
        append_software_encoder_pacing(&mut args);
        assert!(args.windows(2).any(|pair| pair == ["-preset", "veryfast"]));
        let threads = args
            .iter()
            .position(|arg| arg == "-threads")
            .and_then(|index| args.get(index + 1))
            .and_then(|value| value.parse::<usize>().ok())
            .expect("thread cap is passed to ffmpeg");
        assert_eq!(threads, recording_encoder_threads());
        assert!(threads >= 1);
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        assert!(
            threads <= cores.max(1),
            "the encoder must never be given more threads than the machine has"
        );
    }

    #[test]
    fn an_explicit_encoder_choice_is_honored_without_probing() {
        // Explicit choices must not spawn probe processes, so these are safe to
        // assert in a unit test on a machine with no ffmpeg at all.
        assert_eq!(
            select_recording_encoder("software"),
            RecordingEncoder::Software
        );
        assert_eq!(select_recording_encoder("nvenc"), RecordingEncoder::Nvenc);
        assert_eq!(select_recording_encoder("vaapi"), RecordingEncoder::Vaapi);
        // Repeating a choice goes through the memo path and must agree.
        assert_eq!(
            select_recording_encoder("software"),
            RecordingEncoder::Software
        );
    }

    #[test]
    fn unknown_encoder_choice_uses_one_bounded_auto_cache_key() {
        let oversized = "unknown".repeat(1024 * 1024);
        let canonical = canonical_encoder_choice(&oversized);

        assert_eq!(canonical, "auto");
        assert_eq!(canonical.len(), 4);
        assert_eq!(canonical_encoder_choice("auto"), "auto");
        assert_eq!(canonical_encoder_choice("software"), "software");
    }

    #[test]
    fn live_audio_cannot_steal_the_rawvideo_queue_options() {
        let mut args = Vec::new();
        let bytes = super::super::recording_nv12::nv12_frame_bytes(2548, 1378);
        append_recording_inputs(&mut args, "2548x1378", true, bytes, 30, Some("hw:1,0"));
        let mut inputs = args.split(|arg| arg == "pipe:0");
        let video = inputs.next().unwrap();
        let audio = inputs.next().unwrap();
        assert!(inputs.next().is_none());
        assert!(
            video
                .windows(2)
                .any(|pair| pair == ["-thread_queue_size", "60"])
        );
        assert!(
            video
                .windows(2)
                .any(|pair| pair == ["-use_wallclock_as_timestamps", "1"])
        );
        assert!(video.windows(2).any(|pair| pair == ["-framerate", "30"]));
        assert!(video.windows(2).any(|pair| pair == ["-pix_fmt", "nv12"]));
        assert!(video.windows(2).any(|pair| pair == ["-s", "2548x1378"]));
        assert!(!video.iter().any(|arg| arg == "-nofind_stream_info"));
        assert!(audio.iter().any(|arg| arg == "-nofind_stream_info"));
        assert!(
            !audio
                .iter()
                .any(|arg| arg == "-use_wallclock_as_timestamps")
        );
        assert!(
            audio
                .windows(2)
                .any(|pair| pair == ["-thread_queue_size", "1024"])
        );
        assert!(audio.ends_with(&["-f".into(), "alsa".into(), "-i".into(), "hw:1,0".into()]));
    }

    #[test]
    fn video_only_uses_a_small_reader_queue_and_the_requested_rate() {
        let mut args = Vec::new();
        append_recording_inputs(&mut args, "1280x720", false, 1280 * 720 * 4, 60, None);
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-thread_queue_size", "8"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-framerate", "60"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "rgba"]));
        assert_eq!(args.iter().filter(|arg| *arg == "-i").count(), 1);
        assert_eq!(args.last().unwrap(), "pipe:0");
    }

    #[test]
    fn video_packet_queue_is_limited_by_time_and_raw_frame_bytes() {
        assert_eq!(video_queue_packets(1, 1280 * 720 * 4, true), 2);
        assert_eq!(video_queue_packets(60, 1920 * 1080 * 3 / 2, true), 120);
        for bytes in [3840 * 2160 * 3 / 2, 3840 * 2160 * 4, 7680 * 4320 * 4] {
            for with_audio in [true, false] {
                let packets = video_queue_packets(240, bytes, with_audio);
                assert!(packets > 0);
                assert!(packets * bytes <= VIDEO_QUEUE_BYTE_BUDGET);
            }
        }
        assert_eq!(video_queue_packets(30, usize::MAX, true), 1);
    }

    #[test]
    fn synchronized_audio_args_map_second_input_and_bound_duration() {
        let mut args = Vec::new();
        append_recording_audio_output(&mut args, "160k");
        assert!(args.windows(2).any(|pair| pair == ["-map", "0:v:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-map", "1:a:0"]));
        assert!(args.windows(2).any(|pair| pair == ["-b:a", "160k"]));
        assert!(
            args.iter()
                .any(|arg| arg == "asetpts=PTS-STARTPTS,aresample=async=1:first_pts=0")
        );
        assert!(args.iter().any(|arg| arg == "-shortest"));
    }

    /// Exercise the real writer queue and FFmpeg without opening a display or
    /// recording a microphone. Release 20 ms audio packets in one-second
    /// batches, restoring their sample timestamps after the artificial delay.
    #[test]
    #[ignore = "real-time FFmpeg regression, requires lavfi, arealtime, libx264 and AAC"]
    fn audio_bursts_do_not_block_the_screen_recording_writer() {
        use crate::backend::compositor_common::recording_nv12::nv12_frame_bytes;
        use crate::backend::compositor_common::recording_sink::RecordingSink;
        use crate::backend::recording_completion::{RecordingStopReceipt, WriterOutcome};
        use std::time::Instant;

        let mut args = Vec::new();
        let bytes = nv12_frame_bytes(320, 180);
        append_recording_log_args(&mut args);
        append_recording_inputs(&mut args, "320x180", true, bytes, 30, Some("synthetic"));
        // Substitute lavfi for the ALSA device, keeping all input options.
        let format = args.iter().position(|arg| arg == "alsa").unwrap();
        args[format] = "lavfi".into();
        *args.last_mut().unwrap() = "anullsrc=r=48000:cl=stereo:n=960,\
            asetpts=ceil(N/48000)/TB,arealtime,asetpts=N/SR/TB"
            .into();
        args.extend(
            [
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
            ]
            .map(str::to_string),
        );
        append_recording_audio_output(&mut args, "128k");
        // Exercise MP4's constant-rate scheduling. Fragmentation lets us
        // discard the encoded output without needing a seekable file.
        let child = Command::new("ffmpeg")
            .args(args)
            .args([
                "-r",
                "30",
                "-f",
                "mp4",
                "-movflags",
                "+frag_keyframe+empty_moov",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start FFmpeg");
        let mut sink = RecordingSink::spawn(child, bytes, "test");
        let start = Instant::now();
        for frame in 0..120 {
            let at = start + Duration::from_secs_f64(f64::from(frame) / 30.0);
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let mut pixels = sink.take_buffer();
            pixels.fill(frame);
            sink.submit(pixels);
        }
        let (stats, writer) = sink.finish_tracked();
        let mut receipt = RecordingStopReceipt::from_writer(Some(writer));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(outcome) = receipt.poll() {
                assert_eq!(outcome, WriterOutcome::Finished);
                break;
            }
            assert!(Instant::now() < deadline, "encoder did not finalize");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Allow brief process startup jitter. With eight packets the writer
        // drops most of the frames on each one-second cycle.
        assert!(stats.submitted >= 114, "{stats}");
    }
}
