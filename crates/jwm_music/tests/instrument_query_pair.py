#!/usr/bin/python3
"""Instrument exact pinned Music revisions in disposable benchmark worktrees.

No sleeps, gates, query contents or product source modifications are published.
Both builds observe the first SQLite VM callback and first superseded callback.
The baseline continues its original query; the candidate retains cancellation.
"""
import argparse
from pathlib import Path
import subprocess

REVISIONS = {
    "baseline": "850f9cba1a1e1ce823a84a1e80d313ca3f27fef0",
    "candidate": "2eb4467a257df6cf78333e2eda1e04df0725d747",
}
HOOK = """{
            let mut entered = false;
            let mut stale = false;
            move || {
                if !entered {
                    entered = true;
                    eprintln!("MUSIC_QUERY_TEST vm");
                }
                let obsolete = !active();
                if obsolete && !stale {
                    stale = true;
                    eprintln!("MUSIC_QUERY_TEST stale");
                }
                RETURN
            }
        }"""


def replace_once(source, old, new):
    if source.count(old) != 1:
        raise ValueError(f"expected exactly one source anchor: {old[:100]}")
    return source.replace(old, new, 1)


def transform(variant, manifest, lib, app):
    app = replace_once(app, "dispatch_latest_queries(jobs, latest, |id, query| {",
                       'dispatch_latest_queries(jobs, latest, |id, query| {\n'
                       '        eprintln!("MUSIC_QUERY_TEST start {id}");')
    if variant == "baseline":
        app = replace_once(app, "    library: jwm_music::Result<Library>,\n    latest: &AtomicU64,",
                           "    mut library: jwm_music::Result<Library>,\n    latest: &Arc<AtomicU64>,")
        manifest = replace_once(manifest, 'features = ["bundled"]',
                                'features = ["bundled", "hooks"]')
        helper = """
    pub fn search_with_query_probe(
        &mut self, query: &str, limit: usize,
        active: impl Fn() -> bool + Send + 'static,
    ) -> Result<Vec<Track>> {
        self.connection.progress_handler(10_000, Some(HOOK))?;
        let result = self.search(query, limit);
        self.connection.progress_handler(0, None::<fn() -> bool>)?;
        result
    }

""".replace("HOOK", HOOK.replace("RETURN", "false"))
        lib = replace_once(lib, "    fn search_revision(&self) -> Result<SearchRevision> {",
                           helper + "    fn search_revision(&self) -> Result<SearchRevision> {")
        app = replace_once(
            app, "        let result = library\n            .as_ref()\n"
            "            .map_err(|error| error.to_string())\n"
            "            .and_then(|library| library.search(query, 50).map_err(|error| error.to_string()));",
            "        let generation = Arc::clone(latest);\n"
            "        let result = library\n            .as_mut()\n"
            "            .map_err(|error| error.to_string())\n"
            "            .and_then(|library| library.search_with_query_probe(query, 50, move || {\n"
            "                generation.load(Ordering::Acquire) == id\n"
            "            }).map_err(|error| error.to_string()));")
    elif variant == "candidate":
        lib = replace_once(lib, "Some(move || !active())",
                           "Some(" + HOOK.replace("RETURN", "obsolete") + ")")
    else:
        raise ValueError(variant)
    # Finish before the original stale-generation and event-delivery branches.
    anchor = ("        let sent = events\n            .send(match result {" if variant == "baseline"
              else "        if latest.load(Ordering::Acquire) != id {\n            return true;\n        }")
    app = replace_once(app, anchor, '        eprintln!("MUSIC_QUERY_TEST finish {id}");\n' + anchor)
    app = replace_once(app, "            let id = generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);",
                       '            let id = generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);\n'
                       '            eprintln!("MUSIC_QUERY_TEST requested {id}");')
    app = replace_once(app, "                    list.set_sensitive(true);",
                       '                    list.set_sensitive(true);\n'
                       '                    eprintln!("MUSIC_QUERY_TEST rendered {id}");')
    return manifest, lib, app


def instrument(worktree, variant):
    assert subprocess.check_output(["git", "-C", worktree, "rev-parse", "HEAD"],
                                   text=True).strip() == REVISIONS[variant]
    assert not subprocess.check_output(["git", "-C", worktree, "status", "--porcelain"])
    paths = [worktree / "crates/jwm_music" / p
             for p in ("Cargo.toml", "src/lib.rs", "src/app.rs")]
    values = transform(variant, *(p.read_text() for p in paths))
    for path, source in zip(paths, values):
        path.write_text(source)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("variant", choices=REVISIONS)
    parser.add_argument("worktree", type=Path)
    args = parser.parse_args()
    instrument(args.worktree, args.variant)
