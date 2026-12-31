//! Retime subtitle media before the renderer clips cues to its segment.
//! GStreamer 1.20's playbin offset does not cover raw embedded text, and a
//! negative GstPad offset makes textoverlay reject cues with negative running time.
use super::*;
const RETIMED: &str = "jwm-video-subtitle-retimed";
fn time(value: i128) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(value.clamp(0, u64::MAX as i128 - 1) as u64)
}
fn retime(
    mut segment: gst::FormattedSegment<gst::ClockTime>,
    shift: i64,
) -> gst::FormattedSegment<gst::ClockTime> {
    if !segment.rate().is_finite() || segment.rate() <= 0. {
        return segment;
    }
    let start = segment.start().map_or(0, |t| t.nseconds()) as i128 - shift as i128;
    if start < 0 {
        let base = segment.base().map_or(0, |t| t.nseconds()) as i128;
        segment.set_base(time(
            base + ((-start) as f64 / segment.rate().abs()).round() as i128,
        ));
    }
    segment.set_start(time(start));
    if let Some(stop) = segment.stop() {
        segment.set_stop(time(stop.nseconds() as i128 - shift as i128));
    }
    segment
}
fn replace(event: &mut gst::Event, segment: &gst::FormattedSegment<gst::ClockTime>) {
    let offset = event.running_time_offset();
    let mut replacement = gst::event::Segment::builder(segment)
        .seqnum(event.seqnum())
        .build();
    replacement
        .get_mut()
        .unwrap()
        .set_running_time_offset(offset);
    replacement
        .get_mut()
        .unwrap()
        .structure_mut()
        .set(RETIMED, true);
    *event = replacement;
}
#[derive(Clone, Copy)]
struct ParserSeek {
    original: u64,
    shifted: u64,
}
fn shifted_seek(event: &gst::EventRef, shift: i64) -> Option<(gst::Event, ParserSeek)> {
    if shift == 0 {
        return None;
    }
    let gst::EventView::Seek(seek) = event.view() else {
        return None;
    };
    let (rate, flags, start_type, start, stop_type, stop) = seek.get();
    let gst::GenericFormattedValue::Time(Some(start)) = start else {
        return None;
    };
    if start_type != gst::SeekType::Set {
        return None;
    }
    let adjusted = time(start.nseconds() as i128 - shift as i128);
    let stop = match (stop_type, stop) {
        (gst::SeekType::Set, gst::GenericFormattedValue::Time(Some(stop))) => {
            gst::GenericFormattedValue::Time(Some(time(stop.nseconds() as i128 - shift as i128)))
        }
        (_, stop) => stop,
    };
    let mut replacement = gst::event::Seek::builder(
        rate,
        flags,
        start_type,
        gst::GenericFormattedValue::Time(Some(adjusted)),
        stop_type,
        stop,
    )
    .seqnum(event.seqnum())
    .trickmode_interval(seek.trickmode_interval())
    .build();
    replacement
        .get_mut()
        .unwrap()
        .set_running_time_offset(event.running_time_offset());
    Some((
        replacement,
        ParserSeek {
            original: start.nseconds(),
            shifted: adjusted.nseconds(),
        },
    ))
}
fn parser(pad: &gst::Pad, delay: Arc<AtomicI64>) {
    let requested = Mutex::new(None::<ParserSeek>);
    pad.add_probe(
        gst::PadProbeType::EVENT_UPSTREAM | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let Some(gst::PadProbeData::Event(event)) = info.data.as_mut() else {
                return gst::PadProbeReturn::Ok;
            };
            let shift = delay.load(Ordering::Relaxed);
            match event.view() {
                gst::EventView::Seek(_) => {
                    if let Some((replacement, state)) = shifted_seek(event, shift) {
                        if let Ok(mut requested) = requested.lock() {
                            *requested = Some(state);
                        }
                        *event = replacement;
                    } else if let Ok(mut requested) = requested.lock() {
                        *requested = None;
                    }
                }
                gst::EventView::Segment(segment) => {
                    if shift != 0
                        && let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
                    {
                        let mut segment = segment.clone();
                        let requested = requested.lock().ok().and_then(|state| *state);
                        if let Some(requested) = requested
                            && segment
                                .start()
                                .is_some_and(|start| start.nseconds() == requested.shifted)
                        {
                            // subparse already uses the shifted seek for clipping. Only
                            // add the part clamped at media zero to its running-time base.
                            let extra = shift as i128 - requested.original as i128;
                            if extra > 0 {
                                segment.set_base(time(
                                    segment.base().map_or(0, |t| t.nseconds()) as i128
                                        + (extra as f64 / segment.rate().abs()).round() as i128,
                                ));
                            }
                        } else {
                            segment = retime(segment, shift);
                        }
                        replace(event, &segment);
                    }
                }
                _ => (),
            }
            gst::PadProbeReturn::Ok
        },
    );
}

