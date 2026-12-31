//! Host-memory negotiation and first-frame recovery. No timer or decoder
//! rank changes.
use super::*;

fn needs_host_conversion(plugin: &str, version: &str, vpp_rank: gst::Rank) -> bool {
    plugin == "vaapi" && version == "1.20.1" && vpp_rank == gst::Rank::NONE
}

// GL texture upload metadata on host pixels is not direct GLMemory output.
// Keep hardware GL and unknown capabilities untouched. With explicit software
// GL, let glupload convert the decoder's raw frame to the final GL texture.
fn software_gl_upload(software: Option<&std::ffi::OsStr>, caps: &gst::CapsRef) -> bool {
    if software != Some("1".as_ref()) {
        return false;
    }
    let mut upload = false;
    for (_, features) in caps.iter_with_features() {
        if features.is_any() || features.contains("memory:GLMemory") {
            return false;
        }
        upload |= features.contains(gst_video::CAPS_FEATURE_META_GST_VIDEO_GL_TEXTURE_UPLOAD_META);
    }
    upload
}

/// In 1.20.1, vaapidecodebin's postprocessor can advertise packed RGB but
/// deliver an unmappable surface or a planar frame. Keep the selected hardware
/// decoder and let playbin convert its raw video before the first frame.
/// This does not reopen the source, including for nonseekable HTTP streams.
pub(super) fn install_host_conversion(pipeline: &gst::Element, gl: Arc<AtomicBool>) {
    // The tested sinks are RGBA (appsink) and BGRA (little-endian GTK).
    if !cfg!(target_endian = "little") || gst::ElementFactory::find("vaapidecodebin").is_none() {
        return;
    }
    let software_gl = std::env::var_os("LIBGL_ALWAYS_SOFTWARE");
    pipeline.connect("element-setup", false, move |args| {
        let element = args[1].get::<gst::Element>().ok()?;
        let factory = element.factory()?;
        if factory.name() != "vaapidecodebin" {
            return None;
        }
        // The bin's live ghost pad advertises ANY at setup time. Use the
        // factory's static output template before the stream is connected.
        if gl.load(Ordering::Relaxed)
            && !factory
                .static_pad_templates()
                .iter()
                .find(|template| template.name_template() == "src")
                .is_some_and(|template| {
                    software_gl_upload(software_gl.as_deref(), &template.caps())
                })
        {
            return None;
        }
        let plugin = factory.plugin()?;
        // The separate VPP factory normally has rank NONE. Respect an
        // explicit preference for it independently of the decoder rank.
        let vpp = gst::ElementFactory::find("vaapipostproc")?;
        if needs_host_conversion(&plugin.plugin_name(), &plugin.version(), vpp.rank())
            && element.has_property_with_type("disable-vpp", bool::static_type())
        {
            element.set_property("disable-vpp", true);
        }
        None
    });
}

// Disabling factories leaves GStreamer free to choose among the others.
// Neither a disabled factory nor an explicit preference may be reprioritized.
fn automatic_decoder_selection(ranks: Option<&std::ffi::OsStr>, reprioritized: &[&str]) -> bool {
    ranks.is_none_or(|raw| {
        raw.to_str().is_some_and(|text| {
            text.split(',').all(|entry| {
                entry.trim().is_empty()
                    || entry.split_once(':').is_some_and(|(name, rank)| {
                        let name = name.trim();
                        !name.is_empty()
                            && !reprioritized.contains(&name)
                            && (rank.trim() == "0" || rank.trim().eq_ignore_ascii_case("none"))
                    })
            })
        })
    })
}

pub(super) fn may_prefer_stateless_nvdec(
    legacy: gst::Rank,
    stateless: gst::Rank,
    ranks: Option<&std::ffi::OsStr>,
) -> bool {
    legacy <= gst::Rank::PRIMARY
        && stateless > gst::Rank::NONE
        && stateless <= legacy
        && automatic_decoder_selection(ranks, &["nvh264dec", "nvh264sldec"])
}

#[derive(Default)]
pub(super) enum DecoderRecovery {
    #[default]
    Disabled,
    Ready,
    Active {
        software_on_next_open: bool,
    },
}

