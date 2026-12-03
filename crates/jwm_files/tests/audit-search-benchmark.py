#!/usr/bin/env python3
"""Audit a complete, extracted native search-benchmark artifact, read-only.

For each claimed successful row in trials.jsonl, verify its manifest binding
with the existing summarize-search-trials.py validator, receipt SHA256 and
embedded fields, every PNG/accessibility-tree SHA256, captured-clock arithmetic,
in-task input count, native open flow, and the text handler's actual content.
Do not follow the old runner's absolute paths: evidence is located inside the
extracted artifact. Output must be a NEW directory; a directory inside the
artifact is allowed and is excluded from the input scan.

Timing v3 is the current native-flow method: Nemo/Nautilus open when both paths
are visible, then verify native completion and the complete result set after
the open endpoint, under a separate recorded timeout. JWM's bounded result-page
completion precedes the direct open, and the original search surface is checked
afterward. Historical JWM reveal/open receipts keep their original audit.
Timing v1/v2 remain diagnostic_only:
v1 wrote artifacts during timing and used JWM copy-path opening; v2 additionally
waited for full native completion before opening streaming search results.
This script never pools methods or replaces the validator's sample-count,
error-rate or percentile calculations.

Use --ocr to additionally run local Tesseract English OCR on each unique PNG.
The first frame must contain alpha or beta, the both-results frame both, and
the opened frame its complete manifest payload (alpha-proof-4701 or
beta-proof-7193). If whole-frame OCR misses a Nautilus or Nemo result path, try
row-bounded crops from its original PNG using the verified accessibility
geometry. Each required crop must yield the complete expected directory.
Raw OCR text, processed crops and their provenance are preserved. An OCR miss means
needs_manual_review, never an application failure; inspect the original PNG.
OCR is a post-hoc evidence check, not physical monitor presentation timing or
proof that every path was unclipped. Without --ocr, visual review is explicitly
not_performed even when structural checks pass. No GUI or network is used.

Requires Python 3.9+ and the adjacent summarize-search-trials.py. With --ocr,
Tesseract and its eng trained data are needed, plus Pillow for cropped
retries. All native records and their
available capture chains are checked; successful observations additionally need
all three endpoints and a verified open. Other outcomes retain their original
classification. Warmups are checked but excluded from successful-observation
counts. The nearest run index identifies the source phase: pilot and runs
planning fewer than 30 samples are diagnostic and never increase formal counts.
Formal counts require both the formal source phase and current timing v3.
All successful pilot/legacy/formal frames may receive OCR; phase and timing
method remain separate in the report.
No original receipt, screenshot, outcome or summary is modified.

Exit codes: 0 = v3 structural checks passed (and OCR supported, if requested);
1 = inconsistent/missing evidence or malformed input; 2 = diagnostic v1/v2 or
manual visual review needed; 3 = zero reported successful formal v3 observations;
4 = invocation/output error. Zero observations can never produce a pass.

Examples:
  python3 audit-search-benchmark.py /tmp/extracted-artifact
  python3 audit-search-benchmark.py /tmp/extracted-artifact \\
    --output /tmp/independent-audit --ocr --workers 2
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
import hashlib
import importlib.util
from io import BytesIO
import json
import math
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import time


TIMING_V1 = 'xtest-to-atspi-visible-and-x11-capture-v1'
TIMING_V2 = 'xtest-to-atspi-visible-and-x11-capture-v2'
TIMING_V3 = 'xtest-to-atspi-visible-and-x11-capture-v3'
NATIVE_TIMING_METHODS = (TIMING_V2, TIMING_V3)
DIAGNOSTIC_TIMING_METHODS = (TIMING_V1, TIMING_V2)
DIRECT_OPEN = 'native-result-open'
REVEAL_OPEN = 'native-reveal-then-open'
OPEN_FLOWS = {'JWM Files': (DIRECT_OPEN, REVEAL_OPEN), 'Nemo': (DIRECT_OPEN,),
              'Nautilus': (DIRECT_OPEN,)}
SEARCH_TITLE = 'JWM Files · 查找子目录文件名'
RESET_QUERY = 'jwm-benchmark-absent-reset'
ACTION_EVENTS = ('xtest-action', 'launch-controlled-viewer')
METRIC_FRAMES = (('first_correct_ms', 'first'), ('both_correct_ms', 'both'),
                 ('verified_open_ms', 'opened'))
RESULT_FRAME_KINDS = ('first', 'both', 'first-and-both')


class AuditArgumentParser(argparse.ArgumentParser):
    def error(self, message):
        self.print_usage(sys.stderr)
        raise ValueError(message)


def file_sha(path):
    value = hashlib.sha256()
    with Path(path).open('rb') as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b''):
            value.update(block)
    return value.hexdigest()


def write_json(path, data):
    Path(path).write_text(json.dumps(data, ensure_ascii=False, indent=2,
                                    allow_nan=False) + '\n', encoding='utf-8')


def integer(value):
    return type(value) is int and value >= 0


def digest_string(value):
    return isinstance(value, str) and re.fullmatch('[0-9a-f]{64}', value) is not None


def parse_json(text):
    def nonfinite(value):
        raise ValueError('non-finite JSON number: ' + value)
    return json.loads(text, parse_constant=nonfinite)


def load_validator():
    path = Path(__file__).resolve().with_name('summarize-search-trials.py')
    specification = importlib.util.spec_from_file_location('search_receipt_validator', path)
    module = importlib.util.module_from_spec(specification)
    previous = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        specification.loader.exec_module(module)
    finally:
        sys.dont_write_bytecode = previous
    return module, path


def find_manifests(root, input_errors, output):
    manifests = {}
    for path in sorted(root.rglob('manifest.json')):
        if path.resolve().is_relative_to(output):
            continue
        try:
            if not path.resolve().is_relative_to(root):
                raise ValueError('manifest escapes the artifact root')
            value = parse_json(path.read_text(encoding='utf-8'))
            if isinstance(value, dict) and value.get('schema') == 'jwm-search-task-fixture-1':
                manifests.setdefault(file_sha(path), (value, path))
        except (OSError, ValueError, UnicodeError) as error:
            input_errors.append({'path': str(path.relative_to(root)), 'error': str(error)})
    return manifests


def source_phase(directory, root, cache):
    if directory in cache:
        return cache[directory]
    phase = {'source_phase': 'unclassified', 'phase_reason': 'no containing run index found'}
    current = directory
    while current.is_relative_to(root):
        path = current / 'index.json'
        if path.is_file():
            if not path.resolve().is_relative_to(root):
                raise ValueError('run index escapes the artifact root')
            value = parse_json(path.read_text(encoding='utf-8'))
            if isinstance(value, dict) and value.get('schema') == 'jwm-search-comparison-1':
                count = value.get('planned_samples_per_state')
                is_pilot = 'pilot' in directory.relative_to(root).parts or (current / 'gate.json').is_file()
                phase = {'source_phase': 'pilot' if is_pilot else
                         ('formal' if type(count) is int and count >= 30 else 'diagnostic'),
                         'source_run_id': value.get('run_id'), 'planned_samples_per_state': count,
                         'source_index': str(path.relative_to(root)), 'source_index_sha256': file_sha(path)}
                break
        if current == root:
            break
        current = current.parent
    cache[directory] = phase
    return phase


def validate_original_row(report, row, directory, manifests, validator):
    match = manifests.get(row.get('manifest_sha256'))
    if match is None:
        problem(report, 'bound-manifest-missing', row.get('manifest_sha256'))
        return
    manifest, path = match
    report['manifest_sha256'] = row['manifest_sha256']
    try:
        # Reuse the validator's required cohort fields and types as well as its
        # task evaluation. A single-row summary does not grant the >=30-sample
        # qualification; the complete cohort summary remains responsible for it.
        validator.summarize(manifest, [row], manifest_sha256=row['manifest_sha256'],
                            evidence_root=directory.resolve(),
                            require_comparative=row.get('timing_method') == TIMING_V3)
        targets = validator.reference(manifest)
        if manifest.get('file_count') != row.get('corpus_file_count'):
            raise ValueError('row corpus_file_count does not match its bound manifest')
        result = validator.evaluate(row, manifest, targets)
        report['canonical_validator_result'] = result
        expected = 'passed' if report['claimed_success'] else row.get('outcome')
        if result != expected:
            raise ValueError('canonical validator result is ' + str(result))
        if report['claimed_success']:
            report['expected_content'] = manifest['target_paths'][row['expected_target']]['content']
            if row.get('app') in ('Nautilus', 'Nemo'):
                report['expected_result_paths'] = sorted(targets)
            config_path = contained_file(directory, 'worker-config.json')
            config = parse_json(config_path.read_text(encoding='utf-8'))
            scope = config.get('scope_root')
            if not isinstance(scope, str) or not Path(scope).is_absolute():
                raise ValueError('worker-config.json is missing the original absolute scope_root')
            report['declared_scope_root'] = scope
            report['worker_config_sha256'] = file_sha(config_path)
    except (OSError, ValueError, KeyError, TypeError) as error:
        problem(report, 'canonical-receipt-validation-failed', str(error))


def problem(report, code, detail):
    report['evidence_errors'].append({'code': code, 'detail': detail})


def contained_file(directory, name):
    if not isinstance(name, str) or not name or Path(name).is_absolute():
        raise ValueError('reference must be a nonempty relative path')
    if any(part in ('', '.', '..') for part in name.split('/')):
        raise ValueError('reference includes an unsafe path component')
    resolved = (directory / name).resolve(strict=True)
    if not resolved.is_relative_to(directory.resolve()) or not resolved.is_file():
        raise ValueError('reference leaves its state directory or is not a file')
    return resolved


def checked_file(report, directory, name, expected, label):
    try:
        path = contained_file(directory, name)
        actual = file_sha(path)
        if not digest_string(expected) or actual != expected:
            problem(report, label + '-hash-mismatch',
                    {'path': name, 'expected_sha256': expected, 'actual_sha256': actual})
            return None
        return path
    except (OSError, ValueError) as error:
        problem(report, label + '-missing-or-invalid', {'path': name, 'reason': str(error)})
        return None


def read_json(report, path, label):
    try:
        value = parse_json(path.read_text(encoding='utf-8'))
        if not isinstance(value, dict):
            raise ValueError('expected an object')
        return value
    except (OSError, ValueError, UnicodeError) as error:
        problem(report, label + '-invalid-json', str(error))
        return None


def png_dimensions(path):
    with path.open('rb') as stream:
        header = stream.read(24)
    if len(header) != 24 or header[:8] != b'\x89PNG\r\n\x1a\n' or header[12:16] != b'IHDR':
        raise ValueError('file is not a PNG with an IHDR header')
    width, height = struct.unpack('>II', header[16:24])
    if not width or not height:
        raise ValueError('zero PNG dimension')
    return width, height


def frame_kind(screenshot, trial):
    if not isinstance(screenshot, str):
        return None
    name = Path(screenshot).name
    for kind in ('first-and-both', 'first', 'both', 'opened', 'complete-results', 'failure', 'ambiguous'):
        if name == trial + '-' + kind + '.png':
            return kind
    return None


def load_viewer_events(directory, cache):
    if directory not in cache:
        source = directory / 'viewer-events.jsonl'
        events, errors = [], []
        try:
            for line_no, line in enumerate(source.read_text(encoding='utf-8').splitlines(), 1):
                if line.strip():
                    try:
                        events.append(parse_json(line))
                    except ValueError as error:
                        errors.append(f'line {line_no}: {error}')
        except OSError as error:
            errors.append(str(error))
        cache[directory] = (events, errors)
    return cache[directory]


def visible_strings(tree):
    return [node.get(key) for node in tree.get('nodes', [])
            if isinstance(node, dict) and node.get('showing')
            for key in ('name', 'text', 'description') if isinstance(node.get(key), str)]


def audit_jwm_result_geometry(report, row, events, trees):
    """Rebuild result geometry and the actual selection point from raw evidence.

    A readable later PNG does not make a pre-layout 4x4 accessibility row a
    valid input target. Do not trust a driver's geometry-ready declaration.
    """
    targets = set(row.get('result_paths', []))
    captures = [event for event in events if event.get('event') == 'evidence-capture'
                and frame_kind(event.get('screenshot'), str(row.get('trial', '')))
                in ('first', 'both', 'first-and-both')]
    both_rows, both_capture, both_tree_ns, both_size = {}, None, None, (None, None)
    observations = []

    def bounds(node, width, height):
        box = node.get('bounds')
        if not isinstance(box, list) or len(box) != 4 or not all(integer(v) for v in box):
            return None
        x, y, w, h = box
        return box if w > 4 and h > 4 and x + w <= width and y + h <= height else None

    def contains(outer, inner):
        return (outer[0] <= inner[0] and outer[1] <= inner[1]
                and inner[0] + inner[2] <= outer[0] + outer[2]
                and inner[1] + inner[3] <= outer[1] + outer[3])

    def inspect_tree(tree, name, kind, width, height):
        nodes = tree.get('nodes', [])
        by_id = {node.get('id'): node for node in nodes if isinstance(node, dict)}
        if not integer(width) or not integer(height):
            problem(report, 'jwm-result-frame-size-invalid', name)
            return {}
        rows = {}
        for target in targets:
            labels = [node for node in nodes if isinstance(node, dict)
                      and node.get('role') == 'label' and node.get('showing')
                      and target in (node.get('name'), node.get('text'))]
            if not labels and kind == 'first':
                continue
            if len(labels) != 1:
                if kind != 'first':
                    problem(report, 'jwm-result-path-label-missing-or-ambiguous',
                            {'screenshot': name, 'target': target, 'count': len(labels)})
                continue
            label = labels[0]
            ancestor, visited = label, set()
            while ancestor.get('role') != 'list item':
                identity = ancestor.get('parent')
                if identity in visited or identity not in by_id:
                    ancestor = {}
                    break
                visited.add(identity)
                ancestor = by_id[identity]
            label_box, row_box = bounds(label, width, height), bounds(ancestor, width, height)
            rows[target] = {'row_id': ancestor.get('id'), 'row_bounds': row_box,
                            'path_label_id': label.get('id'), 'path_label_bounds': label_box,
                            'raw_row_bounds': ancestor.get('bounds'), 'raw_path_label_bounds': label.get('bounds')}
            valid = bool(label.get('visible') and ancestor.get('showing') and ancestor.get('visible')
                         and row_box is not None and label_box is not None and contains(row_box, label_box))
            rows[target]['allocated_and_visible'] = valid
            if not valid and kind != 'first':
                problem(report, 'jwm-result-geometry-unallocated-or-invalid',
                        {'screenshot': name, 'target': target, **rows[target]})
        boxes = [(target, item['row_bounds']) for target, item in rows.items() if item['allocated_and_visible']]
        for index, (target, a) in enumerate(boxes):
            for other, b in boxes[index + 1:]:
                if max(a[0], b[0]) < min(a[0] + a[2], b[0] + b[2]) \
                        and max(a[1], b[1]) < min(a[1] + a[3], b[1] + b[3]):
                    problem(report, 'jwm-result-rows-overlap',
                            {'screenshot': name, 'targets': [target, other]})
        if not boxes:
            problem(report, 'jwm-result-frame-has-no-valid-target-label', name)
        return rows

    for capture in captures:
        name = capture.get('screenshot')
        tree = trees.get(name, {})
        kind = frame_kind(name, str(row.get('trial', '')))
        width, height = capture.get('width'), capture.get('height')
        rows = inspect_tree(tree, name, kind, width, height)
        observations.append({'screenshot': name, 'kind': kind, 'rows': rows})
        if kind in ('both', 'first-and-both'):
            both_rows, both_capture = rows, capture.get('captured_monotonic_ns')
            both_tree_ns, both_size = tree.get('monotonic_ns'), (width, height)
    # A later completion observation can change geometry before selection.
    # Its complete tree is covered by the original receipt/trace SHA256. Check
    # that tree independently; a ready flag or an asserted hit-test is not proof.
    bases = [event for event in events if event.get('event') == 'result-selection-basis']
    selection_rows, selection_ns = both_rows, both_capture
    selection_basis = {'source': 'saved-both-frame (legacy trace without selection basis)',
                       'rows': both_rows}
    if bases:
        basis = bases[0]
        tree = basis.get('observed_tree')
        tree_ns = tree.get('monotonic_ns') if isinstance(tree, dict) else None
        basis_ns = basis.get('monotonic_ns')
        if len(bases) != 1 or not isinstance(tree, dict) \
                or not all(integer(value) for value in (both_capture, both_tree_ns, tree_ns, basis_ns)) \
                or not both_tree_ns <= tree_ns <= basis_ns or both_capture > basis_ns \
                or not isinstance(basis.get('result_paths'), list) \
                or Counter(basis.get('result_paths', [])) != Counter(row.get('result_paths', [])):
            problem(report, 'jwm-result-selection-basis-invalid',
                    {'count': len(bases), 'both_capture_ns': both_capture,
                     'both_tree_ns': both_tree_ns, 'basis_tree_ns': tree_ns, 'basis_event_ns': basis_ns})
        selection_rows = inspect_tree(tree if isinstance(tree, dict) else {},
                                      'result-selection-basis.observed_tree', 'selection-basis', *both_size)
        selection_ns = basis_ns
        selection_basis = {'source': 'SHA-verified trace result-selection-basis.observed_tree',
                           'tree_monotonic_ns': tree_ns, 'event_monotonic_ns': basis_ns,
                           'rows': selection_rows}
    clicks = [event for event in events if event.get('event') == 'xtest-action'
              and event.get('action') == 'select the instructed duplicate by its visible path']
    point, hit = None, []
    if len(clicks) == 1:
        argv = clicks[0].get('argv', [])
        if isinstance(argv, list) and len(argv) == 5 and argv[0] == 'mousemove' and argv[3:] == ['click', '1']:
            try:
                point = [int(argv[1]), int(argv[2])]
            except (TypeError, ValueError):
                pass
        if point is not None:
            for target, item in selection_rows.items():
                b = item['row_bounds']
                if b and b[0] <= point[0] < b[0] + b[2] and b[1] <= point[1] < b[1] + b[3]:
                    hit.append(target)
    if len(clicks) != 1 or point is None or hit != [row.get('expected_target')] \
            or not integer(selection_ns) or not integer(clicks[0].get('monotonic_ns')) \
            or clicks[0]['monotonic_ns'] < selection_ns:
        problem(report, 'jwm-result-click-not-bound-to-unique-target',
                {'click_count': len(clicks), 'point': point, 'hit_targets': hit,
                 'expected_target': row.get('expected_target')})
    report['jwm_result_geometry'] = {'frames': observations, 'selection_basis': selection_basis,
                                      'selection_point': point, 'hit_targets': hit,
                                      'basis': 'SHA-verified saved UI trees and original XTEST argv; no ready flag trusted'}


def audit_post_validation(report, row, events, completed, trees):
    """Reconstruct v3 streaming-result validation on its independent clock."""
    stop = report['monotonic_stop_ns']
    starts = [event for event in events if event.get('event') == 'post-validation-started']
    finishes = [event for event in events if event.get('event') == 'post-validation-finished']
    if len(starts) != 1 or len(finishes) != 1:
        problem(report, 'post-validation-clock-missing-or-ambiguous',
                {'starts': len(starts), 'finishes': len(finishes)})
        return
    first, last = starts[0], finishes[0]
    start, end = first.get('monotonic_ns'), last.get('monotonic_ns')
    if not integer(start) or not integer(end) or not stop < start <= end:
        problem(report, 'post-validation-clock-order-invalid', {'open': stop, 'start': start, 'end': end})
        return
    elapsed = (end - start) / 1e6
    timeout = row.get('post_validation_timeout_ms')
    duration = row.get('post_validation_ms')
    report['post_validation_clock'] = {'start_ns': start, 'end_ns': end,
                                        'reconstructed_ms': elapsed, 'recorded_ms': duration,
                                        'independent_timeout_ms': timeout}
    if first.get('outside_task_clock') is not True or last.get('outside_task_clock') is not True \
            or row.get('post_validation_started_ns') != start or row.get('post_validation_finished_ns') != end \
            or first.get('timeout_ms') != timeout or type(timeout) not in (int, float) \
            or not math.isfinite(timeout) or not 0 < timeout or elapsed > timeout \
            or type(duration) not in (int, float) or not math.isfinite(duration) \
            or not math.isclose(duration, elapsed, rel_tol=0, abs_tol=0.000001) \
            or last.get('post_validation_ms') != duration:
        problem(report, 'post-validation-clock-or-timeout-mismatch', report['post_validation_clock'])
    if row.get('post_validation_stage') != 'completed' or last.get('stage') != 'completed':
        problem(report, 'successful-row-has-incomplete-post-validation',
                {'row': row.get('post_validation_stage'), 'event': last.get('stage')})
    if len(completed) != 1 or completed[0].get('stage') != 'after-verified-open' \
            or completed[0].get('outside_task_clock') is not True \
            or not integer(completed[0].get('monotonic_ns')) \
            or not start <= completed[0]['monotonic_ns'] <= end:
        problem(report, 'v3-completion-not-on-post-validation-clock', completed)
    ready = [event for event in events if event.get('event') == 'visible-results-ready-for-open']
    if len(ready) != 1 or ready[0].get('completion_was_not_required_to_open') is not True \
            or not integer(ready[0].get('monotonic_ns')) \
            or not report['monotonic_start_ns'] <= ready[0]['monotonic_ns'] <= stop \
            or Counter(ready[0].get('result_paths', [])) != Counter(row.get('result_paths', [])):
        problem(report, 'v3-visible-results-open-policy-evidence-invalid', ready)
    full = [event for event in events if event.get('event') == 'complete-native-result-paths']
    if len(full) != 1 or full[0].get('outside_task_clock') is not True \
            or not integer(full[0].get('monotonic_ns')) or not start <= full[0]['monotonic_ns'] <= end \
            or Counter(full[0].get('result_paths', [])) != Counter(row.get('result_paths', [])):
        problem(report, 'v3-final-native-result-set-mismatch', full)
    else:
        tree = full[0].get('observed_tree')
        if not isinstance(tree, dict) or not isinstance(tree.get('nodes'), list) \
                or not integer(tree.get('monotonic_ns')) or not start <= tree['monotonic_ns'] <= full[0]['monotonic_ns']:
            problem(report, 'v3-final-result-tree-missing-or-invalid', 'complete set must retain its observed UI tree')
    captures = [event for event in events if event.get('event') == 'evidence-capture'
                and frame_kind(event.get('screenshot'), str(row.get('trial', ''))) == 'complete-results']
    if len(captures) != 1 or captures[0].get('during_task_clock') is not False \
            or not integer(captures[0].get('captured_monotonic_ns')) \
            or not start <= captures[0]['captured_monotonic_ns'] <= end:
        problem(report, 'v3-final-result-frame-missing-or-invalid', len(captures))
    if len(full) == 1 and len(captures) == 1 \
            and full[0].get('observed_tree') != trees.get(captures[0].get('screenshot')):
        problem(report, 'v3-final-result-tree-chain-mismatch',
                'the complete-set observation must equal the SHA-verified tree paired with its screenshot')
    post_actions = [event for event in events if event.get('event') == 'xtest-action'
                    and integer(event.get('monotonic_ns')) and start <= event['monotonic_ns'] <= end]
    if row.get('post_validation_actions') != len(post_actions) \
            or last.get('post_validation_actions') != len(post_actions):
        problem(report, 'v3-post-validation-action-count-mismatch', len(post_actions))
    copied = [event for event in events if event.get('event') == 'application-result-clipboard']
    if len(copied) != 1 or not integer(copied[0].get('monotonic_ns')) \
            or not start <= copied[0]['monotonic_ns'] <= end:
        problem(report, 'v3-complete-clipboard-outside-post-validation-clock', copied)


def jwm_search_state(tree, query, paths, selected_path):
    if not isinstance(tree, dict) or tree.get('title') != SEARCH_TITLE or not isinstance(paths, list):
        return False
    nodes = tree.get('nodes', [])
    if not isinstance(nodes, list):
        return False
    if sum(node.get('showing') is True and node.get('editable') is True and node.get('text') == query
           for node in nodes if isinstance(node, dict)) != 1:
        return False
    status = f'第 1–{len(paths)} 项 · 已到最后一页' if paths else '没有匹配的文件名。'
    if status not in visible_strings(tree):
        return False
    by_id = {node.get('id'): node for node in nodes if isinstance(node, dict)}
    observed_paths, selected = [], []
    for node in by_id.values():
        name = node.get('text') or node.get('name', '')
        if not (node.get('role') == 'label' and node.get('showing')
                and isinstance(name, str) and '/' in name and name.endswith('.txt')):
            continue
        parent = node
        visited = set()
        while parent.get('role') != 'list item':
            identity = parent.get('parent')
            if identity in visited or identity not in by_id:
                break
            visited.add(identity)
            parent = by_id[identity]
        if parent.get('role') == 'list item' and parent.get('showing'):
            observed_paths.append(name)
            if parent.get('selected'):
                selected.append(name)
    return observed_paths == paths and (selected_path is None or selected == [selected_path])


def audit_jwm_direct_open(report, row, events, task_actions, start, stop):
    def one_event(name):
        matches = [event for event in events if event.get('event') == name]
        return matches[0] if len(matches) == 1 else {}

    basis = one_event('result-selection-basis').get('observed_tree', {})
    retained = one_event('native-search-retained-after-open')
    restored = retained.get('observed_tree', {})
    validation_start_ns = retained.get('validation_started_ns')
    restored_ns, retained_ns = restored.get('monotonic_ns'), retained.get('monotonic_ns')
    xid = basis.get('window')
    paths, query = row.get('result_paths'), row.get('query')
    timeout_ms = row.get('post_validation_timeout_ms')
    if len(task_actions) != 5 or task_actions[-2].get('action') != 'select the instructed duplicate by its visible path':
        problem(report, 'jwm-direct-open-action-sequence-invalid', task_actions)
    if not (isinstance(xid, str) and xid.isdecimal() and restored.get('window') == xid
            and retained.get('outside_task_clock') is True and restored.get('during_task_clock') is False
            and all(integer(value) for value in (validation_start_ns, restored_ns, retained_ns))
            and stop < validation_start_ns <= restored_ns <= retained_ns
            and type(timeout_ms) in (int, float) and (retained_ns - validation_start_ns) / 1e6 <= timeout_ms
            and jwm_search_state(basis, query, paths, None)
            and jwm_search_state(restored, query, paths, row.get('expected_target'))):
        problem(report, 'jwm-search-state-after-open-invalid', xid)
    if row.get('surface') == 'reused':
        previous = one_event('previous-query-input-observed').get('observed_tree', {})
        reset = one_event('reset-query-cleared-results').get('native_empty_state', {})
        previous_ns, reset_ns = previous.get('monotonic_ns'), reset.get('monotonic_ns')
        if not (xid and previous.get('window') == reset.get('window') == xid
                and integer(previous_ns) and integer(reset_ns) and previous_ns < reset_ns < start
                and jwm_search_state(previous, query, paths, None)
                and jwm_search_state(reset, RESET_QUERY, [], None)):
            problem(report, 'jwm-reused-search-state-invalid', xid)


def audit_native_flow(report, row, events, observation, trees):
    start, stop = report.get('monotonic_start_ns'), report.get('monotonic_stop_ns')
    if not integer(start) or not integer(stop):
        return
    visible = [event for event in events if event.get('event') == 'visible-result-paths']
    if len(visible) != 1 or not isinstance(visible[0].get('result_paths'), list) \
            or Counter(visible[0]['result_paths']) != Counter(row.get('result_paths', [])):
        problem(report, 'visible-result-set-mismatch', visible)
    completed = [event for event in events if event.get('event') == 'native-search-complete']
    if row.get('timing_method') == TIMING_V3 and row.get('app') != 'JWM Files':
        audit_post_validation(report, row, events, completed, trees)
    elif len(completed) != 1 or not integer(completed[0].get('monotonic_ns')) \
            or not start <= completed[0]['monotonic_ns'] <= stop:
        problem(report, 'native-completion-event-missing-or-invalid', completed)
    if any(event.get('event') == 'launch-controlled-viewer' for event in events
           if integer(event.get('monotonic_ns')) and start <= event['monotonic_ns'] <= stop):
        problem(report, 'native-flow-used-driver-viewer-launch', 'native flow must open through the file manager')
    task_actions = [event for event in events if event.get('event') == 'xtest-action'
                    and integer(event.get('monotonic_ns')) and start <= event['monotonic_ns'] <= stop]
    if not task_actions or task_actions[-1].get('argv', [])[-1:] != ['Return']:
        problem(report, 'native-open-return-missing', 'last in-task input must open the selected native item')
    if row.get('app') == 'JWM Files':
        if row.get('timing_method') == TIMING_V3:
            audit_jwm_result_geometry(report, row, events, trees)
        if row.get('open_flow') == DIRECT_OPEN:
            audit_jwm_direct_open(report, row, events, task_actions, start, stop)
            return
        if row.get('surface') == 'reused':
            problem(report, 'unsupported-reused-reveal-success',
                    'native reveal closes JWM search, so this flow cannot reuse the same search surface')
        reveals = [event for event in events if event.get('event') == 'native-reveal-selection']
        if len(reveals) != 1:
            problem(report, 'native-reveal-selection-missing-or-ambiguous', len(reveals))
            return
        reveal = reveals[0]
        selected = reveal.get('selected_row', {})
        node = selected.get('node', {}) if isinstance(selected, dict) else {}
        tree = reveal.get('observed_tree', {})
        nodes = tree.get('nodes', []) if isinstance(tree, dict) else []
        identity = node.get('id')
        actual_parent = str(Path(observation.get('opened_path', '')).parent)
        wanted_title = 'JWM Files · ' + actual_parent
        valid = (reveal.get('search_surface_closed') is True
                 and reveal.get('observed_relative_path') == row.get('opened_path')
                 and reveal.get('observed_parent_title') == wanted_title
                 and isinstance(tree, dict) and tree.get('title') == wanted_title
                 and node.get('selected') is True and node.get('showing') is True
                 and integer(identity) and identity < len(nodes) and nodes[identity] == node
                 and integer(tree.get('monotonic_ns')) and integer(reveal.get('monotonic_ns'))
                 and start <= tree['monotonic_ns'] <= reveal['monotonic_ns'] <= stop)
        if not valid:
            problem(report, 'native-reveal-ui-selection-invalid',
                    {'observed_relative_path': reveal.get('observed_relative_path'),
                     'observed_parent_title': reveal.get('observed_parent_title'),
                     'selected_node_id': identity, 'selected': node.get('selected'),
                     'observed_tree_present': bool(tree)})
        if task_actions and integer(reveal.get('monotonic_ns')) \
                and task_actions[-1]['monotonic_ns'] <= reveal['monotonic_ns']:
            problem(report, 'native-open-preceded-selection-proof', 'Return must follow the verified native selection')
        filename = Path(str(row.get('opened_path', ''))).name
        # Check the selected node's own subtree, not another filename elsewhere
        # in the same directory. Node identifiers come from the retained tree.
        descendants, pending, visited = [], [identity], set()
        while pending:
            index = pending.pop()
            if not integer(index) or index in visited or index >= len(nodes):
                continue
            visited.add(index)
            item = nodes[index]
            if isinstance(item, dict):
                descendants.append(item)
                pending.extend(item.get('children', []))
        if not any(text.rstrip().endswith(filename) for text in visible_strings({'nodes': descendants})):
            problem(report, 'native-reveal-selected-filename-missing', filename)
        report['native_selection'] = {'observed_parent_title': reveal.get('observed_parent_title'),
                                      'observed_relative_path': reveal.get('observed_relative_path'),
                                      'selected_node_id': identity}
    else:
        copied = [event for event in events if event.get('event') == 'application-result-clipboard']
        if len(copied) != 1 or copied[0].get('outside_task_clock') is not True \
                or not integer(copied[0].get('monotonic_ns')) or copied[0]['monotonic_ns'] <= stop \
                or Counter(copied[0].get('result_paths', [])) != Counter(row.get('result_paths', [])):
            problem(report, 'post-validation-result-set-invalid', copied)
        post_actions = [event for event in events if event.get('event') == 'xtest-action'
                        and integer(event.get('monotonic_ns')) and event['monotonic_ns'] > stop]
        if row.get('post_validation_actions') != len(post_actions):
            problem(report, 'post-validation-action-count-mismatch',
                    {'row': row.get('post_validation_actions'), 'actual': len(post_actions)})


def audit_trial(row, directory, artifact_root, viewer_cache, ocr_jobs, manifests, validator,
                warmup=False):
    report = {'trial': row.get('trial'), 'state': str(directory.relative_to(artifact_root)),
              'app': row.get('app'), 'surface': row.get('surface'),
              'corpus_file_count': row.get('corpus_file_count'),
              'expected_target': row.get('expected_target'), 'evidence_errors': [],
              'frames': [], 'ocr_checks': [], 'reconstructed_metrics': {},
              'claimed_success': row.get('outcome') == 'observed' and row.get('evidence') == 'observed',
              'recorded_outcome': row.get('outcome'), 'recorded_reason': row.get('reason'),
              'warmup_excluded': warmup, 'timing_method': row.get('timing_method'),
              'open_flow': row.get('open_flow'),
              'diagnostic_only': row.get('timing_method') in DIAGNOSTIC_TIMING_METHODS}
    validate_original_row(report, row, directory, manifests, validator)
    trace_path = checked_file(report, directory, row.get('receipt'), row.get('receipt_sha256'), 'receipt')
    if trace_path is None:
        return report
    trace = read_json(report, trace_path, 'receipt')
    if trace is None:
        return report
    if row.get('timing_method') not in (TIMING_V1, TIMING_V2, TIMING_V3):
        problem(report, 'unknown-timing-method', row.get('timing_method'))
    if trace.get('schema') != 'jwm-search-native-trace-1' and not report['claimed_success']:
        # Preflight/not-run rows have a hashed diagnostic receipt, not a trial
        # trace. Their original outcome is preserved and never called a pass.
        report['diagnostic_receipt_schema'] = trace.get('schema')
        report['capture_expectation'] = 'no successful-frame claim'
        report['capture_count'] = 0
        return report
    if trace.get('schema') != 'jwm-search-native-trace-1' or trace.get('trial') != row.get('trial'):
        problem(report, 'trace-identity-mismatch', {'schema': trace.get('schema'), 'trial': trace.get('trial')})
    if trace.get('timing_method') != row.get('timing_method'):
        problem(report, 'trace-timing-method-mismatch', trace.get('timing_method'))
    native_timing = row.get('timing_method') in NATIVE_TIMING_METHODS
    if native_timing and (trace.get('open_flow') != row.get('open_flow')
                  or row.get('open_flow') not in OPEN_FLOWS.get(row.get('app'), ())):
        problem(report, 'native-open-flow-mismatch', {'row': row.get('open_flow'),
                                                     'trace': trace.get('open_flow')})
    fields = {key: value for key, value in row.items() if key not in ('receipt', 'receipt_sha256')}
    embedded = trace.get('receipt_fields')
    if embedded != fields:
        keys = sorted(set(fields) | set(embedded or {})) if isinstance(embedded, dict) else list(fields)
        differences = {key: {'row': fields.get(key), 'trace': embedded.get(key) if isinstance(embedded, dict) else None}
                       for key in keys if not isinstance(embedded, dict) or fields.get(key) != embedded.get(key)
                       or (key in fields) != (key in embedded)}
        problem(report, 'trace-receipt-fields-mismatch', differences)
    events = trace.get('events')
    if not isinstance(events, list) or not all(isinstance(event, dict) for event in events):
        problem(report, 'invalid-events', 'trace.events must be an array of objects')
        return report
    timestamps = [event.get('monotonic_ns') for event in events]
    if not all(integer(value) for value in timestamps) or timestamps != sorted(timestamps):
        problem(report, 'event-timestamps-invalid', 'event timestamps must be nondecreasing integer nanoseconds')
    captures = [event for event in events if event.get('event') == 'evidence-capture']
    report['capture_count'] = len(captures)
    report['capture_unavailable_events'] = [event for event in events
                                             if event.get('event') == 'failure-capture-unavailable']
    if not captures and report['claimed_success']:
        problem(report, 'no-captures', 'a successful trial has no evidence-capture events')
    kinds = {}
    trees = {}
    for event in captures:
        name = event.get('screenshot')
        kind = frame_kind(name, row.get('trial', ''))
        frame = {'kind': kind or 'other', 'screenshot': name, 'tree': event.get('tree'),
                 'captured_monotonic_ns': event.get('captured_monotonic_ns'),
                 'screenshot_sha256': event.get('screenshot_sha256')}
        tree_path = checked_file(report, directory, event.get('tree'), event.get('tree_sha256'), 'capture-tree')
        png_path = checked_file(report, directory, name, event.get('screenshot_sha256'), 'capture-png')
        tree = read_json(report, tree_path, 'capture-tree') if tree_path else None
        if tree is not None:
            trees[name] = tree
        captured = event.get('captured_monotonic_ns')
        if not integer(captured) or not integer(event.get('monotonic_ns')) or captured > event['monotonic_ns']:
            problem(report, 'capture-time-invalid', {'screenshot': name, 'capture': captured,
                                                   'event_time': event.get('monotonic_ns')})
        if tree and (not integer(tree.get('monotonic_ns')) or not integer(captured)
                     or tree['monotonic_ns'] > captured):
            problem(report, 'tree-after-capture', {'tree': event.get('tree'), 'tree_time': tree.get('monotonic_ns'),
                                                  'capture_time': captured})
        if native_timing:
            if event.get('artifact_write_deferred') is not True \
                    or event.get('artifact_write_outside_task_clock') is not True \
                    or event.get('monotonic_ns') != captured or event.get('artifact_write_error'):
                problem(report, 'native-deferred-capture-evidence-invalid', name)
            if kind in ('first', 'both', 'first-and-both', 'opened') \
                    and event.get('during_task_clock') is not True:
                problem(report, 'native-endpoint-outside-task-clock', name)
            if kind == 'complete-results' and event.get('during_task_clock') is not False:
                problem(report, 'complete-result-frame-inside-task-clock', name)
            write_start, write_end = (event.get('artifact_write_started_ns'),
                                      event.get('artifact_write_finished_ns'))
            frame['artifact_write_verification'] = 'deferred-flag-only; absolute write clock not recorded'
            if row.get('timing_method') == TIMING_V3 and (write_start is None or write_end is None):
                problem(report, 'v3-artifact-write-clock-missing', name)
            if write_start is not None or write_end is not None:
                frame.update(artifact_write_started_ns=write_start,
                             artifact_write_finished_ns=write_end,
                             artifact_write_verification='recorded-monotonic-bounds')
                duration = event.get('artifact_write_ms')
                if not integer(write_start) or not integer(write_end) or not integer(captured) \
                        or not captured <= write_start <= write_end \
                        or type(duration) not in (int, float) or not math.isfinite(duration) \
                        or not math.isclose(duration, (write_end - write_start) / 1e6,
                                            rel_tol=0, abs_tol=0.000001):
                    problem(report, 'artifact-write-clock-invalid', name)
        if png_path:
            try:
                dimensions = png_dimensions(png_path)
                frame['png_dimensions'] = list(dimensions)
                if list(dimensions) != [event.get('width'), event.get('height')]:
                    problem(report, 'capture-dimensions-mismatch', {'screenshot': name, 'png': dimensions,
                                                                    'receipt': [event.get('width'), event.get('height')]})
                elif tree is not None and report.get('expected_result_paths') and not warmup \
                        and kind in RESULT_FRAME_KINDS:
                    targets = report['expected_result_paths']
                    if row.get('app') == 'Nemo':
                        crops = nemo_result_crops(tree, dimensions, targets, report.get('declared_scope_root'), kind)
                    else:
                        crops = nautilus_result_crops(tree, dimensions, targets, kind)
                    if crops:
                        frame.update(result_path_ocr_crops=crops, tree_sha256=event['tree_sha256'])
            except (OSError, ValueError) as error:
                problem(report, 'invalid-png', {'screenshot': name, 'reason': str(error)})
            if kind:
                image_hash = event['screenshot_sha256']
                if report['claimed_success'] and not warmup and kind in ('first', 'both', 'first-and-both', 'opened'):
                    ocr_jobs.setdefault(image_hash, png_path)
                frame['ocr_key'] = image_hash
                frame['artifact_path'] = str(png_path.relative_to(artifact_root))
        if kind:
            kinds.setdefault(kind, []).append(frame)
        report['frames'].append(frame)
    if not report['claimed_success']:
        report['capture_expectation'] = 'retained diagnostic frames; no successful endpoint assumed'
        return report
    selected = {}
    for metric, role in METRIC_FRAMES:
        candidates = kinds.get(role, []) + (kinds.get('first-and-both', []) if role in ('first', 'both') else [])
        if len(candidates) != 1:
            problem(report, 'missing-or-ambiguous-' + role + '-frame', {'count': len(candidates)})
        else:
            selected[metric] = candidates[0]
    starts = [event for event in events if event.get('event') == 'search-invoked']
    start = starts[0].get('monotonic_start_ns') if len(starts) == 1 else None
    if not integer(start):
        problem(report, 'missing-or-ambiguous-start-clock', {'count': len(starts), 'start': start})
    else:
        report['monotonic_start_ns'] = start
        reconstructed = []
        for metric, frame in selected.items():
            end = frame.get('captured_monotonic_ns')
            actual = row.get(metric)
            if integer(end):
                value = (end - start) / 1e6
                report['reconstructed_metrics'][metric] = {'receipt_ms': actual, 'reconstructed_ms': value,
                                                          'delta_ms': actual - value if type(actual) in (int, float) else None}
                reconstructed.append((metric, value))
                if end < start or type(actual) not in (int, float) or not math.isfinite(actual) \
                        or not math.isclose(actual, value, rel_tol=0, abs_tol=0.000001):
                    problem(report, 'timing-reconstruction-mismatch', {'metric': metric, 'receipt_ms': actual,
                                                                      'reconstructed_ms': value})
        if len(reconstructed) == 3 and [value for _, value in reconstructed] != sorted(value for _, value in reconstructed):
            problem(report, 'timing-order-invalid', dict(reconstructed))
        opened_frame = selected.get('verified_open_ms', {})
        stop = opened_frame.get('captured_monotonic_ns')
        if integer(stop):
            report['monotonic_stop_ns'] = stop
            for frame in report['frames']:
                write_start = frame.get('artifact_write_started_ns')
                if native_timing and integer(write_start) and write_start < stop:
                    problem(report, 'artifact-write-inside-task-clock', frame.get('screenshot'))
            action_events = [event for event in events
                             if event.get('event') in ACTION_EVENTS
                             and integer(event.get('monotonic_ns')) and start <= event['monotonic_ns'] <= stop]
            report['action_count'] = {'receipt': row.get('actions'), 'reconstructed': len(action_events),
                                      'actions': [event.get('action', event['event']) for event in action_events]}
            if row.get('actions') != len(action_events):
                problem(report, 'task-action-count-mismatch', report['action_count'])
            if [event.get('ordinal') for event in action_events] != list(range(1, len(action_events) + 1)):
                problem(report, 'task-action-ordinals-invalid', [event.get('ordinal') for event in action_events])
            if any(event.get('outside_task_clock') or str(event.get('action', '')).startswith('audit only:') for event in action_events):
                problem(report, 'audit-action-inside-task-clock', 'post-validation input appeared before the open screenshot')
            timeout = row.get('timeout_ms')
            if type(timeout) not in (int, float) or (stop - start) / 1e6 > timeout:
                problem(report, 'open-after-timeout', {'elapsed_ms': (stop - start) / 1e6, 'timeout_ms': timeout})
    viewed = [event.get('receipt') for event in events if event.get('event') == 'viewer-observation']
    if len(viewed) != 1 or not isinstance(viewed[0], dict):
        problem(report, 'viewer-observation-missing-or-ambiguous', {'count': len(viewed)})
    else:
        observation = viewed[0]
        if row.get('timing_method') == TIMING_V3:
            read_started = observation.get('read_started_ns')
            after_paint = observation.get('after_paint_monotonic_ns')
            recorded = observation.get('monotonic_ns')
            captured = selected.get('verified_open_ms', {}).get('captured_monotonic_ns')
            report['viewer_paint_boundary'] = {
                'paint_boundary': observation.get('paint_boundary'),
                'read_started_ns': read_started,
                'after_paint_monotonic_ns': after_paint,
                'event_recorded_monotonic_ns': recorded,
                'opened_capture_monotonic_ns': captured,
            }
            if observation.get('paint_boundary') != 'gdk-frame-clock-after-paint' \
                    or not all(integer(value) for value in (read_started, after_paint, recorded, captured)) \
                    or not read_started <= after_paint <= recorded <= captured:
                problem(report, 'v3-viewer-paint-boundary-invalid', report['viewer_paint_boundary'])
        payload = observation.get('opened_content')
        if not isinstance(payload, str):
            problem(report, 'viewer-content-missing', 'opened_content must be actual observed UTF-8 text')
        else:
            content_bytes = payload.encode('utf-8')
            computed = hashlib.sha256(content_bytes).hexdigest()
            report['viewer_content'] = {'opened_content': payload, 'computed_sha256': computed,
                                        'reported_sha256': observation.get('opened_sha256'),
                                        'row_sha256': row.get('opened_sha256'), 'bytes': len(content_bytes)}
            if computed != observation.get('opened_sha256') or computed != row.get('opened_sha256'):
                problem(report, 'viewer-content-hash-mismatch', report['viewer_content'])
            if len(content_bytes) != observation.get('opened_bytes'):
                problem(report, 'viewer-content-length-mismatch', {'computed': len(content_bytes),
                                                                   'reported': observation.get('opened_bytes')})
            if payload != report.get('expected_content'):
                problem(report, 'viewer-content-does-not-match-manifest',
                        {'actual': payload, 'expected': report.get('expected_content')})
            stop = report.get('monotonic_stop_ns')
            visible_time = observation.get('monotonic_ns')
            read_time = observation.get('read_started_ns')
            if not integer(visible_time) or not integer(read_time) or read_time > visible_time \
                    or (integer(report.get('monotonic_start_ns')) and read_time < report['monotonic_start_ns']) \
                    or (integer(stop) and visible_time > stop):
                problem(report, 'viewer-time-inconsistent', {'read_started_ns': read_time,
                                                            'visible_ns': visible_time, 'capture_ns': stop})
            selected_path = row.get('opened_path')
            absolute = observation.get('opened_path')
            if not isinstance(selected_path, str) or not isinstance(absolute, str) \
                    or not Path(absolute).is_absolute() or not absolute.endswith('/' + selected_path):
                problem(report, 'viewer-path-mismatch', {'row': selected_path, 'viewer': absolute})
            declared_scope = report.get('declared_scope_root')
            if declared_scope and absolute != str(Path(declared_scope) / str(selected_path)):
                problem(report, 'viewer-path-outside-declared-scope',
                        {'scope_root': declared_scope, 'row': selected_path, 'viewer': absolute})
            opened_tree = trees.get(selected.get('verified_open_ms', {}).get('screenshot'), {})
            if not payload.strip() or not any(payload.strip() == value.strip() for value in visible_strings(opened_tree)):
                problem(report, 'viewer-content-not-in-opened-tree',
                        'the actual opened text is missing from the showing nodes of the opened screenshot tree')
        original, errors = load_viewer_events(directory, viewer_cache)
        if errors:
            problem(report, 'raw-viewer-log-missing-or-invalid', errors)
        if sum(event == observation for event in original) != 1:
            problem(report, 'viewer-observation-not-unique-in-raw-log', 'expected exactly one identical raw handler event')
        if native_timing:
            audit_native_flow(report, row, events, observation, trees)
    return report


def visible_result_bounds(node, dimensions):
    box = node.get('bounds')
    if node.get('showing') is not True or node.get('visible') is not True \
            or not isinstance(box, list) or len(box) != 4 or not all(integer(v) for v in box):
        return None
    x, y, w, h = box
    width, height = dimensions
    return box if w > 4 and h > 4 and x + w <= width and y + h <= height else None


def nautilus_result_crops(tree, dimensions, targets, kind):
    """Locate each exact target directory inside its own visible result row."""
    context = tree.get('coordinate_context', {})
    if not isinstance(context, dict) or context.get('screen_bounds') != [0, 0, *dimensions]:
        return []
    nodes = tree.get('nodes', [])
    if not isinstance(nodes, list):
        return []
    by_id = {node['id']: node for node in nodes if isinstance(node, dict) and integer(node.get('id'))}
    if len(by_id) != len(nodes):
        return []
    crops = []
    for target in targets:
        parent_path, basename = target.rsplit('/', 1)
        directory = parent_path + '/'
        labels = [node for node in by_id.values() if node.get('role') == 'label'
                  and node.get('showing') is True and node.get('name') == node.get('text') == directory]
        if not labels and kind == 'first':
            continue
        if len(labels) != 1:
            return []
        label = labels[0]
        ancestor, visited = label, set()
        while ancestor.get('role') != 'table row':
            parent = ancestor.get('parent')
            if not integer(parent) or parent in visited or parent not in by_id:
                return []
            visited.add(parent)
            ancestor = by_id[parent]
        label_box, row_box = visible_result_bounds(label, dimensions), visible_result_bounds(ancestor, dimensions)
        if not label_box or not row_box or ancestor.get('name') != basename:
            return []
        x, y, w, h = label_box
        rx, ry, rw, rh = row_box
        if not (rx <= x < x + w <= rx + rw and ry <= y < y + h <= ry + rh):
            return []
        # GTK draws the sublabel a few pixels below its accessibility box.
        # Exclude the preceding filename's descenders and keep this crop in its own row.
        box = [x, y + 3, x + w, min(y + h + 5, ry + rh)]
        crops.append({'target_directory': directory, 'path_label_id': label['id'],
                      'path_label_bounds': label_box, 'row_id': ancestor['id'],
                      'row_bounds': row_box, 'source_crop_ltrb': box})
    if len(crops) == 2:
        a, b = (item['row_bounds'] for item in crops)
        if max(a[0], b[0]) < min(a[0] + a[2], b[0] + b[2]) \
                and max(a[1], b[1]) < min(a[1] + a[3], b[1] + b[3]):
            return []
    return crops


def nemo_result_crops(tree, dimensions, targets, scope_root, kind):
    """Bind each absolute Location cell to the same visible row's Name cell."""
    context = tree.get('coordinate_context', {})
    if not isinstance(scope_root, str) or not Path(scope_root).is_absolute() \
            or not isinstance(context, dict) or context.get('method') != 'gtk3-screen' \
            or context.get('screen_bounds') != [0, 0, *dimensions]:
        return []
    nodes = tree.get('nodes')
    if not isinstance(nodes, list):
        return []
    by_id = {node['id']: node for node in nodes if isinstance(node, dict) and integer(node.get('id'))}
    if len(by_id) != len(nodes):
        return []

    def screen_box(node):
        box = visible_result_bounds(node, dimensions)
        return box if box == node.get('bounds_screen') else None

    tables = [node for node in by_id.values() if node.get('role') == 'tree table'
              and node.get('name') == 'List View' and node.get('showing') is True]
    if len(tables) != 1:
        return []
    table = tables[0]
    table_box = screen_box(table)
    if table_box is None:
        return []
    tx, ty, tw, th = table_box
    direct = [node for node in by_id.values() if node.get('parent') == table['id']]
    headers = {}
    for name in ('Name', 'Location'):
        matches = [node for node in direct if node.get('role') == 'table column header'
                   and node.get('name') == name and node.get('showing') is True]
        if len(matches) != 1 or not screen_box(matches[0]):
            return []
        headers[name] = screen_box(matches[0])
    nx, ny, nw, nh = headers['Name']
    lx, ly, lw, lh = headers['Location']
    if not (tx <= nx < nx + nw <= lx < lx + lw <= tx + tw
            and ny == ly and nh == lh and ty <= ly < ly + lh <= ty + th):
        return []

    cells = [node for node in direct if node.get('role') == 'table cell']
    allocated = []
    for cell in cells:
        if cell.get('showing') is True and cell.get('visible') is True:
            box = screen_box(cell)
            if box is None:
                return []
            allocated.append((cell, box))

    def slot(left, width, top, height):
        return [cell for cell, (x, y, w, h) in allocated
                if max(left, x) < min(left + width, x + w)
                and max(top, y) < min(top + height, y + h)]

    crops = []
    for target in targets:
        relative = Path(target)
        expected = str(Path(scope_root) / relative.parent)
        locations = [node for node in cells
                     if node.get('showing') is True and node.get('name') == node.get('text') == expected]
        if not locations and kind == 'first':
            continue
        if len(locations) != 1 or not screen_box(locations[0]):
            return []
        location = locations[0]
        x, y, w, h = screen_box(location)
        if not (lx <= x < x + w <= lx + lw and ly + lh <= y < y + h <= ty + th) \
                or slot(lx, lw, y, h) != [location]:
            return []
        name_cells = slot(nx, nw, y, h)
        if len(name_cells) != 1:
            return []
        name_cell = name_cells[0]
        name_box = screen_box(name_cell)
        if not name_box or name_box[1::2] != [y, h] or not nx <= name_box[0] < name_box[0] + name_box[2] <= nx + nw:
            return []
        names = [node for node in by_id.values()
                 if node.get('parent') == name_cell['id'] and node.get('role') == 'table cell'
                 and node.get('showing') is True and node.get('name') == node.get('text') == relative.name]
        if len(names) != 1:
            return []
        label = screen_box(names[0])
        # GTK's filename child can geometrically overhang the Name column.
        if not label or label[1::2] != [y, h] or not name_box[0] <= label[0] < name_box[0] + name_box[2]:
            return []
        crops.append({'target_directory': expected, 'table_id': table['id'],
                      'name_cell_id': names[0]['id'], 'location_cell_id': location['id'],
                      'location_bounds': [x, y, w, h], 'source_crop_ltrb': [x, y, x + w, y + h]})
    if len(crops) == 2:
        a, b = (crop['source_crop_ltrb'] for crop in crops)
        if max(a[1], b[1]) < min(a[3], b[3]):
            return []
    return crops