fn is_subparse(element: &gst::Element) -> bool {
    element
        .factory()
        .is_some_and(|factory| factory.name() == "subparse")
}

// GStreamer 1.20's subtitleoverlay can lose FLUSH_START while replacing
// its renderer on a track switch. An unmatched FLUSH_STOP then resets the
// downstream segment under queued video frames. Pair only this seek's first
// unmatched stop. Deliver directly to the peer to avoid reentering the probe.
fn guard_overlay_flush(pad: &gst::Pad, request: gst::Seqnum) -> Option<gst::PadProbeId> {
    let started = AtomicBool::new(false);
    pad.add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH,
        move |pad, info| {
            if let Some(event) = info.event()
                && event.seqnum() == request
            {
                match event.view() {
                    gst::EventView::FlushStart(_) => started.store(true, Ordering::Relaxed),
                    gst::EventView::FlushStop(_) if !started.swap(true, Ordering::Relaxed) => {
                        if let Some(peer) = pad.peer() {
                            let start = gst::event::FlushStart::builder().seqnum(request).build();
                            let _ = peer.send_event(start);
                        }
                    }
                    _ => (),
                }
            }
            gst::PadProbeReturn::Ok
        },
    )
}

// A flushing seek restarts the external subtitle source before subparse
// finishes updating its time segment. Let events through, but hold the new
// bytes until subparse can clip cues against the new segment.
pub(super) fn send_seek(engine: &Engine, event: gst::Event, flushing: bool) -> bool {
    let pipeline = &engine.inner.pipeline;
    if !flushing {
        return pipeline.send_event(event);
    }
    let external = pipeline
        .property::<Option<String>>("current-suburi")
        .is_some();
    let guard_overlay = pipeline.property::<i32>("n-text") > 0
        && !engine.is_remote()
        && gst::ElementFactory::find("subtitleoverlay")
            .and_then(|factory| factory.plugin())
            .is_some_and(|plugin| plugin.version().starts_with("1.20."));
    let mut probes = Vec::new();
    if (external || guard_overlay)
        && let Some(bin) = pipeline.downcast_ref::<gst::Bin>()
    {
        for element in bin.iterate_recurse().into_iter().flatten() {
            if guard_overlay
                && element
                    .factory()
                    .is_some_and(|factory| factory.name() == "subtitleoverlay")
                && let Some(pad) = element.static_pad("src")
                && let Some(id) = guard_overlay_flush(&pad, event.seqnum())
            {
                probes.push((pad, id));
            }
            if external
                && is_subparse(&element)
                && let Some(pad) = element.static_pad("sink")
                && let Some(id) = pad.add_probe(
                    gst::PadProbeType::BLOCK
                        | gst::PadProbeType::BUFFER
                        | gst::PadProbeType::BUFFER_LIST,
                    |_, _| gst::PadProbeReturn::Ok,
                )
            {
                probes.push((pad, id));
            }
        }
    }
    let accepted = pipeline.send_event(event);
    // Both accepted and rejected seeks release all temporary probes.
    for (pad, id) in probes {
        pad.remove_probe(id);
    }
    accepted
}

