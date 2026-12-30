"""Contract checks for the native photo search empty-state witness."""
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import palette
import probe


class EmptyPhotoResult(unittest.TestCase):
    def setUp(self):
        self.paths = list(map(Path, ("first.jpg", "wanted.png", "other.png", "no-metadata.png")))
        self.roles = SimpleNamespace(PUSH_BUTTON=1, DIALOG=2)
        self.root = object()
        self.dialog = SimpleNamespace(get_description=lambda: "0 项匹配 · 已检查 4/4")

    def observe(self, nodes):
        with patch.object(probe, "named_many", return_value=nodes.copy()) as read:
            result = palette.empty_photo_result(self.root, self.paths, self.roles)
            read.assert_called_once_with(
                self.root, {**{path.name: {1} for path in self.paths}, "搜索图片": {2}},
                fresh=True,
            )
            return result

    def test_complete_empty(self):
        self.assertIs(self.observe({"搜索图片": self.dialog}), self.dialog)

    def test_missing_dialog_and_stale_result_refused(self):
        self.assertIsNone(self.observe({}))
        for path in self.paths:
            self.assertIsNone(self.observe({"搜索图片": self.dialog, path.name: object()}))

    def test_partial_nonzero_or_unavailable_result_refused(self):
        for status in ("0 项匹配 · 已检查 3/4", "1 项匹配 · 已检查 4/4",
                       "0 项匹配 · 已检查 4/4 · 1 项无法读取"):
            self.assertIsNone(self.observe({"搜索图片": SimpleNamespace(get_description=lambda: status)}))

    def test_retired_tree_is_not_an_empty_result(self):
        with patch.object(probe, "named_many", side_effect=probe.TreeTransition("retired")):
            with self.assertRaises(probe.TreeTransition):
                palette.empty_photo_result(self.root, self.paths, self.roles)


if __name__ == "__main__":
    unittest.main()
