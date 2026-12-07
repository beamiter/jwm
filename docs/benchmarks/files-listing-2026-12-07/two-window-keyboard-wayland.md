# Files: deferred Home in two native Sway/Wayland windows

A native Wayland follow-up to the [X11 keyboard baseline](two-window-keyboard-x11.md).
It uses the same deferred Home behavior; there is no runtime change. The
focused subject starts loading a warm 100,000-entry folder. In the solo
arm the peer remains on a one-row anchor; in the overlap arm the peer
starts loading its own warm 100,000-entry folder in the same GTK turn.

| Subject-window interval (ms) | Solo P50 / P95 | Peer loading P50 / P95 |
| --- | ---: | ---: |
| Location request → first correct provisional paint | 63.083 / 71.833 | 76.586 / 90.416 |
| First paint → GTK receives Home | 15.672 / 16.866 | 18.009 / 18.791 |
| GTK receives Home → exact model selection | 156.874 / 160.639 | 156.342 / 163.236 |
| Location request → exact model selection | 234.215 / 243.443 | 252.041 / 267.629 |
| Location request → committed list paint | 248.065 / 256.604 | 266.109 / 280.975 |

The subject took longer to select from request in 30 of 32 paired
blocks. The median paired increase was 16.330 ms. Time after GTK actually
received Home did not consistently increase (14 of 32 pairs slower with
the peer loading). Those differences are measured **within one Sway
runner**, not a ranking relative to X11.

## Evidence and limits

- [Release test run](https://github.com/beamiter/jwm/actions/runs/47749875800)
  checked out `4a5feb2a29a33ef5a23a5bdb341a443dd3359fd2`; production
  source descends unchanged from `600dbf4bb3b062edf84e44fc5dea5be30d9e4811`.
  Four logical CPUs, Ubuntu 24.04 runner, kernel `7.0.0-1020-azure`,
  private Sway nested under Xvfb, Xwayland disabled, Cairo renderer,
  disposable HOME, XDG and D-Bus state.
- GTK reports `GdkWaylandDisplay`; Sway reports two visible native
  `xdg_shell` surfaces from the exact Files process. The subject and
  peer were identified by their distinct initial titles and stable
  container IDs (6 and 5); rects `[640,0,640,800]` and
  `[0,25,640,775]` are side-by-side without overlap. The subject
  happened to be the right-hand tile. Input focus targets the fixed
  subject container, not a screen side.
- The native key is injected with `wtype` and counted only when the
  correct focused GTK primary list receives it while showing exactly
  64 provisional rows. Exact committed row identity plus a single
  selected item are required. All 64 timed attempts selected the
  correct file. Four committed-Home controls took 0.154–0.223 ms after
  GTK delivery; four no-key controls stayed unselected. In all four
  late supersessions after provisional Home, no old model committed
  or transferred selection to the replacement folder; the peer still
  fully committed. No input opened any window or preview.
- [Raw receipts](two-window-keyboard-wayland.receipts.txt) match the
  run log and SHA-256 checked artifact `16030082085`:
  `fb1a659e5bead1464c71212884a23a2f9d84ea7a288a7bf4032c04f742f5090d`.
  P50 is median and P95 is nearest rank. The separate [eight-pair
  pilot](https://github.com/beamiter/jwm/actions/runs/47748555838) is not
  pooled. The first-paint-to-Home interval includes input harness delay.
  This does not prove selection-highlight pixels, physical display
  presentation, hardware timing, or behavior on JWM's own compositor.

Run **Files two-window native Wayland keyboard** on demand in GitHub
Actions. The harness also runs on same-repository pull requests changing
its sources, with no routine master-push benchmark.
