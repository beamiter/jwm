import sqlite3,time,random,statistics,json,sys
N=100000
def one(missing,shuffle,variant,seed):
    c=sqlite3.connect(':memory:')
    c.executescript("CREATE TABLE tracks(id INTEGER PRIMARY KEY,root_id,path TEXT UNIQUE,identity TEXT); CREATE INDEX tracks_by_root ON tracks(root_id); CREATE TEMP TABLE scan_prior(track_id INTEGER PRIMARY KEY,path TEXT,identity TEXT); CREATE UNIQUE INDEX scan_prior_path ON scan_prior(path); CREATE TEMP TABLE scan_confirmed(track_id INTEGER PRIMARY KEY); CREATE TEMP TABLE scan_seen(path TEXT PRIMARY KEY,identity TEXT NOT NULL,title TEXT,artist TEXT,album TEXT,duration REAL);")
    if variant:
        c.execute("CREATE TEMP TABLE scan_keep_paths(path TEXT PRIMARY KEY) WITHOUT ROWID")
    order=list(range(N))
    if shuffle: random.Random(seed).shuffle(order)
    pre=[(i+1, f'/music/album-{k//100:04}/track-{k:06}.flac',f'identity-{k:06}-'+('a'*80)) for i,k in enumerate(order)]
    c.executemany('INSERT INTO tracks VALUES(?,1,?,?)',pre)
    c.executemany('INSERT INTO scan_prior VALUES(?,?,?)',pre)
    # 17 changed identities, 17 new entries and deterministic removals
    bykey={k:i+1 for i,k in enumerate(order)}
    gone=set(range(missing))
    change=set(range(missing,missing+17))
    excluded=gone|change
    c.executemany('INSERT INTO scan_confirmed VALUES(?)',[(bykey[k],) for k in range(N) if k not in excluded])
    c.executemany('INSERT INTO scan_seen(path,identity,title) VALUES(?,?,?)',[(f'/music/album-{k//100:04}/track-{k:06}.flac','new','updated') for k in sorted(change)]+[(f'/new/{k}.flac','new','new') for k in range(17)])
    c.commit()
    start=time.perf_counter_ns()
    c.execute('BEGIN')
    if variant:
        c.execute('INSERT INTO scan_keep_paths SELECT p.path FROM scan_prior p JOIN scan_confirmed c ON c.track_id=p.track_id ORDER BY p.path')
        c.execute('INSERT INTO scan_keep_paths SELECT s.path FROM scan_seen s WHERE NOT EXISTS(SELECT 1 FROM scan_keep_paths k WHERE k.path=s.path)')
        keep='scan_keep_paths'
    else:
        c.execute('INSERT INTO scan_seen(path,identity) SELECT p.path,p.identity FROM scan_prior p JOIN scan_confirmed c ON c.track_id=p.track_id WHERE NOT EXISTS(SELECT 1 FROM scan_seen s WHERE s.path=p.path)')
        keep='scan_seen'
    c.commit()
    material=(time.perf_counter_ns()-start)/1e6
    pages=c.execute('PRAGMA temp.page_count').fetchone()[0]-c.execute('PRAGMA temp.freelist_count').fetchone()[0]
    start=time.perf_counter_ns()
    c.execute('BEGIN IMMEDIATE')
    removed=c.execute(f'DELETE FROM tracks WHERE root_id=1 AND path NOT IN (SELECT path FROM {keep})').rowcount
    c.commit()
    delete=(time.perf_counter_ns()-start)/1e6
    assert removed==missing
    assert c.execute('SELECT count(*) FROM tracks').fetchone()[0]==N-missing
    assert c.execute('SELECT count(*) FROM scan_seen WHERE title IS NOT NULL').fetchone()[0]==34
    assert list(c.execute('SELECT id,path,identity FROM tracks ORDER BY id'))==[entry for k,entry in zip(order,pre) if k not in gone]
    return dict(material_ms=material,delete_ms=delete,pages=pages)
for missing in map(int,sys.argv[1:] or (257,20000)):
    for shuffle in (False,True):
        for trial in range(5):
            for variant in (0,1) if trial%2==0 else (1,0):
                print(json.dumps(dict(missing=missing,shuffled=shuffle,trial=trial,variant=variant,**one(missing,shuffle,variant,trial))),flush=True)
