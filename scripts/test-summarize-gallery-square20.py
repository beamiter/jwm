import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('summary', Path(__file__).with_name('summarize-gallery-square20.py'))
summary = importlib.util.module_from_spec(spec)
spec.loader.exec_module(summary)


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.revs = ['a' * 40, 'b' * 40]
        for variant in ('baseline', 'candidate'):
            (self.root / variant).write_bytes(variant.encode())
        for index, variant in enumerate(summary.ORDER, 1):
            p = self.root / f'session-{index}'
            p.mkdir()
            row = {'status': 'passed', 'source_revision': self.revs[variant == 'candidate'],
                   'binary_sha256': hashlib.sha256(variant.encode()).hexdigest(), 'physical_refresh_verified': False,
                   'fixture': {'kind': 'png-square20', 'dimensions': [3840, 2160], 'files': 72,
                               'expected_thumbnail': [192, 108], 'square_factor': 20},
                   'cases': summary.CASES, 'scope': 'warm files, fresh viewer process, key to all 24 first-page X11 window pixels',
                   'crop': {'size': [80, 94], 'straight_alpha_exact': True, 'icc_profile': 'sRGB', 'sha256': 'f' * 64},
                   'samples_ms': [3, 2, 1]}
            (p / 'report.json').write_text(json.dumps(row))

    def test_exact_pairs(self):
        result = summary.summarize(self.root, *self.revs)
        self.assertEqual(result['metrics']['baseline'], {'count': 6, 'p50_ms': 2, 'p95_nearest_rank_ms': 3})
        self.assertEqual(result['order'], list(summary.ORDER))

    def test_wrong_revision_dimensions_and_missing_pixel_cases_fail(self):
        target = self.root / 'session-2' / 'report.json'
        valid = json.loads(target.read_text())
        for variant in ({'source_revision': self.revs[0]}, {'fixture': {**valid['fixture'], 'square_factor': 10}},
                        {'cases': ['grid']}, {'crop': {**valid['crop'], 'straight_alpha_exact': False}},
                        {'samples_ms': [1,2,float('nan')]}, {'binary_sha256': '0' * 64},
                        {'physical_refresh_verified': True}, {'samples_ms': [1,2]}):
            with self.subTest(variant=variant):
                target.write_text(json.dumps({**valid, **variant}))
                with self.assertRaises(ValueError):
                    summary.summarize(self.root, *self.revs)

    def test_identical_binaries_fail(self):
        (self.root / 'candidate').write_bytes(b'baseline')
        with self.assertRaises(ValueError):
            summary.summarize(self.root, *self.revs)


if __name__ == '__main__':
    unittest.main()
