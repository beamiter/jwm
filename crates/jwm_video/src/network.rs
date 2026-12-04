//! Explicit direct HTTP(S) media. Remote input never masquerades as a local file.
use super::*;
pub fn validated_url(input: &str) -> Result<String, String> {
    if input.len() > 8192 || input.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Enter an HTTP or HTTPS media URL".into());
    }
    let uri = gtk::glib::Uri::parse(input, gtk::glib::UriFlags::ENCODED)
        .map_err(|_| "Enter a valid HTTP or HTTPS media URL")?;
    if !["http", "https"].contains(&uri.scheme().to_ascii_lowercase().as_str())
        || uri.host().is_none_or(|host| host.is_empty())
        || uri.userinfo().is_some()
        || uri.fragment().is_some()
        || uri.port() == 0
    {
        return Err("Use HTTP(S) without embedded credentials or fragments".into());
    }
    Ok(uri.to_string())
}
fn selected_url(candidate: &str, selected: &str) -> bool {
    let parse = |url: &str| gtk::glib::Uri::parse(url, gtk::glib::UriFlags::ENCODED).ok();
    let (Some(a), Some(b)) = (parse(candidate), parse(selected)) else {
        return false;
    };
    let port = |uri: &gtk::glib::Uri| {
        if uri.port() < 0 {
            if uri.scheme().eq_ignore_ascii_case("https") {
                443
            } else {
                80
            }
        } else {
            uri.port()
        }
    };
    let path = |uri: &gtk::glib::Uri| {
        let path = uri.path();
        if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_string()
        }
    };
    a.scheme().eq_ignore_ascii_case(&b.scheme())
        && a.host()
            .zip(b.host())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b))
        && port(&a) == port(&b)
        && path(&a) == path(&b)
        && a.query() == b.query()
        && a.userinfo().is_none()
        && a.fragment().is_none()
}
pub(super) fn install(
    pipeline: &gst::Element,
    policy: Arc<Mutex<Option<String>>>,
    locals: Arc<Mutex<Vec<String>>>,
) {
    let setup = policy.clone();
    let setup_locals = locals.clone();
    let bus = pipeline.bus().unwrap().downgrade();
    let setup_bus = bus.clone();
    pipeline.connect("source-setup", false, move |values| {
        let selected = setup.lock().ok().and_then(|p| p.clone());
        if let Ok(source) = values[1].get::<gst::Element>() {
            let source_uri = source
                .clone()
                .dynamic_cast::<gst::URIHandler>()
                .ok()
                .and_then(|handler| handler.uri())
                .map(|uri| uri.to_string());
            let allowed = match &selected {
                Some(selected) => {
                    source
                        .factory()
                        .is_some_and(|factory| factory.name() == "souphttpsrc")
                        && source_uri.as_ref().is_some_and(|uri| {
                            validated_url(uri).is_ok_and(|uri| selected_url(&uri, selected))
                        })
                }
                None => {
                    source
                        .factory()
                        .is_some_and(|factory| factory.name() == "filesrc")
                        && source_uri.as_ref().is_some_and(|uri| {
                            setup_locals
                                .lock()
                                .is_ok_and(|allowed| allowed.contains(uri))
                        })
                }
            };
            if !allowed {
                source.set_locked_state(true);
                if source.find_property("num-buffers").is_some() {
                    source.set_property("num-buffers", 0i32);
                }
                if let Some(bus) = setup_bus.upgrade() {
                    let _ = bus.post(
                        gst::message::Error::builder(
                            gst::ResourceError::NotAuthorized,
                            "Indirect media sources require explicit opening",
                        )
                        .src(&source)
                        .build(),
                    );
                }
            } else if selected.is_some() {
                source.set_property("automatic-redirect", false);
                source.set_property("timeout", 5u32);
                source.set_property("retries", 0i32);
                source.set_property("ssl-strict", true);
                source.set_property("keep-alive", false);
            }
        }
        None
    });
    if let Ok(bin) = pipeline.clone().dynamic_cast::<gst::Bin>() {
        let attached = Mutex::new(Vec::<gtk::glib::WeakRef<gst::Element>>::new());
        bin.connect_deep_element_added(move |_, _, element| {
            if element
                .factory()
                .is_some_and(|factory| factory.name() == "uridecodebin")
            {
                let Ok(mut connected) = attached.lock() else {
                    return;
                };
                connected.retain(|weak| weak.upgrade().is_some());
                if connected
                    .iter()
                    .any(|weak| weak.upgrade().is_some_and(|previous| previous == *element))
                {
                    return;
                }
                connected.push(element.downgrade());
                drop(connected);
                let policy = policy.clone();
                let locals = locals.clone();
                let bus = bus.clone();
                element.connect_notify(Some("uri"), move |decoder, _| {
                    let Some(uri) = decoder.property::<Option<String>>("uri") else {
                        return;
                    };
                    let selected = policy.lock().ok().and_then(|p| p.clone());
                    let permitted = match selected {
                        Some(selected) => {
                            validated_url(&uri).is_ok_and(|uri| selected_url(&uri, &selected))
                        }
                        None => locals.lock().is_ok_and(|allowed| allowed.contains(&uri)),
                    };
                    if !permitted {
                        // playbin sets uridecodebin.uri before source creation.
                        // Clearing here prevents protocol/device activation, unlike
                        // locked-state on a source after it has already been made.
                        decoder.set_property("uri", None::<&str>);
                        if let Some(bus) = bus.upgrade() {
                            let _ = bus.post(
                                gst::message::Error::builder(
                                    gst::ResourceError::NotAuthorized,
                                    "Indirect media sources require explicit opening",
                                )
                                .src(decoder)
                                .build(),
                            );
                        }
                    }
                });
                element.connect("autoplug-continue", false, move |values| {
                    if let Ok(caps) = values[2].get::<gst::Caps>()
                        && caps.iter().any(|structure| {
                            [
                                "application/x-hls",
                                "application/vnd.apple.mpegurl",
                                "application/dash+xml",
                                "application/vnd.ms-sstr",
                            ]
                            .contains(&structure.name().as_str())
                        })
                    {
                        if let Ok(element) = values[0].get::<gst::Element>() {
                            element.post_error_message(gst::error_msg!(
                                gst::ResourceError::NotAuthorized,
                                ["Open a direct media URL; remote playlists are not supported"]
                            ));
                        }
                        return Some(false.to_value());
                    }
                    Some(true.to_value())
                });
            }
        });
    }
}
impl Engine {
    pub fn is_remote(&self) -> bool {
        self.inner.source.lock().is_ok_and(|source| {
            source
                .as_ref()
                .is_some_and(|source| matches!(source.media, MediaSource::Remote(_)))
        })
    }
    pub fn network_uri(&self) -> Option<String> {
        self.inner
            .network_policy
            .lock()
            .ok()
            .and_then(|uri| uri.clone())
    }
    pub fn network_status(&self) -> &'static str {
        if self.inner.failed.load(Ordering::Relaxed) {
            "Network error"
        } else if self.decoded_frames() == 0 && self.inner.target_playing.load(Ordering::Relaxed) {
            "Connecting"
        } else if self.is_playing() {
            "Playing"
        } else if self.is_paused() {
            "Paused"
        } else {
            "Stopped"
        }
    }
    pub fn is_local_source(&self) -> bool {
        self.inner.source.lock().is_ok_and(|source| {
            source
                .as_ref()
                .is_some_and(|source| source.local().is_some())
        })
    }
    pub fn is_seekable(&self) -> bool {
        let mut query = gst::query::Seeking::new(gst::Format::Time);
        if !self.inner.pipeline.query(&mut query) || !query.result().0 {
            return false;
        }
        if self.is_remote() {
            let Some(source) = self
                .inner
                .pipeline
                .property::<Option<gst::Element>>("source")
            else {
                return false;
            };
            let mut bytes = gst::query::Seeking::new(gst::Format::Bytes);
            return source.query(&mut bytes) && bytes.result().0;
        }
        true
    }
    pub fn stream_duration(&self) -> Option<f64> {
        self.inner
            .pipeline
            .query_duration::<gst::ClockTime>()
            .map(|time| time.seconds_f64())
            .filter(|duration| *duration > 0.)
    }
    pub fn open_url(&self, url: &str) -> Result<(), String> {
        let url = validated_url(url)?;
        if let Err(error) = self.checkpoint() {
            self.notice(error)
        }
        self.start_source(
            MediaSource::Remote(url.clone()),
            &url,
            SourceStart::Normal(None),
        )
    }
    pub fn cancel_network(&self) -> Result<(), String> {
        if !self.is_remote() {
            return Err("No network video is open".into());
        }
        self.stop()?;
        *self.inner.source.lock().map_err(|e| e.to_string())? = None;
        *self
            .inner
            .network_policy
            .lock()
            .map_err(|e| e.to_string())? = None;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_deliberate_http_sources() {
        for bad in [
            "file:///etc/passwd",
            "ftp://example.org/x",
            "http://user:secret@example.org/x",
            "http://example.org/x#t=2",
            "http://example.org:0/x",
            "http://example.org/\nx",
        ] {
            assert!(validated_url(bad).is_err(), "{bad}");
        }
        assert!(selected_url("http://localhost:80/", "HTTP://LOCALHOST"));
        assert!(!selected_url(
            "http://localhost/a/b",
            "http://localhost/a%2Fb"
        ));
        assert_eq!(
            validated_url("http://localhost/a%2Fb?q=%26").unwrap(),
            "http://localhost/a%2Fb?q=%26"
        );
        assert_eq!(
            validated_url("http://127.0.0.1:8080/video.mp4?x=1").unwrap(),
            "http://127.0.0.1:8080/video.mp4?x=1"
        );
    }
}
