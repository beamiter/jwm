# JWM Files: Orca reads the right same-name preview after a caret reset

This is an isolated X11 correctness pilot, not a latency benchmark or general
screen-reader certification. No application code, settings, or default
shortcuts were changed.

## What passed

[Run 47772579673](https://github.com/beamiter/jwm/actions/runs/47772579673/job/146472227415)
checked out experiment `ef06e9f5c7dbb7309d9fb482b4de1d229f5408c5` on
Ubuntu 26.04 with GTK 4.22.4, Orca 50.3 and AT-SPI 2.60.4. It used
private Openbox/Xvfb, D-Bus, a Speech Dispatcher connection and a capture sink.

1. On each selected same-name result, Space opened the preview and Tab
   moved focus to the read-only body. An independent AT-SPI client
   checked the exact path, body and process.
2. Native Home → End → Home moved the focused text caret. The observer
   verified offsets 0 → 13 → 0 for alpha and 0 → 12 → 0 for beta. The same
   sequence was used on a stock, read-only GtkTextView.
3. After two observed quiet intervals, native keypad 8 (`KP_Up`, Orca
   desktop layout) requested the current review line, with no Find action.
4. The correct utterance began and ended in both previews. There was no
   completed utterance of the other preview's body after the command.
   Escape returned focus to the exact result in both cases.

| Preview | Expected and completed text | Speech Dispatcher ID | Captured PCM frames with absolute amplitude ≥256 |
| --- | --- | ---: | ---: |
| Alpha | alpha compass | 33 | 10,388 |
| Beta | beta lantern | 46 | 9,782 |

The full Files lifecycle (including close, reopen, renamed-result selection,
and copy) passed with Orca active and in a separate private X11 session on
the same runner with AT-SPI enabled but no Orca process. The
[artifact](https://github.com/beamiter/jwm/actions/runs/47772579673/artifacts/16039656665)
was verified at SHA-256
`f0628243b002ff7d6313829623e1987d2931930d3fb39fac8c011fba9d1adc08`.
Its exact utterance receipts match the job log, and amplitude counts
were recomputed from mono signed-16-bit 16 kHz WAV captures. The captures
are non-silent evidence, not audio transcription.

## Reverse-order check

[Run 47773846459](https://github.com/beamiter/jwm/actions/runs/47773846459/job/146476306178)
checked out `c6141222319d8d9ebc6e80bbb9563b94f2dbcfe8` and reversed
the order without changing application code. Beta then alpha completed
with correct exact text, IDs 33 and 46, and 9,694 and 10,362 above-threshold
PCM frames respectively. Escape returned to the exact selected result.
The full active and no-Orca lifecycle checks both passed again.
The [artifact](https://github.com/beamiter/jwm/actions/runs/47773846459/artifacts/16040255468)
has ZIP SHA-256
`663eee87400dae625f0af18183dad5cc9247dde2ec00816b4f91ad81b51c22ce`;
the exact job receipts and WAV counts were independently verified.

## What the controls rule out

- [Bare keypad 8 without caret reset](https://github.com/beamiter/jwm/actions/runs/47769930749)
  did not complete the correct line for either Files preview on that
  execution. The stock control worked. The Files handler reviewed the
  title or result path rather than reliably reading the body. The alpha
  body also appeared in focus speech but was cancelled; this was not
  counted as completion.
- [First caret-reset run](https://github.com/beamiter/jwm/actions/runs/47771249313)
  spoke both correct bodies and restored focus, then hit GLib critical
  messages during later lifecycle checks and failed the full fixture.
  The isolated same-runner comparison in the later run did not reproduce
  that failure. Its cause remains unresolved.
- [Geometry control](https://github.com/beamiter/jwm/actions/runs/47768549066):
  on GTK 4.22.4 the stock view and four Files preview observations passed
  AT-SPI character/range extents and coordinate-to-offset checks, including
  beta remaining current before and after a held alpha read drained.
  On GTK 4.14.5, the geometry query failed for both stock and Files;
  text and focus receipts were still valid. Geometry is not a speech test.

This demonstrates the stated caret-reset procedure for one pair per order.
It does not establish bare keypad 8, Orca Find, automatic reading,
continuous Say All, Wayland parity or real hardware audio. The initial
negative and partial runs remain in the evidence; no flaky gate was bypassed.
