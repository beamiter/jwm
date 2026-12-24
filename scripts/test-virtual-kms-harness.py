#!/usr/bin/env python3
"""Exercise the virtual KMS evidence checks without a VM or display."""
import importlib.util
from pathlib import Path
import unittest

SPEC = importlib.util.spec_from_file_location("virtual_kms", Path(__file__).with_name("test-virtual-kms.py"))
KMS = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(KMS)


def snapshot(session, primary_frames, *generations):
    outputs, rows = [], []
    for index, generation in enumerate(generations):
        name = f"Virtual-{index + 1}"
        mhz = [74993, 59870][index]
        outputs.append(dict(name=name, refresh_mhz=mhz))
        frames = primary_frames if not index else 2
        rows.append(dict(output_name=name, output_generation=generation,
                         frame_pending=False, refresh_interval_ms=1e6 / mhz,
                         flips=dict(queued=frames, completed=frames, cancelled=0, stale_events=0,
                                    queue_failures=0, unmeasured=0)))
    return dict(outputs=outputs, presentation_timing=dict(outputs=rows, session_started_ns=session))


class DesktopTests(unittest.TestCase):
    def test_pointer_requires_a_fresh_sample_with_the_wayland_clock(self):
        before = dict(input_latency_measurement="wayland_pointer_to_render_end",
                      input_latency_samples=1)
        after = dict(before, input_latency_samples=3, input_latency_p50_ms=2,
                     input_latency_p95_ms=4, input_latency_p99_ms=5)
        self.assertEqual(KMS.validate_pointer_timing(before, after)["samples"], 3)
        for invalid in (dict(input_latency_samples=1), dict(input_latency_p99_ms=3),
                        dict(input_latency_measurement="x11_pointer_to_swap_return"),
                        dict(input_latency_p50_ms=float("nan"))):
            with self.assertRaises(RuntimeError):
                KMS.validate_pointer_timing(before, dict(after, **invalid))

    def test_panel_requires_matching_policy_and_kms_positions_after_cancel(self):
        data = {}
        rates = [74993, 59870]
        for phase, xy in [("swapped", [(1280, 0), (0, 0)]),
                          ("restored", [(0, 0), (1024, 0)]),
                          ("vertical", [(0, 768), (0, 0)]),
                          ("cancelled", [(0, 768), (0, 0)])]:
            heads, monitors = [], []
            for i, (x, y) in enumerate(xy):
                name = f"Virtual-{i + 1}"
                w, h = [KMS.PRIMARY, KMS.SECONDARY][i]
                heads.append(dict(name=name, scale=1.0, refresh_mhz=rates[i],
                                  geometry=dict(x=x, y=y, width=w, height=h)))
                monitors.append(dict(name=name, x=x, y=y, w=w, h=h))
            data["panel_" + phase] = dict(wayland_status=dict(outputs=heads))
            data["monitors_" + phase] = dict(data=monitors[::-1])
        result = KMS.validate_panel_layout(data.__getitem__, rates)
        self.assertEqual(result["cancelled"], result["vertical"])
        data["monitors_cancelled"]["data"][1]["y"] = 0
        with self.assertRaisesRegex(RuntimeError, "cancelled inconsistent geometry"):
            KMS.validate_panel_layout(data.__getitem__, rates)


class HotplugTests(unittest.TestCase):
    def setUp(self):
        self.data = dict(small=snapshot(100, 8, 1, 2), unplugged=snapshot(100, 9, 1),
                         plugged=snapshot(100, 11, 1, 3), reset=snapshot(100, 12, 1, 3))

    def test_retains_primary_and_replaces_secondary(self):
        self.data["reset"]["presentation_timing"]["outputs"].reverse()
        result = KMS.validate_hotplug(self.data)
        self.assertEqual(result["primary_completed"], [8, 9, 11, 12])

    def test_policy_can_hide_stale_scanout(self):
        self.data["unplugged"]["presentation_timing"] = snapshot(100, 9, 1, 2)["presentation_timing"]
        with self.assertRaisesRegex(RuntimeError, "heads disagree"):
            KMS.validate_hotplug(self.data)

    def test_old_output_cannot_be_resurrected(self):
        self.data["plugged"] = snapshot(100, 10, 1, 2)
        with self.assertRaisesRegex(RuntimeError, "retired output"):
            KMS.validate_hotplug(self.data)

    def test_a_restarted_or_stalled_primary_fails(self):
        for bad in (snapshot(101, 9, 1), snapshot(100, 9, 4), snapshot(100, 8, 1)):
            self.data["unplugged"] = bad
            with self.assertRaises(RuntimeError):
                KMS.validate_hotplug(self.data)

    def test_refresh_must_agree_with_the_active_mode(self):
        self.data["plugged"]["outputs"][1]["refresh_mhz"] = 74998
        with self.assertRaisesRegex(RuntimeError, "mode timing"):
            KMS.validate_hotplug(self.data)


