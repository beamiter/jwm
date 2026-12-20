//! Native mixed-directory thumbnail workload for the paired GTK benchmark.
use super::{display_ms, process_peak_rss_kib, visit, wait_for};
use crate::{thumbnail_loader::diagnostics_snapshot, visible_in_file_view};
use gtk4::{self as gtk, prelude::*};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

fn painted_thumbnail(grid: &gtk::GridView, name: &str, phase: &str, start: Instant) -> Duration {
    let pixel_size = if std::env::var_os("JWM_DIAG_FILES_THUMBNAIL_ZOOM_200").is_some() { (120, 90) } else { (56, 42) };
    let clock = grid.frame_clock().unwrap();
    let painted = Rc::new(Cell::new(None));
    let handler = clock.connect_after_paint({
        let (grid, name, painted) = (grid.clone(), name.to_owned(), painted.clone());
        move |_| {
            if painted.get().is_none()
                && visit(grid.upcast_ref(), &mut |widget| {
                    let Some(image) = widget.downcast_ref::<gtk::Image>() else {
                        return false;
                    };
                    image.widget_name() == "jwm-files-grid-icon"
                        && visible_in_file_view(widget, &grid)
                        && image
                            .next_sibling()
                            .and_downcast::<gtk::Label>()
                            .is_some_and(|label| label.text().as_str() == name)
                        && image
                            .paintable()
                            .and_downcast::<gtk::gdk::Texture>()
                            .is_some_and(|texture| (texture.width(), texture.height()) == pixel_size)
                })
            {
                painted.set(Some(start.elapsed()));
            }
        }
    });
    grid.queue_draw();
    let deadline = Instant::now() + Duration::from_secs(12);
    wait_for(Duration::from_secs(13), || {
        assert!(Instant::now() < deadline, "{phase} did not paint {name}");
        painted.get().is_some()
    });
    clock.disconnect(handler);
    painted.get().unwrap()
}

fn scroll_to_row(grid: &gtk::GridView, position: u32) {
    grid.activate_action("list.scroll-to-item", Some(&position.to_variant()))
        .unwrap();
}

