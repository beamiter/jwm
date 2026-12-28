#!/usr/bin/env bash
set -euo pipefail

if [[ ${JWM_FILE_X11_SMOKE_PRIVATE_BUS:-} != 1 ]]; then
  exec dbus-run-session -- env JWM_FILE_X11_SMOKE_PRIVATE_BUS=1 bash "$0" "$@"
fi

binary=$1
root=$(mktemp -d)
child=
desktop_child=
cleanup() {
  if [[ -n "$desktop_child" && $(readlink "/proc/$desktop_child/exe" || true) == "$binary" ]]; then
    kill "$desktop_child" 2>/dev/null || true
  fi
  if [[ -n "$child" ]]; then
    kill "$child" 2>/dev/null || true
    wait "$child" 2>/dev/null || true
  fi
  rm -rf -- "$root"
}
trap cleanup EXIT

mkdir -p "$root/start" "$root/next"
printf 'test note\n' > "$root/next/test.txt"

export XDG_DATA_HOME="$root/xdg-data" XDG_CONFIG_HOME="$root/xdg-config"
export XDG_STATE_HOME="$root/xdg-state"
mkdir -m700 "$XDG_STATE_HOME"
mkdir -p "$XDG_DATA_HOME/applications" "$XDG_CONFIG_HOME"
mkdir -p "$root/open-doc" "$root/open-link" "$root/open-broken" "$root/link-target"
printf 'original\n' > "$root/open-doc/"$'report space%\x80.txt'
printf 'lookalike\n' > "$root/open-doc/"$'report space%\xef\xbf\xbd.txt'
ln -s ../link-target "$root/open-link/linked"
ln -s ../missing "$root/open-broken/broken"
cat > "$root/record.py" <<'PYTHON'
import os
import sys
with open(os.path.join(os.path.dirname(__file__), "launch.receipt"), "ab") as out:
    out.write(os.fsencode(sys.argv[1]) + b"\n")
PYTHON
cat > "$XDG_DATA_HOME/applications/org.jwm.TestOpen.desktop" <<DESKTOP
[Desktop Entry]
Name=JWM Files private test handler
Type=Application
Exec=/usr/bin/python3 $root/record.py %f
MimeType=text/plain;inode/directory;
NoDisplay=true
DESKTOP
cat > "$XDG_CONFIG_HOME/mimeapps.list" <<'DESKTOP'
[Default Applications]
text/plain=org.jwm.TestOpen.desktop;
inode/directory=org.jwm.TestOpen.desktop;
DESKTOP


title_id() {
  timeout 15s xdotool search --sync --onlyvisible --name "$1" | sed -n '1p'
}

for _ in 1 2 3 4 5; do
  if xdotool getdisplaygeometry >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done
xdotool getdisplaygeometry >/dev/null

source "$(dirname "$0")/terminal-fixture-x11.sh"
prepare_terminal_fixture

GDK_BACKEND=x11 GSK_RENDERER=cairo "$binary" "$root/start" &
child=$!
window=$(title_id '^JWM Files · .*/start$')
xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers ctrl+l
xdotool type --clearmodifiers "$root/next"
xdotool key Return
next=$(title_id '^JWM Files · .*/next$')
[[ "$next" == "$window" ]]
printf 'GTK4 X11 smoke: keyboard navigation opened the new directory in the same window\n'

xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers ctrl+shift+n
dialog=$(title_id '^JWM Files · New Folder$')
xdotool windowfocus --sync "$dialog"
xdotool type --clearmodifiers 'smoke-child'
xdotool key Return
for _ in {1..30}; do
  [[ ! -d "$root/next/smoke-child" ]] || break
  sleep 0.1
done
[[ -d "$root/next/smoke-child" ]]
[[ ! -e "$root/start/smoke-child" ]]
[[ $(cat "$root/next/test.txt") == 'test note' ]]
printf 'GTK4 X11 smoke: New Folder wrote only into the selected directory\n'

xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers alt+Left
back=$(title_id '^JWM Files · .*/start$')
[[ "$back" == "$window" ]]
xdotool key --clearmodifiers alt+Right
forward=$(title_id '^JWM Files · .*/next$')
[[ "$forward" == "$window" ]]
printf 'GTK4 X11 smoke: Back and Forward revisited both directories in the same window\n'

visit_path() {
  xdotool windowfocus --sync "$window"
  xdotool key --clearmodifiers ctrl+l
  xdotool type --clearmodifiers "$root/$1"
  xdotool key Return
  # Keep the search status (including timeout 124) separate from a wrong XID.
  # Only query focus and title after failure, before the cleanup trap runs.
  local matched rc=0
  matched=$(title_id "^JWM Files · .*/$1\$") || rc=$?
  if (( rc != 0 )) || [[ "$matched" != "$window" ]]; then
    printf 'visit_path failed target=%q search_status=%s expected_xid=%s matched_xid=%q focus=%q title=%q\n' \
      "$1" "$rc" "$window" "$matched" "$(xdotool getwindowfocus -f 2>/dev/null || true)" \
      "$(xdotool getwindowname "$window" 2>/dev/null || true)" >&2
    return "$((rc == 0 ? 1 : rc))"
  fi
}
activate_first_row() {
  # Wait for the first row widgets to bind following navigation.
  sleep 0.2
  xdotool mousemove --window "$window" 350 72 click --repeat 2 --delay 85 1
}

visit_path open-doc
activate_first_row
for _ in {1..50}; do
  [[ ! -s "$root/launch.receipt" ]] || break
  sleep 0.1
done
sleep 0.2
printf '%s\n' "$root/open-doc/"$'report space%\x80.txt' > "$root/expected.receipt"
cmp "$root/expected.receipt" "$root/launch.receipt"
printf 'GTK4 X11 smoke: the MIME handler received the exact non-UTF-8 path once\n'

visit_path open-link
activate_first_row
[[ $(title_id '^JWM Files · .*/open-link/linked$') == "$window" ]]

