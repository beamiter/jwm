//! Production layout algorithms plus the final hinted resize planner, including
//! tiny-gap degeneracy and intentional overlapping layout families.
use super::layout::*;
use super::master_resize::*;
use super::types::Rect;

type Calculate = fn(&LayoutParams, &[LayoutClient<u32>]) -> Vec<LayoutResult<u32>>;
const LAYOUTS: &[(&str, Calculate)] = &[
    ("tile", calculate_tile),
    ("fibonacci", calculate_fibonacci),
    ("centeredmaster", calculate_centered_master),
    ("bstack", calculate_bstack),
    ("grid", calculate_grid),
    ("deck", calculate_deck),
    ("threecol", calculate_three_col),
    ("tatami", calculate_tatami),
    ("monocle", calculate_monocle),
    ("fullscreen", calculate_fullscreen),
    ("vstack", calculate_vstack),
];
fn overlap(a: ResizeFrame<u32>, b: ResizeFrame<u32>) -> bool {
    let (ax, ay, bx, by) = (
        i64::from(a.rect.x),
        i64::from(a.rect.y),
        i64::from(b.rect.x),
        i64::from(b.rect.y),
    );
    ax < bx + i64::from(b.rect.w) + 2 * i64::from(b.border)
        && bx < ax + i64::from(a.rect.w) + 2 * i64::from(a.border)
        && ay < by + i64::from(b.rect.h) + 2 * i64::from(b.border)
        && by < ay + i64::from(a.rect.h) + 2 * i64::from(a.border)
}
fn verify(frames: &[ResizeFrame<u32>], out: &[ResizeFrame<u32>]) {
    assert_eq!(frames.len(), out.len());
    for i in 0..frames.len() {
        assert_eq!(frames[i].client, out[i].client);
        assert!(out[i].rect.w > 0 && out[i].rect.h > 0);
        for j in i + 1..frames.len() {
            if !overlap(frames[i], frames[j]) {
                assert!(!overlap(out[i], out[j]), "new overlap {i},{j}: {out:?}");
            }
        }
    }
}
#[test]
fn all_native_layouts_resize_both_axes_without_new_overlaps_or_arrange_drift() {
    let fit = |_: u32, w, h| (w, h);
    let mut accepted = 0;
    for &(name, calculate) in LAYOUTS {
        for (width, height) in [(1600, 900), (900, 1600), (91, 73), (1, 1)] {
            for n in [1, 2, 4, 7, 13] {
                for masters in [0, 1, 2, n + 2] {
                    for requested_gap in [0, 10, 50] {
                        let gap = if matches!(name, "monocle" | "fullscreen") {
                            0
                        } else {
                            requested_gap
                        };
                        let border = if name == "fullscreen" { 0 } else { 2 };
                        let p = LayoutParams {
                            screen_area: Rect::new(-1600, 40, width, height),
                            n_master: masters,
                            m_fact: 0.55,
                            gap,
                        };
                        let clients: Vec<_> = (0..n)
                            .map(|key| LayoutClient {
                                key,
                                factor: 1.0,
                                border_w: border,
                            })
                            .collect();
                        let frames: Vec<_> = calculate(&p, &clients)
                            .into_iter()
                            .map(|r| ResizeFrame {
                                client: r.key,
                                rect: r.rect,
                                border,
                            })
                            .collect();
                        for anchor in &frames {
                            for horizontal in [true, false] {
                                for delta in [-0.12, 0.12] {
                                    let start = intent_from_rect(
                                        anchor.client,
                                        anchor.rect,
                                        p.screen_area,
                                        gap,
                                        border,
                                    );
                                    let wanted = adjust_intent(start, horizontal, delta).unwrap();
                                    if let Some((effective, out)) = bounded_plan(
                                        p.screen_area,
                                        gap,
                                        &frames,
                                        start,
                                        wanted,
                                        &fit,
                                    ) {
                                        verify(&frames, &out);
                                        accepted += 1;
                                        assert_eq!(
                                            out,
                                            exact_plan(
                                                p.screen_area,
                                                gap,
                                                &frames,
                                                effective,
                                                &fit
                                            )
                                            .unwrap()
                                        );
                                        if width >= 900 && frames.len() == 1 && delta < 0.0 {
                                            let resized = out
                                                .iter()
                                                .find(|f| f.client == anchor.client)
                                                .unwrap();
                                            assert!(
                                                if horizontal {
                                                    resized.rect.w < anchor.rect.w
                                                } else {
                                                    resized.rect.h < anchor.rect.h
                                                },
                                                "{name} singleton did not shrink"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(accepted > 10000);
}
#[test]
fn scrolling_columns_preserve_separation_and_resize_width_and_single_row_height() {
    let p = ScrollingParams {
        screen_area: Rect::new(-1600, 40, 1600, 900),
        column_width_ratio: 0.55,
        column_width_factors: vec![1.0; 3],
        gap: 10,
        viewport_x: 0.0,
    };
    let columns = vec![
        vec![LayoutClient {
            key: 0,
            factor: 1.0,
            border_w: 2,
        }],
        vec![
            LayoutClient {
                key: 1,
                factor: 1.0,
                border_w: 2,
            },
            LayoutClient {
                key: 2,
                factor: 1.0,
                border_w: 2,
            },
        ],
        vec![LayoutClient {
            key: 3,
            factor: 1.0,
            border_w: 2,
        }],
    ];
    let (results, _) = calculate_scrolling(&p, &columns, 0);
    let frames: Vec<_> = results
        .into_iter()
        .map(|r| ResizeFrame {
            client: r.key,
            rect: r.rect,
            border: 2,
        })
        .collect();
    for horizontal in [true, false] {
        let start = intent_from_rect(0, frames[0].rect, p.screen_area, p.gap, 2);
        let wanted = adjust_intent(start, horizontal, -0.1).unwrap();
        let (_, out) = bounded_plan(p.screen_area, p.gap, &frames, start, wanted, &|_, w, h| {
            (w, h)
        })
        .unwrap();
        verify(&frames, &out);
        assert!(if horizontal {
            out[0].rect.w < frames[0].rect.w
        } else {
            out[0].rect.h < frames[0].rect.h
        });
    }
}
#[test]
fn tiny_grid_and_vstack_cannot_gain_the_reviewed_overlap() {
    for (calculate, n, gap, anchor) in [
        (calculate_grid as Calculate, 4, 50, 1),
        (calculate_vstack as Calculate, 7, 10, 0),
    ] {
        let p = LayoutParams {
            screen_area: Rect::new(-1600, 40, 91, 73),
            n_master: 1,
            m_fact: 0.55,
            gap,
        };
        let clients: Vec<_> = (0..n)
            .map(|key| LayoutClient {
                key,
                factor: 1.0,
                border_w: 2,
            })
            .collect();
        let frames: Vec<_> = calculate(&p, &clients)
            .into_iter()
            .map(|r| ResizeFrame {
                client: r.key,
                rect: r.rect,
                border: 2,
            })
            .collect();
        let start = intent_from_rect(anchor, frames[anchor as usize].rect, p.screen_area, gap, 2);
        let wanted = adjust_intent(start, true, 0.12).unwrap();
        if let Some((_, out)) =
            bounded_plan(p.screen_area, gap, &frames, start, wanted, &|_, w, h| {
                (w, h)
            })
        {
            verify(&frames, &out);
        }
    }
}
#[test]
fn hundred_rearranges_and_output_roundtrips_do_not_accumulate_geometry() {
    let clients: Vec<_> = (0..4)
        .map(|key| LayoutClient {
            key,
            factor: 1.0,
            border_w: 2,
        })
        .collect();
    for &(name, calculate) in LAYOUTS {
        let gap = if matches!(name, "monocle" | "fullscreen") {
            0
        } else {
            10
        };
        let mut p = LayoutParams {
            screen_area: Rect::new(-1600, 40, 1600, 900),
            n_master: 2,
            m_fact: 0.55,
            gap,
        };
        let calc = |p: &LayoutParams| {
            calculate(p, &clients)
                .into_iter()
                .map(|r| ResizeFrame {
                    client: r.key,
                    rect: r.rect,
                    border: 2,
                })
                .collect::<Vec<_>>()
        };
        let frames = calc(&p);
        let start = intent_from_rect(1, frames[1].rect, p.screen_area, gap, 2);
        let wanted = adjust_intent(start, true, -0.08).unwrap();
        if let Some((intent, expected)) =
            bounded_plan(p.screen_area, gap, &frames, start, wanted, &|_, w, h| {
                (w, h)
            })
        {
            for _ in 0..100 {
                assert_eq!(
                    expected,
                    exact_plan(p.screen_area, gap, &calc(&p), intent, &|_, w, h| (w, h)).unwrap()
                );
            }
            p.screen_area = Rect::new(100, 200, 1200, 700);
            let changed = calc(&p);
            if let Some(out) = exact_plan(p.screen_area, gap, &changed, intent, &|_, w, h| (w, h)) {
                verify(&changed, &out);
            }
            p.screen_area = Rect::new(-1600, 40, 1600, 900);
            assert_eq!(
                expected,
                exact_plan(p.screen_area, gap, &calc(&p), intent, &|_, w, h| (w, h)).unwrap()
            );
        }
    }
}

mod bounded_plan_regression {
    use super::*;

    fn fixture(count: usize, mixed_borders: bool) -> (Rect, Vec<ResizeFrame<u32>>) {
        let mut x = -1000;
        let frames: Vec<_> = (0..count)
            .map(|index| {
                let border = if mixed_borders {
                    [0, 1, 3, 2][index % 4]
                } else {
                    0
                };
                let frame = ResizeFrame {
                    client: index as u32 + 17,
                    rect: Rect::new(x, 40, 96, 600 - 2 * border),
                    border,
                };
                x += 96 + 2 * border;
                frame
            })
            .collect();
        (Rect::new(-1000, 40, x + 1000, 600), frames)
    }

    // Reference search deliberately calls the public exact planner afresh for
    // each probe. It shares no scratch storage or coordinate preparation with
    // bounded_plan, and records whether probes alternate between success/fail.
    fn reference(
        area: Rect,
        frames: &[ResizeFrame<u32>],
        start: ResizeIntent<u32>,
        wanted: ResizeIntent<u32>,
        fit: &impl Fn(u32, i32, i32) -> (i32, i32),
        trace: &mut Vec<bool>,
    ) -> Option<(ResizeIntent<u32>, Vec<ResizeFrame<u32>>)> {
        if start.client != wanted.client || !wanted.width.is_finite() || !wanted.height.is_finite()
        {
            return None;
        }
        let mut probe = |intent| {
            let plan = exact_plan(area, 0, frames, intent, fit);
            trace.push(plan.is_some());
            plan
        };
        if let Some(plan) = probe(wanted) {
            return Some((wanted, plan));
        }
        let mut result = (start, probe(start)?);
        let (mut accepted, mut rejected) = (0.0, 1.0);
        for _ in 0..32 {
            let t = (accepted + rejected) / 2.0;
            let intent = ResizeIntent {
                client: wanted.client,
                width: start.width + (wanted.width - start.width) * t,
                height: start.height + (wanted.height - start.height) * t,
            };
            if let Some(plan) = probe(intent) {
                accepted = t;
                result = (intent, plan);
            } else {
                rejected = t;
            }
        }
        Some(result)
    }

    #[test]
    fn minimum_width_boundary_has_independent_pixel_expectation_and_mixed_probe_results() {
        let area = Rect::new(0, 0, 1000, 600);
        let frames = [
            ResizeFrame {
                client: 10,
                rect: Rect::new(0, 0, 500, 600),
                border: 0,
            },
            ResizeFrame {
                client: 20,
                rect: Rect::new(500, 0, 500, 600),
                border: 0,
            },
        ];
        let start = intent_from_rect(10, frames[0].rect, area, 0, 0);
        let wanted = ResizeIntent {
            width: 0.99,
            ..start
        };
        let fit = |_: u32, w: i32, h| (w.max(200), h);
        let mut trace = Vec::new();
        let expected = reference(area, &frames, start, wanted, &fit, &mut trace).unwrap();
        let actual = bounded_plan(area, 0, &frames, start, wanted, &fit).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            trace.len(),
            34,
            "failed request, feasible start and 32 bisections"
        );
        assert!(trace[2..].windows(2).any(|pair| pair == [true, false]));
        assert!(trace[2..].windows(2).any(|pair| pair == [false, true]));
        assert_eq!(
            actual.1,
            [
                ResizeFrame {
                    client: 10,
                    rect: Rect::new(0, 0, 800, 600),
                    border: 0
                },
                ResizeFrame {
                    client: 20,
                    rect: Rect::new(800, 0, 200, 600),
                    border: 0
                },
            ]
        );
        assert!(actual.0.width > 0.8 && actual.0.width < 0.800_500_001);
        assert!(
            exact_plan(
                area,
                0,
                &frames,
                ResizeIntent {
                    width: 0.801,
                    ..actual.0
                },
                &fit
            )
            .is_none()
        );
    }

    #[test]
    fn bisection_matches_fresh_exact_plans_across_borders_and_preserves_input_order() {
        for count in [2, 8, 32] {
            for mixed in [false, true] {
                let (area, frames) = fixture(count, mixed);
                let anchor = frames[0];
                let start = intent_from_rect(anchor.client, anchor.rect, area, 0, anchor.border);
                let fit = |_: u32, w: i32, h: i32| (w.max(32), h.max(24));
                let mut reordered = frames.clone();
                reordered.reverse();
                for input in [&frames, &reordered] {
                    for wanted in [
                        ResizeIntent {
                            width: 0.90,
                            ..start
                        },
                        ResizeIntent {
                            width: 0.005,
                            ..start
                        },
                        ResizeIntent {
                            height: 0.02,
                            ..start
                        },
                    ] {
                        let expected = reference(area, input, start, wanted, &fit, &mut Vec::new());
                        let actual = bounded_plan(area, 0, input, start, wanted, &fit);
                        assert_eq!(
                            actual, expected,
                            "count={count} mixed={mixed} request={wanted:?}"
                        );
                        let (intent, out) = actual.unwrap();
                        verify(input, &out);
                        assert_eq!(out, exact_plan(area, 0, input, intent, &fit).unwrap());
                        assert!(
                            out.iter()
                                .all(|frame| frame.rect.w >= 32 && frame.rect.h >= 24)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_invalid_start_cannot_reuse_a_preceding_successful_partial_plan() {
        let (area, frames) = fixture(8, true);
        let start = intent_from_rect(frames[0].client, frames[0].rect, area, 0, frames[0].border);
        let wanted = ResizeIntent {
            width: 0.90,
            ..start
        };
        let fit = |_: u32, w: i32, h| (w.max(32), h);
        for invalid in [
            ResizeIntent {
                width: f64::NAN,
                ..start
            },
            ResizeIntent {
                width: -0.1,
                ..start
            },
            ResizeIntent {
                height: 1.1,
                ..start
            },
            ResizeIntent {
                client: 999,
                ..start
            },
        ] {
            assert!(bounded_plan(area, 0, &frames, start, wanted, &fit).is_some());
            assert!(reference(area, &frames, invalid, wanted, &fit, &mut Vec::new()).is_none());
            assert!(bounded_plan(area, 0, &frames, invalid, wanted, &fit).is_none());
        }
        let infeasible = |_: u32, w: i32, h| (w.max(area.w), h);
        assert!(bounded_plan(area, 0, &frames, start, wanted, &infeasible).is_none());
    }

    #[cfg(feature = "alloc-counter")]
    #[test]
    #[ignore = "process-wide allocation counter, run alone with --test-threads=1 and --release"]
    fn minimum_width_bisection_allocation_profile() {
        use std::{cell::Cell, hint::black_box, time::Instant};

        const REPETITIONS: u32 = 128;
        for count in [2, 8, 32] {
            for mixed in [false, true] {
                let (area, frames) = fixture(count, mixed);
                let anchor = frames[0];
                let start = intent_from_rect(anchor.client, anchor.rect, area, 0, anchor.border);
                let wanted = ResizeIntent {
                    width: 0.90,
                    ..start
                };
                let fit = |_: u32, w: i32, h| (w.max(32), h);
                let expected = reference(area, &frames, start, wanted, &fit, &mut Vec::new());
                assert!(expected.is_some());
                assert_eq!(
                    bounded_plan(area, 0, &frames, start, wanted, &fit),
                    expected
                );
                let probes = Cell::new(0);
                let counted_fit = |key, w: i32, h| {
                    if key == anchor.client {
                        probes.set(probes.get() + 1);
                    }
                    (w.max(32), h)
                };
                assert_eq!(
                    bounded_plan(area, 0, &frames, start, wanted, &counted_fit),
                    expected
                );
                assert_eq!(
                    probes.get(),
                    34,
                    "each measured request must enter all 32 bisections"
                );
                for _ in 0..4 {
                    black_box(bounded_plan(area, 0, &frames, start, wanted, &fit));
                }
                let timer = Instant::now();
                let before = crate::alloc_counter::current().unwrap();
                for _ in 0..REPETITIONS {
                    black_box(bounded_plan(
                        black_box(area),
                        0,
                        black_box(&frames),
                        start,
                        wanted,
                        &fit,
                    ));
                }
                let allocations = crate::alloc_counter::current().unwrap() - before;
                let elapsed = timer.elapsed();
                eprintln!(
                    "bounded_plan frames={count} mixed_borders={mixed} probes=34 repetitions={REPETITIONS} allocations={allocations} allocations_per_call={:.2} ns_per_call={}",
                    allocations as f64 / f64::from(REPETITIONS),
                    elapsed.as_nanos() / u128::from(REPETITIONS),
                );
            }
        }
    }
}
