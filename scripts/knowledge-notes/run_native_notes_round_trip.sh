#!/usr/bin/env bash
# Run only on a development/CI host that permits creating a private X display.
set -euo pipefail
if [[ $# != 2 && ( $# != 3 || ( ${3-} != --video && ${3-} != --capture-video ) ) ]]; then
    printf 'usage: %s CHECKOUT NEW_EVIDENCE_FILE [--video|--capture-video]\n' "$0" >&2
    exit 2
fi
driver=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd -- "$1" && pwd)
evidence=$(realpath -m -- "$2")
[[ ! -e "$evidence" ]] || { echo 'Evidence file already exists' >&2; exit 2; }
cd -- "$repo"
export JWM_EDITOR_CHECKOUT=$(git rev-parse HEAD)
work=$(mktemp -d /tmp/jwm-knowledge-notes.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir -m 700 -- "$work/runtime"
unset DBUS_SESSION_BUS_ADDRESS AT_SPI_BUS_ADDRESS DISPLAY XAUTHORITY WAYLAND_DISPLAY WAYLAND_SOCKET
export XDG_RUNTIME_DIR="$work/runtime"
export XDG_DATA_HOME="$work/data"
export TMPDIR=/tmp
export CARGO_PROFILE_DEV_DEBUG=0
export JWM_EDITOR_PRIVATE_X11=1
case ${JWM_TEST_REPEAT_VIDEO_CITATION:-0} in
    0) ;;
    1)
        [[ ${3-} == --video || ${3-} == --capture-video ]] || {
            echo 'Repeat Video citation requires a Video mode' >&2; exit 2;
        }
        [[ "$driver" == "$repo/scripts/knowledge-notes" ]] || {
            echo 'Repeat Video driver must come from the checkout being measured' >&2; exit 2;
        }
        [[ -z "$(git status --porcelain=v1 --untracked-files=normal)" ]] || {
            echo 'Repeat Video requires a clean checkout; commit the candidate locally first' >&2; exit 2;
        }
        ;;
    *) echo 'JWM_TEST_REPEAT_VIDEO_CITATION must be 0 or 1' >&2; exit 2 ;;
esac
witness=()
generator_witness=()
case ${JWM_VIDEO_FRAME_WITNESS:-0} in
    0) ;;
    1)
        [[ ${3-} == --capture-video ]] || { echo 'Frame witness requires --capture-video' >&2; exit 2; }
        [[ "$driver" == "$repo/scripts/knowledge-notes" ]] || {
            echo 'Frame witness driver must come from the checkout being measured' >&2; exit 2;
        }
        source_status=$(git status --porcelain=v1 --untracked-files=normal)
        [[ -z "$source_status" ]] || {
            echo 'Frame witness requires a clean checkout; commit the candidate locally first' >&2; exit 2;
        }
        witness=(--frame-witness)
        generator_witness=(--frame-witness 0)
        ;;
    *) echo 'JWM_VIDEO_FRAME_WITNESS must be 0 or 1' >&2; exit 2 ;;
esac
mixed=()
case ${JWM_TEST_MIXED_PICTURE_CITATION:-0} in
    0) ;;
    1)
        [[ ${3-} == --capture-video && ${JWM_TEST_REPEAT_VIDEO_CITATION:-0} == 1 && ${JWM_VIDEO_FRAME_WITNESS:-0} == 1 ]] || {
            echo 'Mixed citation requires live, repeated, marked Video acceptance' >&2; exit 2;
        }
        mixed=(--mixed-picture)
        ;;
    *) echo 'JWM_TEST_MIXED_PICTURE_CITATION must be 0 or 1' >&2; exit 2 ;;