def ocr_one(key, image_path, output, tesseract, timeout, *, psm=11, provenance=None):
    stem = output / key
    argv = [str(tesseract), str(image_path), str(stem), '-l', 'eng', '--psm', str(psm)]
    environment = dict(os.environ)
    environment['OMP_THREAD_LIMIT'] = '1'
    started = time.monotonic()
    result = {'image_sha256': provenance['processed_png_sha256'] if provenance else key,
              'source': str(image_path), 'argv': argv, 'ocr_text_file': 'ocr/' + key + '.txt'}
    if provenance:
        result['provenance'] = provenance
    try:
        process = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, env=environment)
        result.update(returncode=process.returncode, stderr_file='ocr/' + key + '.stderr.txt')
        (output / (key + '.stderr.txt')).write_text(process.stderr, encoding='utf-8')
    except (OSError, subprocess.TimeoutExpired) as error:
        result.update(returncode=None, error=str(error))
    text_path = stem.with_suffix('.txt')
    result['text'] = text_path.read_text(encoding='utf-8', errors='replace') if text_path.is_file() else ''
    if not text_path.exists():
        text_path.write_text('', encoding='utf-8')
    result['elapsed_s'] = time.monotonic() - started
    write_json(stem.with_suffix('.json'), {key: value for key, value in result.items() if key != 'text'})
    return result


