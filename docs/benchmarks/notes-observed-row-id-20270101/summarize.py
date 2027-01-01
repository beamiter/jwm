#!/usr/bin/env python3
"""Read actual retained paired Rust benchmark logs; no discarded samples."""
import csv, pathlib, statistics, math
here=pathlib.Path(__file__).resolve().parent
with (here/'native-module-pairs.csv').open('w',newline='') as dst:
    writer=csv.writer(dst)
    writer.writerow(['session','cpu','case','trial','a_total_ms','b_total_ms','a_reconcile_ms','b_reconcile_ms','observed','hits'])
    for session in ('ab','aa'):
        for cpu in (2,6):
            path=here/f'{session}-cpu{cpu}.log'
            text=path.read_text()
            assert 'test result: ok. 1 passed; 0 failed;' in text, path
            rows=[line.split('OBSERVED_ID_PAIR ',1)[1].split(',') for line in text.splitlines() if 'OBSERVED_ID_PAIR ' in line]
            assert len(rows)==12
            for mode in ('warm','sparse'):
                subset=[r for r in rows if r[0]==mode]
                assert len(subset)==6 and [int(r[1]) for r in subset]==list(range(6))
                assert all(int(r[6])==20000 for r in subset)
                for row in subset: writer.writerow([session,cpu,*row])
                def summary(a,b):
                    left=[float(r[a]) for r in subset];right=[float(r[b]) for r in subset]
                    return statistics.median(left),statistics.median(right),max(left),max(right),sum(y<x for x,y in zip(left,right))
                print(session,cpu,mode,'total',summary(2,3),'reconcile',summary(4,5))
