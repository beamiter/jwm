#!/usr/bin/env bash
set -euo pipefail
state=$(mktemp -d)
pid=
cleanup() {
  code=$?
  if [[ -n "$pid" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  if [[ "$code" != 0 ]]; then
    for log in "$state"/weston.log "$state"/{save,restore}.log; do
      if [[ -f "$log" ]]; then tail -n 55 "$log"; fi
    done
  fi
  rm -rf -- "$state"
}
trap cleanup EXIT
mkdir -m 700 "$state/run" "$state/data" "$state/config" "$state/state" "$state/cache"
export XDG_RUNTIME_DIR="$state/run" XDG_DATA_HOME="$state/data" XDG_CONFIG_HOME="$state/config"
export XDG_STATE_HOME="$state/state" XDG_CACHE_HOME="$state/cache" WAYLAND_DISPLAY=knowledge-cold-smoke
export GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=none GIO_USE_VFS=local
printf '[shell]\nclose-animation=none\n' > "$state/weston.ini"
weston --backend=x11 --renderer=pixman --config="$state/weston.ini" --socket="$WAYLAND_DISPLAY" \
    --width=1280 --height=800 --idle-time=0 --log="$state/weston.log" &
pid=$!
unset DISPLAY WAYLAND_SOCKET
for _ in {1..80}; do
  kill -0 "$pid"
  [[ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]] || break
  sleep .1
done
[[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
for phase in save restore; do
  JWM_KNOWLEDGE_COLD_PHASE="$phase" WAYLAND_DEBUG=client timeout 30s \
    cargo test --locked knowledge_ui::tests::diagnostic_native_knowledge_pdf_cold_page \
      -- --exact --ignored --nocapture > "$state/$phase.log" 2>&1
  grep -E "^KNOWLEDGE_PDF_COLD phase=$phase page=2 pid=[0-9]+$" "$state/$phase.log"
  grep -Eq 'xdg_surface[@#][0-9]+\.configure\(' "$state/$phase.log"
  grep -Eq 'wl_surface[@#][0-9]+\.attach\(wl_buffer' "$state/$phase.log"
  printf 'KNOWLEDGE_PDF_COLD_WAYLAND_PHASE_OK %s\n' "$phase"
  kill -0 "$pid"
done
test "$(grep -h '^KNOWLEDGE_PDF_COLD phase=' "$state"/{save,restore}.log | sed 's/.*pid=//' | sort -u | wc -l)" -eq 2
grep -Fx 'KNOWLEDGE_PDF_COLD_REPLACEMENT_REFUSED saved_page=2' "$state/restore.log"