esac
renderer=${JWM_VIDEO_WITNESS_RENDERER:-cairo}
case "$renderer" in
    cairo) ;;
    gl)
        (( ${#witness[@]} )) || { echo 'GL comparison requires frame witness' >&2; exit 2; }
        ;;
    *) echo 'Witness renderer must be cairo or gl' >&2; exit 2 ;;
esac
witness_renderer=()
if (( ${#witness[@]} )); then
    witness_renderer=(--witness-renderer "$renderer")
fi
tools=(cargo dbus-run-session xvfb-run xdotool xprop)
if [[ ${3-} == --video || ${3-} == --capture-video ]]; then
    tools+=(ffmpeg ffprobe)
fi
if [[ ${3-} == --capture-video ]]; then
    tools+=(xclip)
fi
if (( ${#witness[@]} )); then
    tools+=(import)
    /usr/bin/python3 -c 'from PIL import Image, ImageChops'
fi
for tool in "${tools[@]}"; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 2; }
done
/usr/bin/python3 -c 'import gi; gi.require_version("Atspi", "2.0"); from gi.repository import Atspi'
if (( ${#mixed[@]} )); then
    /usr/bin/python3 -m unittest discover -s "$driver" -p 'test_picture_capture_receipt.py' -v
fi
cargo build --locked --manifest-path crates/jwm_files/Cargo.toml \
    --target-dir "$work/build" --bin jwm-files
cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml \
    --target-dir "$work/build" --bin jwm-notes --no-default-features --features accessibility
if (( ${#mixed[@]} )); then
    cargo build --locked --manifest-path crates/jwm_apps/Cargo.toml \
        --target-dir "$work/build" --bin jwm-image-viewer --no-default-features --features accessibility
fi
mode=()
if [[ ${3-} == --video || ${3-} == --capture-video ]]; then
    mode=("$3")
    cargo build --locked --manifest-path crates/jwm_video/Cargo.toml \
        --target-dir "$work/build" --bin jwm-video
    if [[ $3 == --video ]]; then
        cargo test --locked --manifest-path crates/jwm_video/Cargo.toml \
            --target-dir "$work/build" --lib -- \
            mpris::tests::mpris_position_uses_exact_integer_microseconds --exact
    fi
    export JWM_VIDEO_TEST_FIXTURE="$work/fixture.mkv"
    python3 crates/jwm_video/tests/make-knowledge-video.py "$JWM_VIDEO_TEST_FIXTURE" "${generator_witness[@]}"
    if (( ${#witness[@]} )); then
        /usr/bin/python3 "$driver/video_frame_witness.py" "$JWM_VIDEO_TEST_FIXTURE" --source 0
    fi
    cargo test --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
        --target-dir "$work/build" --features media-reader,image-reader --test native_video_editor_seed -- \
        seed_native_video_notes_round_trip --exact --ignored
    cargo test --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
        --target-dir "$work/build" --features media-reader,image-reader --test native_video_editor_seed -- \
        mixed_picture_video_citations_are_independent_after_reopen --exact --ignored
    fixture="$work/data/video-editor-fixture.json"
else
    cargo test --locked --manifest-path crates/jwm_knowledge/Cargo.toml \
        --target-dir "$work/build" --features local --test native_editor_seed -- \
        seed_native_editor_round_trip --exact --ignored
    fixture="$work/data/editor-fixture.json"
fi
# The composed lane adds a second capture, a fresh Notes process and two
# Picture reads. Existing Video-only runs keep their exact overall deadline;
# each original per-stage assertion and deadline is also unchanged.
deadline=100s
if (( ${#mixed[@]} )); then deadline=160s; fi
timeout --kill-after=5s "$deadline" dbus-run-session -- \
    xvfb-run -a -s '-screen 0 1280x900x24 -nolisten tcp -noreset' \
    /usr/bin/python3 "$driver/native_notes_round_trip.py" \
    --bin-dir "$work/build/debug" --fixture "$fixture" \
    --evidence "$evidence" "${mode[@]}" "${witness[@]}" "${witness_renderer[@]}" "${mixed[@]}"
