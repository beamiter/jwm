import hashlib
import json
import math
from pathlib import Path
import statistics
import tarfile

root = Path(__file__).resolve().parent
phases = ('preparing_ns', 'staging_ns', 'finalizing_ns', 'proof_ns', 'closing_ns')
fields = ('elapsed_ns', *phases, 'throughput_bytes_per_second', 'cpu_seconds',
          'user_cpu_seconds', 'system_cpu_seconds')
arms = ('baseline', 'reversible')

def nearest(values, p):
    return sorted(values)[math.ceil(len(values) * p) - 1]

def verify_raw(packet, report):
    raw = {}
    with tarfile.open(packet / 'raw.tar.gz', 'r:gz') as archive:
        for member in archive:
            if member.isfile():
                name = Path(member.name).name
                assert name not in raw
                raw[name] = archive.extractfile(member).read()
    for command in report['raw_commands']:
        stdout = Path(command['stdout'])
        for stream in ('stdout', 'stderr'):
            content = raw[Path(command[stream]).name]
            assert hashlib.sha256(content).hexdigest() == command[f'{stream}_sha256']
        assert json.loads(raw[stdout.with_suffix('.process.json').name]) == command
    return raw

def validate(label, count, filesystem, has_summary):
    packet = root / label
    report = json.loads((packet/'report.json').read_bytes())
    provenance = json.loads((root/('build-provenance-tmpfs.json' if filesystem == 'tmpfs' else 'build-provenance.json')).read_bytes())
    assert report['status'] == ('passed' if has_summary else 'failed')
    if not has_summary:
        assert '[Errno 28] No space left on device' in report['error']
    assert report['cache_state'] == 'warm'
    assert all(report[k] == provenance['revision'] for k in ('source_commit','source_commit_after'))
    assert all(report[k] == provenance['binary_sha256'] for k in ('binary_sha256','binary_sha256_after'))
    assert report['cpu_affinity'] == [8] and report['source_dirty'] == ''
    assert report['fixture_storage']['fstype'] == report['state_storage']['fstype'] == filesystem
    assert report['samples'] == 20
    assert len(report['cleanup']) == 2 and all(c['success'] for c in report['cleanup'])
    series, = report['series']
    assert series['bytes'] == series['source_identity']['bytes'] == 1_000_000_000
    assert series['size_unit'] == 'decimal_GB' and series['decimal_gb'] == 1
    assert series['source_identity']['allocated_bytes'] >= series['bytes']
    src = tuple(series['source_identity'][k] for k in ('device','inode'))
    valid = [p for p in series['pairs'] if set(p) == set(arms) and all(r.get('validated') for r in p.values())]
    assert len(valid) == count and series['pairs'][:count] == valid
    if has_summary:
        assert series['validated_pairs'] == count == len(series['pairs'])
        assert len(report['raw_commands']) == 2 * count
    raw_logs = verify_raw(packet, report)
    for index, pair in enumerate(valid):
        assert list(pair) == list(arms if index % 2 == 0 else reversed(arms))
        for arm, receipt in pair.items():
            raw = receipt['evidence']
            assert raw in report['raw_commands'] and raw['returncode'] == 0 and not raw['timed_out']
            perf = json.loads(raw_logs[Path(raw['stdout']).name])
            assert all(perf[k] == receipt[k] for k in ('bytes', 'elapsed_ns', *phases, 'operation_id', 'proof_available'))
            assert raw['command'][1] == arm and receipt['validated'] and receipt['bytes'] == series['bytes']
            assert sum(receipt[k] for k in phases) == receipt['elapsed_ns'] > 0
            assert receipt['throughput_bytes_per_second'] == receipt['bytes'] * 1_000_000_000 / receipt['elapsed_ns']
            assert receipt['cpu_seconds'] == raw['user_cpu_seconds'] + raw['system_cpu_seconds'] > 0
            assert receipt['proof_available'] == (arm == 'reversible') == (receipt['proof_ns'] > 0)
            cache = receipt['cache']
            assert cache['verified'] and cache['sampled_pages'] == cache['resident_pages'] > 200
            output = receipt['output_identity']
            assert output['allocated_bytes'] >= output['bytes'] == receipt['bytes']
            assert output['sha256'] == series['source_sha256']
            assert (output['device'], output['inode']) != src
    print(label, f'{count} fully validated pairs, {len(report["raw_commands"])} raw receipts verified')
    print('field                         baseline      reversible      paired diff')
    for field in fields:
        arrays = [[p[arm][field] for p in valid] for arm in arms]
        deltas = [b-a for a,b in zip(*arrays)]
        q = [[nearest(a,p) for p in (.5,.95,.99)] for a in arrays]
        if has_summary:
            stats = series['summary'][field]
            assert [stats['baseline'][f'p{int(p*100)}'] for p in (.5,.95,.99)] == q[0]
            assert [stats['candidate'][f'p{int(p*100)}'] for p in (.5,.95,.99)] == q[1]
            assert stats['paired_median_candidate_minus_baseline'] == statistics.median(deltas)
            larger = field == 'throughput_bytes_per_second'
            assert stats['improvement_direction'] == ('higher' if larger else 'lower')
            assert stats['candidate_improved_pairs'] == sum((delta > 0 if larger else delta < 0) for delta in deltas)
        print(f'{field:28} {q[0][0]:13,.3f} {q[1][0]:13,.3f} {statistics.median(deltas):+15,.3f}')

validate('native-warm-partial', 9, 'ext4', False)
validate('tmpfs-warm', 20, 'tmpfs', True)

smoke = root / 'cold-source-smoke'
report = json.loads((smoke / 'report.json').read_bytes())
assert report['status'] == 'passed' and report['cache_state'] == 'cold'
assert len(report['raw_commands']) == 4
series, = report['series']
assert series['bytes'] == 1_000_009 and series['size_unit'] == 'bytes_smoke'
for pair in series['pairs']:
    for receipt in pair.values():
        assert receipt['cache']['verified'] and receipt['cache']['resident_pages'] == 0
verify_raw(smoke, report)

for size in (10, 100):
    preflight = root / f'capacity-{size}gb'
    report = json.loads((preflight / 'report.json').read_bytes())
    assert report['status'] == 'failed' and not report['series'] and not report['cleanup']
    assert 'insufficient capacity before fixture creation' in report['error']
    assert report['capacity']['required_bytes'] == 2 * size * 1_000_000_000 + 256 * 1024**2
    assert not report['raw_commands'] and not verify_raw(preflight, report)