pub(super) fn install(pipeline: &gst::Element, delay: Arc<AtomicI64>) {
    let Ok(bin) = pipeline.clone().dynamic_cast::<gst::Bin>() else {
        return;
    };
    let attached = Mutex::new(Vec::<gtk::glib::WeakRef<gst::Pad>>::new());
    bin.connect_deep_element_added(move |_, _, element| {
        if element.is::<gst::Bin>() {
            return;
        }
        let is_parser = is_subparse(element);
        let Some(pad) = element.static_pad(if is_parser { "src" } else { "text_sink" }) else {
            return;
        };
        let Ok(mut pads) = attached.lock() else {
            return;
        };
        pads.retain(|weak| weak.upgrade().is_some());
        if pads
            .iter()
            .any(|weak| weak.upgrade().is_some_and(|existing| existing == pad))
        {
            return;
        }
        pads.push(pad.downgrade());
        drop(pads);
        let delay = delay.clone();
        if is_parser {
            parser(&pad, delay);
            return;
        }
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = info.data.as_mut()
                && !event
                    .structure()
                    .is_some_and(|structure| structure.get::<bool>(RETIMED).unwrap_or(false))
                && let gst::EventView::Segment(segment) = event.view()
                && let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>()
            {
                let shift = delay.load(Ordering::Relaxed);
                if shift != 0 {
                    let segment = retime(segment.clone(), shift);
                    replace(event, &segment);
                }
            }
            gst::PadProbeReturn::Ok
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_pairs_only_one_unmatched_stop_for_the_current_seek() {
        use gst::EventType::{FlushStart, FlushStop};
        gst::init().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = events.clone();
        let sink = gst::Pad::builder(gst::PadDirection::Sink)
            .event_function(move |_, _, event| {
                received
                    .lock()
                    .unwrap()
                    .push((event.seqnum(), event.type_()));
                true
            })
            .build();
        let src = gst::Pad::builder(gst::PadDirection::Src).build();
        src.link(&sink).unwrap();
        sink.set_active(true).unwrap();
        src.set_active(true).unwrap();
        let stop = |seq| {
            assert!(src.push_event(gst::event::FlushStop::builder(true).seqnum(seq).build()));
        };
        let stale = gst::Seqnum::next();
        let missing = gst::Seqnum::next();
        let probe = guard_overlay_flush(&src, missing).unwrap();
        stop(stale);
        stop(missing);
        stop(missing);
        src.remove_probe(probe);

        let paired = gst::Seqnum::next();
        let probe = guard_overlay_flush(&src, paired).unwrap();
        assert!(src.push_event(gst::event::FlushStart::builder().seqnum(paired).build()));
        stop(paired);
        src.remove_probe(probe);

        let abandoned = gst::Seqnum::next();
        src.remove_probe(guard_overlay_flush(&src, abandoned).unwrap());
        stop(abandoned);
        assert_eq!(
            *events.lock().unwrap(),
            [
                (stale, FlushStop),
                (missing, FlushStart),
                (missing, FlushStop),
                (missing, FlushStop),
                (paired, FlushStart),
                (paired, FlushStop),
                (abandoned, FlushStop)
            ]
        );
        src.set_active(false).unwrap();
        sink.set_active(false).unwrap();
    }

    #[test]
    fn media_delay_maps_to_running_time_at_every_supported_rate() {
        gst::init().unwrap();
        for rate in [0.25, 0.5, 1., 2., 4.] {
            for shift in [-800_000_000, 800_000_000] {
                let mut original = gst::FormattedSegment::<gst::ClockTime>::new();
                original.set_start(time(2_000_000_000));
                original.set_stop(time(6_000_000_000));
                original.set_base(time(100_000_000));
                original.set_rate(rate);
                let modified = retime(original.clone(), shift);
                let position = time(3_200_000_000);
                let before = original.to_running_time(position).unwrap().nseconds() as i128;
                let after = modified.to_running_time(position).unwrap().nseconds() as i128;
                assert!((after - before - (shift as f64 / rate).round() as i128).abs() <= 1);
            }
        }
    }
    #[test]
    fn origin_clamp_and_negative_delay_clip_have_valid_running_times() {
        gst::init().unwrap();
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(time(200_000_000));
        segment.set_rate(2.);
        let delayed = retime(segment, 800_000_000);
        assert_eq!(
            delayed.to_running_time(time(100_000_000)),
            Some(time(350_000_000))
        );
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(time(1_400_000_000));
        let advanced = retime(segment, -800_000_000);
        let (start, stop) = advanced
            .clip(time(2_000_000_000), time(3_000_000_000))
            .unwrap();
        assert_eq!(advanced.to_running_time(start), Some(gst::ClockTime::ZERO));
        assert_eq!(advanced.to_running_time(stop), Some(time(800_000_000)));
    }
    #[test]
    fn only_absolute_seek_coordinates_shift_and_metadata_survives() {
        gst::init().unwrap();
        for stop_type in [gst::SeekType::None, gst::SeekType::End, gst::SeekType::Set] {
            let stop = gst::GenericFormattedValue::new(
                gst::Format::Time,
                if stop_type == gst::SeekType::End {
                    -1_000_000_000
                } else {
                    6_000_000_000
                },
            );
            let mut original = gst::event::Seek::builder(
                2.,
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::SeekType::Set,
                gst::GenericFormattedValue::Time(Some(time(5_000_000_000))),
                stop_type,
                stop,
            )
            .trickmode_interval(time(17_000_000))
            .build();
            original.get_mut().unwrap().set_running_time_offset(-42);
            let (replacement, _) = shifted_seek(&original, 800_000_000).unwrap();
            let gst::EventView::Seek(seek) = replacement.view() else {
                panic!()
            };
            let (_, flags, _, start, kind, end) = seek.get();
            assert_eq!(replacement.seqnum(), original.seqnum());
            assert_eq!(replacement.running_time_offset(), -42);
            assert_eq!(seek.trickmode_interval(), Some(time(17_000_000)));
            assert_eq!(flags, gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE);
            assert_eq!(kind, stop_type);
            assert_eq!(
                start,
                gst::GenericFormattedValue::Time(Some(time(4_200_000_000)))
            );
            assert_eq!(
                end,
                if stop_type == gst::SeekType::Set {
                    gst::GenericFormattedValue::Time(Some(time(5_200_000_000)))
                } else {
                    stop
                }
            );
        }
        for start_type in [gst::SeekType::End, gst::SeekType::None] {
            let event = gst::event::Seek::new(
                1.,
                gst::SeekFlags::FLUSH,
                start_type,
                time(1_000_000_000),
                gst::SeekType::None,
                gst::ClockTime::NONE,
            );
            assert!(shifted_seek(&event, 800_000_000).is_none());
        }
    }
}
