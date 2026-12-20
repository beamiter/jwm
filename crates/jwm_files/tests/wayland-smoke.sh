#!/usr/bin/env bash
set -euo pipefail

benchmark=false
atspi=false
parent_display=
case "${1:-}" in
  "")
    # Weston 13's headless backend has no seat for GTK's grabbing popovers.
    # Only the compositor connects to this private X server.
    exec xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
      bash -ec 'export JWM_FILE_SEARCH_PRIVATE_WESTON_X_DISPLAY="$DISPLAY"; exec bash "$0" --private-input-seat' "$0"
    ;;
  --atspi)
    exec env -u DISPLAY -u WAYLAND_DISPLAY -u WAYLAND_SOCKET \
      -u DBUS_SESSION_BUS_ADDRESS -u AT_SPI_BUS_ADDRESS -u GTK_MODULES -u NO_AT_BRIDGE \
      dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
      bash -ec 'export JWM_FILE_SEARCH_PRIVATE_WESTON_X_DISPLAY="$DISPLAY"; exec bash "$0" --private-input-seat --atspi' "$0"
    ;;
  --private-input-seat)
    if [[ "${2:-}" == --atspi ]]; then atspi=true; fi
    parent_display=${DISPLAY:?missing Xvfb display}
    weston_command=(env "DISPLAY=$parent_display" weston --backend=x11)
    ;;
  --fresh-benchmark)
    benchmark=true
    weston_command=(weston --backend=headless)
    ;;
  *) echo "Usage: $0 [--fresh-benchmark|--atspi]" >&2; exit 2 ;;
esac

fixture=$(mktemp -d)
weston_pid=
client_log="$fixture/client.log"
weston_log="$fixture/weston.log"
cleanup() {
  local result=$?
  if [[ -n "$weston_pid" ]]; then
    kill "$weston_pid" 2>/dev/null || true
    wait "$weston_pid" 2>/dev/null || true
  fi
  if [[ "$result" != 0 ]]; then
    if [[ -f "$fixture/weston-first-phase.log" ]]; then tail -n 30 "$fixture/weston-first-phase.log" >&2; fi
    if [[ -f "$weston_log" ]]; then tail -n 80 "$weston_log" >&2; fi
    if [[ -f "$client_log" ]]; then tail -n 120 "$client_log" >&2; fi
  fi
  # The private D-Bus session may stop before its document portal releases
  # the FUSE mount. Do not traverse it or count teardown in the measurements.
  local documents="$fixture/run/doc"
  if [[ "$benchmark" == true ]]; then
    for _ in {1..50}; do
      if ! findmnt --kernel --nocanonicalize --mountpoint "$documents" >/dev/null 2>&1; then
        break
      fi
      sleep 0.1
    done
    if findmnt --kernel --nocanonicalize --mountpoint "$documents" >/dev/null 2>&1; then
      echo 'Private Wayland benchmark document portal did not unmount' >&2
      exit 1
    fi
  fi
  rm -rf --one-file-system -- "$fixture"
  exit "$result"
}
trap cleanup EXIT

mkdir -m 700 "$fixture/run" "$fixture/config" "$fixture/data" "$fixture/files" "$fixture/state"
export XDG_STATE_HOME="$fixture/state"
export XDG_RUNTIME_DIR="$fixture/run" XDG_CONFIG_HOME="$fixture/config" XDG_DATA_HOME="$fixture/data"
export WAYLAND_DISPLAY=jwm-files-test GDK_BACKEND=wayland GSK_RENDERER=cairo GTK_A11Y=test
export JWM_FILE_SMOKE_FIXTURE="$fixture/files"
unset DISPLAY WAYLAND_SOCKET
# Keep the same desktop shell and input seat across the independent clients.
# Weston 13's default close fade retains extra views after the GTK process
# exits. The multi-window tests close several toplevels together. Retire
# their views synchronously without changing the benchmark or AT-SPI setup.
weston_config=(--no-config)
if [[ "$benchmark" == false && "$atspi" == false ]]; then
  printf '[shell]\nclose-animation=none\n' >"$fixture/weston.ini"
  weston_config=(--config="$fixture/weston.ini")
