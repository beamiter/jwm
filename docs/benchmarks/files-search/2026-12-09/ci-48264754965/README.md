# Current-master A/B: watched filename catalogue versus staged SQL

[CI run 48264754965](https://github.com/beamiter/jwm/actions/runs/48264754965), Arch X11, one 100,000-file warmed corpus, fresh processes and 32 interleaved pairs (16 in each order). Each process opened both distinct same-name fixtures through the same search panel. The controlled viewer reported GTK after-paint; all 128 path-and-content receipts passed. Both arms took five observed actions per open. The candidate really used the opt-in route for every measured query.

| Phase | Current default P50/P95 (ms) | Experimental P50/P95 (ms) | Candidate faster |
| --- | ---: | ---: | ---: |
| First search to correct open | 900.052 / 923.144 | 432.241 / 440.704 | 32/32 |
| Repeated search to correct open | 322.438 / 330.284 | 321.940 / 353.576 | 15/32 |

The median paired first-open improvement was 469.074 ms. Repeated median latency was essentially unchanged; the nearest-rank P95 was 23.292 ms higher in this run. This is not evidence of a repeated-search improvement. Results do not establish performance versus Folio/Finder, real monitor presentation, other filesystems, or safety on a changing/mounted tree.

Default: `0464ccc59cd7862afd500f3cebf4c5068b921e6d`; experimental: `4d3675e766b231c30724e7149f5c960f64cc2336`, including diagnostic route logging only in this branch. Both used the same pinned adapter `7ff1705aa22e52544bb56c6266722b3492d359f3`. The archived source metadata binds each binary checksum to its exact commit. Artifact 16264708100 ZIP SHA-256: `250db5537a7a2e4c93271e6f44314dc75b600757b248552d075853e32fe968b7`. Download the archive from the Actions run, verify its SHA-256, then run `python3 audit.py <archive.zip>` from this directory to recompute the table and validate the manifest identity, receipt content, mode markers and timestamps. P95 uses nearest rank. No runtimes were changed or shipped by this evidence report.
