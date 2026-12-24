import unittest
from types import SimpleNamespace
import probe

Role = SimpleNamespace(ENTRY=1, TEXT=2, PUSH_BUTTON=3, LIST_ITEM=4, DOCUMENT_TEXT=5,
                       LABEL=6, STATIC=7)


class Node:
    def __init__(self, name="", role=0, pid=0, children=(), action=None, focused=False):
        self.name, self.role, self.pid = name, role, pid
        self.children, self.action, self.focused = list(children), action, focused

    def clear_cache(self): pass
    def get_child_count(self): return len(self.children)
    def get_child_at_index(self, i): return self.children[i]
    def get_role(self): return self.role
    def get_name(self): return self.name
    def get_process_id(self): return self.pid
    def get_action_iface(self): return self if self.action else None
    def get_n_actions(self): return 2
    def get_action_name(self, i): return ("menu", "click")[i]
    def do_action(self, i): return i == 1 and self.action()
    def get_state_set(self): return self
    def contains(self, _): return self.focused


class Receipt:
    value = None

    def exists(self): return self.value is not None
    def read_text(self): return self.value

    def write_text(self, value):
        self.value = value
        return len(value)


class TestProbe(unittest.TestCase):
    def setUp(self):
        self.receipt = Receipt()
        self.title = probe.INITIAL
        self.button = Node(probe.CONTROL, Role.PUSH_BUTTON,
                           action=lambda: self.receipt.write_text("activated\n") > 0)
        self.target = Node(probe.TARGET, Role.LIST_ITEM, action=self.select_target)
        self.editor = Node(probe.EDITOR, Role.DOCUMENT_TEXT, focused=True)
        self.search = Node(probe.SEARCH, Role.ENTRY)
        self.gtk = Node(pid=101, children=[self.button])
        self.notes = Node(pid=102, children=[self.target, self.editor, self.search])
        self.desk = Node(children=[self.gtk, self.notes])
        self.atspi = SimpleNamespace(Role=Role, StateType=SimpleNamespace(FOCUSED=1),
                                     get_desktop=lambda _: self.desk)

    def select_target(self):
        self.title = probe.TARGET
        return True

    def run_probe(self):
        return probe.evaluate(self.atspi, 101, 102, self.receipt,
                              lambda title: self.title == title, 0)

    def test_working(self):
        self.assertEqual(self.run_probe(), "notes-named-controls-action-and-focus-observed")

    def test_unregistered(self):
        self.desk.children.pop()
        self.assertEqual(self.run_probe(), "notes-no-atspi-application-for-pid")

    def test_missing_controls(self):
        self.notes.children.remove(self.search)
        self.assertEqual(self.run_probe(), "notes-atspi-controls-missing")

    def test_action_unavailable(self):
        self.target.action = None
        self.assertEqual(self.run_probe(), "notes-result-not-actionable")

    def test_lost_focus(self):
        self.editor.focused = False
        self.assertEqual(self.run_probe(), "notes-result-selection-or-focus-not-observed")

    def test_title_must_change(self):
        self.target.action = lambda: True
        self.assertEqual(self.run_probe(), "notes-result-selection-or-focus-not-observed")

    def test_gtk_callback_must_run(self):
        self.button.action = lambda: True
        with self.assertRaisesRegex(probe.ProbeError, "gtk-positive-control-action-not-observed"):
            self.run_probe()

    def test_wrong_pid_does_not_satisfy_control(self):
        self.gtk.pid += 900
        with self.assertRaisesRegex(probe.ProbeError, "gtk-positive-control-not-found"):
            self.run_probe()

    def test_gtk_control_can_be_present_but_not_actionable(self):
        self.button.action = None
        with self.assertRaisesRegex(probe.ProbeError, "gtk-positive-control-not-actionable"):
            self.run_probe()

    def preview_lane(self, present, leaking=False):
        target = "Verified quartz cup"
        self.target.name = target
        self.search.focused = True
        decoy = Node("Prefix only quartz decoy", Role.PUSH_BUTTON)
        phase = Node("预览 · 正在核对…", Role.LABEL)
        root = Node(children=[self.search, self.target, decoy])
        exact = False
        opened = []

        def current():
            nonlocal exact
            if exact:
                exact = False
                if present:
                    root.children = [self.search, phase] + ([self.target] if leaking else [])
                    return root
            elif phase in root.children:
                root.children = [self.search, self.target]
            return root

        def send(*args):
            nonlocal exact
            if args == ("key", "e"):
                exact = True
                if not present:
                    root.children = [self.search, self.target]
            if args == ("key", "Down", "Return"):
                opened.append(target)

        def window(title):
            return title == (opened[-1] if opened else probe.INITIAL)

        outcome = probe.provisional_search(self.atspi, current, window, send, OSError)
        self.assertEqual(opened, [target])
        return outcome

    def test_observed_preview_and_final_open(self):
        self.assertEqual(self.preview_lane(present=True),
                         "notes-provisional-nonactionable-then-verified-open")

    def test_final_open_is_not_a_preview_pass(self):
        self.assertEqual(self.preview_lane(present=False),
                         "notes-verified-open-but-live-preview-not-observed")

    def test_preview_with_actionable_result_is_rejected(self):
        with self.assertRaisesRegex(probe.ProbeError, "provisional-preview-was-actionable"):
            self.preview_lane(present=True, leaking=True)

    def test_transport_failure_diagnostics_omit_exception_text(self):
        try:
            next(probe.children(SimpleNamespace()))
        except AttributeError as exc:
            payload = probe.failure_payload(exc)
        else:
            self.fail("expected the incomplete transport object to fail")
        self.assertEqual(payload["outcome"], "probe-transport-or-fixture-error")
        self.assertEqual(payload["error_type"], "AttributeError")
        self.assertEqual(len(payload["probe_stack"]), 1)
        self.assertRegex(payload["probe_stack"][0], r"^children:[0-9]+$")
        self.assertNotIn("SimpleNamespace", repr(payload))
        os_failure = probe.failure_payload(OSError(5, "private-path"))
        self.assertEqual(os_failure["error_code"], 5)
        self.assertNotIn("private-path", repr(os_failure))

    def test_stale_receipt(self):
        self.receipt.write_text("activated\n")
        with self.assertRaisesRegex(probe.ProbeError, "stale-positive-control-receipt"):
            self.run_probe()

    def test_notes_window_required(self):
        self.title = None
        with self.assertRaisesRegex(probe.ProbeError, "initial-notes-window-not-ready"):
            self.run_probe()

    def test_desktop_required(self):
        self.desk = None
        with self.assertRaisesRegex(probe.ProbeError, "desktop-unavailable"):
            self.run_probe()

    def test_ambiguous_result_is_not_activated(self):
        self.notes.children.append(self.target)
        with self.assertRaisesRegex(probe.ProbeError, "ambiguous-control"):
            self.run_probe()
        self.assertEqual(self.title, probe.INITIAL)

    def test_conflict_snapshot_retries_only_retired_atspi_object(self):
        class TransportError(Exception):
            def __init__(self, message, code=1, domain="atspi_error"):
                self.message, self.code, self.domain = message, code, domain

        path = "/org/a11y/atspi/accessible/0/202914184810805067776"
        stale = TransportError(path)
        unregistered = TransportError(f"Unknown object '{path}'")
        calls = iter((stale, unregistered, "fresh focused editor"))

        def check(_):
            value = next(calls)
            if isinstance(value, Exception):
                raise value
            return value

        self.assertIsNone(probe.conflict_tree_snapshot(lambda: self.notes, check, TransportError))
        self.assertIsNone(probe.conflict_tree_snapshot(lambda: self.notes, check, TransportError))
        self.assertEqual(probe.conflict_tree_snapshot(lambda: self.notes, check, TransportError),
                         "fresh focused editor")

        for error in (TransportError("bus disconnected"), TransportError(path, 2),
                      TransportError(path, domain="other_error"),
                      TransportError("Unknown object '/org/a11y/atspi/cache'"),
                      TransportError("Unknown object '/org/a11y/atspi/accessible/root'"),
                      TransportError(f"Unknown interface '{path}'")):
            def report():
                raise error

            with self.assertRaises(TransportError) as raised:
                probe.conflict_tree_snapshot(report, check, TransportError)
            self.assertIs(raised.exception, error)

    def test_bounded_tree(self):
        self.desk.children.extend([self.gtk] * 256)
        with self.assertRaisesRegex(probe.ProbeError, "invalid-node-count"):
            self.run_probe()