impl Engine {
    /// Opt in only when the caller permits automatic decoder selection.
    /// Explicit GStreamer rank preferences still take precedence.
    pub fn enable_first_frame_recovery(&self) {
        if automatic_decoder_selection(std::env::var_os("GST_PLUGIN_FEATURE_RANK").as_deref(), &[])
            && let Ok(mut recovery) = self.inner.decoder_recovery.lock()
            && matches!(*recovery, DecoderRecovery::Disabled)
        {
            *recovery = DecoderRecovery::Ready;
        }
    }

    pub fn using_software_recovery(&self) -> bool {
        self.inner
            .decoder_recovery
            .lock()
            .is_ok_and(|state| matches!(*state, DecoderRecovery::Active { .. }))
    }

    pub fn set_software_decoding(&self, enabled: bool) -> Result<(), String> {
        let mut state = self
            .inner
            .decoder_recovery
            .lock()
            .map_err(|e| e.to_string())?;
        if let DecoderRecovery::Active {
            software_on_next_open,
        } = &mut *state
        {
            *software_on_next_open = enabled;
            return Ok(());
        }
        self.set_software_flag(enabled)
    }

    fn set_software_flag(&self, enabled: bool) -> Result<(), String> {
        let value = self.inner.pipeline.property_value("flags");
        let class =
            gtk::glib::FlagsClass::with_type(value.type_()).ok_or("Missing playback flags")?;
        let value = if enabled {
            class.set_by_nick(value, "force-sw-decoders")
        } else {
            class.unset_by_nick(value, "force-sw-decoders")
        }
        .map_err(|_| "Software decoder preference is unavailable".to_owned())?;
        self.inner.pipeline.set_property_from_value("flags", &value);
        Ok(())
    }

    pub(super) fn restore_decoder_preference(&self) -> Result<(), String> {
        let mut state = self
            .inner
            .decoder_recovery
            .lock()
            .map_err(|e| e.to_string())?;
        if let DecoderRecovery::Active {
            software_on_next_open,
        } = *state
        {
            self.set_software_flag(software_on_next_open)?;
            *state = DecoderRecovery::Ready;
        }
        Ok(())
    }

    fn failed_first_frame_decoder(&self) -> Option<String> {
        if self.inner.gl_presentation.load(Ordering::Relaxed)
            || self.inner.pipeline.current_state() != gst::State::Ready
            || self.decoded_frames() != 1
            || self.presentation_qos() != Some((0, 0))
            || self
                .inner
                .source
                .lock()
                .ok()?
                .as_ref()?
                .local()?
                .display_path_only
        {
            return None;
        }
        let capabilities = self.capabilities();
        if capabilities.software_only {
            return None;
        }
        let (decoder, _) = capabilities
            .active_video_decoders
            .into_iter()
            .find(|(_, class)| class.split('/').any(|part| part == "Hardware"))?;
        // A stream error alone is ambiguous. GstBaseSink keeps the preroll
        // sample even if GTK failed to map it. Confirm the same mapping fails
        // on that exact sample, only after the bus reports an actual error.
        let sample = self
            .inner
            .native_sink
            .lock()
            .ok()?
            .as_ref()?
            .property::<Option<gst::Sample>>("last-sample")?;
        let caps = sample.caps()?;
        let features = caps.features(0)?;
        if features.is_any() || !features.contains("memory:SystemMemory") {
            return None;
        }
        let info = gst_video::VideoInfo::from_caps(caps).ok()?;
        let buffer = sample.buffer()?;
        (buffer.n_memory() == 1
            && gst_video::VideoFrame::from_buffer_readable(buffer.to_owned(), &info).is_err())
        .then_some(decoder)
    }

