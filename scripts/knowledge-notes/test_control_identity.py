from types import SimpleNamespace as Obj
from unittest import TestCase
from native_notes_round_trip import (
    action_index, capture_status, collected_document_title, named, stable_observations,
)


class ControlIdentityTests(TestCase):
    atspi = Obj(StateType=Obj(SHOWING="showing", SENSITIVE="sensitive"))

    def node(self, role, *, showing=True, enabled=True, names=()):
        state = Obj(contains=lambda flag: {"showing": showing, "sensitive": enabled}[flag])
        action = Obj(get_n_actions=lambda: len(names), get_action_name=lambda i: names[i])
        return Obj(get_name=lambda: "视图", get_role=lambda: role, get_role_name=lambda: role,
                   get_state_set=lambda: state, get_action_iface=lambda: action)

    def pick(self, *nodes):
        return named(nodes, "视图", self.atspi, {"toggle"}, require_action=True)

    def test_mixed_restart_callback_does_not_shadow_video_result_receipt(self):
        # A nested def in an if-block binds in main's function scope. The
        # successful visible replacement refusal then writes into this dict.
        import symtable
        from pathlib import Path
        path = Path(__file__).with_name("native_notes_round_trip.py")
        symbols = symtable.symtable(path.read_text(encoding="utf-8"), str(path), "exec")
        main = symbols.lookup("main").get_namespace()
        receipt = main.lookup("receipt")
        self.assertTrue(receipt.is_assigned())
        self.assertFalse(receipt.is_namespace(), "Video result receipt must not bind a callback")

    def test_homonymous_wrapper_and_label_do_not_shadow_the_toggle(self):
        inner = self.node("toggle", names=("click",))
        outer = self.node("button", names=("activate",))
        self.assertIs(self.pick(outer, self.node("label"), inner), inner)

    def test_two_equivalent_visible_controls_still_fail(self):
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.pick(self.node("toggle", names=("click",)), self.node("toggle", names=("click",)))

    def test_hidden_disabled_and_non_actionable_do_not_match(self):
        self.assertIsNone(self.pick(self.node("toggle", showing=False, names=("click",)),
                                   self.node("toggle", enabled=False, names=("click",)),
                                   self.node("toggle")))

    def test_action_disambiguation(self):
        self.assertEqual(action_index(self.node("toggle", names=("activate", "click"))), 1)
        with self.assertRaisesRegex(RuntimeError, "ambiguous"):
            action_index(self.node("toggle", names=("click", "click")))


    def test_capture_status_excludes_unknown_labels_and_deduplicates(self):
        self.assertEqual(capture_status([
            "/private/path", "Mark A and B first", "Mark A and B first",
            "Select an embedded subtitle track before capturing the range",
        ]), ["markers-not-ready", "subtitles-not-selected"])


    def test_track_snapshot_skips_defunct_node_and_continues_with_sibling(self):
        def gone():
            raise ValueError("Object does not exist at path /fixture")
        stale = Obj(clear_cache=gone)
        valid = Obj(clear_cache=lambda: None, get_child_count=lambda: 0)
        parent = Obj(clear_cache=lambda: None, get_child_count=lambda: 3,
                     get_child_at_index=lambda index: (stale, valid, None)[index])
        result = list(stable_observations(parent, lambda _: "stable", (ValueError,)))
        self.assertEqual([(path, marker) for path, _, marker in result],
                         [((), "stable"), ((1,), "stable")])

    def test_track_snapshot_does_not_hide_unrelated_observation_errors(self):
        def unrelated():
            raise ValueError("caller disconnected")
        with self.assertRaisesRegex(ValueError, "caller disconnected"):
            list(stable_observations(Obj(clear_cache=unrelated), lambda _: None, (ValueError,)))


class CollectedDocumentTests(TestCase):
    atspi = Obj(Role=Obj(LIST_ITEM="row", LABEL="label"))
    basename = "Video research note.md"
    parent = "/isolated/fixture/notebook"

    def row(self, index, parent, *, visible=True, route_visible=True):
        title = object()
        return title, [
            ((index,), object(), ("row", "", visible)),
            ((index, 0, 0, 1), title, ("label", self.basename, visible)),
            ((index, 0, 1), object(), ("label", parent, visible and route_visible)),
        ]

    def pick(self, items):
        return collected_document_title(items, self.basename, self.parent, self.atspi)

    def test_exact_same_row_path_not_sidebar_or_other_basename(self):
        _, other = self.row(0, "/different")
        title, exact = self.row(1, self.parent)
        spoof = ((0, 1), object(), ("label", self.parent, False))
        sidebar = ((2,), object(), ("label", self.parent, True))
        self.assertIs(self.pick(other + [spoof, sidebar] + exact), title)

    def test_basename_without_its_own_visible_parent_does_not_match(self):
        _, row = self.row(0, self.parent, route_visible=False)
        unrelated = ((1,), object(), ("label", self.parent, True))
        self.assertIsNone(self.pick(row + [unrelated]))

    def test_two_visible_exact_rows_fail_instead_of_selecting_first(self):
        _, a = self.row(0, self.parent)
        _, b = self.row(1, self.parent)
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            self.pick(a + b)

    def test_hidden_exact_row_is_not_a_candidate(self):
        _, old = self.row(0, self.parent, visible=False)
        title, new = self.row(1, self.parent)
        self.assertIs(self.pick(old + new), title)

    def test_pre_input_receipt_uses_only_the_exact_matched_rows_state(self):
        _, other = self.row(0, "/different")
        title, exact = self.row(1, self.parent)
        other[0] = (other[0][0], other[0][1], (*other[0][2], True, True))
        exact[0] = (exact[0][0], exact[0][1], (*exact[0][2], False, True))
        receipt = {}
        self.assertIs(collected_document_title(other + exact, self.basename, self.parent,
                                               self.atspi, receipt=receipt), title)
        self.assertEqual(receipt, {"row_before_input": {"selected": False, "focused": True}})
        receipt = {}
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            collected_document_title(exact + self.row(2, self.parent)[1],
                                     self.basename, self.parent, self.atspi, receipt=receipt)
        self.assertEqual(receipt, {})