def result_token_checks(text, kind):
    alpha = re.search(r'\balpha\b', text, re.IGNORECASE) is not None
    beta = re.search(r'\bbeta\b', text, re.IGNORECASE) is not None
    checks = dict(contains_alpha=alpha, contains_beta=beta)
    if kind in ('first', 'first-and-both'):
        checks['first_target_token_visible'] = alpha or beta
    if kind in ('both', 'first-and-both'):
        checks['both_target_tokens_visible'] = alpha and beta
    return checks


def result_crop_ocr(key, image_hash, image_path, box, output, tesseract, timeout):
    from PIL import Image, ImageChops, ImageOps

    source = image_path.read_bytes()
    if hashlib.sha256(source).hexdigest() != image_hash:
        raise ValueError('original PNG changed after structural verification')
    with Image.open(BytesIO(source)) as image:
        gray = image.crop(tuple(box)).convert('L')
    counts = gray.histogram()
    background = counts.index(max(counts))
    difference = ImageChops.difference(gray, Image.new('L', gray.size, background))
    ink = difference.point(lambda value: 255 if value >= 12 else 0).getbbox()
    if ink is None:
        raise ValueError('result crop has no text contrast')
    # Trim blank sides without overriding any glyph pixels or selecting expected text.
    left, right = max(0, ink[0] - 4), min(gray.width, ink[2] + 4)
    contrast = ImageOps.autocontrast(gray.crop((left, 0, right, gray.height)))
    enlarged = contrast.resize((contrast.width * 3, contrast.height * 3), Image.Resampling.LANCZOS)
    derived = output / (key + '.png')
    ImageOps.expand(enlarged, border=16, fill=255).save(derived)
    provenance = {'original_png': str(image_path), 'original_png_sha256': image_hash,
                  'source_crop_ltrb': box, 'grayscale_trimmed_x_range': [left, right],
                  'preprocessing': 'grayscale, horizontal blank trim, autocontrast, Lanczos 3x, white border 16px',
                  'processed_png': 'ocr/' + derived.name, 'processed_png_sha256': file_sha(derived)}
    return ocr_one(key, derived, output, tesseract, timeout, psm=7, provenance=provenance)


