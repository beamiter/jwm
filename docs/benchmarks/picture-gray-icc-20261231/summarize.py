"""Summarize paired decoder-only receipts; do not infer UI latency."""
import collections
import csv
import statistics
import sys

for path in sys.argv[1:]:
    groups = collections.defaultdict(list)
    with open(path, newline='') as f:
        for row in csv.DictReader(f):
            groups[row['cpu'], row['file']].append(row)
    print(path)
    all_rows = [row for rows in groups.values() for row in rows]
    assert len(all_rows) == 128 and len(groups) == 16
    print('lower_peak_pairs', sum(int(row['candidate_peak_kib']) < int(row['base_peak_kib']) for row in all_rows))
    for (cpu, name), rows in sorted(groups.items()):
        assert len(rows) == 8
        assert len({r['sha256'] for r in rows}) == 1
        assert {r['pair'] for r in rows} == {str(i) for i in range(8)}
        print(cpu,name,*[round(statistics.median(float(r[key]) for r in rows),3) for key in (
            'base_ms','candidate_ms','base_peak_kib','candidate_peak_kib')])