visit_path open-broken
activate_first_row
sleep 0.3
[[ $(xdotool getwindowname "$window") == "JWM Files · $root/open-broken" ]]
cmp "$root/expected.receipt" "$root/launch.receipt"
printf 'GTK4 X11 smoke: directory links stayed in the browser and broken links did not launch\n'

mkdir -p "$root/rename-fixture"
printf 'source\n' > "$root/rename-fixture/a-source.txt"
printf 'destination\n' > "$root/rename-fixture/z-existing.txt"
visit_path rename-fixture
rename_first_row() {
  sleep 0.2
  xdotool mousemove --window "$window" 350 72 click 1
  xdotool key --clearmodifiers F2
  local dialog
  dialog=$(title_id '^JWM Files · Rename$')
  xdotool windowfocus --sync "$dialog"
  xdotool key --clearmodifiers ctrl+a
  xdotool type --clearmodifiers "$1"
  xdotool key Return
}
rename_first_row z-existing.txt
sleep 0.5
[[ $(cat "$root/rename-fixture/a-source.txt") == 'source' ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
# Invalid names remain editable in the modal form. Dismiss that form with a
# real key before asking the browser to open a second rename operation.
conflict_dialog=$(title_id '^JWM Files · Rename$')
xdotool windowfocus --sync "$conflict_dialog"
xdotool key --clearmodifiers Escape
for _ in {1..40}; do
  if ! xdotool getwindowname "$conflict_dialog" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
if xdotool getwindowname "$conflict_dialog" >/dev/null 2>&1; then
  printf 'GTK4 X11 rename: invalid-name form did not close after Escape\n' >&2
  exit 1
fi
[[ $(cat "$root/rename-fixture/a-source.txt") == 'source' ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
xdotool windowfocus --sync "$window"
rename_first_row renamed.txt
for _ in {1..30}; do
  [[ ! -f "$root/rename-fixture/renamed.txt" ]] || break
  sleep 0.1
done
[[ ! -e "$root/rename-fixture/a-source.txt" ]]
[[ $(cat "$root/rename-fixture/renamed.txt") == 'source' ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
printf 'GTK4 X11 smoke: F2 renamed the selected item without replacing a conflict\n'

# Revisit the directory through a fresh listing so the successful rename
# receipt is already available before delivering a real undo shortcut.
visit_path next
visit_path rename-fixture
xdotool key --clearmodifiers ctrl+l
xdotool type --clearmodifiers 'unsubmitted-text'
xdotool key --clearmodifiers ctrl+z Escape
[[ ! -e "$root/rename-fixture/a-source.txt" ]]
[[ $(cat "$root/rename-fixture/renamed.txt") == 'source' ]]
xdotool key --clearmodifiers ctrl+z
dialog=$(title_id '^JWM Files · 确认撤销或重做$')
[[ ! -e "$root/rename-fixture/a-source.txt" ]]
[[ $(cat "$root/rename-fixture/renamed.txt") == 'source' ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
xdotool windowfocus --sync "$dialog"
# The default action must cancel even when the real shortcut opened this dialog.
xdotool key --clearmodifiers Return
for _ in {1..40}; do
  if ! xdotool getwindowname "$dialog" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
if xdotool getwindowname "$dialog" >/dev/null 2>&1; then
  printf 'GTK4 X11 undo: confirmation did not close after default Cancel\n' >&2
  exit 1
fi
[[ ! -e "$root/rename-fixture/a-source.txt" ]]
[[ $(cat "$root/rename-fixture/renamed.txt") == 'source' ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers ctrl+z
dialog=$(title_id '^JWM Files · 确认撤销或重做$')
xdotool windowfocus --sync "$dialog"
# Cancel initially has focus; explicitly select and activate the undo button.
xdotool key --clearmodifiers Tab space
for _ in {1..40}; do
  [[ ! -f "$root/rename-fixture/a-source.txt" ]] || break
  sleep 0.1
done
[[ $(cat "$root/rename-fixture/a-source.txt") == 'source' ]]
[[ ! -e "$root/rename-fixture/renamed.txt" ]]
[[ $(cat "$root/rename-fixture/z-existing.txt") == 'destination' ]]
printf 'GTK4 X11 undo: confirmed Ctrl+Z restored the original name without capturing address edits\n'

mkdir -p "$root/watch-fixture"
printf 'first\n' > "$root/watch-fixture/a-first.txt"
printf 'target\n' > "$root/watch-fixture/m-middle.txt"
printf 'last\n' > "$root/watch-fixture/z-last.txt"
visit_path watch-fixture
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers Down
printf 'ahead\n' > "$root/watch-fixture/0-ahead.txt"
sleep 0.65
xdotool key --clearmodifiers F2
dialog=$(title_id '^JWM Files · Rename$')
xdotool windowfocus --sync "$dialog"
xdotool key --clearmodifiers ctrl+a
xdotool type --clearmodifiers 'n-kept-selection.txt'
xdotool key Return
for _ in {1..30}; do
  [[ ! -f "$root/watch-fixture/n-kept-selection.txt" ]] || break
  sleep 0.1
done
[[ $(cat "$root/watch-fixture/n-kept-selection.txt") == 'target' ]]
[[ $(cat "$root/watch-fixture/a-first.txt") == 'first' ]]
[[ $(cat "$root/watch-fixture/0-ahead.txt") == 'ahead' ]]
sleep 0.65
xdotool windowfocus --sync "$window"
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers F2
dialog=$(title_id '^JWM Files · Rename$')
xdotool windowfocus --sync "$dialog"
xdotool key Escape
xdotool windowfocus --sync "$window"
rm "$root/watch-fixture/0-ahead.txt"
sleep 0.65
xdotool key --clearmodifiers F2
sleep 0.15
if xdotool search --onlyvisible --name '^JWM Files · Rename$' >/dev/null 2>&1; then
  echo 'Deletion left a substitute selected' >&2
  exit 1
fi
printf 'GTK4 X11 smoke: watcher refresh kept an unchanged selection and cleared a deleted one\n'

mkdir -p "$root/location-cancel"
xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers ctrl+l
xdotool type --clearmodifiers "$root/location-cancel"
xdotool key Escape
sleep 0.25
[[ $(xdotool getwindowname "$window") == "JWM Files · $root/watch-fixture" ]]
visit_path location-cancel
printf 'GTK4 X11 smoke: Escape cancelled address editing and Ctrl+L reopened it\n'

mkdir -p "$root/grid-switch"
printf 'intended\n' > "$root/grid-switch/a-target.txt"
printf 'untouched\n' > "$root/grid-switch/z-other.txt"
visit_path grid-switch
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+2 F2
dialog=$(title_id '^JWM Files · Rename$')
xdotool windowfocus --sync "$dialog"
xdotool key --clearmodifiers ctrl+a
xdotool type --clearmodifiers 'grid-renamed.txt'
xdotool key Return
for _ in {1..30}; do
  [[ ! -f "$root/grid-switch/grid-renamed.txt" ]] || break
  sleep 0.1
done
[[ ! -e "$root/grid-switch/a-target.txt" ]]
[[ $(cat "$root/grid-switch/grid-renamed.txt") == 'intended' ]]
[[ $(cat "$root/grid-switch/z-other.txt") == 'untouched' ]]
xdotool windowfocus --sync "$window"
xdotool key --clearmodifiers ctrl+1
printf 'GTK4 X11 grid: switching modes preserved the selected rename target\n'

mkdir -p "$root/copy-from" "$root/copy-to" "$root/copy-conflict"
copy_name=$'file space%\x80.txt'
printf 'copy me exactly\n' > "$root/copy-from/$copy_name"
printf 'existing\n' > "$root/copy-conflict/$copy_name"
visit_path copy-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+c
visit_path copy-conflict
xdotool key --clearmodifiers ctrl+v
sleep 0.55
[[ $(cat "$root/copy-conflict/$copy_name") == 'existing' ]]
copy_link=$'file space%\x80 (copy).txt'
copy_sibling=$'file space%\x80 (copy 2).txt'
ln -s missing "$root/copy-conflict/$copy_link"
xdotool key --clearmodifiers ctrl+shift+v
for _ in {1..40}; do
  [[ ! -f "$root/copy-conflict/$copy_sibling" ]] || break
  sleep 0.1
done
cmp "$root/copy-from/$copy_name" "$root/copy-conflict/$copy_sibling"
[[ $(cat "$root/copy-conflict/$copy_name") == 'existing' ]]
[[ $(readlink "$root/copy-conflict/$copy_link") == missing ]]
printf 'GTK4 X11 copy: explicit keep-both published a byte-exact sibling without replacement\n'
visit_path copy-to
xdotool key --clearmodifiers ctrl+v
for _ in {1..40}; do
  [[ ! -f "$root/copy-to/$copy_name" ]] || break
  sleep 0.1
done
cmp "$root/copy-from/$copy_name" "$root/copy-to/$copy_name"
[[ $(find "$root/copy-to" -mindepth 1 -maxdepth 1 -type f | wc -l) == 1 ]]
[[ $(cat "$root/copy-conflict/$copy_name") == 'existing' ]]
printf 'GTK4 X11 copy: exact native bytes were copied without overwriting a conflict\n'

# Reproduce copying an extracted private folder into a group-writable repo.
mkdir -p "$root/tree-copy-from/private-folder/nested" "$root/tree-copy-to"
chmod 700 "$root/tree-copy-from/private-folder"
chmod 775 "$root/tree-copy-to"
printf 'folder payload\n' > "$root/tree-copy-from/private-folder/payload.txt"
printf 'nested payload\n' > "$root/tree-copy-from/private-folder/nested/payload.txt"
visit_path tree-copy-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+c
visit_path tree-copy-to
xdotool key --clearmodifiers ctrl+v
for _ in {1..100}; do
  if [[ -f "$root/tree-copy-to/private-folder/nested/payload.txt" ]] \
    && [[ $(find "$root/tree-copy-to" -mindepth 1 -maxdepth 1 | wc -l) == 1 ]] \
    && [[ -z $(find "$root" -maxdepth 1 -name '.jwm-files-copy-*' -print -quit) ]]; then
    break
  fi
  sleep 0.1
done
cmp "$root/tree-copy-from/private-folder/payload.txt" "$root/tree-copy-to/private-folder/payload.txt"
cmp "$root/tree-copy-from/private-folder/nested/payload.txt" "$root/tree-copy-to/private-folder/nested/payload.txt"
[[ $(stat -c '%a' "$root/tree-copy-from/private-folder") == 700 ]]
[[ $(stat -c '%a' "$root/tree-copy-to") == 775 ]]
[[ $(find "$root/tree-copy-to" -mindepth 1 -maxdepth 1 | wc -l) == 1 ]]
[[ -z $(find "$root" -maxdepth 1 -name '.jwm-files-copy-*' -print -quit) ]]
printf 'GTK4 X11 copy: private folder copied into a user-owned 0775 directory with exact contents and staging cleanup\n'

xdotool key --clearmodifiers ctrl+l
xdotool type --clearmodifiers "$root/next"
xdotool key --clearmodifiers ctrl+a ctrl+c
xdotool key --clearmodifiers BackSpace ctrl+v
sleep 0.25
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/next$') == "$window" ]]
[[ ! -e "$root/next/$copy_name" ]]
printf 'GTK4 X11 copy: address editing retained normal text clipboard shortcuts\n'

# Exercise real Ctrl+X/Ctrl+V key handling, including a focused editable
# address, then compare native inode and content in private fixtures.
mkdir -p "$root/cut-from" "$root/cut-to"
cut_name=$'cut name%\x81.txt'
printf 'one real cut\n' > "$root/cut-from/$cut_name"
original_id=$(stat -c '%d:%i' "$root/cut-from/$cut_name")
visit_path cut-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+l
xdotool type --clearmodifiers "$root/cut-to"
xdotool key --clearmodifiers ctrl+a ctrl+x ctrl+v
sleep 0.25
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/cut-to$') == "$window" ]]
[[ $(stat -c '%d:%i' "$root/cut-from/$cut_name") == "$original_id" ]]
[[ ! -e "$root/cut-to/$cut_name" ]]
printf 'GTK4 X11 cut: the focused address handled text cut and paste\n'
visit_path cut-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+x
[[ $(stat -c '%d:%i' "$root/cut-from/$cut_name") == "$original_id" ]]
visit_path cut-to
xdotool key --clearmodifiers ctrl+v
for _ in {1..40}; do
  [[ ! -f "$root/cut-to/$cut_name" ]] || break
  sleep 0.1
done
if [[ -e "$root/cut-from/$cut_name" || ! -f "$root/cut-to/$cut_name" ]]; then
  printf 'GTK4 X11 cut: Ctrl+V did not move the cut fixture into the empty target\n' >&2
  printf 'Focused X11 window: %s\n' "$(xdotool getwindowfocus getwindowname)" >&2
  exit 1
fi
[[ $(stat -c '%d:%i' "$root/cut-to/$cut_name") == "$original_id" ]]
[[ $(cat "$root/cut-to/$cut_name") == 'one real cut' ]]
printf 'GTK4 X11 cut: real shortcuts moved the exact inode and left address editing alone\n'

mkdir -m755 "$root/cut-folder-from"
mkdir -m775 "$root/cut-folder-to"
mkdir -m700 "$root/cut-folder-from/recording"
printf 'folder payload\n' > "$root/cut-folder-from/recording/.payload"
folder_id=$(stat -c '%d:%i' "$root/cut-folder-from/recording")
visit_path cut-folder-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+x
visit_path cut-folder-to
xdotool key --clearmodifiers ctrl+v
for _ in {1..40}; do
  [[ ! -f "$root/cut-folder-to/recording/.payload" ]] || break
  sleep 0.1
done
[[ ! -e "$root/cut-folder-from/recording" ]]
[[ $(stat -c '%d:%i' "$root/cut-folder-to/recording") == "$folder_id" ]]
[[ $(cat "$root/cut-folder-to/recording/.payload") == 'folder payload' ]]
[[ $(stat -c '%a' "$root/cut-folder-to") == 775 ]]
printf 'GTK4 X11 cut: moved a folder to a group-writable local directory with its inode and contents intact\n'

# The clipboard path shortcut must populate an editable field, not the
# process-local file-copy buffer. Navigate only from that pasted text.
mkdir -p "$root/path-copy/target folder %"
visit_path path-copy
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+shift+c ctrl+l ctrl+a BackSpace ctrl+v
sleep 0.2
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/path-copy/target folder %$') == "$window" ]]
printf 'GTK4 X11 clipboard: Ctrl+Shift+C pasted the exact path into the address bar\n'

# The lossy lookalike has the same rendered name. Prove the reopened
# directory's native identity via a write only to the disposable fixture.
raw_dir="$root/uri-source/"$'a-raw-%20-\x80'
lookalike="$root/uri-source/"$'a-raw-%20-\xef\xbf\xbd'
mkdir -p "$raw_dir" "$lookalike" "$root/uri-away"
visit_path uri-source
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers ctrl+shift+c
visit_path uri-away
xdotool key --clearmodifiers ctrl+l ctrl+a BackSpace ctrl+v
sleep 0.2
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/uri-source/a-raw-%20-.*$') == "$window" ]]
xdotool key --clearmodifiers ctrl+shift+n
uri_dialog=$(title_id '^JWM Files · New Folder$')
xdotool windowfocus --sync "$uri_dialog"
xdotool type --clearmodifiers 'raw-uri-proof'
xdotool key --clearmodifiers Return
for _ in {1..35}; do
  [[ ! -d "$raw_dir/raw-uri-proof" ]] || break
  sleep 0.1
done
[[ -d "$raw_dir/raw-uri-proof" && ! -e "$lookalike/raw-uri-proof" ]]
printf 'GTK4 X11 location: copied raw file URI reopened the byte-exact directory\n'

mkdir -p "$root/uri-away/literal%20" "$root/uri-away/literal "
visit_path uri-away/literal%20
xdotool key --clearmodifiers ctrl+l ctrl+a BackSpace
xdotool type --clearmodifiers "file://outside.invalid$root/uri-away"
xdotool key --clearmodifiers Return
sleep 0.25
[[ $(xdotool getwindowname "$window") == "JWM Files · $root/uri-away/literal%20" ]]
xdotool key --clearmodifiers Escape
printf 'GTK4 X11 location: rejected a remote URI and kept literal percent path semantics\n'

exercise_terminal_fixture

mkdir -p "$root/find-in-folder/zz intended target"
for i in {1..90}; do mkdir "$root/find-in-folder/a-$i"; done
visit_path find-in-folder
xdotool key --clearmodifiers ctrl+f
sleep 0.25
xdotool type --clearmodifiers 'INTENDED TARGET'
# Searching and stepping must not activate the directory until we paste
# the copied selection into the address bar.
xdotool key --clearmodifiers Return
sleep 0.72
[[ $(xdotool getwindowname "$window") == "JWM Files · $root/find-in-folder" ]]
xdotool key --clearmodifiers Escape ctrl+shift+c ctrl+l ctrl+a BackSpace ctrl+v
sleep 0.2
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/find-in-folder/zz intended target$') == "$window" ]]
printf 'GTK4 X11 find: Ctrl+F selected the offscreen literal filename without activating it\n'

visit_path copy-from
sleep 0.2
xdotool mousemove --window "$window" 350 72 click 1
xdotool key --clearmodifiers space
preview=$(title_id '^JWM Files · Preview$')
[[ "$preview" != "$window" ]]
xdotool windowfocus --sync "$preview"
xdotool key --clearmodifiers Escape
for _ in {1..20}; do
  xdotool search --onlyvisible --name '^JWM Files · Preview$' >/dev/null 2>&1 || break
  sleep 0.1
done
if xdotool search --onlyvisible --name '^JWM Files · Preview$' >/dev/null 2>&1; then
  echo 'Quick preview remained visible after Escape' >&2
  exit 1
fi
[[ $(title_id '^JWM Files · .*/copy-from$') == "$window" ]]
printf 'GTK4 X11 preview: Space opened the selected text and Escape returned to browsing\n'

mkdir -p "$root/tab-start" "$root/tab-branch-a" "$root/tab-branch-b"
visit_path tab-start
visit_path tab-branch-a
xdotool key --clearmodifiers ctrl+t
visit_path tab-branch-b
xdotool key --clearmodifiers ctrl+Page_Up
[[ $(title_id '^JWM Files · .*/tab-branch-a$') == "$window" ]]
xdotool key --clearmodifiers alt+Left
[[ $(title_id '^JWM Files · .*/tab-start$') == "$window" ]]
xdotool key --clearmodifiers ctrl+Page_Down
[[ $(title_id '^JWM Files · .*/tab-branch-b$') == "$window" ]]
xdotool key --clearmodifiers alt+Left
[[ $(title_id '^JWM Files · .*/tab-branch-a$') == "$window" ]]
xdotool key --clearmodifiers ctrl+w
[[ $(title_id '^JWM Files · .*/tab-start$') == "$window" ]]
xdotool key --clearmodifiers ctrl+w
# A later navigation proves the last tab is still interactive.
visit_path tab-branch-b
printf 'GTK4 X11 tabs: real shortcuts kept both histories and left the final tab open\n'

xdotool key --clearmodifiers ctrl+shift+t
[[ $(title_id '^JWM Files · .*/tab-branch-a$') == "$window" ]]
xdotool key --clearmodifiers alt+Right
[[ $(title_id '^JWM Files · .*/tab-branch-b$') == "$window" ]]
xdotool key --clearmodifiers alt+Left
[[ $(title_id '^JWM Files · .*/tab-branch-a$') == "$window" ]]
xdotool key --clearmodifiers ctrl+w
[[ $(title_id '^JWM Files · .*/tab-branch-b$') == "$window" ]]
printf 'GTK4 X11 tabs: Ctrl+Shift+T restored the exact closed tab and its forward history\n'

# Explicit session state is private, and a new Files process never consumes
# it unless the user asks. Earlier smoke actions may create view preferences
# or journals, so give this separate session bus a fresh private state root.
dbus-run-session -- bash -s -- "$binary" "$root" <<'SESSION_BUS'
set -Eeuo pipefail
binary=$1
root=$2
export XDG_STATE_HOME="$root/xdg-session-state"
mkdir -m700 "$XDG_STATE_HOME"
trap 'printf "GTK4 X11 session smoke failed at line %s: %s\n" "$LINENO" "$BASH_COMMAND" >&2' ERR
session_child=
cleanup() {
  if [[ -n "$session_child" ]]; then
    kill "$session_child" 2>/dev/null || true
    wait "$session_child" 2>/dev/null || true
  fi
}
trap cleanup EXIT
title_id() {
  timeout 15s xdotool search --sync --onlyvisible --name "$1" | sed -n '1p'
}
session_raw="$root/"$'session-raw-%20-\x80'
session_lookalike="$root/"$'session-raw-%20-\xef\xbf\xbd'
session_record="$XDG_STATE_HOME/jwm-files/tabs-v1"
mkdir "$root/session-a" "$root/session-launch" "$session_raw" "$session_lookalike"
[[ ! -e "$XDG_STATE_HOME/jwm-files" ]]
GDK_BACKEND=x11 GSK_RENDERER=cairo "$binary" "$root/session-a" &
session_child=$!
session_window=$(title_id '^JWM Files · .*/session-a$')
[[ $(xdotool getwindowpid "$session_window") == "$session_child" ]]
[[ ! -e "$session_record" ]]
xdotool windowfocus --sync "$session_window"
xdotool key --clearmodifiers ctrl+t
sleep 0.15
[[ $(title_id '^JWM Files · .*/session-a$') == "$session_window" ]]
xdotool key --clearmodifiers ctrl+l ctrl+a BackSpace
session_uri=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).as_uri())' "$session_raw")
xdotool type --clearmodifiers "$session_uri"
xdotool key --clearmodifiers Return
[[ $(title_id '^JWM Files · .*/session-raw-%20-.*$') == "$session_window" ]]
xdotool key --clearmodifiers ctrl+alt+s
for _ in {1..50}; do [[ ! -s "$session_record" ]] || break; sleep 0.1; done
[[ $(stat -c '%a' "$session_record") == 600 ]]
python3 - "$session_record" "$root/session-a" "$session_raw" <<'PYSESSION'
import os, pathlib, sys
buf = pathlib.Path(sys.argv[1]).read_bytes()
assert buf[:10] == b'JWMFILE1\x02\x01'
pos = 10
for arg in sys.argv[2:]:
    size = int.from_bytes(buf[pos:pos+2], 'little')
    pos += 2
    assert buf[pos:pos+size] == os.fsencode(arg)
    pos += size
assert pos == len(buf)
PYSESSION
old_state=$(sha256sum "$session_record")
kill "$session_child"
wait "$session_child" 2>/dev/null || true
session_child=
GDK_BACKEND=x11 GSK_RENDERER=cairo "$binary" "$root/session-launch" &
session_child=$!
fresh_session_window=$(title_id '^JWM Files · .*/session-launch$')
[[ $(xdotool getwindowpid "$fresh_session_window") == "$session_child" ]]
if xdotool search --onlyvisible --name '^JWM Files · .*/session-raw-%20-.*$'; then
  echo 'a fresh launch unexpectedly restored saved tabs' >&2
  exit 1
fi
[[ $(sha256sum "$session_record") == "$old_state" ]]
xdotool windowfocus --sync "$fresh_session_window"
xdotool key --clearmodifiers ctrl+alt+r
restored_session=$(title_id '^JWM Files · .*/session-raw-%20-.*$')
[[ "$restored_session" != "$fresh_session_window" &&
   $(xdotool getwindowpid "$restored_session") == "$session_child" ]]
xdotool windowfocus --sync "$restored_session"
xdotool key --clearmodifiers ctrl+shift+n
session_dialog=$(title_id '^JWM Files · New Folder$')
xdotool windowfocus --sync "$session_dialog"
xdotool type --clearmodifiers 'restored-exact-proof'
xdotool key --clearmodifiers Return
for _ in {1..35}; do [[ ! -d "$session_raw/restored-exact-proof" ]] || break; sleep 0.1; done
[[ -d "$session_raw/restored-exact-proof" && ! -e "$session_lookalike/restored-exact-proof" ]]
xdotool windowfocus --sync "$restored_session"
xdotool key --clearmodifiers ctrl+Page_Up
[[ $(title_id '^JWM Files · .*/session-a$') == "$restored_session" ]]
[[ $(sha256sum "$session_record") == "$old_state" ]]
kill "$session_child"
wait "$session_child" 2>/dev/null || true
session_child=
printf 'GTK4 X11 session: explicit restore reopened ordered tabs and exact native bytes after restart\n'
SESSION_BUS

# Launch through the shipped desktop entry in a disposable XDG profile.
desktop_entry="$(dirname "$0")/../data/org.jwm.Files.desktop"
desktop_folder="$root/desktop fixture % 你好"
mkdir "$desktop_folder"
before_mime=$(sha256sum "$XDG_CONFIG_HOME/mimeapps.list")
before_default=$(gio mime inode/directory | sed -n '1p')
[[ "$before_default" == *org.jwm.TestOpen.desktop* ]]
install -m644 "$desktop_entry" "$XDG_DATA_HOME/applications/org.jwm.Files.desktop"
PATH="$(dirname "$binary"):$PATH" GDK_BACKEND=x11 GSK_RENDERER=cairo \
  gio launch "$XDG_DATA_HOME/applications/org.jwm.Files.desktop" "$desktop_folder"
desktop_window=$(title_id '^JWM Files · .*/desktop fixture % 你好$')
[[ -n "$desktop_window" && "$desktop_window" != "$window" ]]
desktop_child=$(xdotool getwindowpid "$desktop_window")
[[ "$desktop_child" == "$child" && $(readlink "/proc/$desktop_child/exe") == "$binary" ]]
[[ $(xdotool getwindowname "$desktop_window") == "JWM Files · $desktop_folder" ]]
[[ "$before_mime" == "$(sha256sum "$XDG_CONFIG_HOME/mimeapps.list")" ]]
[[ "$before_default" == "$(gio mime inode/directory | sed -n '1p')" ]]
# Register the advertised directory capability while preserving a configured default.
grep -Fxq 'MimeType=inode/directory;' "$desktop_entry"
if command -v update-desktop-database >/dev/null; then
  update-desktop-database "$XDG_DATA_HOME/applications"
fi
[[ "$before_default" == "$(gio mime inode/directory | sed -n '1p')" ]]
printf 'GTK4 X11 launcher: shipped desktop entry opened the exact local folder in the existing Files process\n'

# Opt-in service runs only in an isolated session bus, never an existing desktop bus.
GDK_BACKEND=x11 GSK_RENDERER=cairo timeout 35s dbus-run-session -- bash -s -- "$binary" "$root" <<'BUS'
set -euo pipefail
binary=$1
root=$2
first=
second=
ordinary=
cleanup() {
  if [[ -n "$ordinary" ]]; then kill "$ordinary" 2>/dev/null || true; wait "$ordinary" 2>/dev/null || true; fi
  if [[ -n "$second" ]]; then kill "$second" 2>/dev/null || true; wait "$second" 2>/dev/null || true; fi
  if [[ -n "$first" ]]; then kill "$first" 2>/dev/null || true; wait "$first" 2>/dev/null || true; fi
}
trap cleanup EXIT
name=org.freedesktop.FileManager1
export_file() {
  gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
    --method org.freedesktop.DBus.GetNameOwner "$name"
}
if export_file >/dev/null 2>&1; then
  echo 'fresh session bus unexpectedly has a FileManager1 owner' >&2
  exit 1
fi
first_path="$root/bus-start"
second_path="$root/bus-other"
opened_path="$root/bus exact % 你好"
ordinary_path="$root/bus-ordinary"
mkdir "$first_path" "$second_path" "$opened_path" "$ordinary_path"
"$binary" -- "$ordinary_path" > "$root/bus-ordinary.log" 2>&1 & ordinary=$!
ordinary_window=$(timeout 10s xdotool search --sync --onlyvisible --name '^JWM Files · .*/bus-ordinary$' | sed -n '1p')
[[ $(xdotool getwindowpid "$ordinary_window") == "$ordinary" ]]
if export_file >/dev/null 2>&1; then
  echo 'ordinary window must not claim FileManager1' >&2
  exit 1
fi
"$binary" --file-manager-service -- "$first_path" > "$root/bus-first.log" 2>&1 & first=$!
owner=
for n in {1..50}; do
  if owner=$(export_file 2>/dev/null); then break; fi
  sleep 0.1
done
[[ -n "$owner" ]]
"$binary" --file-manager-service -- "$second_path" > "$root/bus-second.log" 2>&1 & second=$!
for n in {1..50}; do
  if grep -Fq 'session name unavailable; existing owner unchanged' "$root/bus-second.log"; then break; fi
  sleep 0.1
done
grep -Fq 'session name unavailable; existing owner unchanged' "$root/bus-second.log"
[[ $(export_file) == "$owner" ]]
uri=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).as_uri())' "$opened_path")
call() {
  gdbus call --session --dest "$name" --object-path /org/freedesktop/FileManager1 \
    --method org.freedesktop.FileManager1.ShowFolders "$1" ""
}
if call "['$uri','file://remote.invalid/tmp/not-local']" > "$root/bus-invalid.log" 2>&1; then
  echo 'invalid mixed local and remote request was not rejected' >&2
  exit 1
fi
grep -Fq 'org.freedesktop.DBus.Error.InvalidArgs' "$root/bus-invalid.log"
if xdotool search --onlyvisible --name '^JWM Files · .*/bus exact % 你好$' >/dev/null 2>&1; then
  echo 'invalid batch partially opened a folder' >&2
  exit 1
fi
call "['$uri']"
opened=$(timeout 10s xdotool search --sync --onlyvisible --name '^JWM Files · .*/bus exact % 你好$' | sed -n '1p')
[[ $(xdotool getwindowname "$opened") == "JWM Files · $opened_path" ]]
[[ $(xdotool getwindowpid "$opened") == "$first" ]]
printf 'GTK4 X11 FileManager1: opt-in folder request opened exact native folder and preserved existing owner\n'
missing_path="$root/bus-missing"
mkdir "$missing_path"
missing_uri=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).as_uri())' "$missing_path/does-not-exist")
if gdbus call --session --dest "$name" --object-path /org/freedesktop/FileManager1 \
  --method org.freedesktop.FileManager1.ShowItems "['$missing_uri']" "" > "$root/reveal-missing.log" 2>&1; then
  echo 'ShowItems returned success without selecting an item' >&2
  exit 1
fi
if ! grep -Fq 'GDBus.Error:org.freedesktop.DBus.Error.Failed:' "$root/reveal-missing.log" ||
   ! grep -Fq 'requested native item was not found in its parent folder' "$root/reveal-missing.log"; then
  cat "$root/reveal-missing.log" >&2
  exit 1
fi
printf 'GTK4 X11 FileManager1: ShowItems refused to acknowledge a missing item\n'
reveal_path="$root/bus-reveal"
paste_path="$root/bus-copy"
mkdir "$reveal_path" "$paste_path"
reveal_file="$reveal_path/zz exact % 你好.txt"
printf 'selected over native D-Bus\n' > "$reveal_file"
for i in {1..90}; do touch "$reveal_path/a-$i.txt"; done
item_uri=$(python3 -c 'import pathlib,sys; print(pathlib.Path(sys.argv[1]).as_uri())' "$reveal_file")
gdbus call --session --dest "$name" --object-path /org/freedesktop/FileManager1 \
  --method org.freedesktop.FileManager1.ShowItems "['$item_uri']" ""
reveal_window=$(timeout 10s xdotool search --sync --onlyvisible --name '^JWM Files · .*/bus-reveal$' | sed -n '1p')
[[ $(xdotool getwindowpid "$reveal_window") == "$first" ]]
xdotool windowfocus --sync "$reveal_window"
xdotool key --clearmodifiers ctrl+c ctrl+l
xdotool type --clearmodifiers "$paste_path"
xdotool key Return
[[ $(timeout 10s xdotool search --sync --onlyvisible --name '^JWM Files · .*/bus-copy$' | sed -n '1p') == "$reveal_window" ]]
xdotool key --clearmodifiers ctrl+v
for n in {1..50}; do
  [[ ! -f "$paste_path/${reveal_file##*/}" ]] || break
  sleep 0.1
done
cmp "$reveal_file" "$paste_path/${reveal_file##*/}"
printf 'GTK4 X11 FileManager1: ShowItems selected the requested file rather than an adjacent row\n'

gdbus call --session --dest "$name" --object-path /org/freedesktop/FileManager1 \
  --method org.freedesktop.FileManager1.ShowItemProperties "['$item_uri']" ""
property_window=$(timeout 10s xdotool search --sync --onlyvisible --name '^JWM Files · Properties$' | sed -n '1p')
[[ $(xdotool getwindowpid "$property_window") == "$first" ]]
printf 'GTK4 X11 FileManager1: ShowItemProperties mapped a native panel without convenience activation\n'

BUS

# A separate display with room for two visible, non-overlapping Files windows.
# The test drives XTEST events only after authenticating the private display.
mkdir -m700 "$root/dnd"
(
  cd "$(dirname "$0")/.."
  dbus-run-session -- xvfb-run -a -s '-screen 0 2400x1000x24 -nolisten tcp -noreset' bash -c '
    GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none \
    JWM_FILE_DND_PRIVATE_DISPLAY="$DISPLAY" JWM_FILE_DND_FIXTURE="$1" \
    timeout 50s cargo test --locked wayland_acceptance::native_x11_drop_copies_one_exact_file -- --exact --ignored --nocapture
  ' files-dnd "$root/dnd"
)

# Check selection, folder actions and copying the exact selected paths.
# Each test owns a private display and a new Files process.
(
  cd "$(dirname "$0")/.."
  for test in \
    selection_actions_acceptance::native_selection_actions_preserve_exact_visible_scope_and_text_shortcuts \
    pointer_evolution_acceptance::native_terminal_arguments_copy_keeps_exact_bytes_across_views_and_text_focus \
    pointer_evolution_acceptance::native_breadcrumb_parent_remaps_after_compact_layout \
    pointer_evolution_acceptance::native_files_rubberband_multi_drag_middle_click_side_buttons_and_type_ahead \
    pointer_evolution_acceptance::native_files_round3_comparison_rubberband_filter_bidirectional_copy_and_same_kind_select \
    pointer_evolution_acceptance::native_files_round4_comparison_drag_out_context_menu_shortcuts_and_copy_names \
    pointer_evolution_acceptance::native_grid_modified_marquee_preserves_original_selection_and_exact_tile_bounds \
    pointer_evolution_acceptance::native_grid_rubberband_autoscroll_keeps_anchor_and_columns \
    folder_context_acceptance::native_grid_cell_gutters_open_folder_actions_without_changing_selection
  do
    GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix \
      dbus-run-session -- xvfb-run -a -s '-screen 0 1600x1000x24 -nolisten tcp -noreset' \
      timeout 65s cargo test --locked --bin jwm-files "$test" -- --exact --ignored --nocapture
  done
)

# Exercise the normal Home Trash keyboard refresh on an authenticated private display.
(
  cd "$(dirname "$0")/.."
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' bash -c '
    GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none JWM_FILE_TRASH_PRIVATE_DISPLAY="$DISPLAY" \
    timeout 65s cargo test --locked trash_restore_acceptance::native_trash_undo_locates_verified_restored_originals -- --exact --ignored --nocapture
  '
)

# Drive both read-only storage tools with XTEST and verify real GTK rows,
# cancellation, clipboard contents and the exact item selected on reveal.
(
  cd "$(dirname "$0")/.."
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' bash -c '
    set -e
    export GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none
    JWM_FILE_STORAGE_PRIVATE_DISPLAY="$DISPLAY" \
    timeout 65s cargo test --locked --bin jwm-files \
      ui_upgrade_acceptance::storage::native_storage_tools_filter_all_rows_and_reveal_verified_native_names \
      -- --exact --ignored --nocapture
    JWM_FILE_INSPECTOR_PRIVATE_DISPLAY="$DISPLAY" \
    timeout 45s cargo test --locked --bin jwm-files \
      inspector_ui::acceptance::native_inspector_keeps_only_the_last_request_under_load \
      -- --exact --ignored --nocapture
    JWM_FILE_PALETTE_PRIVATE_DISPLAY="$DISPLAY" \
    timeout 45s cargo test --locked --bin jwm-files \
      command_palette::acceptance::native_palette_late_bookmarks_preserve_selection_context_and_shortcuts \
      -- --exact --ignored --nocapture
  '
)

# Exercise the shipped opt-in helper, real GIO dispatch and rollback in a
# disposable XDG profile.
default_helper="$(dirname "$0")/../scripts/jwm-files-default"
dbus-run-session -- bash -s -- "$binary" "$root" "$desktop_entry" "$default_helper" <<'DEFAULT_BUS'
  set -euo pipefail
  binary=$1
  root=$2
  desktop_entry=$3
  default_helper=$4
  title_id() {
    timeout 15s xdotool search --sync --onlyvisible --name "$1" | sed -n '1p'
  }
  trial="$root/folder-default-pilot"
  trial_child=
  trap 'if [[ -n "$trial_child" && $(readlink "/proc/$trial_child/exe" || true) == "$binary" ]]; then kill "$trial_child" 2>/dev/null || true; fi' EXIT
  export HOME="$trial/home"
  export XDG_CONFIG_HOME="$trial/config" XDG_CONFIG_DIRS="$trial/system-config"
  export XDG_DATA_HOME="$trial/data" XDG_DATA_DIRS="$trial/system-data"
  export XDG_CACHE_HOME="$trial/cache" XDG_STATE_HOME="$trial/state"
  export XDG_CURRENT_DESKTOP=JWM GIO_USE_VFS=local GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none
  PATH="$(dirname "$binary"):$PATH"
  export PATH
  apps="$XDG_DATA_HOME/applications"
  target="$trial/- supplied folder % 资料 #"
  mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_CONFIG_DIRS" "$apps" "$XDG_DATA_DIRS" \
           "$XDG_CACHE_HOME" "$XDG_STATE_HOME" "$target"
  cat > "$trial/record.py" <<'PYTHON'
import os
from pathlib import Path
import sys

receipt = Path(__file__).with_name("original-handler.receipt")
staged = receipt.with_suffix(".stage")
staged.write_bytes(os.fsencode(sys.argv[1]))
staged.replace(receipt)
PYTHON
  cat > "$apps/org.jwm.TestPreviousFolder.desktop" <<DESKTOP
[Desktop Entry]
Name=Previous folder handler
Type=Application
Exec=/usr/bin/python3 $trial/record.py %f
MimeType=text/plain;inode/directory;
NoDisplay=true
DESKTOP
  inherited="$XDG_CONFIG_DIRS/mimeapps.list"
  generic="$XDG_CONFIG_HOME/mimeapps.list"
  override="$XDG_CONFIG_HOME/jwm-mimeapps.list"
  printf '%s\n' '[Default Applications]' 'inode/directory=org.jwm.TestPreviousFolder.desktop;' > "$inherited"
  printf '%s\n' '# unchanged user preference' '[Default Applications]' 'text/plain=org.jwm.TestPreviousFolder.desktop;' > "$generic"
  old_bytes=$(sha256sum "$inherited" "$generic")
  install -m644 "$desktop_entry" "$apps/org.jwm.Files.desktop"
  desktop_bytes=$(sha256sum "$apps/org.jwm.Files.desktop")
  desktop-file-validate "$apps/org.jwm.Files.desktop"
  update-desktop-database "$apps"

  open_with_previous() {
    local receipt="$trial/original-handler.receipt"
    rm -f -- "$receipt"
    [[ $(gio mime inode/directory | sed -n '1p') == *org.jwm.TestPreviousFolder.desktop ]]
    timeout 5s gio open "$target"
    for _ in {1..50}; do
      [[ ! -f "$receipt" ]] || break
      sleep 0.1
    done
    printf '%s' "$target" | cmp - "$receipt"
  }

  open_with_previous
  python3 "$default_helper" status --json
  [[ $(sha256sum "$inherited" "$generic") == "$old_bytes" ]]
  [[ ! -e "$override" ]]
  rm -- "$trial/original-handler.receipt"
  python3 "$default_helper" enable --json
  [[ $(sha256sum "$apps/org.jwm.Files.desktop") == "$desktop_bytes" ]]
  [[ $(gio mime inode/directory | sed -n '1p') == *org.jwm.Files.desktop ]]
  timeout 5s gio open "$target"
  trial_window=$(title_id '^JWM Files · .*/- supplied folder % 资料 #$')
  [[ $(xdotool getwindowname "$trial_window") == "JWM Files · $target" ]]
  trial_child=$(xdotool getwindowpid "$trial_window")
  [[ "$trial_child" =~ ^[0-9]+$ && $(readlink "/proc/$trial_child/exe") == "$binary" ]]
  [[ ! -e "$trial/original-handler.receipt" ]]
  echo 'GTK4 X11 folder default pilot: GIO launched the native JWM Files window at the exact folder'

  python3 "$default_helper" disable --json
  open_with_previous
  [[ $(sha256sum "$inherited" "$generic") == "$old_bytes" ]]
  [[ $(sha256sum "$apps/org.jwm.Files.desktop") == "$desktop_bytes" ]]
  [[ ! -e "$override" ]]
  [[ $(gio mime text/plain | sed -n '1p') == *org.jwm.TestPreviousFolder.desktop ]]
  echo 'GTK4 X11 folder default pilot: rollback dispatched to the previous handler and preserved unrelated preferences'
DEFAULT_BUS