def crop_jobs_for_result_misses(reports, results, original_jobs):
    jobs = {}
    for report in reports:
        if report['evidence_errors']:
            continue
        for frame in report['frames']:
            crops = frame.get('result_path_ocr_crops')
            image_hash = frame.get('ocr_key')
            raw = results.get(image_hash, {})
            if frame['kind'] not in RESULT_FRAME_KINDS or not crops or raw.get('returncode') != 0:
                continue
            checks = result_token_checks(raw['text'], frame['kind'])
            if all(value for key, value in checks.items() if key.endswith('_visible')):
                continue
            for crop in crops:
                box = crop['source_crop_ltrb']
                key = hashlib.sha256(json.dumps([image_hash, box]).encode()).hexdigest()
                jobs.setdefault(key, (image_hash, original_jobs[image_hash], box))
                crop['ocr_key'] = key
    return jobs


def apply_ocr(report, results, crop_results=None):
    crop_results = crop_results or {}
    expected_payload = str(report.get('expected_content', '')).strip() or None
    for frame in report['frames']:
        kind = frame['kind']
        if kind not in ('first', 'both', 'first-and-both', 'opened'):
            continue
        result = results.get(frame.get('ocr_key'))
        check = {'frame': frame.get('artifact_path', frame.get('screenshot')), 'kind': kind,
                 'ocr_text_file': result.get('ocr_text_file') if result else None,
                 'status': 'needs_manual_review', 'checks': {}}
        if not result or result.get('returncode') != 0:
            check['reason'] = 'OCR unavailable, image missing, or OCR command failed'
        else:
            text = result['text']
            check['checks'].update(result_token_checks(text, kind))
            if kind == 'opened':
                check['expected_payload'] = expected_payload
                pattern = None
                if expected_payload and len(expected_payload.split('-')) == 3:
                    token, proof, number = expected_payload.split('-')
                    pattern = (r'\b' + re.escape(token) + r'\s*[-‐‑‒–—]\s*' + re.escape(proof)
                               + r'\s*[-‐‑‒–—]\s*' + re.escape(number) + r'\b')
                check['checks']['complete_expected_payload_visible'] = bool(pattern and re.search(pattern, text, re.IGNORECASE))
            required = [value for key, value in check['checks'].items() if key.endswith('_visible')]
            if required and all(required):
                check['status'] = 'ocr_supported'
            else:
                attempts = []
                if kind in RESULT_FRAME_KINDS:
                    for crop in frame.get('result_path_ocr_crops', []):
                        result = crop_results.get(crop.get('ocr_key'))
                        if result:
                            exact = result.get('returncode') == 0 and result['text'].strip() == crop['target_directory']
                            attempts.append({**crop, **{k: v for k, v in result.items() if k != 'text'},
                                             'complete_expected_directory_visible': exact})
                if attempts:
                    check['result_path_crop_ocr'] = {'tree_sha256': frame['tree_sha256'], 'attempts': attempts}
                exact_count = sum(attempt['complete_expected_directory_visible'] for attempt in attempts)
                if (kind == 'first' and exact_count >= 1) or (kind in ('both', 'first-and-both') and exact_count == 2):
                    check.update(status='ocr_supported', ocr_support='exact-directory-crops')
                else:
                    check['reason'] = 'Expected text was not recovered exactly enough by English OCR; inspect the original screenshot'
            if '…' in text or re.search(r'\.{3,}', text):
                check['ellipsis_suspected'] = True
        report['ocr_checks'].append(check)
    report['visual_review'] = ('ocr_supported' if report['ocr_checks'] and
                              all(check['status'] == 'ocr_supported' for check in report['ocr_checks'])
                              else 'needs_manual_review')


