from types import SimpleNamespace as Obj
from unittest import TestCase
from native_notes_round_trip import action_index, capture_status, named


class ControlIdentityTests(TestCase):
    atspi = Obj(StateType=Obj(SHOWING="showing", SENSITIVE="sensitive"))

    def node(self, role, *, showing=True, enabled=True, names=()):
        state = Obj(contains=lambda flag: {"showing": showing, "sensitive": enabled}[flag])
        action = Obj(get_n_actions=lambda: len(names), get_action_name=lambda i: names[i])
        return Obj(get_name=lambda: "视图", get_role=lambda: role, get_role_name=lambda: role,
                   get_state_set=lambda: state, get_action_iface=lambda: action)

    def pick(self, *nodes):
        return named(nodes, "视图", self.atspi, {"toggle"}, require_action=True)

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
