//! Stream-tag ReplayGain and a neutral-by-default three-band audio filter.
use gst::prelude::*;
use gstreamer as gst;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayGain {
    #[default]
    Off,
    Track,
    Album,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    pub replay_gain: ReplayGain,
    pub bands_db: [f64; 3],
}
#[derive(Clone, Copy, Debug, Default)]
struct Tags {
    track: Option<f64>,
    track_peak: Option<f64>,
    album: Option<f64>,
    album_peak: Option<f64>,
}
#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub settings: Settings,
    pub gain_db: Option<f64>,
    pub applied_db: f64,
    pub album_gain: bool,
    pub peak_protection: bool,
}
#[derive(Default)]
struct State {
    settings: Settings,
    tags: Tags,
}
impl State {
    fn snapshot(&self) -> Snapshot {
        let (gain, peak, album) = match self.settings.replay_gain {
            ReplayGain::Off => (None, None, false),
            ReplayGain::Track => (self.tags.track, self.tags.track_peak, false),
            ReplayGain::Album => match self.tags.album {
                Some(gain) => (Some(gain), self.tags.album_peak, true),
                None => (self.tags.track, self.tags.track_peak, false),
            },
        };
        let mut factor = gain
            .map(|gain| 10f64.powf(gain / 20.).min(10.))
            .unwrap_or(1.);
        if gain.is_some()
            && let Some(peak) = peak
        {
            factor = factor.min(1. / peak);
        }
        Snapshot {
            settings: self.settings,
            gain_db: gain,
            applied_db: 20. * factor.log10(),
            album_gain: album,
            peak_protection: self.settings.replay_gain != ReplayGain::Off
                || self.settings.bands_db.iter().any(|gain| *gain != 0.),
        }
    }
}
pub struct Effects {
    pub bin: gst::Bin,
    state: Arc<Mutex<State>>,
    gain: gst::Element,
    equalizer: gst::Element,
    limiter: gst::Element,
}
impl Effects {
    pub fn new() -> Result<Self, String> {
        let make = |name| {
            gst::ElementFactory::make(name)
                .build()
                .map_err(|error| error.to_string())
        };
        let input = make("audioconvert")?;
        let caps = make("capsfilter")?;
        caps.set_property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("format", "F32LE")
                .field("layout", "interleaved")
                .build(),
        );
        // GStreamer 1.20.3 can register GstIirEqualizerBand twice when
        // filters are first created concurrently. Each engine still owns
        // its own element. Only serialize the factory call.
        let equalizer = {
            static CREATE: Mutex<()> = Mutex::new(());
            let _guard = CREATE.lock().unwrap_or_else(|error| error.into_inner());
            make("equalizer-3bands")?
        };
        let gain = make("volume")?;
        let limiter = make("rglimiter")?;
        let output = make("audioconvert")?;
        limiter.set_property("enabled", false);
        let bin = gst::Bin::new();
        bin.add_many([&input, &caps, &equalizer, &gain, &limiter, &output])
            .map_err(|error| error.to_string())?;
        gst::Element::link_many([&input, &caps, &equalizer, &gain, &limiter, &output])
            .map_err(|error| error.to_string())?;
        for pad in [
            input.static_pad("sink").unwrap(),
            output.static_pad("src").unwrap(),
        ] {
            bin.add_pad(&gst::GhostPad::with_target(&pad).map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        }
        let state = Arc::new(Mutex::new(State::default()));
        let stream_state = Arc::clone(&state);
        let stream_gain = gain.clone();
        let stream_limiter = limiter.clone();
        input.static_pad("sink").unwrap().add_probe(
            gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                let Some(event) = info.event() else {
                    return gst::PadProbeReturn::Ok;
                };
                let mut state = stream_state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                match event.view() {
                    gst::EventView::StreamStart(_) => state.tags = Tags::default(),
                    gst::EventView::Tag(event) => {
                        let tags = event.tag();
                        if let Some(value) = tags.get::<gst::tags::TrackGain>() {
                            state.tags.track = valid_gain(value.get());
                        }
                        if let Some(value) = tags.get::<gst::tags::AlbumGain>() {
                            state.tags.album = valid_gain(value.get());
                        }
                        if let Some(value) = tags.get::<gst::tags::TrackPeak>() {
                            state.tags.track_peak = valid_peak(value.get());
                        }
                        if let Some(value) = tags.get::<gst::tags::AlbumPeak>() {
                            state.tags.album_peak = valid_peak(value.get());
                        }
                    }
                    _ => return gst::PadProbeReturn::Ok,
                }
                apply(&state, &stream_gain, &stream_limiter);
                gst::PadProbeReturn::Ok
            },
        );
        Ok(Self {
            bin,
            state,
            gain,
            equalizer,
            limiter,
        })
    }
    pub fn reset_source(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.tags = Tags::default();
        apply(&state, &self.gain, &self.limiter);
    }
    pub fn snapshot(&self) -> Snapshot {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .snapshot()
    }
    pub fn set(&self, settings: Settings) -> Result<(), String> {
        if settings
            .bands_db
            .iter()
            .any(|gain| !gain.is_finite() || !(-24. ..=12.).contains(gain))
        {
            return Err("Equalizer bands must be finite values from -24 to +12 dB".into());
        }
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.settings = settings;
        if state.snapshot().peak_protection {
            self.limiter.set_property("enabled", true);
        }
        for (index, gain) in settings.bands_db.iter().enumerate() {
            self.equalizer.set_property(&format!("band{index}"), *gain);
        }
        apply(&state, &self.gain, &self.limiter);
        Ok(())
    }
}
fn valid_gain(value: f64) -> Option<f64> {
    (value.is_finite() && (-60. ..=60.).contains(&value)).then_some(value)
}
fn valid_peak(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0. && value <= 64.).then_some(value)
}
fn apply(state: &State, gain: &gst::Element, limiter: &gst::Element) {
    let snapshot = state.snapshot();
    gain.set_property(
        "volume",
        10f64.powf(snapshot.applied_db / 20.).clamp(0., 10.),
    );
    limiter.set_property("enabled", snapshot.peak_protection);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_filters_keep_independent_bands() {
        gst::init().unwrap();
        let gains = [-6., -2., 2., 6.];
        let ready = std::sync::Barrier::new(gains.len());
        let filters = std::thread::scope(|scope| {
            gains
                .map(|gain| {
                    let ready = &ready;
                    scope.spawn(move || {
                        ready.wait();
                        let effects = Effects::new().unwrap();
                        effects
                            .set(Settings {
                                bands_db: [gain, 0., 0.],
                                ..Default::default()
                            })
                            .unwrap();
                        effects
                    })
                })
                .map(|worker| worker.join().unwrap())
        });
        for (filter, gain) in filters.iter().zip(gains) {
            assert_eq!(filter.equalizer.property::<f64>("band0"), gain);
            assert_eq!(filter.equalizer.property::<f64>("band1"), 0.);
        }
    }

    #[test]
    fn finite_gain_peak_and_equalizer_limits_are_explicit() {
        gst::init().unwrap();
        let effects = Effects::new().unwrap();
        for value in [f64::NAN, f64::INFINITY, -25., 13.] {
            assert!(
                effects
                    .set(Settings {
                        bands_db: [value, 0., 0.],
                        ..Default::default()
                    })
                    .is_err()
            );
        }
        assert_eq!(effects.snapshot().settings.bands_db, [0.; 3]);
        assert!(valid_gain(f64::NAN).is_none());
        assert!(valid_gain(100.).is_none());
        assert!(valid_peak(-1.).is_none());
        assert!(valid_peak(f64::INFINITY).is_none());
        let state = State {
            settings: Settings {
                replay_gain: ReplayGain::Track,
                ..Default::default()
            },
            tags: Tags {
                track: Some(18.),
                track_peak: Some(0.8),
                ..Default::default()
            },
        };
        assert!(10f64.powf(state.snapshot().applied_db / 20.) * 0.8 <= 1.000001);
        let missing = State {
            settings: state.settings,
            tags: Tags {
                track_peak: Some(2.),
                ..Default::default()
            },
        };
        assert_eq!(missing.snapshot().applied_db, 0.);
        assert!(missing.snapshot().gain_db.is_none());
    }
}