def finalize_report(report, ocr_requested, results, crop_results=None):
    report['structural_evidence_consistent'] = not report['evidence_errors']
    report['visual_review'] = 'not_performed'
    if report.get('claimed_success') and not report.get('warmup_excluded') and ocr_requested:
        apply_ocr(report, results, crop_results)
    if report['evidence_errors']:
        report['status'] = 'evidence_inconsistent'
    elif report.get('warmup_excluded'):
        report['status'] = 'warmup_excluded'
    elif not report.get('claimed_success'):
        report['status'] = 'recorded_non_success'
    elif report.get('diagnostic_only') or report.get('source_phase') != 'formal':
        report['status'] = 'diagnostic_only'
    elif report['visual_review'] == 'needs_manual_review':
        report['status'] = 'needs_manual_review'
    else:
        report['status'] = 'structural_checks_passed'


def main():
    parser = AuditArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('artifact_root', type=Path,
                        help='complete extracted artifact containing native state directories and corpus manifests')
    parser.add_argument('--output', type=Path,
                        help='new directory (excluded from scanning); default: sibling ARTIFACT_ROOT-audit')
    parser.add_argument('--ocr', action='store_true',
                        help='run optional offline English OCR; retain raw text and flag misses for manual review')
    parser.add_argument('--tesseract', type=Path, default=Path('/usr/bin/tesseract'),
                        help='Tesseract executable, used only with --ocr (default: /usr/bin/tesseract)')
    parser.add_argument('--workers', type=int, default=2,
                        help='parallel OCR processes, 1..8 (default: 2)')
    parser.add_argument('--ocr-timeout', type=int, default=45,
                        help='per-image OCR timeout in seconds, 1..300 (default: 45)')
    args = parser.parse_args()
    root = args.artifact_root.resolve(strict=True)
    if not root.is_dir() or not 1 <= args.workers <= 8 or not 1 <= args.ocr_timeout <= 300:
        parser.error('input must be a directory; workers must be 1..8; timeout must be 1..300')
    output = (args.output or root.with_name(root.name + '-audit')).resolve()
    if output == root or root.is_relative_to(output):
        parser.error('audit output must not be the original artifact root or its ancestor')
    validator, validator_path = load_validator()
    output.mkdir(parents=False, exist_ok=False)
    ocr_output = output / 'ocr'
    ocr_version = 'not requested'
    if args.ocr:
        ocr_output.mkdir()
        try:
            version = subprocess.run([str(args.tesseract), '--version'], capture_output=True,
                                     text=True, timeout=10)
            lines = version.stdout.splitlines() or version.stderr.splitlines()
            ocr_version = lines[0] if lines else 'unavailable: no version output'
        except (OSError, subprocess.TimeoutExpired) as error:
            ocr_version = 'unavailable: ' + str(error)
    audit = {'schema': 'jwm-native-independent-artifact-audit-3',
             'created_at': datetime.now(timezone.utc).isoformat(), 'artifact_root': str(root),
             'auditor_sha256': file_sha(Path(__file__)),
             'validator_sha256': file_sha(validator_path),
             'ocr_requested': args.ocr, 'tesseract': ocr_version,
             'ocr_language': 'eng' if args.ocr else None,
             'ocr_page_segmentation': 11 if args.ocr else None,
             'states': [], 'trials': [], 'input_errors': [],
             'original_receipts_modified': False,
             'interpretation': [
                 'Read-only post-hoc verification of original receipt bytes, captured-clock arithmetic and handler content.',
                 'v3 opens visible duplicate paths before streaming completion, then validates the complete set on an independent clock.',
                 'v1 and v2 remain diagnostic only; v2 required native completion before opening and cannot be pooled with v3.',
                 'Captured timestamps, never artifact write completion times, reconstruct all three endpoints.',
                 'When absolute artifact-write clocks are absent, deferred-writing flags are declarations, not independently reconstructed intervals.',
                 'Structural checks do not prove isolation, authentic input generation, physical monitor presentation, or every pixel.',
                 'OCR is optional. An OCR miss requires manual inspection and never changes an application outcome.',
                 'Positive OCR tokens do not certify unclipped paths, the absence of occlusion, or a performance ranking.',
                 'Whole-frame OCR is shared by identical PNG bytes; references are checked independently.',
                 'A Nautilus or Nemo result token miss can retry using nonoverlapping, SHA-verified result geometry and exact directory OCR.',
                 'Failed/unsupported/not-run records retain their original classification; their available hashes are checked.',
                 'Warmups and non-native worker profiles never count as successful native observations.',
                 'Formal counts require current timing v3 and formal source phase; legacy methods, pilot, diagnostic and warmup records cannot increase them.',
                 'Use summarize-search-trials.py for comparative eligibility, sample balance, error rates and percentiles.',
             ]}
    manifests = find_manifests(root, audit['input_errors'], output)
    audit['bound_manifests_found'] = [{'sha256': key, 'path': str(value[1].relative_to(root))}
                                       for key, value in manifests.items()]
    viewer_cache, ocr_jobs, trial_ids, phase_cache = {}, {}, {}, {}
    trial_files = sorted(path for path in list(root.rglob('trials.jsonl')) + list(root.rglob('warmups.jsonl'))
                         if not path.resolve().is_relative_to(output))
    for trial_file in trial_files:
        if not trial_file.resolve().is_relative_to(root):
            audit['input_errors'].append({'path': str(trial_file), 'error': 'trial file escapes artifact root'})
            continue
        warmup = trial_file.name == 'warmups.jsonl'
        try:
            phase = source_phase(trial_file.parent, root, phase_cache)
        except (OSError, ValueError, UnicodeError) as error:
            phase = {'source_phase': 'unclassified', 'phase_reason': str(error)}
            audit['input_errors'].append({'path': str(trial_file.relative_to(root)), 'error': str(error)})
        state = {'directory': str(trial_file.parent.relative_to(root)),
                 'source_jsonl': str(trial_file.relative_to(root)),
                 'source_sha256': file_sha(trial_file), 'warmup_excluded': warmup,
                 'recorded_rows': 0, 'native_rows_audited': 0, 'non_native_rows_skipped': 0,
                 'claimed_successful_observations': 0, 'outcomes': {}, **phase}
        outcomes = Counter()
        try:
            for line_no, line in enumerate(trial_file.read_text(encoding='utf-8').splitlines(), 1):
                if not line.strip():
                    continue
                try:
                    row = parse_json(line)
                    if not isinstance(row, dict):
                        raise ValueError('expected an object')
                except ValueError as error:
                    audit['input_errors'].append({'path': state['source_jsonl'], 'line': line_no, 'error': str(error)})
                    continue
                state['recorded_rows'] += 1
                outcomes[str(row.get('outcome', 'missing'))] += 1
                if row.get('app') not in OPEN_FLOWS and not row.get('timing_method'):
                    state['non_native_rows_skipped'] += 1
                    continue
                state['native_rows_audited'] += 1
                identity = row.get('trial')
                known = trial_ids.setdefault(trial_file.parent, set())
                if not isinstance(identity, str) or not identity or identity in known:
                    audit['input_errors'].append({'path': state['source_jsonl'], 'line': line_no,
                                                  'error': 'missing or duplicate trial id'})
                else:
                    known.add(identity)
                if not warmup and row.get('outcome') == 'observed' and row.get('evidence') == 'observed':
                    state['claimed_successful_observations'] += 1
                try:
                    item = audit_trial(row, trial_file.parent, root, viewer_cache, ocr_jobs,
                                       manifests, validator, warmup=warmup)
                except Exception as error:
                    item = {'trial': identity, 'state': state['directory'], 'frames': [], 'ocr_checks': [],
                            'claimed_success': row.get('outcome') == 'observed' and row.get('evidence') == 'observed',
                            'warmup_excluded': warmup, 'recorded_outcome': row.get('outcome'),
                            'recorded_reason': row.get('reason'),
                            'evidence_errors': [{'code': 'auditor-could-not-complete', 'detail': str(error)}]}
                item.update(source_jsonl=state['source_jsonl'], source_line=line_no,
                            receipt=row.get('receipt'), receipt_sha256=row.get('receipt_sha256'),
                            timing_method=row.get('timing_method'),
                            diagnostic_only=row.get('timing_method') in DIAGNOSTIC_TIMING_METHODS, **phase)
                if phase.get('source_run_id') and row.get('run_id') != phase['source_run_id']:
                    problem(item, 'source-run-id-mismatch',
                            {'row': row.get('run_id'), 'containing_run': phase['source_run_id']})
                audit['trials'].append(item)
        except (OSError, UnicodeError) as error:
            audit['input_errors'].append({'path': state['source_jsonl'], 'error': str(error)})
        state['outcomes'] = dict(outcomes)
        if not state['native_rows_audited'] and state['non_native_rows_skipped']:
            state['source_phase'] = 'non-native'
        audit['states'].append(state)
    all_successes = [item for item in audit['trials'] if item.get('claimed_success') and not item.get('warmup_excluded')]
    successes = [item for item in all_successes if item['source_phase'] == 'formal'
                 and item.get('timing_method') == TIMING_V3]
    print(json.dumps({'stage': 'structural-audit-complete', 'native_records': len(audit['trials']),
                      'formal_successful_observations_reported': len(successes),
                      'successes_by_source_phase': dict(Counter(item['source_phase'] for item in all_successes)),
                      'unique_pngs_for_optional_ocr': len(ocr_jobs)}), flush=True)
    results, crop_results = {}, {}
    if args.ocr:
        with ThreadPoolExecutor(max_workers=args.workers) as executor:
            futures = {executor.submit(ocr_one, key, source, ocr_output, args.tesseract, args.ocr_timeout): key
                       for key, source in ocr_jobs.items()}
            for future in as_completed(futures):
                key = futures[future]
                try:
                    results[key] = future.result()
                except Exception as error:
                    results[key] = {'returncode': None, 'error': str(error), 'text': ''}
                if len(results) % 25 == 0 or len(results) == len(futures):
                    print(json.dumps({'stage': 'ocr', 'completed': len(results), 'total': len(futures)}), flush=True)
            jobs = crop_jobs_for_result_misses(audit['trials'], results, ocr_jobs)
            futures = {executor.submit(result_crop_ocr, key, *source, ocr_output,
                                       args.tesseract, args.ocr_timeout): key for key, source in jobs.items()}
            for future in as_completed(futures):
                key = futures[future]
                try:
                    crop_results[key] = future.result()
                except Exception as error:
                    crop_results[key] = {'returncode': None, 'error': str(error), 'text': ''}
    for report in audit['trials']:
        finalize_report(report, args.ocr, results, crop_results)
    counts = Counter(report['status'] for report in audit['trials'])
    success_counts = Counter(report['status'] for report in successes)
    audit['successful_observations_reported'] = len(successes)
    audit['successful_observations_count_scope'] = 'formal source phase AND timing v3; v1/v2, pilot, diagnostic and warmups excluded'
    audit['formal_successful_observations_reported'] = len(successes)
    audit['all_source_phases_and_methods_successes_reported'] = len(all_successes)
    audit['diagnostic_method_successes_reported'] = sum(item.get('diagnostic_only', False) for item in all_successes)
    audit['successful_observations_by_source_phase'] = dict(Counter(item['source_phase'] for item in all_successes))
    audit['audit_status_counts_by_source_phase'] = {
        phase: dict(Counter(item['status'] for item in audit['trials'] if item['source_phase'] == phase))
        for phase in sorted({item['source_phase'] for item in audit['trials']})}
    audit['native_records_audited'] = len(audit['trials'])
    audit['warmup_records_excluded'] = sum(bool(item.get('warmup_excluded')) for item in audit['trials'])
    audit['recorded_native_outcomes'] = dict(Counter(item.get('recorded_outcome') for item in audit['trials']
                                                    if not item.get('warmup_excluded') and item['source_phase'] == 'formal'
                                                    and item.get('timing_method') == TIMING_V3))
    audit['recorded_native_outcomes_count_scope'] = 'formal source phase AND timing v3; warmups excluded'
    audit['recorded_native_outcomes_by_source_phase'] = {
        phase: dict(Counter(item.get('recorded_outcome') for item in audit['trials']
                            if item['source_phase'] == phase and not item.get('warmup_excluded')))
        for phase in sorted({item['source_phase'] for item in audit['trials']})}
    audit['phase_and_method_groups'] = []
    pairs = sorted({(item['source_phase'], str(item.get('timing_method'))) for item in audit['trials']})
    for phase, method in pairs:
        records = [item for item in audit['trials']
                   if item['source_phase'] == phase and str(item.get('timing_method')) == method]
        measured = [item for item in records if not item.get('warmup_excluded')]
        audit['phase_and_method_groups'].append({
            'source_phase': phase, 'timing_method': method,
            'current_formal_method': phase == 'formal' and method == TIMING_V3,
            'native_records': len(measured), 'warmups_excluded': len(records) - len(measured),
            'claimed_successes': sum(bool(item.get('claimed_success')) for item in measured),
            'recorded_outcomes': dict(Counter(item.get('recorded_outcome') for item in measured)),
            'audit_status_counts': dict(Counter(item['status'] for item in records))})
    audit['audit_status_counts'] = dict(counts)
    audit['successful_observation_audit_counts'] = dict(success_counts)
    audit['unique_images_ocr_attempted'] = len(results)
    audit['unique_result_crops_ocr_attempted'] = len(crop_results)
    audit['evidence_error_count'] = sum(len(item['evidence_errors']) for item in audit['trials'])
    audit['needs_manual_review_frames'] = [dict(trial=item['trial'], state=item['state'], **check)
                                           for item in audit['trials'] for check in item['ocr_checks']
                                           if check['status'] != 'ocr_supported']
    audit['state_trial_files_found'] = len(trial_files)
    audit['all_successful_structural_evidence_consistent'] = (all(not item['evidence_errors'] for item in successes)
                                                             if successes else None)
    audit['all_successful_visual_evidence_ocr_supported'] = (
        all(item['visual_review'] == 'ocr_supported' for item in successes) if args.ocr and successes else None)
    if audit['evidence_error_count'] or audit['input_errors']:
        audit['status'], exitcode = 'evidence_inconsistent', 1
    elif not successes and any(item.get('diagnostic_only') for item in all_successes):
        audit['status'], exitcode = 'diagnostic_only', 2
    elif not successes:
        audit['status'], exitcode = 'no_successful_observations', 3
    elif success_counts['diagnostic_only'] or any(item['visual_review'] == 'needs_manual_review'
                                                for item in all_successes):
        audit['status'], exitcode = 'diagnostic_or_manual_review_required', 2
    else:
        audit['status'], exitcode = 'structural_checks_passed', 0
    audit['formal_v3_successes_structurally_consistent'] = sum(not item['evidence_errors'] for item in successes)
    write_json(output / 'audit.json', audit)
    print(json.dumps({'status': audit['status'], 'successful_observations_reported': len(successes),
                      'audit_status_counts': dict(counts), 'audit_json': str(output / 'audit.json')}), flush=True)
    return exitcode


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, ValueError) as error:
        print('Artifact audit error: ' + str(error), file=sys.stderr)
        raise SystemExit(4)