fi
start_weston() {
  "${weston_command[@]}" --renderer=pixman "${weston_config[@]}" \
    --socket="$WAYLAND_DISPLAY" --width=1280 --height=800 --idle-time=0 \
    --log="$weston_log" &
  weston_pid=$!
  for _ in {1..80}; do
    [[ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]] || break
    if ! kill -0 "$weston_pid" 2>/dev/null; then
      echo 'Weston exited before its private socket became available' >&2
      exit 1
    fi
    sleep 0.1
  done
  [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
}
start_weston
if [[ "$benchmark" == true ]]; then
  # Isolate the timed clients from the smoke compositor and its prior sessions.
  GTK_A11Y=none JWM_FILE_FRESH_WINDOW_SAMPLES="${JWM_FILE_FRESH_WINDOW_SAMPLES:-5}" \
    JWM_FILE_FRESH_WINDOW_ENTRIES="${JWM_FILE_FRESH_WINDOW_ENTRIES:-10000}" \
    dbus-run-session -- timeout 150s cargo test --locked bench_ui::fresh_window_benchmark -- \
    --exact --ignored --nocapture
  kill -0 "$weston_pid"
  exit 0
fi
# This Xvfb instance is owned by the wrapper; the compositor is its only
# GUI client. Identify Weston's window before starting any GTK Wayland clients.
[[ "$parent_display" == "${JWM_FILE_SEARCH_PRIVATE_WESTON_X_DISPLAY:-}" ]]
weston_window=$(DISPLAY="$parent_display" timeout 8s xdotool search --sync --onlyvisible \
  --class '^Weston Compositor$')
[[ "$weston_window" =~ ^[0-9]+$ ]]
DISPLAY="$parent_display" timeout 8s xdotool windowfocus --sync "$weston_window"
if [[ "$atspi" == true ]]; then
  WAYLAND_DEBUG=client JWM_FILE_SEARCH_PRIVATE_WESTON_WINDOW="$weston_window" \
    bash tests/search-preview-atspi.sh --private-weston >"$client_log" 2>&1
  grep -E '^\{"mode": "(control|row_before|preview|preview_loading|row_after)"' "$client_log"
  grep -E '^files-search-preview-(latest|bound|cancel|atspi-latest)-v1 ' "$client_log"
  for key in 1 15 57; do
    grep -Eq "wl_keyboard[@#][0-9]+\\.key\\([0-9]+, [0-9]+, $key, 1\\)" "$client_log"
  done
  kill -0 "$weston_pid"
  exit 0
fi
WAYLAND_DEBUG=client timeout 45s cargo test --locked native_wayland_window_maps_and_navigates --   --ignored --nocapture >"$client_log" 2>&1
grep -F 'GTK4 Wayland smoke: native window mapped and navigation replaced the listing' "$client_log"
grep -Eq 'wl_seat[@#][0-9]+\.get_pointer\(' "$client_log"
grep -Eq 'wl_seat[@#][0-9]+\.get_keyboard\(' "$client_log"
grep -Eq 'xdg_surface[@#][0-9]+\.configure\(' "$client_log"
grep -Eq 'wl_surface[@#][0-9]+\.attach\(wl_buffer' "$client_log"
printf 'GTK4 Wayland smoke: compositor configured a native surface and the client attached a buffer\n'
grep -F 'GTK4 Wayland mounts: lazy native locations panel opened without changing the folder' "$client_log"
grep -Fx 'GTK4 Wayland bookmarks: explicit native bookmark navigation preserved GTK configuration' "$client_log"
grep -Fx 'GTK4 Wayland bookmark labels: duplicate labels exposed distinct paths and opened exact folders' "$client_log"
grep -Fx 'GTK4 Wayland bookmark accessibility: all labels and complete target descriptions match' "$client_log"
grep -F 'GTK4 Wayland comparison: explicit right-pane copy refused overwrite and refreshed exact bytes' "$client_log"
grep -F 'GTK4 Wayland comparison: replaced right directory required an explicit refresh' "$client_log"
grep -F 'GTK4 Wayland comparison: independent navigation and read-only shortcut focus verified' "$client_log"
grep -F 'GTK4 Wayland content check: matching and different same-name bytes verified' "$client_log"
grep -F 'GTK4 Wayland content check: right refresh discarded pending comparison' "$client_log"
grep -F 'GTK4 Wayland windows: cross-window copy preserved conflicts and published exact bytes' "$client_log"
grep -F 'GTK4 Wayland windows: secondary navigation left the original browser unchanged' "$client_log"
grep -F 'GTK4 Wayland grid: list and icon modes kept the same selection' "$client_log"
grep -F 'GTK4 Wayland grid: moving the active directory cleared stale selection' "$client_log"
grep -F 'GTK4 Wayland preview: selected file text shown in the quick preview' "$client_log"
grep -F 'GTK4 Wayland wake: cancelling a dialog delivered deferred invalidation' "$client_log"
grep -F 'GTK4 Wayland copy: delivered conflict status before a successful paste' "$client_log"
grep -F 'GTK4 Wayland copy: keep-both preserved the original and dangling link' "$client_log"
grep -F 'GTK4 Wayland tabs: separate history, cancelled scans and tab buttons verified' "$client_log"
grep -F 'GTK4 Wayland tabs: matching folder names disambiguated and accessible selection changed' "$client_log"
grep -Fx 'GTK4 Wayland preview: switching tabs retired the old same-name preview' "$client_log"
grep -F 'GTK4 Wayland undo: directory-bound rename conflicts were non-destructive' "$client_log"
grep -F 'GTK4 Wayland Markdown: native heading style and exact source toggle verified' "$client_log"
grep -F 'GTK4 Wayland PNG: native texture appeared and cleared when returning to Markdown' "$client_log"
grep -F 'GTK4 Wayland JPEG: native texture honored the selected photo orientation' "$client_log"
grep -Fx 'GTK4 Wayland WAV preview: exact PCM peaks shown, malformed file refused and old waveform cleared' "$client_log"
grep -Fx 'GTK4 Wayland WAV preview: FFmpeg extensible PCM mapped at 96000 Hz without playback' "$client_log"
grep -Fx 'GTK4 Wayland WAV preview: FFmpeg 24-bit stereo PCM showed exact normalized peaks' "$client_log"
grep -Fx 'GTK4 Wayland move to Trash: default Enter action cancelled without any write' "$client_log"
grep -Fx 'GTK4 Wayland move to Trash: read and cancel unchanged, fresh write and exact readback' "$client_log"
grep -Fx 'GTK4 Wayland Trash confirmation: stale Copy disposal kept Restore guarded' "$client_log"
grep -Fx 'GTK4 Wayland restore original: default Enter cancelled with payload and sidecar unchanged' "$client_log"
grep -Fx 'GTK4 Wayland restore original: exact inode restored and sibling revision retained' "$client_log"
grep -F 'GTK4 Wayland Trash: same-path entries remained distinct in the home view' "$client_log"
grep -F 'GTK4 Wayland Trash: selected the exact revision and kept both entries on recovery' "$client_log"
grep -F 'GTK4 Wayland Trash pages: next page reached the exact omitted newest entry' "$client_log"
grep -F 'GTK4 Wayland reveal: exact native item selected and scrolled into view' "$client_log"
grep -F 'GTK4 Wayland clipboard: raw filename bytes round-tripped through a file URI' "$client_log"
grep -F 'GTK4 Wayland properties: dangling link metadata and exact raw path shown without follow' "$client_log"
grep -F 'GTK4 Wayland location: raw bytes round-tripped through the editable URI' "$client_log"
grep -Fx 'GTK4 Wayland scoped filename search: local Unicode result, no external or hidden results' "$client_log"
grep -Fx 'GTK4 Wayland scoped search copy: Unicode and exact raw URI, stale rows rejected' "$client_log"
grep -Fx 'GTK4 Wayland scoped search reveal: replaced item refused; rebuilt exact sibling revealed' "$client_log"
grep -Fx 'GTK4 Wayland scoped search pages: exact 51st duplicate reached without stale rows' "$client_log"
grep -Fx 'GTK4 Wayland batch copy: native picker, exact path bytes, conflict kept, per-file result' "$client_log"
grep -Fx 'GTK4 Wayland folder copy: raw leaf and empty directory, descendant and conflict refused' "$client_log"
grep -Fx 'GTK4 Wayland cut focus: a focused sidebar could neither arm nor consume a cut' "$client_log"
grep -Fx 'GTK4 Wayland cut and paste: native identity retained, no overwrite, cancel, no replay' "$client_log"
grep -Fx 'GTK4 Wayland transfer progress: visible across navigation and cancellable before publication' "$client_log"
grep -Fx 'GTK4 Wayland folder cut: descendant and conflict refused, held destination got the exact folder once' "$client_log"
grep -Fx 'GTK4 Wayland multi-selection: copied, cut and trashed the exact mixed selection' "$client_log"
grep -Fx 'GTK4 Wayland clipboard: external KDE cut moved the exact raw filename' "$client_log"
grep -Fx 'GTK4 Wayland listing order: sizes and dates, rapid changes and exact selected paths after refresh' "$client_log"
grep -Fx 'GTK4 Wayland move inventory: empty read created nothing; offline target and unverified parent remained read-only' "$client_log"
grep -Fx 'GTK4 Wayland move review: explicit offline, different, and equal checks left files and records unchanged' "$client_log"
grep -Fx 'GTK4 Wayland move destinations: saved paths distinguish same-name files and dispatch exact comparisons' "$client_log"
grep -Fx 'GTK4 Wayland move responsiveness: blocked comparison did not stall reopened source inventory or refresh' "$client_log"
grep -Fx 'GTK4 Wayland copy journal: fresh state left untouched; saved, incomplete and unreadable records shown without destination check' "$client_log"
grep -Fx 'GTK4 Wayland copy journal check: explicit probe only; refresh dismissed the delayed result' "$client_log"
grep -Fx 'GTK4 Wayland managed journal: new numbered record and pending retired cleanup shown separately' "$client_log"
grep -Fx 'GTK4 Wayland managed journal cleanup: cancel preserved evidence; confirm removed only retired metadata' "$client_log"
grep -Fx 'GTK4 Wayland managed journal cleanup: overlapping refresh did not restore stale pending state' "$client_log"
grep -Fx 'GTK4 Wayland managed journal retirement: cancel, stale selection and exact live metadata move' "$client_log"
grep -Fx 'GTK4 Wayland managed copy: only explicit paste recorded; same-name target never replaced' "$client_log"
grep -F 'GTK4 Wayland find: exact selected row and stale snapshot rejection verified' "$client_log"
grep -F 'GTK4 Wayland find: one early Enter applied once and an edited query discarded it' "$client_log"
if ! kill -0 "$weston_pid" 2>/dev/null; then
  echo "Weston exited after the main native Wayland test" >&2
  exit 1
fi
# Drive the Wayland seat through the Weston window on the private Xvfb.
search_test=index_native_name_acceptance::native_recursive_search_distinguishes_escaped_names_and_reveals_renamed_inode
WAYLAND_DEBUG=client JWM_FILE_SEARCH_PREVIEW_WARM_RECEIPTS=1 JWM_FILE_SEARCH_PRIVATE_WESTON_WINDOW="$weston_window" \
  timeout 45s cargo test --locked "$search_test" -- --exact --ignored --nocapture >"$client_log" 2>&1
grep -Fx 'GTK4 wayland search preview: Space and Escape verified via native keyboard' "$client_log"
grep -E '^files-search-preview-warm-(v1|summary-v1) backend=wayland ' "$client_log"
grep -Eq 'wl_keyboard[@#][0-9]+\.key\([0-9]+, [0-9]+, 1, 1\)' "$client_log"
grep -Eq 'wl_keyboard[@#][0-9]+\.key\([0-9]+, [0-9]+, 57, 1\)' "$client_log"
kill -0 "$weston_pid"

# A previously visible panel must not hide a search scoped to the new directory.
scope_search_test=index_native_name_acceptance::native_search_replaces_visible_panel_after_its_directory_changes
timeout 45s cargo test --locked "$scope_search_test" -- --exact --ignored --nocapture >"$client_log" 2>&1
grep -Fx 'SCOPE_GATE: stale visible panel was replaced and exact new scope opened' "$client_log"
kill -0 "$weston_pid"

# F5 must arrive as a native Wayland key, not as an X11 GTK fallback.
trash_test=trash_restore_acceptance::native_trash_undo_locates_verified_restored_originals
WAYLAND_DEBUG=client JWM_FILE_TRASH_PRIVATE_WESTON_WINDOW="$weston_window" \
  timeout 45s cargo test --locked "$trash_test" -- --exact --ignored --nocapture >"$client_log" 2>&1
grep -Fx 'files-trash-refresh-wayland-v1 native_f5=true exact_external_item=true read_only=true' "$client_log"
grep -Fx 'files-trash-refresh-busy-wayland-v1 repeated=10 followups=1 close_followups=0' "$client_log"
grep -Eq 'wl_keyboard[@#][0-9]+\.key\([0-9]+, [0-9]+, 63, 1\)' "$client_log"
kill -0 "$weston_pid"

for test_name in \
  thumbnail_acceptance::grid_thumbnails_follow_exact_paths_and_clear_replaced_tiles \
  thumbnail_acceptance::grid_thumbnails_revisit_visible_rows_without_reusing_offscreen_pixels \
  grid::tests::deferred_grid_keeps_shared_model_action_state_zoom_and_reentrant_activation \
  grid_activation_acceptance::native_primary_grid_factory_is_deferred_and_activation_keeps_shared_state \
  transfer_queue_acceptance::queued_transfers_keep_sources_destinations_and_fifo_order \
  transfer_queue_acceptance::queued_batch_history_keeps_exact_reports_after_later_completion \
  operation_history::tests::native_history_rename_undo_redo_preserves_lineage_and_consent \
  operation_history::batch_member_acceptance::native_history_finishes_synced_batch_member_only_after_exact_consent \
  operation_history::batch_reversal_acceptance::native_history_batch_undo_redo_reopens_exact_raw_dependency_chain \
  operation_history::resume_acceptance::native_history_resume_recovers_synced_prefix_after_process_exit \
  operation_history::copy_publication_acceptance::native_history_finishes_synced_copy_with_offline_directories_after_consent \
  operation_history::regular_move_acceptance::native_history_resumes_regular_move_after_explicit_consent \
  operation_history::symlink_move_acceptance::native_history_resumes_raw_symlink_move_after_process_exit \
  operation_history::restaging_acceptance::native_history_restages_only_after_explicit_confirmation \
  operation_history::held_republish_acceptance::native_history_republishes_held_sources_only_after_confirmation \
  operation_history::tree_copy_acceptance::native_history_resumes_directory_copy_after_process_exit \
  operation_history::folder_move_acceptance::native_history_resumes_directory_move_after_process_exit \
  tabs::tests::native_tabs_restore_selection_and_scroll_by_exact_view_context \
  tabs::tests::native_opens_selected_directory_in_new_tab_without_rebinding \
  knowledge_ui::tests::native_knowledge_search_indexes_scoped_text_and_rejects_stale_hits \
  knowledge_ui::tests::native_pdf_knowledge_reads_pages_and_reopens_a_saved_excerpt \
  knowledge_ui::tests::native_text_knowledge_hands_off_verified_notes_member \
  knowledge_ui::tests::native_knowledge_creates_and_hands_off_a_markdown_note \
  knowledge_ui::tests::native_saved_excerpts_copy_exact_quote_and_durable_source \
  knowledge_ui::tests::native_contextual_backlinks_verify_and_highlight_citing_note \
  knowledge_ui::tests::native_anchor_window_reopens_exact_text_and_pdf_without_fallback \
  knowledge_ui::search::tests::native_knowledge_search_retains_a_page_until_explicit_refresh \
  knowledge_ui::search::tests::native_knowledge_restarts_a_queued_index_refresh \
  knowledge_ui::search::tests::native_knowledge_follows_watched_edits_and_reconciles_a_window_gap \
  knowledge_ui::search::tests::native_knowledge_pdf_search_reaches_the_verified_matching_page \
  navigation_history_acceptance::native_history_menu_uses_exact_tab_visits_and_rejects_stale_rows \
  navigation_history_acceptance::native_history_filter_preserves_duplicate_occurrences_and_rejects_stale_rows \
  tab_context_acceptance::native_pinned_tabs_preserve_view_group_close_and_saved_session \
  recent_tabs_acceptance::native_reopens_an_exact_closed_tab_from_the_operations_menu \
  reveal_tab_acceptance::native_reveal_checks_never_displayed_background_tabs_before_switching \
  tab_switcher_acceptance::native_switcher_filters_exact_tabs_and_rejects_stale_rows \
  tab_switcher_acceptance::native_tab_strip_reveals_active_tab_without_stealing_focus \
  tab_transfer_acceptance::native_moves_exact_tab_to_ready_window_without_losing_source \
  tab_transfer_acceptance::native_moves_never_displayed_guarded_tabs_and_refuses_replacements \
  tabs::tests::native_reorders_tabs_and_closes_inactive_without_reloading_view; do
  # Retire the healthy compositor before the independent multi-window
  # phase. Keep all earlier receipts and fail if either instance exits early.
  if [[ "$test_name" == tab_context_acceptance::native_pinned_tabs_preserve_view_group_close_and_saved_session ]]; then
    kill -0 "$weston_pid"
    kill -TERM "$weston_pid"
    status=0
    wait "$weston_pid" || status=$?
    weston_pid=
    if [[ "$status" != 0 && "$status" != 143 ]]; then
      printf 'Weston did not shut down cleanly before tab tests (%s)\n' "$status" >&2
      exit 1
    fi
    [[ ! -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]]
    mv -- "$weston_log" "$fixture/weston-first-phase.log"
    start_weston
    weston_window=$(DISPLAY="$parent_display" timeout 8s xdotool search --sync --onlyvisible \
      --class '^Weston Compositor
  test_timeout=30s
  if [[ "$test_name" == operation_history::folder_move_acceptance::native_history_resumes_directory_move_after_process_exit ]]; then
    # Three sequential durable-recovery scenarios exceed 30s on CI; their
    # internal 20s waits and all native assertions remain independently bounded.
    test_timeout=60s
  fi
  test_env=()
  if [[ "$test_name" == knowledge_ui::* ]]; then
    # Each Knowledge acceptance seeds its own DB and opens its initial space.
    knowledge_root=$(mktemp -d "$fixture/knowledge.XXXXXX")
    test_env=(env "XDG_DATA_HOME=$knowledge_root/data" "XDG_STATE_HOME=$knowledge_root/state"
      "XDG_CONFIG_HOME=$knowledge_root/config" "XDG_CACHE_HOME=$knowledge_root/cache")
  fi
  timeout "$test_timeout" "${test_env[@]}" cargo test --locked "$test_name" -- --exact --ignored --nocapture
  if ! kill -0 "$weston_pid" 2>/dev/null; then
    echo "Weston exited after $test_name" >&2
    exit 1
  fi
done
)
    [[ "$weston_window" =~ ^[0-9]+$ ]]
    DISPLAY="$parent_display" timeout 8s xdotool windowfocus --sync "$weston_window"
    printf 'Private Weston compositor deliberately renewed before independent tab tests\n'
  fi
  cargo test --locked -- --list --ignored | grep -Fx "$test_name: test"
  test_timeout=30s
  if [[ "$test_name" == operation_history::folder_move_acceptance::native_history_resumes_directory_move_after_process_exit ]]; then
    # Three sequential durable-recovery scenarios exceed 30s on CI; their
    # internal 20s waits and all native assertions remain independently bounded.
    test_timeout=60s
  fi
  test_env=()
  if [[ "$test_name" == knowledge_ui::* ]]; then
    # Each Knowledge acceptance seeds its own DB and opens its initial space.
    knowledge_root=$(mktemp -d "$fixture/knowledge.XXXXXX")
    test_env=(env "XDG_DATA_HOME=$knowledge_root/data" "XDG_STATE_HOME=$knowledge_root/state"
      "XDG_CONFIG_HOME=$knowledge_root/config" "XDG_CACHE_HOME=$knowledge_root/cache")
  fi
  timeout "$test_timeout" "${test_env[@]}" cargo test --locked "$test_name" -- --exact --ignored --nocapture
  if ! kill -0 "$weston_pid" 2>/dev/null; then
    echo "Weston exited after $test_name" >&2
    exit 1
  fi
done
