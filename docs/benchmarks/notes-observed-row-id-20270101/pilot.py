#!/usr/bin/env python3
"""Explore actual SQLite reconciliation, not filesystem or full Notes GUI."""
import sqlite3, random, time, csv, hashlib, statistics, sys
from pathlib import Path
N=100_000
SCHEMA="""CREATE TABLE documents(id INTEGER PRIMARY KEY,path BLOB UNIQUE NOT NULL,stamp TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,normalized TEXT NOT NULL,modified INTEGER NOT NULL,nanos INTEGER NOT NULL);
CREATE VIRTUAL TABLE document_search USING fts5(normalized,content=documents,content_rowid=id,tokenize='trigram');
CREATE TRIGGER document_insert AFTER INSERT ON documents BEGIN INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END;
CREATE TRIGGER document_delete AFTER DELETE ON documents BEGIN INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized); END;
CREATE TRIGGER document_update AFTER UPDATE ON documents WHEN old.id IS NOT new.id OR old.normalized IS NOT new.normalized BEGIN INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized); INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END;"""
UPSERT="""INSERT INTO documents(path,stamp,title,body,normalized,modified,nanos) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,title=excluded.title,body=excluded.body,normalized=excluded.normalized,modified=excluded.modified,nanos=excluded.nanos"""
def row(i, depth, changed=False):
    # Non-UTF8 filename bytes retained; no file or user data.
    path=(b'/notebook/'+b'folder-0123456789abcdef/'*depth+f'{i:06}'.encode()+bytes([255 if i%29==0 else 97])+b'.md')
    return (path,f'stamp-{"c" if changed else "a"}-{i}',f'title {i}',f'body {"changed" if changed else "original"} {i}',f'body {"changed" if changed else "original"} {i}',i+int(changed),i%19)
def digest(c):
    h=hashlib.sha256()
    for r in c.execute('SELECT * FROM documents ORDER BY id'):
        h.update(repr(r).encode())
    for expr in ('"original"','"changed"','"999"'):
        h.update(repr(c.execute('SELECT rowid FROM document_search WHERE document_search MATCH ? ORDER BY rowid',(expr,)).fetchall()).encode())
    return h.hexdigest()
def one(c, arm, rows, verify):
    c.execute('BEGIN IMMEDIATE')
    if arm=='A':
        c.execute('CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID')
        lookup='SELECT stamp FROM documents WHERE path=?1'
        missing='path NOT IN(SELECT path FROM observed)'
    else:
        c.execute('CREATE TEMP TABLE observed(id INTEGER PRIMARY KEY)')
        lookup='SELECT stamp,id FROM documents WHERE path=?1'
        missing='id NOT IN(SELECT id FROM observed)'
    l,w,o=c.cursor(),c.cursor(),c.cursor()
    start=time.perf_counter_ns()
    for r in rows:
        old=l.execute(lookup,(r[0],)).fetchone()
        if old is None or old[0]!=r[1]:
            if arm=='B': observed=w.execute(UPSERT+' RETURNING id',r).fetchone()[0]
            else: w.execute(UPSERT,r)
        elif arm=='B': observed=old[1]
        o.execute('INSERT INTO observed VALUES(?1)',(r[0] if arm=='A' else observed,))
    walk=time.perf_counter_ns()
    n=c.execute('SELECT EXISTS(SELECT 1 FROM documents WHERE '+missing+')').fetchone()[0]
    if n: c.execute('DELETE FROM documents WHERE '+missing)
    stop=time.perf_counter_ns()
    pages=c.execute('PRAGMA temp.page_count').fetchone()[0]
    size=c.execute('PRAGMA temp.page_size').fetchone()[0]
    proof=digest(c) if verify else None
    c.rollback()
    return (walk-start)/1e6,(stop-walk)/1e6,(stop-start)/1e6,pages*size,proof
def run(depth):
    c=sqlite3.connect(':memory:')
    c.executescript(SCHEMA)
    c.executemany(UPSERT,(row(i,depth) for i in range(N)))
    c.commit()
    rng=random.Random(124)
    ids=list(range(N));rng.shuffle(ids)
    variants={
      'warm': [row(i,depth) for i in ids],
      'sparse': [row(i,depth, i%1000==0) for i in ids if i%997!=0]+[row(N+i,depth) for i in range(100)],
      'changed': [row(i,depth, i%10==0) for i in ids if i%101!=0]+[row(N+i,depth) for i in range(1000)]}
    with open(f'pairs-{depth}.csv','w',newline='') as output:
        writer=csv.writer(output);writer.writerow(['case','pair','order','arm','stage_ms','remove_ms','total_ms','temp_bytes','proof'])
        for mode,rows in variants.items():
            a=one(c,'A',rows,True);b=one(c,'B',rows,True)
            assert a[-1]==b[-1], (mode,a[-1],b[-1])
            print(depth,mode,'proof',a[-1],flush=True)
            for pair,order in enumerate(('AB','BA','AA','AB','BA','AA','AB','BA','AA','AA')):
                for arm in order:
                    result=one(c,arm,rows,False)
                    writer.writerow([mode,pair,order,arm,*result[:-1],a[-1]]);output.flush()
            print(depth,mode,'done',flush=True)
    c.close()
if __name__=='__main__':
    print('sqlite',sqlite3.sqlite_version,flush=True)
    run(int(sys.argv[1]))
