use gtk::prelude::*;
use jwm_video::Engine;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

fn main() -> gtk::glib::ExitCode {
    let application = gtk::Application::builder()
        .application_id("org.jwm.Video")
        .flags(gtk::gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let weak_application = application.downgrade();
    let controls = Rc::new(jwm_video::mpris::MediaControls::new(move || {
        let application = weak_application.clone();
        gtk::glib::timeout_add_local_once(Duration::from_millis(50), move || {
            if let Some(application) = application.upgrade() {
                for window in application.windows() {
                    window.close();
                }
                application.quit();
            }
        });
    }));
    let service = Rc::new(RefCell::new(None));
    let started_service = service.clone();
    let started_controls = controls.clone();
    application.connect_startup(move |_| {
        *started_service.borrow_mut() = jwm_mpris::Service::new(
            "org.mpris.MediaPlayer2.jwm_video",
            "JWM Video",
            "org.jwm.Video",
            started_controls.clone(),
        )
        .map(Rc::new)
        .map_err(|error| eprintln!("Media controls unavailable: {error}"))
        .ok();
    });
    let activated_controls = controls.clone();
    let activated_service = service.clone();
    application.connect_activate(move |application| {
        open_window(
            application,
            None,
            activated_controls.clone(),
            activated_service.borrow().clone(),
        )
    });
    application.connect_open(move |application, files, _| {
        open_window(
            application,
            files.first().and_then(|file| file.path()),
            controls.clone(),
            service.borrow().clone(),
        );
    });
    application.run()
}

fn open_window(
    application: &gtk::Application,
    path: Option<std::path::PathBuf>,
    controls: Rc<jwm_video::mpris::MediaControls>,
    service: Option<Rc<jwm_mpris::Service>>,
) {
    let engine = match Engine::new_native(false) {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("Cannot start video engine: {error}");
            return;
        }
    };
    let resume_error = jwm_video::resume::ResumeStore::default_directory()
        .and_then(|directory| engine.enable_resume(&directory))
        .err();
    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title("JWM Video")
        .default_width(960)
        .default_height(640)
        .build();
    controls.activate(&engine, &window);
    {
        let controls = controls.clone();
        let engine = engine.clone();
        window.connect_is_active_notify(move |window| {
            if window.is_active() {
                controls.activate(&engine, window);
            }
        });
    }
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let picture = gtk::Picture::builder()
        .hexpand(true)
        .vexpand(true)
        .can_shrink(true)
        .build();
    let transport = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    transport.set_margin_start(12);
    transport.set_margin_end(12);
    let open = gtk::Button::with_label("Open video");
    let play = gtk::Button::with_label("Play / Pause");
    let resume = gtk::Button::with_label("Resume last video");
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., 1., 0.1);
    seek.set_hexpand(true);
    seek.set_draw_value(false);
    let status = gtk::Label::new(Some("Open a local video"));
    status.set_margin_bottom(8);
    if let Some(error) = resume_error {
        status.set_text(&format!("Playback history unavailable · {error}"));
    }
    transport.append(&open);
    transport.append(&play);
    transport.append(&resume);
    transport.append(&seek);
    content.append(&picture);
    content.append(&transport);
    let tracks = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    tracks.set_margin_start(12);
    tracks.set_margin_end(12);
    let audio = gtk::ComboBoxText::new();
    audio.set_hexpand(true);
    let subtitles = gtk::ComboBoxText::new();
    subtitles.set_hexpand(true);
    subtitles.append(Some("off"), "Off");
    let load_subtitles = gtk::Button::with_label("Load subtitles…");
    let information = gtk::Button::with_label("Playback information");
    let software = gtk::CheckButton::with_label("Software decoding on next open");
    tracks.append(&gtk::Label::new(Some("Audio")));
    tracks.append(&audio);
    tracks.append(&gtk::Label::new(Some("Subtitles")));
    tracks.append(&subtitles);
    tracks.append(&load_subtitles);
    content.append(&tracks);
    let decoding = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    decoding.set_margin_start(12);
    decoding.append(&information);
    decoding.append(&software);
    content.append(&decoding);
    content.append(&status);
    window.set_child(Some(&content));
    {
        let engine = engine.clone();
        picture.add_tick_callback(move |picture, _| {
            if !engine.resuming()
                && let Some(paintable) = engine.paintable()
                && picture.paintable().as_ref() != Some(&paintable)
            {
                picture.set_paintable(Some(&paintable));
            }
            if !engine.resuming()
                && !engine.subtitles_loading()
                && let Some(texture) = engine.texture()
            {
                picture.set_paintable(Some(&texture));
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    let update_seek = Rc::new(Cell::new(false));
    let pending_seek = Rc::new(Cell::new(None));
    {
        let update_seek = Rc::clone(&update_seek);
        let pending_seek = Rc::clone(&pending_seek);
        seek.connect_value_changed(move |seek| {
            if !update_seek.get() {
                pending_seek.set(Some(seek.value()));
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        play.connect_clicked(move |_| {
            let result = if engine.is_playing() {
                engine.pause()
            } else {
                engine.play()
            };
            if let Err(error) = result {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let weak_window = window.downgrade();
        open.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let chooser = gtk::FileChooserNative::new(
                Some("Open video"),
                Some(&window),
                gtk::FileChooserAction::Open,
                Some("Open"),
                Some("Cancel"),
            );
            let engine = engine.clone();
            let status = status.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(path) = chooser.file().and_then(|file| file.path())
                    && let Err(error) = engine.open(&path)
                {
                    status.set_text(&error);
                }
                chooser.destroy();
            });
            chooser.show();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let updating = Rc::clone(&update_seek);
        audio.connect_changed(move |audio| {
            if !updating.get()
                && let Some(index) = audio.active_id().and_then(|id| id.parse::<i32>().ok())
                && let Err(error) = engine.select_audio(index)
            {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let updating = Rc::clone(&update_seek);
        subtitles.connect_changed(move |subtitles| {
            if !updating.get()
                && let Some(id) = subtitles.active_id()
            {
                let index = id.parse::<i32>().ok();
                if let Err(error) = engine.select_subtitle(index) {
                    status.set_text(&error);
                }
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let weak_window = window.downgrade();
        load_subtitles.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let chooser = gtk::FileChooserNative::new(
                Some("Load subtitles"),
                Some(&window),
                gtk::FileChooserAction::Open,
                Some("Load"),
                Some("Cancel"),
            );
            let engine = engine.clone();
            let status = status.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(path) = chooser.file().and_then(|file| file.path())
                    && let Err(error) = engine.load_subtitle(&path)
                {
                    status.set_text(&error);
                }
                chooser.destroy();
            });
            chooser.show();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        resume.connect_clicked(move |_| {
            if let Err(error) = engine.resume_last() {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let controls = controls.clone();
        window.connect_close_request(move |_| {
            if let Err(error) = engine.checkpoint() {
                eprintln!("Playback position could not be saved: {error}");
            }
            controls.deactivate(&engine);
            gtk::glib::Propagation::Proceed
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        software.connect_toggled(move |software| {
            if let Err(error) = engine.set_software_decoding(software.is_active()) {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let weak_window = window.downgrade();
        information.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else { return; };
            let report = engine.capabilities();
            let active = report.active_video_decoders.iter().map(|(name, class)| format!("{name} ({class})")).collect::<Vec<_>>().join("\n");
            let decoder_output = report.active_video_decoder_caps.iter().map(|(name,caps)| format!("{name}\n{caps}")).collect::<Vec<_>>().join("\n");
            let hardware = if report.registered_hardware_decoders.is_empty() { "None registered".into() } else { report.registered_hardware_decoders.join("\n") };
            let text = format!("Active video decoder\n{}\n\nDecoder output caps\n{decoder_output}\n\nNegotiated video output\n{}\n\nPresentation\n{}\n\nRegistered hardware decoder factories\n{hardware}\n\nDecoder preference\n{}\n\nReopen the video to apply a changed decoder preference. Hardware playback requires a working matching GStreamer plugin and driver.",
                if active.is_empty() { "No active decoder" } else { &active },
                report.negotiated_video_caps.as_deref().unwrap_or("No negotiated frames"),
                engine.presentation_description(),
                if report.software_only { "Software only" } else { "GStreamer automatic selection" });
            let label = gtk::Label::new(Some(&text));
            label.set_selectable(true); label.set_wrap(true);
            label.set_margin_top(16); label.set_margin_bottom(16); label.set_margin_start(16); label.set_margin_end(16);
            let scroll = gtk::ScrolledWindow::builder().child(&label).build();
            gtk::Window::builder().title("Playback information").transient_for(&window)
                .default_width(620).default_height(450).child(&scroll).build().present();
        });
    }
    if let Some(path) = path
        && let Err(error) = engine.open(&path)
    {
        status.set_text(&error);
    }
    let weak_window = window.downgrade();
    let mut checkpoint_at = std::time::Instant::now();
    let mut audio_labels = Vec::new();
    let mut subtitle_labels = Vec::new();
    gtk::glib::timeout_add_local(Duration::from_millis(33), move || {
        if weak_window.upgrade().is_none() {
            return gtk::glib::ControlFlow::Break;
        }
        if let Some(position) = pending_seek.take() {
            match engine.seek(position) {
                Err(error) => status.set_text(&error),
                Ok(()) => {
                    if let Some(service) = &service {
                        service.expect_seek((position * 1_000_000.) as i64);
                    }
                }
            }
        }
        if checkpoint_at.elapsed() >= Duration::from_secs(5) {
            if let Err(error) = engine.checkpoint() {
                status.set_text(&error);
            }
            checkpoint_at = std::time::Instant::now();
        }
        play.set_label(if engine.is_playing() { "Pause" } else { "Play" });
        let duration = engine.duration();
        update_seek.set(true);
        seek.set_range(0., duration.max(1.));
        seek.set_value(engine.position());
        load_subtitles.set_sensitive(
            !engine.subtitles_loading() && (engine.is_paused() || engine.is_playing()),
        );
        let current_audio = engine.audio_tracks();
        if current_audio != audio_labels {
            audio.remove_all();
            for (index, label) in current_audio.iter().enumerate() {
                audio.append(Some(&index.to_string()), label);
            }
            audio_labels = current_audio;
        }
        audio.set_sensitive(!audio_labels.is_empty());
        audio.set_active_id(Some(&engine.selected_audio().to_string()));
        let current_subtitles = engine.subtitle_tracks();
        if current_subtitles != subtitle_labels {
            subtitles.remove_all();
            subtitles.append(Some("off"), "Off");
            for (index, label) in current_subtitles.iter().enumerate() {
                subtitles.append(Some(&index.to_string()), label);
            }
            subtitle_labels = current_subtitles;
        }
        subtitles.set_active_id(Some(
            &engine
                .selected_subtitle()
                .map_or_else(|| "off".into(), |index| index.to_string()),
        ));
        update_seek.set(false);
        for event in engine.events() {
            match event {
                Ok(()) => {
                    let _ = engine.pause();
                    status.set_text("Playback finished");
                }
                Err(error) => status.set_text(&error),
            }
        }
        if let Some(service) = &service {
            service.publish();
        }
        gtk::glib::ControlFlow::Continue
    });
    window.present();
}