class TestClippedGap(unittest.TestCase):
    def run_fixture(self, old_hit=False, wheel=36, scale=1):
        title = probe.INITIAL
        scroll = 0
        titles = (probe.INITIAL, "JWM Keys target 00", "JWM Keys target 01",
                  "JWM Keys target 02")
        clock = 0.0
        clicks = []
        atspi = SimpleNamespace(Role=Role, CoordType=SimpleNamespace(SCREEN=1))

        def current():
            nodes = []
            for i, label in enumerate(titles):
                raw_y = 200 + i * 48 - scroll
                top = max(raw_y, 200)
                bottom = raw_y + 44
                if bottom <= top:
                    continue
                node = Node(label, Role.LIST_ITEM)
                rect = SimpleNamespace(x=8, y=top, width=220,
                                       height=(44 if old_hit else bottom-top)*scale)
                node.get_component_iface = lambda rect=rect: SimpleNamespace(
                    get_extents=lambda _: rect)
                nodes.append(node)
            return Node(children=nodes)

        def send(*argv):
            nonlocal title, scroll
            self.assertEqual(argv[0], "mousemove")
            self.assertEqual(argv[3], "click")
            y = int(argv[2])
            clicks.append((y, argv[4]))
            if argv[4] == "5":
                scroll += wheel
                return
            for i, label in reversed(list(enumerate(titles))):
                raw = 200 + i * 48 - scroll
                top = max(200, raw)
                if raw + 44 <= top:
                    continue
                bottom = top + 44 if old_hit else raw + 44
                if top <= y < bottom:
                    title = label
                    break

        def sleep(seconds):
            nonlocal clock
            clock += seconds

        from unittest.mock import patch
        with patch.object(probe.time, "monotonic", lambda: clock), patch.object(probe.time, "sleep", sleep):
            outcome = probe.clipped_gap(atspi, current, lambda expected: title == expected, send, OSError)
        self.assertEqual(clicks[:2], [(260, "1"), (260, "5")])
        self.assertEqual(clicks[2:], [(220, "1"), (210, "1"), (204, "1"), (220, "1")]
                         if wheel == 36 else
                         [(232, "1"), (222, "1"), (210, "1"), (232, "1")])
        return outcome

    def test_fixed_geometry_and_positive_controls(self):
        for wheel in (36, 72):
            with self.subTest(wheel=wheel):
                self.assertEqual(self.run_fixture(wheel=wheel), "notes-clipped-gap-preserves-editor-and-visible-rows-open")

    def test_old_geometry_rejected(self):
        for wheel in (36, 72):
            with self.subTest(wheel=wheel):
                with self.assertRaisesRegex(probe.ProbeError, "clipped-gap-opened-another-note"):
                    self.run_fixture(old_hit=True, wheel=wheel)

    def test_unobserved_wheel_rejected(self):
        for wheel in (0, 48, 108):
            with self.subTest(wheel=wheel):
                with self.assertRaisesRegex(probe.ProbeError, "clipped-gap-wheel-not-observed"):
                    self.run_fixture(wheel=wheel)

    def test_unexpected_geometry_rejected(self):
        with self.assertRaisesRegex(probe.ProbeError, "clipped-gap-unexpected-unscrolled-geometry"):
            self.run_fixture(scale=2)


