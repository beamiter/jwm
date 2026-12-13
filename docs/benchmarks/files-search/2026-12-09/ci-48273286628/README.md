# Opt-in JWM Files catalogue versus Folio on 100,000 files

[CI 48273286628](https://github.com/beamiter/jwm/actions/runs/48273286628) ran 32 paired, interleaved first-search-to-correct-open tasks on the same private Arch X11 display with a warmed corpus and fresh application processes. The pinned adapter verified both visible result parents/selection, exact relative path and content digest for two same-name files, and a common GTK frame-clock after-paint endpoint. All 64 opens were exact; all 32 JWM queries logged the opt-in route.

| App | P50 (ms) | P95 (ms) | Actions | Correct |
| --- | ---: | ---: | ---: | ---: |
| JWM Files (experimental catalogue) | 598.897 | 630.175 | 5 | 32/32 |
| Folio v0.8.5 | 664.933 | 686.688 | 4 | 32/32 |

JWM was faster in 31 of 32 pairs with a 67.674 ms median paired advantage. Folio still needed one fewer action. This proves neither default-build superiority nor overall SOTA; no Finder, physical display, cold disk or Wayland timing is included. Do not combine these values numerically with separate-host benchmarks.

JWM diagnostic commit `3c2754ce669cd7a97947572bd15c38c2d77446d8` on the pinned opt-in candidate; Folio `155b807249958fdda04a0a4e924b8bc9cec195e2`; adapter `1687ef34d0187502ad59160ce648802ce1ede62b`. P95 is nearest rank. Artifact 16269212535 archive SHA-256: `43b42c69a973a9fabe1e2d16b7452bc9b62cf5e768784c5d439b234433f3107d`. Download the archive from the Actions run, verify that digest, then run `python3 audit.py <archive.zip>` from this directory to verify route markers, timing and receipts. The earlier diagnostic had exact opens but failed to activate the candidate in the private profile and is not an opt-in performance result.
