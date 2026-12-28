//! Real wp_viewport commits, production GL readback and presentation ACKs
//! on the owned 800x600 compositor. No host, hardware encoder or X server.
use super::*;
use crate::backend::wayland::state::JwmWaylandState;
use crate::remote::ScalingPolicy;
use smithay::wayland::viewporter::ViewportCachedState;

#[test]
fn desktop_upscaling_switches_storage_preserves_bars_and_handles_withdrawal() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    for policy in [ScalingPolicy::Auto, ScalingPolicy::Gpu, ScalingPolicy::Cpu] {
        let (mut server, peer) = server_and_peer(false);
        assert!(matches!(peer.recv(&mut server), Reply::Connected));
        peer.command.send(Command::PrepareDesktop(policy)).unwrap();
        let prepared = peer.recv(&mut server);
        assert!(matches!(prepared, Reply::ResizeEnabled), "{prepared:?}");
        let surface = viewer_surface(&server);
        let mut capture = None;
        for (seq, (width, height), storage) in [
            (1, (320, 240), (320, 240)),
            (2, (800, 600), (800, 600)),
            // Odd black bars (62 and 63 pixels) need fractional sampling.
            (3, (333, 198), (333, 252)),
            (4, (320, 240), (320, 240)),
            (5, (320, 240), (800, 600)),
        ] {
            if seq == 5 {
                server
                    .display
                    .handle()
                    .remove_global::<JwmWaylandState>(server.state.viewporter_state.global());
                server.roundtrip();
            }
            let color = if seq % 2 == 0 {
                [0, 0, 255]
            } else {
                [255, 0, 0]
            };
            let image = RgbImage::from_fn(width, height, |x, y| {
                if x >= width / 2 && y < height / 2 {
                    Rgb([0, 255, 0])
                } else {
                    Rgb(color)
                }
            });
            let frame =
                RecyclableDecodedFrame::new(seq, 1600, 1200, image, new_decode_buffer_pool());
            peer.command
                .send(Command::DrawFrame(Box::new(frame)))
                .unwrap();
            let drawn = peer.recv(&mut server);
            assert!(matches!(drawn, Reply::Drawn(true)), "{drawn:?}");
            let feedback = wait_feedback(&mut server, &surface);
            let buffer = committed_buffer(&surface);
            let expected = if policy == ScalingPolicy::Cpu {
                (800, 600)
            } else {
                storage
            };
            smithay::wayland::shm::with_buffer_contents(&buffer, |_, _, data| {
                assert_eq!(
                    (data.width, data.height),
                    expected,
                    "{policy:?} frame {seq}"
                );
            })
            .unwrap();
            with_states(&surface, |states| {
                let mut view = states.cached_state.get::<ViewportCachedState>();
                let current = view.current();
                if expected == (800, 600) {
                    assert!(current.src.is_none() && current.dst.is_none());
                } else {
                    assert_eq!(current.dst, Some((800, 600).into()));
                    assert!(current.src.is_some());
                }
            });
            let reader = capture.get_or_insert_with(|| Capture::new(&mut server));
            let pixels = read_viewer_pixels(&mut server, &mut gl, reader);
            let sample = |x: usize, y: usize| {
                let offset = (y * 800 + x) * 4;
                let p = &pixels[offset..offset + 4];
                [p[2], p[1], p[0]]
            };
            assert_eq!(sample(100, 120), color);
            assert_eq!(sample(700, 120), [0, 255, 0]);
            assert_eq!(sample(700, 480), color);
            if seq == 3 {
                for y in 0..600 {
                    if !(60..539).contains(&y) {
                        assert_eq!(sample(20, y), [0; 3], "bar at {y}");
                    } else if (64..535).contains(&y) {
                        assert_eq!(sample(20, y), color, "picture at {y}");
                    }
                }
            } else {
                assert_eq!(sample(0, 0), color);
                assert_eq!(sample(799, 599), color);
            }
            buffer.release();
            server.roundtrip();
            assert!(peer.poll(&mut server).presented.is_empty());
            present(&mut server, feedback);
            assert_eq!(peer.poll(&mut server).presented, [seq]);
        }
        peer.stop(&mut server);
    }
}

#[test]
fn rejected_viewports_retry_the_same_picture_without_an_early_ack() {
    let Some(mut gl) = HeadlessSmithayGles::new() else {
        return;
    };
    let (mut server, peer) = server_and_peer(false);
    assert!(matches!(peer.recv(&mut server), Reply::Connected));
    peer.command
        .send(Command::PrepareDesktop(ScalingPolicy::Auto))
        .unwrap();
    let prepared = peer.recv(&mut server);
    assert!(matches!(prepared, Reply::ResizeEnabled), "{prepared:?}");
    let surface = viewer_surface(&server);
    let image = RgbImage::from_pixel(400, 300, Rgb([255, 0, 0]));
    let frame = RecyclableDecodedFrame::new(51, 800, 600, image, new_decode_buffer_pool());
    peer.command
        .send(Command::DrawFrame(Box::new(frame)))
        .unwrap();
    assert!(matches!(peer.recv(&mut server), Reply::Drawn(true)));
    for _ in 0..2 {
        let feedback = wait_feedback(&mut server, &surface);
        let buffer = committed_buffer(&surface);
        smithay::wayland::shm::with_buffer_contents(&buffer, |_, _, data| {
            assert_eq!((data.width, data.height), (400, 300));
        })
        .unwrap();
        buffer.release();
        for callback in feedback {
            callback.discarded();
        }
        server.roundtrip();
        peer.command.send(Command::Redraw).unwrap();
        let reply = peer.recv(&mut server);
        assert!(
            matches!(&reply, Reply::Snapshot(s) if s.presented.is_empty()),
            "{reply:?}"
        );
    }
    let feedback = wait_feedback(&mut server, &surface);
    let buffer = committed_buffer(&surface);
    smithay::wayland::shm::with_buffer_contents(&buffer, |_, _, data| {
        assert_eq!((data.width, data.height), (800, 600));
    })
    .unwrap();
    let mut capture = Capture::new(&mut server);
    verify_actual_gl_pixels(&mut server, &mut gl, &mut capture);
    present(&mut server, feedback);
    assert_eq!(peer.poll(&mut server).presented, [51]);
    assert!(peer.poll(&mut server).presented.is_empty());
    peer.stop(&mut server);
}
