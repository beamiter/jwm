//! Versioned positions on the seekable timeline of recorded media.

use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;

/// The duration and embedded track counts observed from a playback input.
/// Time is relative to that input's timeline origin in integer nanoseconds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MediaTimeline {
    duration_ns: u64,
    audio_tracks: u32,
    subtitle_tracks: u32,
}

impl MediaTimeline {
    pub fn new(duration_ns: u64, audio_tracks: u32, subtitle_tracks: u32) -> Option<Self> {
        let timeline = Self {
            duration_ns,
            audio_tracks,
            subtitle_tracks,
        };
        timeline.is_valid().then_some(timeline)
    }

    pub fn duration_ns(self) -> u64 {
        self.duration_ns
    }

    pub fn audio_tracks(self) -> u32 {
        self.audio_tracks
    }

    pub fn subtitle_tracks(self) -> u32 {
        self.subtitle_tracks
    }

    fn is_valid(self) -> bool {
        // GStreamer reserves the maximum clock time for an unknown timestamp.
        self.duration_ns > 0 && self.duration_ns < u64::MAX
    }
}

/// A point or a nonempty half-open interval within the source's media timeline.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaSelection {
    Point { at_ns: u64 },
    Range { start_ns: u64, end_ns: u64 },
}

impl MediaSelection {
    pub fn start_ns(self) -> u64 {
        match self {
            Self::Point { at_ns } => at_ns,
            Self::Range { start_ns, .. } => start_ns,
        }
    }

    pub fn end_ns(self) -> Option<u64> {
        match self {
            Self::Point { .. } => None,
            Self::Range { end_ns, .. } => Some(end_ns),
        }
    }

    fn fits(self, timeline: MediaTimeline) -> bool {
        match self {
            Self::Point { at_ns } => at_ns < timeline.duration_ns,
            Self::Range { start_ns, end_ns } => start_ns < end_ns && end_ns <= timeline.duration_ns,
        }
    }
}

/// Zero-based ordinals for selected embedded tracks in the exact source revision.
/// An absent ordinal leaves that track choice unspecified.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct MediaTracks {
    pub audio: Option<u32>,
    pub subtitles: Option<u32>,
}

impl MediaTracks {
    fn fit(self, timeline: MediaTimeline) -> bool {
        self.audio.is_none_or(|track| track < timeline.audio_tracks)
            && self
                .subtitles
                .is_none_or(|track| track < timeline.subtitle_tracks)
    }
}

/// An anchor measured on a seekable input. The surrounding excerpt binds it to
/// an exact saved source version. External subtitle files are outside this anchor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MediaAnchor {
    version: u32,
    timeline: MediaTimeline,
    selection: MediaSelection,
    tracks: MediaTracks,
    #[serde(default, skip_serializing_if = "is_false")]
    play_in_video: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl MediaAnchor {
    pub fn capture(
        timeline: MediaTimeline,
        selection: MediaSelection,
        tracks: MediaTracks,
    ) -> Option<Self> {
        let anchor = Self {
            version: FORMAT_VERSION,
            timeline,
            selection,
            tracks,
            play_in_video: false,
        };
        anchor.is_valid().then_some(anchor)
    }

    /// Preserve renderer/track-selection semantics for an A/B capture made by
    /// JWM Video. Older Files excerpts keep their existing playback route.
    pub fn for_video(mut self) -> Option<Self> {
        self.play_in_video = true;
        self.is_valid().then_some(self)
    }

    pub fn plays_in_video(self) -> bool {
        self.play_in_video
    }

    pub fn timeline(self) -> MediaTimeline {
        self.timeline
    }

    pub fn selection(self) -> MediaSelection {
        self.selection
    }

    pub fn tracks(self) -> MediaTracks {
        self.tracks
    }

    pub fn is_valid(self) -> bool {
        self.version == FORMAT_VERSION
            && self.timeline.is_valid()
            && self.selection.fits(self.timeline)
            && (!self.play_in_video || self.selection.end_ns().is_some())
            && self.tracks.fit(self.timeline)
    }

    /// Check the actual reopened playback timeline before applying a saved seek.
    pub fn matches_timeline(self, timeline: MediaTimeline) -> bool {
        self.is_valid() && self.timeline == timeline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_point_range_and_track_witnesses_without_rounding() {
        let last = 9_007_199_254_740_993;
        let timeline = MediaTimeline::new(last, 2, 1).unwrap();
        let tracks = MediaTracks {
            audio: Some(1),
            subtitles: Some(0),
        };
        let capture = |selection| MediaAnchor::capture(timeline, selection, tracks);
        assert_eq!(
            capture(MediaSelection::Point { at_ns: last - 1 })
                .unwrap()
                .selection()
                .start_ns(),
            last - 1
        );
        let range = MediaSelection::Range {
            start_ns: last - 1,
            end_ns: last,
        };
        let anchor = capture(range).unwrap();
        assert_eq!(anchor.selection().end_ns(), Some(last));
        assert_eq!(anchor.tracks(), tracks);
        assert!(anchor.matches_timeline(timeline));
        assert!(!anchor.matches_timeline(MediaTimeline::new(last + 1, 2, 1).unwrap()));
        assert!(capture(MediaSelection::Point { at_ns: last }).is_none());
        assert!(
            capture(MediaSelection::Range {
                start_ns: 2,
                end_ns: 2
            })
            .is_none()
        );
        assert!(
            capture(MediaSelection::Range {
                start_ns: 2,
                end_ns: 1
            })
            .is_none()
        );
        assert!(
            capture(MediaSelection::Range {
                start_ns: 0,
                end_ns: last + 1
            })
            .is_none()
        );
        assert!(
            MediaAnchor::capture(
                timeline,
                range,
                MediaTracks {
                    audio: Some(2),
                    subtitles: None
                }
            )
            .is_none()
        );
        assert!(MediaTimeline::new(0, 0, 0).is_none());
        assert!(MediaTimeline::new(u64::MAX, 0, 0).is_none());
    }
}
