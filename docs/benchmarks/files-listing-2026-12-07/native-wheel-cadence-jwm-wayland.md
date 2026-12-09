# Nested Wayland wheel cadence control

This experiment tests where a timing change appears when the same native Files test
injects a wheel detent at a different cadence. It is not a runtime change, an
optimization, or evidence about physical touchpads or display presentation.

## Controlled run

In one private Xvfb → nested JWM Winit → GTK Wayland session, 32 pairs of fresh
Files processes opened warmed 100K and 1M fixtures. A single test binary alternated
0, 8, and 16 ms of intentional wait before dispatch, rotating their order across
blocks and reversing it in alternating pairs. Each process handled 12 detents.
All 768 events delivered exactly once and moved the viewport by 93 logical pixels;
the exact focus, quiet-before-injection and first/full-paint checks stayed active.
The first detent in each process has no preceding paint and is excluded from the
cadence comparison, leaving 704 samples. For comparison, reduce each phase to one
median per process, then take the median of its 32 paired differences versus the
0 ms phase, separately by directory size.

“Dispatch” is the instant immediately before launching the XTEST helper, after the
intentional wait. “GTK event” is the GTK scroll capture, and “paint” is the
client frame clock's after-paint with the qualifying adjustment. The last
column includes the whole gap from the preceding paint, so a shifted measurement
origin is not mistaken for faster wheel response.

| Entries | Planned hold vs 0 | Previous paint → dispatch | Dispatch → GTK event | GTK event → paint | Dispatch → paint | Previous paint → paint |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100K | 8 ms | +8.486 | −5.655 | +0.073 | −5.724 | +2.505 |
| 1M | 8 ms | +8.515 | −5.494 | −0.093 | −5.812 | +2.831 |
| 100K | 16 ms | +16.551 | −0.402 | −0.267 | −1.281 | +15.838 |
| 1M | 16 ms | +16.551 | −0.184 | −0.457 | −0.769 | +15.579 |

Values are milliseconds. Columns are independent medians of paired differences,
so they need not add exactly. An 8 ms hold shortened dispatch→paint in 21/32
100K processes and 19/32 1M processes; it lengthened the previous-paint-to-paint
interval in 28/32 and 27/32 respectively. The dispatch-to-paint contrast at 1M
also depends on the ordering: +0.745 ms with forward cycles and −6.518 ms with
reversed cycles (16 processes per direction). This is descriptive evidence from
one run, not a bound across machines.

In this run most of the observed 8 ms contrast was **before GTK received the
event**, not in GTK event-to-paint. The experiment does not tell which component
within the host helper, X11, Winit, compositor and client delivery path accounts
for it. It also does not explain every past GTK timing fluctuation: earlier
[unmodified-cadence](native-wheel-jwm-wayland.md) runs were separate runner
observations, not randomized comparative controls. Do not add a sleep to the
product or count the smaller dispatch interval as a performance gain. The next
useful attribution check is timestamping native axis receipt and forwarding in
the compositor on the same run, keeping the published benchmark cadence unchanged.

## Evidence

- [Exact hosted run](https://github.com/beamiter/jwm/actions/runs/47850946247),
  checkout `43e7d942f35b5e828511e98ce82a15db09d68b77`, tree
  `c32395548be34585a2acc0ca37d88cebe6071114`. GTK 4.14.5, software rendering,
  four reported CPUs, Linux 7.0.0-1018-aws, fixture filesystem reported as ext2/ext3.
- [Raw archive](https://github.com/beamiter/jwm/actions/runs/47850946247/artifacts/16072324294),
  SHA-256 `8240a165ed9e0ce1a33b1387eb3ef4220ddb8944c16e80e1bbd197a96b7fa6ab`.
  Independently checked all 1,986 ordered receipt lines against the job transcript
  and all 1,920 process-emitted lines against the archived GTK log, including the
  delay schedule, identities and displacement.
- [Per-process medians](cadence-block-medians.csv) retain all 64 process blocks
  × 3 holds and observation counts; the raw archive supplies per-detent fields.
  [Diagnostic draft #572](https://github.com/beamiter/jwm/pull/572) deliberately
  enables the altered cadence only for data collection and must not be merged.
