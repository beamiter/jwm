//! Two read-only IPC snapshots. Keep the report free of client titles,
//! stale quantiles, and any claim about when a panel emitted light.
use jwm::backend::api::{
    PresentationTimingOutputStatus as Head, PresentationTimingStatus as Snapshot,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

fn snapshot(mut response: Value) -> Result<Snapshot, String> {
    let data = response
        .get_mut("presentation_timing")
        .filter(|v| v.is_object())
        .ok_or("KMS timing is unavailable. Use a native wayland-udev session.")?;
    let sample: Snapshot = serde_json::from_value(data.take()).map_err(|e| e.to_string())?;
    if sample.session_started_ns == 0 || sample.sampled_at_ns < sample.session_started_ns {
        return Err("Missing KMS session clock. Update the running compositor.".into());
    }
    if sample.outputs.is_empty()
        || sample.any_frame_pending != sample.outputs.iter().any(|o| o.frame_pending)
    {
        return Err("Missing or inconsistent KMS outputs".into());
    }
    for head in &sample.outputs {
        let Some(f) = &head.flips else {
            return Err("Missing KMS flip counters".into());
        };
        let accounted = f
            .completed
            .checked_add(f.cancelled)
            .and_then(|n| n.checked_add(f.unmeasured))
            .and_then(|n| n.checked_add(u64::from(head.frame_pending)));
        if head.output_name.is_empty()
            || head.output_generation == 0
            || !head.refresh_interval_ms.is_finite()
            || head.refresh_interval_ms <= 0.0
            || accounted != Some(f.queued)
            || f.blocking_repaints > f.unmeasured
            || f.watchdog_repolls > f.queued
            || f.async_pending && !head.frame_pending
            || f.async_completed > f.async_accepted
            || f.async_completed > f.direct_completed
            || f.direct_completed > f.completed
            || f.async_accepted > f.queued
            || head.direct_repaints > f.queued
        {
            return Err(format!("Invalid KMS snapshot for {}", head.output_name));
        }
    }
    Ok(sample)
}

fn heads(sample: &Snapshot) -> Result<BTreeMap<&str, &Head>, String> {
    let by_name: BTreeMap<_, _> = sample
        .outputs
        .iter()
        .map(|h| (h.output_name.as_str(), h))
        .collect();
    if by_name.len() != sample.outputs.len() {
        return Err("Duplicate KMS output name".into());
    }
    Ok(by_name)
}

fn report(start: &Snapshot, end: &Snapshot, output: Option<&str>) -> Result<Value, String> {
    if start.session_started_ns != end.session_started_ns
        || start.async_flip_enabled != end.async_flip_enabled
        || start.mixed_refresh_enabled != end.mixed_refresh_enabled
    {
        return Err("KMS session or presentation settings changed during measurement".into());
    }
    let elapsed = end
        .sampled_at_ns
        .checked_sub(start.sampled_at_ns)
        .filter(|&ns| ns > 0)
        .ok_or("Non-increasing KMS clock")?;
    let seconds = Duration::from_nanos(elapsed).as_secs_f64();
    let before = heads(start)?;
    let after = heads(end)?;
    if before.keys().ne(after.keys()) {
        return Err("KMS outputs changed during measurement".into());
    }
    let mut outputs = Vec::new();
    let mut observed_async = false;
    let mut observed_direct = false;
    for (name, a) in before {
        let b = after[name];
        let f = a.flips.as_ref().ok_or("Missing initial KMS counters")?;
        let g = b.flips.as_ref().ok_or("Missing final KMS counters")?;
        if f.modesets != g.modesets {
            return Err(format!("KMS output {name} changed mode during measurement"));
        }
        if a.output_generation != b.output_generation
            || a.refresh_interval_ms != b.refresh_interval_ms
        {
            return Err(format!(
                "KMS output {name} changed generation or refresh rate"
            ));
        }
        let delta = |x: u64, y: u64| {
            y.checked_sub(x)
                .ok_or_else(|| format!("KMS counters reset on {name}"))
        };
        let queued = delta(f.queued, g.queued)?;
        let repaints = delta(a.direct_repaints, b.direct_repaints)?;
        if repaints > queued {
            return Err(format!(
                "More direct repaints than KMS submissions on {name}"
            ));
        }
        let completed = delta(f.completed, g.completed)?;
        let unmeasured = delta(f.unmeasured, g.unmeasured)?;
        let blocking_repaints = delta(f.blocking_repaints, g.blocking_repaints)?;
        let watchdog_repolls = delta(f.watchdog_repolls, g.watchdog_repolls)?;
        // A watchdog can repoll a flip queued before the sample began.
        // Neither a repoll nor a blocking repaint is a matched event.
        if blocking_repaints > unmeasured
            || watchdog_repolls.saturating_sub(u64::from(a.frame_pending)) > queued
        {
            return Err(format!("Inconsistent KMS recovery counts on {name}"));
        }
        let direct = delta(f.direct_completed, g.direct_completed)?;
        let accepted = delta(f.async_accepted, g.async_accepted)?;
        let confirmed = delta(f.async_completed, g.async_completed)?;
        // There is at most one pending frame per output. Conservatively
        // exclude a completion that could belong to the previous window.
        let fresh = confirmed.saturating_sub(u64::from(f.async_pending));
        // A pending synchronous frame could also be direct. The confirmed
        // fresh async subset is a second independent lower bound.
        let fresh_direct = direct.saturating_sub(u64::from(a.frame_pending)).max(fresh);
        if fresh > accepted
            || accepted > queued
            || fresh_direct > queued
            || confirmed > direct
            || direct > completed
        {
            return Err(format!("Inconsistent KMS completion counts on {name}"));
        }
        let row = json!({
            "output_name": name,
            "output_generation": b.output_generation,
            "mode_generation": g.modesets,
            "refresh_interval_ms": b.refresh_interval_ms,
            "pending_start": a.frame_pending,
            "pending_end": b.frame_pending,
            "queued": queued,
            "completed": completed,
            "completed_per_second": completed as f64 / seconds,
            "direct_completed": direct,
            "direct_queued_and_completed_min": fresh_direct,
            "async_accepted": accepted,
            "async_completed": confirmed,
            "async_queued_and_completed_min": fresh,
            "async_fallbacks": delta(f.async_fallbacks, g.async_fallbacks)?,
            "async_timeouts": delta(f.async_timeouts, g.async_timeouts)?,
            "cancelled": delta(f.cancelled, g.cancelled)?,
            "unmeasured": unmeasured,
            "blocking_repaints": blocking_repaints,
            "watchdog_repolls": watchdog_repolls,
            "queue_failures": delta(f.queue_failures, g.queue_failures)?,
            "stale_events": delta(f.stale_events, g.stale_events)?,
            "coalesced_redraws": delta(a.coalesced_redraws, b.coalesced_redraws)?,
            "resumed_redraws": delta(a.resumed_redraws, b.resumed_redraws)?,
            "cursor_reuses": delta(a.cursor_reuses, b.cursor_reuses)?,
            "direct_repaints": repaints,
        });
        if output.is_none_or(|selected| selected == name) {
            observed_async |= fresh != 0;
            observed_direct |= fresh_direct != 0;
            outputs.push(row);
        }
    }
    if outputs.is_empty() {
        return Err("No matching KMS output".into());
    }
    Ok(json!({
        "format": "jwm-kms-timing-v1",
        "measurement_kind": "matched_drm_events",
        "clock_domain": "CLOCK_MONOTONIC",
        "sample_seconds": seconds,
        "mixed_refresh_enabled": end.mixed_refresh_enabled,
        "async_flip_enabled": end.async_flip_enabled,
        "direct_observed": observed_direct,
        "async_observed": observed_async,
        "outputs": outputs,
    }))
}

pub(crate) fn run(
    seconds: u32,
    output: Option<&str>,
    require_direct: bool,
    require_async: bool,
) -> io::Result<()> {
    let read = || {
        super::ipc_query("get_wayland_status")
            .and_then(snapshot)
            .map_err(io::Error::other)
    };
    let start = read()?;
    if let Some(name) = output
        && !start.outputs.iter().any(|head| head.output_name == name)
    {
        return Err(io::Error::other(format!("No matching KMS output {name}")));
    }
    std::thread::sleep(Duration::from_secs(u64::from(seconds)));
    let data = report(&start, &read()?, output).map_err(io::Error::other)?;
    println!("{}", serde_json::to_string_pretty(&data)?);
    if require_async && data["async_observed"] != true {
        return Err(io::Error::other(
            "No newly queued asynchronous flip was confirmed within the sample",
        ));
    }
    if require_direct && data["direct_observed"] != true {
        return Err(io::Error::other(
            "No newly queued direct scanout was confirmed within the sample",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm::backend::api::FlipTimingStatus;

    fn sample(ns: u64, pending: bool) -> Snapshot {
        let flips = FlipTimingStatus {
            queued: 10 + u64::from(pending),
            completed: 10,
            direct_completed: 8,
            async_accepted: 4 + u64::from(pending),
            async_completed: 4,
            async_pending: pending,
            ..Default::default()
        };
        snapshot(json!({
            "windows": [{"title": "not part of the report"}],
            "presentation_timing": {
                "session_started_ns": 10, "sampled_at_ns": ns, "async_flip_enabled": true,
                "any_frame_pending": pending,
                "outputs": [{
                    "output_name":"DP-1", "output_generation":51,
                    "refresh_interval_ms":8.0, "frame_pending":pending,
                    "watchdog_timeout_ms":100, "frame_callback_roots":1,
                    "visible_surface_count":1, "send_frame_callbacks":false,
                    "flips": flips
                }]
            }
        }))
        .unwrap()
    }

    #[test]
    fn kms_cannot_count_an_earlier_pending_flip_or_a_request_as_new_async_evidence() {
        let start = sample(100, true);
        let mut end = sample(2_000_000_100, true);
        for (n, observed) in [(0, false), (1, false), (2, true)] {
            let f = end.outputs[0].flips.as_mut().unwrap();
            f.queued = 11 + n;
            f.completed = 10 + n;
            f.direct_completed = 8 + n;
            f.async_accepted = 5 + n;
            f.async_completed = 4 + n;
            let result = report(&start, &end, None).unwrap();
            assert_eq!(result["sample_seconds"], 2.0);
            assert_eq!(result["async_observed"], observed);
            assert_eq!(result["direct_observed"], observed);
            assert_eq!(result["outputs"][0]["completed_per_second"], n as f64 / 2.0);
            assert!(!result.to_string().contains("title"));
        }
        let start = sample(100, false);
        let result = report(&start, &sample(200, true), None).unwrap();
        assert_eq!(result["outputs"][0]["async_accepted"], 1);
        assert_eq!(result["async_observed"], false);
    }

    #[test]
    fn kms_reports_recovery_separately_from_measured_completions() {
        let mut older = json!({"presentation_timing": sample(100, true)});
        let counters = older["presentation_timing"]["outputs"][0]["flips"]
            .as_object_mut()
            .unwrap();
        counters.remove("blocking_repaints");
        counters.remove("watchdog_repolls");
        let start = snapshot(older).unwrap();
        let mut end = sample(200, true);
        end.outputs[0].flips.as_mut().unwrap().watchdog_repolls = 1;
        let pending = report(&start, &end, None).unwrap();
        assert_eq!(pending["outputs"][0]["watchdog_repolls"], 1);
        assert_eq!(pending["outputs"][0]["queued"], 0);
        let f = end.outputs[0].flips.as_mut().unwrap();
        f.queued += 2;
        f.unmeasured = 2;
        f.blocking_repaints = 1;
        let end = snapshot(json!({"presentation_timing": end})).unwrap();
        let result = report(&start, &end, None).unwrap();
        let head = &result["outputs"][0];
        assert_eq!(head["unmeasured"], 2);
        assert_eq!(head["blocking_repaints"], 1);
        assert_eq!(head["completed_per_second"], 0.0);
        assert_eq!(result["direct_observed"], false);
        assert_eq!(result["async_observed"], false);

        // The totals still look plausible but the interval does not.
        for change in [
            |f: &mut FlipTimingStatus| f.blocking_repaints += 1,
            |f: &mut FlipTimingStatus| f.watchdog_repolls += 2,
            |f: &mut FlipTimingStatus| f.blocking_repaints -= 1,
            |f: &mut FlipTimingStatus| f.watchdog_repolls -= 1,
        ] {
            let mut next = end.clone();
            next.sampled_at_ns += 100;
            change(next.outputs[0].flips.as_mut().unwrap());
            let next = snapshot(json!({"presentation_timing": next})).unwrap();
            assert!(report(&end, &next, None).is_err());
        }
    }

    #[test]
    fn kms_tracks_each_head_independently_across_reordering_and_fallback() {
        let mut start = sample(100, false);
        let mut head = start.outputs[0].clone();
        head.output_name = "HDMI-A-1".into();
        head.output_generation = 22;
        head.refresh_interval_ms = 16.0;
        start.outputs.push(head);
        let mut end = start.clone();
        end.sampled_at_ns += 1_000_000_000;
        end.outputs.reverse();
        let slow = &mut end.outputs[0];
        slow.coalesced_redraws = 12;
        slow.resumed_redraws = 7;
        slow.cursor_reuses = 20;
        slow.direct_repaints = 5;
        let f = slow.flips.as_mut().unwrap();
        f.queued += 7;
        f.completed += 7;
        f.direct_completed += 5;
        f.async_fallbacks += 1;
        let result = report(&start, &end, None).unwrap();
        let rows = &result["outputs"];
        assert_eq!(rows[0]["output_name"], "DP-1");
        assert_eq!(rows[0]["completed"], 0);
        assert_eq!(rows[1]["completed"], 7);
        assert_eq!(rows[1]["async_fallbacks"], 1);
        assert_eq!(rows[1]["coalesced_redraws"], 12);
        assert_eq!(rows[1]["resumed_redraws"], 7);
        assert_eq!(rows[1]["cursor_reuses"], 20);
        assert_eq!(rows[1]["direct_repaints"], 5);
        assert_eq!(result["async_observed"], false);
        assert_eq!(result["direct_observed"], true);
        let first_only = report(&start, &end, Some("DP-1")).unwrap();
        assert_eq!(first_only["outputs"].as_array().unwrap().len(), 1);
        assert_eq!(first_only["direct_observed"], false);
        assert!(report(&start, &end, Some("DP-2")).is_err());
        // The unselected head changed modes and returned to the original
        // refresh interval. Neither the topology nor the final rate tells us.
        let mut restored = end.clone();
        restored.outputs[0].flips.as_mut().unwrap().modesets = 2;
        assert!(
            report(&start, &restored, Some("DP-1"))
                .unwrap_err()
                .contains("HDMI-A-1 changed mode")
        );
        end.outputs[0].direct_repaints = 8;
        assert!(
            report(&start, &end, Some("DP-1"))
                .unwrap_err()
                .contains("direct repaints")
        );
    }

    #[test]
    fn kms_refuses_restarts_resets_and_incomparable_output_domains() {
        let start = sample(100, false);
        for edit in [
            |s: &mut Snapshot| s.session_started_ns += 1,
            |s: &mut Snapshot| s.async_flip_enabled = false,
            |s: &mut Snapshot| s.mixed_refresh_enabled = true,
            |s: &mut Snapshot| s.sampled_at_ns = 100,
            |s: &mut Snapshot| s.outputs[0].refresh_interval_ms = 16.0,
            |s: &mut Snapshot| s.outputs[0].output_name = "DP-2".into(),
            |s: &mut Snapshot| s.outputs[0].output_generation += 1,
            |s: &mut Snapshot| s.outputs[0].flips.as_mut().unwrap().completed -= 1,
            |s: &mut Snapshot| s.outputs[0].flips.as_mut().unwrap().async_completed += 1,
            |s: &mut Snapshot| s.outputs.push(s.outputs[0].clone()),
            |s: &mut Snapshot| s.outputs.clear(),
        ] {
            let mut end = sample(200, false);
            edit(&mut end);
            assert!(report(&start, &end, None).is_err());
        }
        for response in [Value::Null, json!({}), json!({"presentation_timing":null})] {
            assert!(snapshot(response).is_err());
        }
        let mut older = sample(100, true);
        older.session_started_ns = 0;
        assert!(snapshot(json!({"presentation_timing": older})).is_err());
        for edit in [
            |f: &mut FlipTimingStatus| f.blocking_repaints = 1,
            |f: &mut FlipTimingStatus| f.watchdog_repolls = 11,
            |f: &mut FlipTimingStatus| f.queued += 2,
        ] {
            let mut inconsistent = sample(100, false);
            edit(inconsistent.outputs[0].flips.as_mut().unwrap());
            assert!(snapshot(json!({"presentation_timing": inconsistent})).is_err());
        }
    }
}