pub(super) fn measure(
    window: &gtk::Window,
    grid: &gtk::GridView,
    images: u32,
    grid_start: Instant,
) {
    let zoom_large = std::env::var_os("JWM_DIAG_FILES_THUMBNAIL_ZOOM_200").is_some();
    if zoom_large {
        for _ in 0..2 {
            gtk::prelude::WidgetExt::activate_action(window, "win.zoom-in", None).unwrap();
        }
    }
    let initial = painted_thumbnail(grid, "entry-000000.png", "initial viewport", grid_start);
    let adjustment = grid.vadjustment().expect("scrollable grid");
    if std::env::var_os("JWM_DIAG_FILES_THUMBNAIL_EVICT").is_some() {
        assert_eq!(images, 1000, "fixed native cache-pressure corpus");
        let (positions, stride) = if zoom_large { (96, 10) } else { (40, 24) };
        for index in (1..=positions).map(|step| step * stride) {
            scroll_to_row(grid, index * 2 + 1);
            let name = format!("entry-{index:06}.png");
            painted_thumbnail(grid, &name, "cache pressure", Instant::now());
        }
        let pressure = diagnostics_snapshot().expect("thumbnail metrics enabled");
        if zoom_large {
            assert_eq!(pressure.max_cache_entries_per_loader, 256);
            assert!(pressure.max_cache_bytes_per_loader <= 256 * 120 * 90 * 4);
        } else {
            assert!(pressure.max_cache_entries_per_loader > 256 && pressure.max_cache_entries_per_loader <= pressure.cache_entry_limit);
        }
        assert!(pressure.max_cache_bytes_per_loader <= pressure.cache_byte_limit);
        assert!(pressure.max_pending_per_loader <= pressure.visible_limit);
        assert_eq!(pressure.active_loads_peak, 1);
        gtk::prelude::WidgetExt::activate_action(window, "win.show-list", None).unwrap();
        wait_for(Duration::from_secs(8), || !grid.is_mapped());
        let before = diagnostics_snapshot().unwrap();
        let revisit_start = Instant::now();
        gtk::prelude::WidgetExt::activate_action(window, "win.show-grid", None).unwrap();
        wait_for(Duration::from_secs(8), || grid.is_mapped() && adjustment.page_size() > 0.0);
        scroll_to_row(grid, 1);
        let revisit = painted_thumbnail(grid, "entry-000000.png", "evicted revisit", revisit_start);
        let after = diagnostics_snapshot().unwrap();
        if zoom_large {
            assert_eq!(after.cache_hits, before.cache_hits);
            assert!(after.decode_successes > before.decode_successes);
        } else {
            assert!(after.cache_hits > before.cache_hits);
        }
        println!("JWM_FILES_THUMBNAIL_PRESSURE entries={} cap={} peak_bytes={} painted_positions={positions} initial_ms={:.3} revisit_ms={:.3} revisit_new_decodes={} revisit_hits={}", after.max_cache_entries_per_loader, after.cache_entry_limit, after.max_cache_bytes_per_loader, display_ms(initial), display_ms(revisit), after.decode_successes-before.decode_successes, after.cache_hits-before.cache_hits);
        return;
    }
    // The adjustment's upper bound is an estimate while distant rows are
    // unrealized. Reveal the exact PNG row rather than using that estimate.
    let last_image = images - 2;
    scroll_to_row(grid, last_image * 2 + 1);
    let last = format!("entry-{last_image:06}.png");
    painted_thumbnail(grid, &last, "distant viewport", Instant::now());
    assert!(adjustment.value() > adjustment.lower() + adjustment.page_size());

    // Unmapping resets painted grid tiles. It retains the worker cache, so
    // returning to the top tests a new validated reply, not a retained image.
    gtk::prelude::WidgetExt::activate_action(window, "win.show-list", None).unwrap();
    wait_for(Duration::from_secs(8), || !grid.is_mapped());
    let before = diagnostics_snapshot().expect("thumbnail metrics enabled");
    let revisit_start = Instant::now();
    gtk::prelude::WidgetExt::activate_action(window, "win.show-grid", None).unwrap();
    wait_for(Duration::from_secs(8), || {
        grid.is_mapped() && adjustment.page_size() > 0.0
    });
    scroll_to_row(grid, 1);
    let revisit = painted_thumbnail(grid, "entry-000000.png", "cached revisit", revisit_start);
    let after = diagnostics_snapshot().unwrap();
    assert!(after.decode_successes > 0);
    assert!(after.cache_hits > before.cache_hits);
    println!("JWM_FILES_THUMBNAIL_PAINT_MS={:.3}", display_ms(initial));
    println!("JWM_FILES_THUMBNAIL_REVISIT_MS={:.3}", display_ms(revisit));
    println!(
        "JWM_FILES_THUMBNAIL_REVISIT_HITS={}",
        after.cache_hits - before.cache_hits
    );
}

pub(super) fn report() {
    let measured = diagnostics_snapshot().expect("thumbnail metrics enabled");
    println!(
        "JWM_FILES_THUMBNAIL_STATS cache_hits={} cache_misses={} decode_starts={} decode_successes={} decode_wall_ns_total={} decode_wall_ns_max={} cancel_signals={} cancelled_results={} stale_drops={} replies_ready={} replies_taken={} pending_peak={} requested_peak={} ready_peak={} cache_entries_peak={} cache_bytes_peak={} active_loads_peak={} visible_limit={} cache_entry_limit={} cache_byte_limit={} rss_kib={}",
        measured.cache_hits,
        measured.cache_misses,
        measured.decode_starts,
        measured.decode_successes,
        measured.decode_wall_ns_total,
        measured.decode_wall_ns_max,
        measured.cancel_signals,
        measured.cancelled_results,
        measured.stale_drops,
        measured.replies_ready,
        measured.replies_taken,
        measured.max_pending_per_loader,
        measured.max_requested_per_loader,
        measured.max_ready_per_loader,
        measured.max_cache_entries_per_loader,
        measured.max_cache_bytes_per_loader,
        measured.active_loads_peak,
        measured.visible_limit,
        measured.cache_entry_limit,
        measured.cache_byte_limit,
        process_peak_rss_kib().expect("Linux process peak RSS"),
    );
}