class TestKeyboardReadiness(unittest.TestCase):
    def fixture(self, stall=False, missing_initial=False, no_action=False, wrong_focus=False):
        from unittest.mock import patch
        clock = 0.0
        title = probe.INITIAL
        actions = []
        editor = Node(probe.EDITOR, Role.DOCUMENT_TEXT, focused=True)
        search = Node(probe.SEARCH, Role.ENTRY)
        initial = Node(probe.INITIAL, Role.PUSH_BUTTON, action=lambda: True)
        targets = [Node(f"JWM Keys target {i:02}", Role.PUSH_BUTTON, action=lambda: True)
                   for i in (0, 1, 23)]
        phase = Node("预览 · 正在核对…", Role.LABEL)
        typed = False
        saw_filtered = False
        exposed_last = False
        atspi = SimpleNamespace(Role=Role, StateType=SimpleNamespace(FOCUSED=1))
        if no_action:
            targets[0].action = None

        def current():
            nonlocal saw_filtered
            rows = targets[:2]
            if typed and not stall and clock >= .3:
                saw_filtered = True
                if wrong_focus:
                    search.focused = False
            elif typed and clock >= .1 and not stall:
                rows = [phase]
            else:
                rows = ([] if missing_initial else [initial]) + rows
            if exposed_last:
                rows = [targets[2]]
            return Node(children=[editor, search, *rows])

        def focus(node):
            for n in [editor, search, initial, *targets]:
                n.focused = n is node

        def send(*argv):
            nonlocal typed, exposed_last, title
            actions.append(argv)
            if argv == ("type", "--", "JWM Keys"):
                typed = True
            elif argv == ("key", "ctrl+f"):
                focus(search)
            elif argv == ("key", "Down"):
                if saw_filtered:
                    focus(targets[1] if targets[0].focused else targets[0])
            elif argv == ("key", "Up"):
                if search.focused:
                    exposed_last = True
                    focus(targets[2])
                else:
                    focus(targets[0])
            elif argv == ("key", "Escape"):
                focus(editor)
            elif argv == ("key", "Return"):
                title = targets[2].name
                focus(editor)
            else:
                self.fail(f"unexpected key {argv!r}")

        def sleep(seconds):
            nonlocal clock
            clock += seconds

        with patch.object(probe.time, "monotonic", lambda: clock), patch.object(probe.time, "sleep", sleep):
            try:
                outcome = probe.keyboard_results(atspi, current, lambda expected: title == expected, send, OSError)
            except probe.ProbeError as error:
                outcome = str(error)
        return outcome, actions

    def test_filtered_generation_precedes_original_key_sequence(self):
        result, actions = self.fixture()
        self.assertEqual(result, "notes-keyboard-down-up-escape-reveal-and-enter-observed")
        self.assertEqual(actions, [("key", "ctrl+f"), ("type", "--", "JWM Keys"),
                                  ("key", "Down"), ("key", "Down"), ("key", "Up"),
                                  ("key", "Escape"), ("key", "ctrl+f"),
                                  ("key", "Up"), ("key", "Return")])

    def test_unchanged_unfiltered_tree_does_not_admit_key(self):
        result, actions = self.fixture(stall=True)
        self.assertEqual(result, "keyboard-filtered-results-not-ready")
        self.assertEqual(actions, [("key", "ctrl+f"), ("type", "--", "JWM Keys")])

    def test_missing_initial_button_rejected(self):
        result, actions = self.fixture(missing_initial=True)
        self.assertEqual(result, "keyboard-initial-result-not-actionable")
        self.assertEqual(actions, [("key", "ctrl+f")])

    def test_nonactionable_or_unfocused_filtered_tree_rejected(self):
        for kwargs in ({"no_action": True}, {"wrong_focus": True}):
            with self.subTest(**kwargs):
                result, actions = self.fixture(**kwargs)
                self.assertEqual(result, "keyboard-filtered-results-not-ready")
                self.assertEqual(actions, [("key", "ctrl+f"), ("type", "--", "JWM Keys")])


if __name__ == "__main__":
    unittest.main()
