#!/usr/bin/env python3
"""Validate exact before/after native Picture gallery receipts, not scanout."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import statistics

ORDER = ('baseline', 'candidate', 'candidate', 'baseline')
CASES = ['grid', 'end-enter', 'filmstrip click', 'escape', 'source replacement', 'mirror', 'crop export']
SHA = re.compile(r'[0-9a-f]{64}\Z')
REV = re.compile(r'[0-9a-f]{40}\Z')


def summarize(root, baseline, candidate):
    if not REV.fullmatch(baseline) or not REV.fullmatch(candidate) or baseline == candidate:
        raise ValueError('Expected distinct exact revision hashes')
    revisions = dict(baseline=baseline, candidate=candidate)
    hashes = {variant: hashlib.sha256((root / variant).read_bytes()).hexdigest() for variant in revisions}
    if len(set(hashes.values())) != 2:
        raise ValueError('Expected different source binaries')
    rows = []
    measurements = {variant: [] for variant in revisions}
    for index, variant in enumerate(ORDER, 1):
        row = json.loads((root / f'session-{index}' / 'report.json').read_text())
        if not (row.get('status') == 'passed' and row.get('source_revision') == revisions[variant]
                and row.get('binary_sha256') == hashes[variant]
                and row.get('physical_refresh_verified') is False
                and row.get('fixture') == {'kind': 'png-square20', 'dimensions': [3840, 2160],
                                            'files': 72, 'expected_thumbnail': [192, 108], 'square_factor': 20}
                and row.get('cases') == CASES
                and row.get('scope') == 'warm files, fresh viewer process, key to all 24 first-page X11 window pixels'):
            raise ValueError(f'Wrong or incomplete gallery receipt {index}')
        crop = row.get('crop', {})
        if not (crop.get('size') == [80, 94] and crop.get('straight_alpha_exact') is True
                and isinstance(crop.get('icc_profile'), str) and crop['icc_profile'].lower().startswith('srgb')
                and isinstance(crop.get('sha256'), str) and SHA.fullmatch(crop['sha256'])):
            raise ValueError(f'Wrong or incomplete crop receipt {index}')
        samples = row.get('samples_ms', [])
        if len(samples) != 3 or any(type(value) not in (int, float) or not math.isfinite(value) or value <= 0 for value in samples):
            raise ValueError(f'Expected three positive finite observations in session {index}')
        measurements[variant].extend(samples)
        rows.append({'variant': variant, **row})
    metrics = {variant: {'count': len(values), 'p50_ms': statistics.median(values),
                         'p95_nearest_rank_ms': sorted(values)[math.ceil(.95 * len(values)) - 1]}
               for variant, values in measurements.items()}
    return {'revisions': revisions, 'binary_sha256': hashes, 'order': list(ORDER), 'sessions': rows,
            'metrics': metrics, 'scope': 'private X11, warm fixture files, correct first 24 visible color markers; not physical scanout'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('--baseline', required=True)
    parser.add_argument('--candidate', required=True)
    args = parser.parse_args()
    result = summarize(args.root, args.baseline, args.candidate)
    (args.root / 'summary.json').write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result))


if __name__ == '__main__':
    main()