    pub(super) fn retry_first_frame(
        &self,
        error: &gtk::glib::Error,
    ) -> Result<Option<String>, String> {
        if !error.matches(gst::StreamError::Failed) {
            return Ok(None);
        }
        let mut state = self
            .inner
            .decoder_recovery
            .lock()
            .map_err(|e| e.to_string())?;
        if !matches!(*state, DecoderRecovery::Ready) {
            return Ok(None);
        }
        let Some(decoder) = self.failed_first_frame_decoder() else {
            return Ok(None);
        };
        // Keep the original URI (a pinned /proc/self/fd entry), source ID,
        // pending seek, queue, and history. Null flushes the failed pipeline's bus.
        self.inner
            .pipeline
            .set_state(gst::State::Null)
            .map_err(|e| e.to_string())?;
        self.set_software_flag(true)?;
        *state = DecoderRecovery::Active {
            software_on_next_open: false,
        };
        drop(state);
        self.inner.decoded_frames.store(0, Ordering::Relaxed);
        if self.resuming()
            || self.subtitles_loading()
            || !self.inner.target_playing.load(Ordering::Relaxed)
        {
            self.pause_for_preroll()?;
        } else {
            self.play()?;
        }
        Ok(Some(decoder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_conversion_is_specific_to_the_affected_vaapi_postprocessor() {
        use gst::Rank;
        let needs = needs_host_conversion;
        assert!(needs("vaapi", "1.20.1", Rank::NONE));
        for version in ["", "1.20.0", "1.20.10", "1.20.2", "1.22.0", "1.24.1"] {
            assert!(!needs("vaapi", version, Rank::NONE), "{version}");
        }
        for plugin in ["va", "nvcodec", "libav"] {
            assert!(!needs(plugin, "1.20.1", Rank::NONE), "{plugin}");
        }
        for explicit in [Rank::MARGINAL, Rank::PRIMARY] {
            assert!(!needs("vaapi", "1.20.1", explicit));
        }
    }

    #[test]
    fn only_explicit_software_gl_with_host_upload_uses_the_compatibility_path() {
        gst::init().unwrap();
        let enabled = Some("1".as_ref());
        let upload = "video/x-raw(meta:GstVideoGLTextureUploadMeta)";
        let caps = format!("video/x-raw(memory:VASurface);{upload};video/x-raw")
            .parse::<gst::Caps>()
            .unwrap();
        assert!(software_gl_upload(enabled, &caps));
        for value in [None, Some(""), Some("0"), Some("invalid")] {
            assert!(!software_gl_upload(value.map(AsRef::as_ref), &caps));
        }
        for output in ["video/x-raw(memory:GLMemory)", "video/x-raw(ANY)"] {
            let caps = format!("{upload};{output}").parse::<gst::Caps>().unwrap();
            assert!(!software_gl_upload(enabled, &caps), "{output}");
        }
        for caps in [
            gst::Caps::new_any(),
            gst::Caps::new_empty(),
            "video/x-raw".parse().unwrap(),
        ] {
            assert!(!software_gl_upload(enabled, &caps));
        }
    }

    #[test]
    fn automatic_decoder_retry_preserves_explicit_factory_preferences() {
        use std::os::unix::ffi::OsStrExt;
        assert!(automatic_decoder_selection(None, &[]));
        for value in ["", "nvh264sldec:NONE,nvh264dec:NONE", "a:none, b:0"] {
            assert!(automatic_decoder_selection(Some(value.as_ref()), &[]));
        }
        for value in [
            "vaapidecodebin:PRIMARY",
            "nvh264dec:300",
            "a:NONE,b:1",
            "invalid",
        ] {
            assert!(!automatic_decoder_selection(Some(value.as_ref()), &[]));
        }
        assert!(!automatic_decoder_selection(
            Some(std::ffi::OsStr::from_bytes(b"\xff")),
            &[]
        ));
    }

    #[test]
    fn nvdec_preference_never_promotes_a_disabled_or_overridden_decoder() {
        use gst::Rank;
        let may_promote = |value: Option<&str>| {
            may_prefer_stateless_nvdec(Rank::PRIMARY, Rank::SECONDARY, value.map(AsRef::as_ref))
        };
        for ranks in [None, Some(""), Some("  "), Some("other:NONE,third:0")] {
            assert!(may_promote(ranks), "{ranks:?}");
        }
        for entry in [
            "nvh264sldec:NONE",
            "nvh264dec:0",
            "nvh264dec:NONE, nvh264sldec:none",
            "other:0, nvh264sldec : 0",
            "nvh264sldec:SECONDARY",
            "nvh264dec:PRIMARY",
            "avdec_h264:300",
            "unknown",
        ] {
            assert!(!may_promote(Some(entry)), "{entry}");
        }
        // Applications may have adjusted ranks directly before Engine::new.
        for (legacy, stateless) in [
            (Rank::NONE, Rank::NONE),
            (Rank::PRIMARY, Rank::NONE),
            (Rank::PRIMARY + 1, Rank::PRIMARY),
            (Rank::SECONDARY, Rank::PRIMARY),
        ] {
            assert!(!may_prefer_stateless_nvdec(legacy, stateless, None));
        }
    }
}