class PresentationTests(unittest.TestCase):
    def setUp(self):
        self.events = [["start"]]
        for i in range(1, 13):
            self.events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 12 else i % 3)])
            self.events.append(["dma_presented", str(i), "0" if i <= 3 else "8"])
            if i == 6:
                self.events.append(["paused", "6"])
        self.events[2] = ["dma_discarded", "1"]

    def test_feedback_distinguishes_direct_and_composited_frames(self):
        self.assertEqual(KMS.dma_feedback(self.events, 12, True, 6),
                         dict(committed=12, zero_copy=9, composed=2, discarded=1, last_slot=3))
        for row in self.events:
            if row[0] == "dma_presented":
                row[2] = "0"
        self.assertEqual(KMS.dma_feedback(self.events, 12, False, 6)["composed"], 11)
        with self.assertRaisesRegex(RuntimeError, "wrong settled"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_composed_measurement_starts_after_the_client_pauses(self):
        events = []
        for i in range(1, 49):
            events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 48 else i % 3)])
            if i == 24:
                events.append(["paused", "24"])
            events.append(["dma_discarded", str(i)] if i < 24 else ["dma_presented", str(i), "0"])
        read = {"composed_events": events}.__getitem__
        proof, _ = KMS.dma_stream(read, "composed", 24)
        self.assertEqual(proof["composed"], 25)
        events[events.index(["dma_presented", "25", "0"])] = ["dma_discarded", "25"]
        with self.assertRaisesRegex(RuntimeError, "wrong settled presentation route at commit 25"):
            KMS.dma_stream(read, "composed", 24)

    def test_missing_repeated_or_misplaced_barrier_fails(self):
        marker = ["paused", "6"]
        split = self.events.index(marker)
        before, after = self.events[:split], self.events[split + 1:]
        for events in (before + after, self.events + [marker], [marker] + before + after,
                       before + [["paused", "7"]] + after, before + after + [marker]):
            with self.assertRaisesRegex(RuntimeError, "barrier"):
                KMS.dma_feedback(events, 12, True, 6)

    def test_missing_repeated_or_premature_feedback_fails(self):
        for events in (self.events[:-1], self.events + self.events[-1:],
                       [self.events[2], *self.events]):
            with self.assertRaisesRegex(RuntimeError, "feedback"):
                KMS.dma_feedback(events, 12, True, 6)

    def test_wrong_flags_or_late_discard_fail(self):
        for last in (["dma_presented", "12", "9"], ["dma_discarded", "12"]):
            with self.assertRaises(RuntimeError):
                KMS.dma_feedback(self.events[:-1] + [last], 12, True, 6)

    def test_composed_run_must_never_claim_zero_copy(self):
        for row in self.events:
            if row[0] == "dma_presented" and row[1] != "4":
                row[2] = "0"
        with self.assertRaisesRegex(RuntimeError, "false zero-copy"):
            KMS.dma_feedback(self.events, 12, False, 6)

    def test_no_buffer_rotation_fails(self):
        for row in self.events:
            if row[0] == "dma_commit" and row[1] != "12":
                row[4] = "0"
        with self.assertRaisesRegex(RuntimeError, "rotation"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_final_buffer_is_distinct_from_every_previous_buffer(self):
        self.events[-2][-1] = "1"
        with self.assertRaisesRegex(RuntimeError, "sequence"):
            KMS.dma_feedback(self.events, 12, True, 6)

    def test_no_desktop_redraws_or_other_head_work_in_the_stable_interval(self):
        def row(n):
            return dict(output_generation=10, direct_repaints=n,
                        flips=dict(queued=n, completed=n, direct_completed=n))
        before, after = [row(3), row(2)], [row(123), row(2)]
        result = KMS.steady_repaints(before, after, 120)
        self.assertEqual(result[0]["direct_repaints"], 120)
        after[1]["flips"]["queued"] += 1
        with self.assertRaisesRegex(RuntimeError, "idle head"):
            KMS.steady_repaints(before, after, 120)
        after[0]["direct_repaints"] -= 1
        with self.assertRaisesRegex(RuntimeError, "missing steady"):
            KMS.steady_repaints(before, after, 120)


class RetainedBufferTests(unittest.TestCase):
    def setUp(self):
        events = []
        for i in range(1, 85):
            events.append(["dma_commit", str(i), "1024", "768", str(3 if i == 84 else i % 3)])
            events.append(["dma_presented", str(i), "8"])
            if i == 24:
                events.append(["paused", "24"])
        self.data = {"recovery_events": events}
        for label, generations in (
            ("ready", (1, 2)), ("vt", (3, 4)), ("unplugged", (3,)), ("plugged", (3, 5)),
            ("reset", (3, 5)), ("restored", (3, 5)), ("final", (3, 5)), ("released", (3, 5)),
        ):
            key = "recovery" if label == "final" else "recovery_" + label
            frames = 24 if label == "ready" else 61 if label in ("final", "released") else 1
            state = snapshot(1 if label == "ready" else 2, frames, *generations)
            for idx, row in enumerate(state["presentation_timing"]["outputs"]):
                row["direct_repaints"] = 0 if idx else frames - 1
                row["flips"]["direct_completed"] = 0 if idx else frames
            state["direct_scanout"] = dict(active=label != "released")
            self.data[key] = {"wayland_status": state}

    def test_primary_continues_after_device_and_connector_changes(self):
        proof = KMS.validate_dma_recovery(self.data.__getitem__)
        self.assertEqual(proof["steady"][0]["direct_repaints"], 60)
        self.assertEqual(proof["steady"][1]["completed"], 0)

    def test_reopening_primary_when_only_secondary_changes_fails(self):
        head = self.data["recovery_unplugged"]["wayland_status"]["presentation_timing"]["outputs"][0]
        head["output_generation"] += 1
        with self.assertRaisesRegex(RuntimeError, "primary generation"):
            KMS.validate_dma_recovery(self.data.__getitem__)

    def test_still_active_after_exit_fails(self):
        self.data["recovery_released"]["wayland_status"]["direct_scanout"]["active"] = True
        with self.assertRaisesRegex(RuntimeError, "recovery_released"):
            KMS.validate_dma_recovery(self.data.__getitem__)


class VTTests(unittest.TestCase):
    def setUp(self):
        self.data = dict(pre_vt=snapshot(100, 30, 1, 2), post_vt=snapshot(200, 1, 3, 4),
                         final_vt=snapshot(200, 12, 3, 4))

    def test_fresh_session_and_frames(self):
        result = KMS.validate_vt(self.data, True)
        self.assertEqual(result["primary_completed_after_resume"], [1, 12])

    def test_input_must_discover_devices_before_another_physical_event(self):
        def reply(**runtime):
            return {"success": True, "data": {"runtime": runtime}}
        devices = [{"identifier": "keyboard"}, {"identifier": "pointer"}]
        cases = dict(before_vt_inputs=reply(active=True, devices=devices),
                     after_vt_inputs=reply(active=True, devices=devices[::-1]),
                     paused_gesture=reply(provider="libinput", state="suspended",
                                          session_active=False, operational=False))
        self.assertEqual(KMS.validate_vt_inputs(cases.__getitem__), 2)
        cases["after_vt_inputs"]["data"]["runtime"]["devices"] = []
        with self.assertRaisesRegex(RuntimeError, "input devices missing"):
            KMS.validate_vt_inputs(cases.__getitem__)
        cases["paused_gesture"]["data"]["runtime"]["session_active"] = True
        with self.assertRaisesRegex(RuntimeError, "suspended input"):
            KMS.validate_vt_inputs(cases.__getitem__)

    def test_switch_without_new_session_or_generation_fails(self):
        for bad in (snapshot(100, 31, 3, 4), snapshot(200, 1, 3, 2), snapshot(200, 1, 1, 4)):
            self.data["post_vt"] = bad
            with self.assertRaises(RuntimeError):
                KMS.validate_vt(self.data, True)

    def test_still_picture_after_failed_handoff_is_insufficient(self):
        for index in (0, 1):
            for fault in ("queue_failures", "cancelled", "stale_events", "unmeasured"):
                self.data["post_vt"] = snapshot(200, 1, 3, 4)
                self.data["post_vt"]["presentation_timing"]["outputs"][index]["flips"][fault] = 1
                with self.assertRaisesRegex(RuntimeError, "incomplete frame delivery"):
                    KMS.validate_vt(self.data, True)

    def test_single_head_requires_new_completed_frames(self):
        data = dict(pre_vt=snapshot(100, 30, 1), post_vt=snapshot(200, 2, 2),
                    final_vt=snapshot(200, 2, 2))
        with self.assertRaisesRegex(RuntimeError, "no new frame"):
            KMS.validate_vt(data, False)


if __name__ == "__main__":
    unittest.main()
