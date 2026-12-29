mod citation_tracks;
mod knowledge_launch;
mod palette;
mod seek_dispatch;
mod timeline;
use gtk::prelude::*;
use jwm_video::Engine;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

// GTK publishes accessibility updates immediately, even when the new
// picture is only queued for drawing. Finish the update after it paints.
fn after_paint(
    clock: &gtk::gdk::FrameClock,
    callback: impl Fn() -> gtk::glib::ControlFlow + 'static,
) {
    let handler = Rc::new(Cell::new(None));
    let remove = handler.clone();
    handler.set(Some(clock.connect_after_paint(move |clock| {
        if callback().is_break()
            && let Some(id) = remove.take()
        {
            clock.disconnect(id);
        }
    })));
}

fn wait_for_subtitle_frame(picture: &gtk::Picture, pending: Rc<Cell<bool>>) {
    let (Some(paintable), Some(clock)) = (picture.paintable(), picture.frame_clock()) else {
        return;
    };
    // A native sink updates its existing paintable. The mapped RGBA
    // fallback replaces it with a new texture on the next tick.
    let changed = Rc::new(Cell::new(false));
    let flag = changed.clone();
    let handler = Cell::new(Some(
        paintable.connect_invalidate_contents(move |_| flag.set(true)),
    ));
    let picture = picture.downgrade();
    let started = std::time::Instant::now();
    pending.set(true);
    after_paint(&clock, move || {
        // A failed seek may never deliver a replacement frame.
        if !changed.get()
            && picture.upgrade().and_then(|p| p.paintable()).as_ref() == Some(&paintable)
            && started.elapsed() < Duration::from_secs(2)
        {
            return gtk::glib::ControlFlow::Continue;
        }
        if let Some(id) = handler.take() {
            paintable.disconnect(id);
        }
        pending.set(false);
        gtk::glib::ControlFlow::Break
    });
}

// GtkExpander::set_label creates a new GtkLabel even for identical text.
// Keep the caption widget attached across refreshes and source transitions;
// otherwise a 33-ms refresh can retire an accessibility proxy mid-traversal.
fn video_queue_expander(queue_list: &gtk::ListBox) -> (gtk::Expander, gtk::Label) {
    let caption = gtk::Label::new(Some("Upcoming videos"));
    let expander = gtk::Expander::builder()
        .label_widget(&caption)
        .child(
            &gtk::ScrolledWindow::builder()
                .max_content_height(160)
                .propagate_natural_height(true)
                .child(queue_list)
                .build(),
        )
        .build();
    (expander, caption)
}

fn refresh_video_queue_caption(caption: &gtk::Label, remote: bool) {
    let text = if remote {
        "Local queue (inactive for network video)"
    } else {
        "Upcoming videos"
    };
    if caption.label() != text {
        caption.set_label(text);
    }
}

enum OpenTarget {
    Local(std::path::PathBuf),
    Url(String),
    Verified(knowledge_launch::Launch),
}
fn main() -> gtk::glib::ExitCode {
    let args = std::env::args_os().collect::<Vec<_>>();
    if args
        .get(1)
        .is_some_and(|arg| arg == "--thumbnail-worker" || arg == "--thumbnail-validate")
    {
        let result = if args.len() == 5 && args[1] == "--thumbnail-worker" {
            args[2]
                .to_str()
                .zip(args[3].to_str())
                .ok_or("Invalid preview arguments".to_owned())
                .and_then(|(time, stamp)| {
                    jwm_video::thumbnail::run_worker(time, stamp, std::path::Path::new(&args[4]))
                })
        } else if args.len() == 4 && args[1] == "--thumbnail-validate" {
            args[2]
                .to_str()
                .ok_or("Invalid preview stamp".to_owned())
                .and_then(|stamp| {
                    jwm_video::thumbnail::run_validation(stamp, std::path::Path::new(&args[3]))
                })
        } else {
            Err("Invalid preview arguments".into())
        };
        return match result {
            Ok(()) => gtk::glib::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Thumbnail worker: {error}");
                gtk::glib::ExitCode::FAILURE
            }
        };
    }
    let capture = args
        .get(1)
        .is_some_and(|arg| arg == knowledge_launch::CAPTURE_OPTION);
    let verified = capture
        || args
            .get(1)
            .is_some_and(|arg| arg == knowledge_launch::OPTION);
    let launch = if verified {
        let parsed = if capture {
            knowledge_launch::Launch::parse_capture(&args[2..])
        } else {
            knowledge_launch::Launch::parse(&args[2..])
        };
        match parsed {
            Ok(launch) => Some(launch),
            Err(error) => {
                eprintln!("{error}");
                return gtk::glib::ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    let mut flags = gtk::gio::ApplicationFlags::HANDLES_OPEN;
    if verified {
        // The descriptor belongs to this process and cannot be forwarded by
        // GApplication's ordinary Open path to a different display instance.
        flags |= gtk::gio::ApplicationFlags::NON_UNIQUE;
    }
    let application = gtk::Application::builder()
        .application_id("org.jwm.Video")
        .flags(flags)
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
    let launch = RefCell::new(launch);
    application.connect_activate(move |application| {
        let targets = launch
            .borrow_mut()
            .take()
            .map(OpenTarget::Verified)
            .into_iter()
            .collect();
        open_window(
            application,
            targets,
            activated_controls.clone(),
            activated_service.borrow().clone(),
        )
    });
    application.connect_open(move |application, files, _| {
        let targets = files
            .iter()
            .map(|file| {
                file.path()
                    .map(OpenTarget::Local)
                    .unwrap_or_else(|| OpenTarget::Url(file.uri().to_string()))
            })
            .collect::<Vec<_>>();
        if targets
            .iter()
            .all(|target| matches!(target, OpenTarget::Local(_)))
        {
            open_window(
                application,
                targets,
                controls.clone(),
                service.borrow().clone(),
            );
        } else {
            for target in targets {
                open_window(
                    application,
                    vec![target],
                    controls.clone(),
                    service.borrow().clone(),
                );
            }
        }
    });
    let status = if verified {
        application.run_with_args(&["jwm-video"])
    } else {
        application.run()
    };
    jwm_content_recent::flush_pending();
    status
}

fn open_window(
    application: &gtk::Application,
    targets: Vec<OpenTarget>,
    controls: Rc<jwm_video::mpris::MediaControls>,
    service: Option<Rc<jwm_mpris::Service>>,
) {
    let window = gtk::ApplicationWindow::builder()
        .application(application)
        .title("JWM Video")
        .default_width(960)
        .default_height(640)
        .build();
    // Realize without presenting. GTK decides the renderer for this actual
    // surface; the requested GSK_RENDERER may have fallen back to Cairo.
    gtk::prelude::WidgetExt::realize(&window);
    let renderer = window.renderer();
    let engine = match Engine::new_native_for_renderer(false, renderer.as_ref()) {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("Cannot start video engine: {error}");
            window.destroy();
            return;
        }
    };
    let resume_error = jwm_video::resume::ResumeStore::default_directory()
        .and_then(|directory| engine.enable_resume(&directory))
        .err();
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
    let open_url = gtk::Button::with_label("Open URL…");
    let cancel_network = gtk::Button::with_label("Cancel network video");
    let network_state = gtk::Label::new(None);
    network_state.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    network_state.set_hexpand(true);
    let enqueue = gtk::Button::with_label("Enqueue videos…");
    let next = gtk::Button::with_label("Play next queued video");
    let restore_queue = gtk::Button::with_label("Restore queue");
    let history = gtk::Button::with_label("Playback history");
    let queue_list = gtk::ListBox::new();
    queue_list.set_selection_mode(gtk::SelectionMode::None);
    let (queue_expander, queue_caption) = video_queue_expander(&queue_list);
    let queue_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for button in [&enqueue, &next, &restore_queue, &history] {
        queue_actions.append(button);
    }
    let play = gtk::Button::with_label("Play / Pause");
    let resume = gtk::Button::with_label("Resume last video");
    let step = gtk::Button::with_label("Next frame");
    let screenshot = gtk::Button::with_label("Save screenshot…");
    let screenshot_busy = Rc::new(Cell::new(false));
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
    transport.append(&step);
    transport.append(&screenshot);
    transport.append(&seek);
    content.append(&picture);
    content.append(&transport);
    content.append(&queue_actions);
    let network_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    network_actions.set_margin_start(12);
    network_actions.append(&open_url);
    network_actions.append(&cancel_network);
    network_actions.append(&network_state);
    content.append(&network_actions);
    content.append(&queue_expander);
    let tracks = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    tracks.set_margin_start(12);
    tracks.set_margin_end(12);
    let audio = gtk::ComboBoxText::new();
    audio.set_hexpand(true);
    let subtitles = gtk::ComboBoxText::new();
    subtitles.set_hexpand(true);
    subtitles.append(Some("off"), "Off");
    let load_subtitles = gtk::Button::with_label("Load subtitles…");
    let subtitle_delay = gtk::SpinButton::with_range(-60., 60., 0.1);
    subtitle_delay.set_digits(3);
    subtitle_delay.set_numeric(true);
    subtitle_delay.set_tooltip_text(Some(
        "Subtitle delay in seconds: positive later, negative earlier",
    ));
    let delay_label = gtk::Label::with_mnemonic("Subtitle _delay (s)");
    delay_label.set_mnemonic_widget(Some(&subtitle_delay));
    let reset_delay = gtk::Button::with_label("Reset subtitle delay");
    let information = gtk::Button::with_label("Playback information");
    let software = gtk::CheckButton::with_label("Software decoding on next open");
    tracks.append(&gtk::Label::new(Some("Audio")));
    tracks.append(&audio);
    tracks.append(&gtk::Label::new(Some("Subtitles")));
    tracks.append(&subtitles);
    tracks.append(&load_subtitles);
    content.append(&tracks);
    let subtitle_timing = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    subtitle_timing.set_margin_start(12);
    subtitle_timing.append(&delay_label);
    subtitle_timing.append(&subtitle_delay);
    subtitle_timing.append(&reset_delay);
    content.append(&subtitle_timing);
    let playback = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    playback.set_margin_start(12);
    playback.set_margin_end(12);
    let speed = gtk::SpinButton::with_range(0.25, 4., 0.25);
    speed.set_digits(2);
    speed.set_numeric(true);
    speed.set_value(1.);
    speed.set_tooltip_text(Some("Playback speed"));
    let mark_a = gtk::Button::with_label("Set A");
    let mark_b = gtk::Button::with_label("Set B");
    let clear_repeat = gtk::Button::with_label("Clear A–B");
    let repeat_state = gtk::Label::new(Some("A — · B —"));
    let speed_label = gtk::Label::with_mnemonic("_Speed (×)");
    speed_label.set_mnemonic_widget(Some(&speed));
    playback.append(&speed_label);
    playback.append(&speed);
    playback.append(&mark_a);
    playback.append(&mark_b);
    playback.append(&clear_repeat);
    playback.append(&repeat_state);
    content.append(&playback);

    let decoding = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    decoding.set_margin_start(12);
    decoding.append(&information);
    decoding.append(&software);
    content.append(&decoding);
    content.append(&status);
    let seek_source = Rc::new(Cell::new(None));
    window.set_child(Some(&content));
    let timeline = match timeline::Timeline::install(&seek, &engine, seek_source.clone()) {
        Ok(timeline) => Some(timeline),
        Err(error) => {
            status.set_text(&format!("Timeline preview unavailable: {error}"));
            None
        }
    };
    {
        let engine = engine.clone();
        picture.add_tick_callback(move |picture, _| {
            if engine.decoded_frames() == 0 {
                picture.set_paintable(gtk::gdk::Paintable::NONE);
            }
            if engine.decoded_frames() > 0
                && !engine.resuming()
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
    let pending_seek = Rc::new(seek_dispatch::SeekDispatch::default());
    {
        let update_seek = Rc::clone(&update_seek);
        let pending_seek = Rc::clone(&pending_seek);
        let seek_source = seek_source.clone();
        let engine = engine.clone();
        let service = service.clone();
        let weak_window = window.downgrade();
        let status = status.downgrade();
        let dispatch = Rc::new(move |(source, position)| {
            if weak_window.upgrade().is_none() {
                return;
            }
            match engine.seek_for_source(source, position) {
                Err(error) => {
                    if let Some(status) = status.upgrade() {
                        status.set_text(&error);
                    }
                }
                Ok(()) => {
                    if let Some(service) = &service {
                        service.expect_seek((position * 1_000_000.) as i64);
                    }
                }
            }
        });
        seek.connect_value_changed(move |seek| {
            if !update_seek.get() {
                pending_seek.request(
                    seek_source.get().map(|source| (source, seek.value())),
                    dispatch.clone(),
                );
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
            let chooser = gtk::FileChooserDialog::new(
                Some("Open video"),
                Some(&window),
                gtk::FileChooserAction::Open,
                &[
                    ("_Cancel", gtk::ResponseType::Cancel),
                    ("_Open", gtk::ResponseType::Accept),
                ],
            );
            chooser.set_modal(true);
            chooser.set_default_response(gtk::ResponseType::Accept);
            chooser.set_select_multiple(true);
            let engine = engine.clone();
            let status = status.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept {
                    let files = chooser.files();
                    let paths = (0..files.n_items())
                        .filter_map(|index| {
                            files
                                .item(index)
                                .and_downcast::<gtk::gio::File>()
                                .and_then(|file| file.path())
                        })
                        .collect::<Vec<_>>();
                    if let Some(first) = paths.first()
                        && let Err(error) = engine
                            .open(first)
                            .and_then(|()| engine.enqueue(&paths[1..]))
                    {
                        status.set_text(&error);
                    }
                }
                chooser.destroy();
            });
            chooser.show();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let weak_window = window.downgrade();
        enqueue.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let chooser = gtk::FileChooserDialog::new(
                Some("Enqueue videos"),
                Some(&window),
                gtk::FileChooserAction::Open,
                &[
                    ("_Cancel", gtk::ResponseType::Cancel),
                    ("_Enqueue", gtk::ResponseType::Accept),
                ],
            );
            chooser.set_modal(true);
            chooser.set_default_response(gtk::ResponseType::Accept);
            chooser.set_select_multiple(true);
            let engine = engine.clone();
            let status = status.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept {
                    let files = chooser.files();
                    let paths = (0..files.n_items())
                        .filter_map(|i| {
                            files
                                .item(i)
                                .and_downcast::<gtk::gio::File>()
                                .and_then(|f| f.path())
                        })
                        .collect::<Vec<_>>();
                    if let Err(error) = engine.enqueue(&paths) {
                        status.set_text(&error);
                    }
                }
                chooser.destroy();
            });
            chooser.show();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        next.connect_clicked(move |_| match engine.play_next() {
            Ok(true) => status.set_text("Playing next queued video"),
            Ok(false) => status.set_text("Queue is empty"),
            Err(error) => status.set_text(&error),
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        restore_queue.connect_clicked(move |_| {
            if let Err(error) = engine.restore_queue() {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let weak_window = window.downgrade();
        history.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let entries = match engine.playback_history() {
                Ok(entries) => entries,
                Err(error) => {
                    status.set_text(&error);
                    return;
                }
            };
            let dialog = gtk::Window::builder()
                .title("Playback history")
                .transient_for(&window)
                .modal(true)
                .default_width(560)
                .default_height(360)
                .build();
            let list = gtk::Box::new(gtk::Orientation::Vertical, 4);
            let feedback = gtk::Label::new(None);
            feedback.set_wrap(true);
            list.append(&feedback);
            if entries.is_empty() {
                list.append(&gtk::Label::new(Some("No saved videos")));
            }
            for entry in entries {
                let button = gtk::Button::with_label(&format!(
                    "{} · {:.1} s",
                    entry.path.display(),
                    entry.position
                ));
                let engine = engine.clone();
                let status = status.clone();
                let weak = dialog.downgrade();
                let feedback = feedback.clone();
                button.connect_clicked(move |_| match engine.open_history(&entry) {
                    Ok(()) => {
                        if let Some(dialog) = weak.upgrade() {
                            dialog.close();
                        }
                    }
                    Err(error) => {
                        status.set_text(&error);
                        feedback.set_text(&error);
                    }
                });
                list.append(&button);
            }
            dialog.set_child(Some(&gtk::ScrolledWindow::builder().child(&list).build()));
            dialog.present();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let weak = window.downgrade();
        open_url.connect_clicked(move |_| {
            let Some(parent) = weak.upgrade() else { return };
            use jwm_content_ui::forms::{self, Action, Form, Tone};
            let dialog = forms::dialog(
                &parent,
                "Open network video",
                510,
                "_Cancel",
                "_Open",
                Action::Submit,
            );
            let form = Form::in_dialog(
                &dialog,
                "network-server-symbolic",
                "Open network video",
                "The player connects only after you choose Open.",
            );
            let entry = gtk::Entry::builder()
                .placeholder_text("https://example.org/video.mp4")
                .max_length(8192)
                .activates_default(true)
                .build();
            form.field("HTTP(S) media _URL", &entry);
            let feedback = forms::feedback();
            form.root.append(&feedback);
            dialog.set_response_sensitive(gtk::ResponseType::Accept, false);
            entry.connect_changed({
                let dialog = dialog.downgrade();
                let feedback = feedback.clone();
                move |entry| {
                    let Some(dialog) = dialog.upgrade() else {
                        return;
                    };
                    let text = entry.text();
                    let result = jwm_video::network::validated_url(&text);
                    dialog.set_response_sensitive(gtk::ResponseType::Accept, result.is_ok());
                    if let Err(message) = result
                        && !text.is_empty()
                    {
                        forms::set_field_feedback(entry, &feedback, Tone::Error, &message);
                    } else {
                        forms::set_field_feedback(entry, &feedback, Tone::Info, "");
                    }
                }
            });
            gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&entry));
            let engine = engine.clone();
            let status = status.clone();
            dialog.connect_response(move |dialog, response| {
                if response == gtk::ResponseType::Accept {
                    match engine.open_url(entry.text().as_str()) {
                        Ok(()) => {
                            status.set_text("Opening network video…");
                            dialog.destroy();
                        }
                        Err(error) => {
                            forms::set_feedback(&feedback, Tone::Error, &error);
                            entry.grab_focus();
                        }
                    }
                } else {
                    dialog.destroy();
                }
            });
            dialog.present();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        cancel_network.connect_clicked(move |_| {
            if let Err(error) = engine.cancel_network() {
                status.set_text(&error)
            } else {
                status.set_text("Network video cancelled")
            }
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
        let pending = Rc::new(RefCell::new(None::<gtk::FileChooserNative>));
        load_subtitles.connect_clicked(move |_| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            if let Some(chooser) = pending.borrow().as_ref() {
                chooser.show();
                return;
            }
            let chooser = gtk::FileChooserNative::new(
                Some("Load subtitles"),
                Some(&window),
                gtk::FileChooserAction::Open,
                Some("Load"),
                Some("Cancel"),
            );
            let engine = engine.clone();
            let status = status.clone();
            *pending.borrow_mut() = Some(chooser.clone());
            let pending = Rc::downgrade(&pending);
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(path) = chooser.file().and_then(|file| file.path())
                    && let Err(error) = engine.load_subtitle(&path)
                {
                    status.set_text(&error);
                }
                chooser.destroy();
                if let Some(pending) = pending.upgrade() {
                    pending.borrow_mut().take();
                }
            });
            chooser.show();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let updating = update_seek.clone();
        subtitle_delay.connect_value_changed(move |spin| {
            if !updating.get()
                && let Err(error) = engine.set_subtitle_delay(spin.value())
            {
                status.set_text(&error);
            }
        });
    }
    let resetting_delay = Rc::new(Cell::new(false));
    {
        let engine = engine.clone();
        let status = status.clone();
        let picture = picture.downgrade();
        let pending = resetting_delay.clone();
        reset_delay.connect_clicked(move |_| {
            if pending.get() {
                return;
            }
            let paused = engine.is_paused();
            if let Err(error) = engine.set_subtitle_delay(0.) {
                status.set_text(&error);
            } else if paused && let Some(picture) = picture.upgrade() {
                wait_for_subtitle_frame(&picture, pending.clone());
            }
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
        let timeline = timeline.clone();
        let pending_seek = pending_seek.clone();
        window.connect_close_request(move |_| {
            pending_seek.close();
            if let Err(error) = engine.checkpoint() {
                eprintln!("Playback position could not be saved: {error}");
            }
            if let Err(error) = engine.shutdown() {
                eprintln!("Playback could not be shut down: {error}");
            }
            if let Some(timeline) = &timeline {
                timeline.shutdown();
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
            let timeline = engine.timeline_capability().err().unwrap_or_else(||"Available".into());
            let pitch_filter=engine.pitch_filter().unwrap_or_else(||"No pitch-preserving filter available".into());
            let (memory_types,non_gl_frames)=engine.decoder_memory_witness();
            let actual_memory=memory_types.map(|types|types.join(", ")).unwrap_or_else(||"Waiting for decoded video buffers".into());
            let text = format!("Active video decoder\n{}\n\nDecoder output caps\n{decoder_output}\n\nActual decoder allocator types\n{actual_memory}\nNon-GL decoded buffers in this source: {non_gl_frames}\n\nNegotiated video output\n{}\n\nPresentation\n{}\n\nRegistered hardware decoder factories\n{hardware}\n\nDecoder preference\n{}\n\nTimeline controls\n{timeline}\n\nAudio pitch filter\n{pitch_filter}\n\nReopen the video to apply a changed decoder preference. Hardware playback requires a working matching GStreamer plugin and driver.",
                if active.is_empty() { "No active decoder" } else { &active },
                report.negotiated_video_caps.as_deref().unwrap_or("No negotiated frames"),
                engine.presentation_description(),
                if report.software_only { "Software only" } else { "GStreamer automatic selection" });
            let label = gtk::Label::new(Some(&text));
            label.set_selectable(true); label.set_wrap(true);
            label.set_margin_top(16); label.set_margin_bottom(16); label.set_margin_start(16); label.set_margin_end(16);
            let selected = |name: &str, ordinal: Option<i32>, labels: Vec<String>| {
                let selected = ordinal
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| labels.get(index).map(|label| format!("Track {}: {label}", index + 1)))
                    .unwrap_or_else(|| "No active track".into());
                let label = gtk::Label::new(Some(&format!("{name}: {selected}")));
                label.set_xalign(0.0);
                label.set_wrap(true);
                label.set_selectable(true);
                label
            };
            let details = gtk::Box::new(gtk::Orientation::Vertical, 4);
            details.append(&selected("Audio track", Some(engine.selected_audio()), engine.audio_tracks()));
            details.append(&selected("Subtitle track", engine.selected_subtitle(), engine.subtitle_tracks()));
            details.append(&label);
            let scroll = gtk::ScrolledWindow::builder().child(&details).build();
            gtk::Window::builder().title("Playback information").transient_for(&window)
                .default_width(620).default_height(450).child(&scroll).build().present();
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        let updating = update_seek.clone();
        speed.connect_value_changed(move |speed| {
            if !updating.get()
                && let Err(error) = engine.set_playback_speed(speed.value())
            {
                status.set_text(&error);
            }
        });
    }
    for (button, action) in [
        (
            mark_a.clone(),
            Engine::mark_repeat_a as fn(&Engine) -> Result<(), String>,
        ),
        (mark_b.clone(), Engine::mark_repeat_b),
        (clear_repeat.clone(), Engine::clear_ab_repeat),
    ] {
        let engine = engine.clone();
        let status = status.clone();
        button.connect_clicked(move |_| {
            if let Err(error) = action(&engine) {
                status.set_text(&error);
            }
        });
    }
    {
        let engine = engine.clone();
        let status = status.clone();
        step.connect_clicked(move |_| match engine.step_frame() {
            Ok(()) => status.set_text("Frame step requested"),
            Err(error) => status.set_text(&error),
        });
    }
    {
        let weak_window = window.downgrade();
        let picture = picture.clone();
        let status = status.clone();
        let busy = screenshot_busy.clone();
        screenshot.connect_clicked(move |_| {
            if busy.get() {
                return;
            }

            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let captured = picture
                .paintable()
                .zip(window.renderer())
                .ok_or_else(|| "Wait for a displayed video frame".to_owned())
                .and_then(|(paintable, renderer)| {
                    jwm_video::screenshot::Screenshot::capture(&paintable, &renderer)
                });
            let captured = match captured {
                Ok(captured) => captured,
                Err(error) => {
                    status.set_text(&error);
                    return;
                }
            };
            busy.set(true);
            let chooser = gtk::FileChooserDialog::new(
                Some("Save video screenshot"),
                Some(&window),
                gtk::FileChooserAction::Save,
                &[
                    ("_Cancel", gtk::ResponseType::Cancel),
                    ("_Save", gtk::ResponseType::Accept),
                ],
            );
            chooser.set_modal(true);
            chooser.set_default_response(gtk::ResponseType::Accept);
            chooser.set_current_name("Screenshot.png");
            let filter = gtk::FileFilter::new();
            filter.set_name(Some("PNG image"));
            filter.add_pattern("*.png");
            chooser.add_filter(&filter);
            let status = status.clone();
            let busy = busy.clone();
            chooser.connect_response(move |chooser, response| {
                if response == gtk::ResponseType::Accept {
                    if let Some(path) = chooser.file().and_then(|file| file.path()) {
                        let captured = captured.clone();
                        let status = status.clone();
                        let busy = busy.clone();
                        status.set_text("Saving screenshot…");
                        let (tx, rx) = std::sync::mpsc::channel();
                        std::thread::spawn(move || {
                            let _ = tx.send(captured.save_new(&path));
                        });
                        gtk::glib::timeout_add_local(Duration::from_millis(25), move || {
                            match rx.try_recv() {
                                Ok(Ok(())) => {
                                    busy.set(false);
                                    status.set_text("Screenshot saved");
                                    gtk::glib::ControlFlow::Break
                                }
                                Ok(Err(error)) => {
                                    busy.set(false);
                                    status.set_text(&error);
                                    gtk::glib::ControlFlow::Break
                                }
                                Err(std::sync::mpsc::TryRecvError::Empty) => {
                                    gtk::glib::ControlFlow::Continue
                                }
                                Err(_) => {
                                    busy.set(false);
                                    status.set_text(
                                        "Screenshot writer stopped before reporting completion",
                                    );
                                    gtk::glib::ControlFlow::Break
                                }
                            }
                        });
                    } else {
                        busy.set(false);
                        status.set_text("Choose a local screenshot destination");
                    }
                } else {
                    busy.set(false);
                }
                chooser.destroy();
            });
            chooser.present();
        });
    }
    use palette::Id;
    palette::install(
        &window,
        vec![
            (Id::Open, open.clone()),
            (Id::OpenUrl, open_url.clone()),
            (Id::CancelNetwork, cancel_network.clone()),
            (Id::Enqueue, enqueue.clone()),
            (Id::Next, next.clone()),
            (Id::RestoreQueue, restore_queue.clone()),
            (Id::History, history.clone()),
            (Id::PlayPause, play.clone()),
            (Id::Resume, resume.clone()),
            (Id::Step, step.clone()),
            (Id::Screenshot, screenshot.clone()),
            (Id::Subtitles, load_subtitles.clone()),
            (Id::MarkA, mark_a.clone()),
            (Id::MarkB, mark_b.clone()),
            (Id::ClearRepeat, clear_repeat.clone()),
            (Id::Information, information.clone()),
            (Id::ResetSubtitleDelay, reset_delay.clone()),
        ],
    );
    let mut targets = targets.into_iter();
    if let Some(target) = targets.next() {
        let result = match target {
            OpenTarget::Local(path) => engine.open(&path),
            OpenTarget::Url(url) => engine.open_url(&url),
            OpenTarget::Verified(launch) => engine
                .open_verified_media(
                    launch.input,
                    &launch.display_path,
                    launch.expected_version,
                    launch.anchor,
                )
                .map(|generation| {
                    if let Some(reply) = launch.reply {
                        let choose_tracks = gtk::Button::with_label("Choose citation tracks…");
                        let weak_parent = window.downgrade();
                        let track_engine = engine.clone();
                        choose_tracks.connect_clicked(move |_| {
                            if let Some(parent) = weak_parent.upgrade() {
                                citation_tracks::show(&parent, &track_engine, generation);
                            }
                        });
                        tracks.append(&choose_tracks);
                        let send = gtk::Button::with_label("Send A–B to Notes");
                        let engine = engine.clone();
                        let status = status.clone();
                        let weak_window = window.downgrade();
                        let pending = RefCell::new(Some(reply));
                        send.connect_clicked(move |button| {
                            let mut pending = pending.borrow_mut();
                            let Some(reply) = pending.as_ref() else {
                                return;
                            };
                            let result = engine.capture_media_range(generation).and_then(
                                |(anchor, witness)| {
                                    if witness != launch.expected_version {
                                        return Err("The requesting Notes draft expects another media version".into());
                                    }
                                    reply.send(anchor, witness)
                                }
                            );
                            match result {
                                Ok(()) => {
                                    pending.take();
                                    button.set_sensitive(false);
                                    status.set_text("Range sent. Return to Notes to check insertion.");
                                    if let Some(window) = weak_window.upgrade() {
                                        window.close();
                                    }
                                }
                                Err(error) => status.set_text(&error),
                            }
                        });
                        playback.append(&send);
                    }
                }),
        };
        if let Err(error) = result {
            status.set_text(&error);
        }
        let mut rest = Vec::new();
        for target in targets {
            match target {
                OpenTarget::Local(path) => rest.push(path),
                OpenTarget::Url(_) => status.set_text("Open one network URL at a time"),
                OpenTarget::Verified(_) => {
                    status.set_text("Open one saved media request at a time")
                }
            }
        }
        if !rest.is_empty()
            && let Err(error) = engine.enqueue(&rest)
        {
            status.set_text(&error);
        }
    }
    let weak_window = window.downgrade();
    let mut checkpoint_at = std::time::Instant::now();
    let mut audio_labels = Vec::new();
    let mut subtitle_labels = Vec::new();
    let mut current_audio = Vec::new();
    let mut current_subtitles = Vec::new();
    let mut shown_queue = Vec::new();
    gtk::glib::timeout_add_local(Duration::from_millis(33), move || {
        if weak_window.upgrade().is_none() {
            return gtk::glib::ControlFlow::Break;
        }
        let queue_update = engine.queued_paths_if_changed(&shown_queue);
        let queue_nonempty = queue_update
            .as_ref()
            .map_or(!shown_queue.is_empty(), |paths| !paths.is_empty());
        let remote = engine.is_remote();
        next.set_sensitive(!remote && queue_nonempty);
        enqueue.set_sensitive(!remote);
        restore_queue.set_sensitive(!remote);
        queue_expander.set_sensitive(!remote);
        cancel_network.set_sensitive(remote);
        refresh_video_queue_caption(&queue_caption, remote);
        if remote {
            let duration = engine
                .stream_duration()
                .map(|seconds| format!("{seconds:.1} s"))
                .unwrap_or_else(|| "Length unavailable".into());
            let seeking = if engine.timeline_capability().is_ok() {
                "Seeking available"
            } else {
                "Not seekable"
            };
            network_state.set_text(&format!(
                "{} · {duration} · {seeking}",
                engine.network_status()
            ));
            network_state.set_tooltip_text(engine.network_uri().as_deref());
        } else {
            network_state.set_text("");
            network_state.set_tooltip_text(None);
        }

        if let Some(queued) = queue_update {
            while let Some(child) = queue_list.first_child() {
                queue_list.remove(&child);
            }
            for (index, path) in queued.iter().enumerate() {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let label = gtk::Label::new(Some(&path.display().to_string()));
                label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                label.set_hexpand(true);
                let remove = gtk::Button::with_label("Remove");
                let engine = engine.clone();
                let status = status.clone();
                let expected = path.clone();
                remove.connect_clicked(move |_| {
                    if let Err(error) = engine.remove_queued_if(index, &expected) {
                        status.set_text(&error);
                    }
                });
                row.append(&label);
                row.append(&remove);
                queue_list.append(&row);
            }
            shown_queue = queued;
        }
        engine.record_recent_open();
        if checkpoint_at.elapsed() >= Duration::from_secs(5) {
            if let Err(error) = engine.checkpoint() {
                status.set_text(&error);
            }
            checkpoint_at = std::time::Instant::now();
        }
        play.set_label(if engine.is_playing() { "Pause" } else { "Play" });
        let opening_anchor = engine.knowledge_media_pending();
        play.set_sensitive(!opening_anchor);
        let duration = engine.duration();
        update_seek.set(true);
        let source = engine.source_generation();
        seek_source.set(source);
        seek.set_range(0., duration.max(1.));
        // A throttled drag still owns this range. Do not snap the thumb
        // back to playback until that latest target is dispatched.
        if !pending_seek.pending_for(source) {
            seek.set_value(engine.position());
        }
        load_subtitles.set_sensitive(
            !engine.is_remote()
                && !engine.subtitles_loading()
                && (engine.is_paused() || engine.is_playing()),
        );
        engine.audio_tracks_into(&mut current_audio);
        if current_audio != audio_labels {
            audio.remove_all();
            for (index, label) in current_audio.iter().enumerate() {
                audio.append(Some(&index.to_string()), label);
            }
            std::mem::swap(&mut audio_labels, &mut current_audio);
        }
        audio.set_sensitive(!audio_labels.is_empty() && (!remote || engine.is_seekable()));
        audio.set_active_id(Some(&engine.selected_audio().to_string()));
        engine.subtitle_tracks_into(&mut current_subtitles);
        if current_subtitles != subtitle_labels {
            subtitles.remove_all();
            subtitles.append(Some("off"), "Off");
            for (index, label) in current_subtitles.iter().enumerate() {
                subtitles.append(Some(&index.to_string()), label);
            }
            std::mem::swap(&mut subtitle_labels, &mut current_subtitles);
        }
        subtitles.set_sensitive(!remote || engine.is_seekable());
        subtitles.set_active_id(Some(
            &engine
                .selected_subtitle()
                .map_or_else(|| "off".into(), |index| index.to_string()),
        ));
        speed.set_value(engine.playback_speed());
        let editing_delay = weak_window
            .upgrade()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
            .is_some_and(|focus| focus == subtitle_delay || focus.is_ancestor(&subtitle_delay));
        if !resetting_delay.get()
            && (!editing_delay || subtitle_delay.value() != engine.subtitle_delay())
        {
            subtitle_delay.set_value(engine.subtitle_delay());
        }
        let delay_enabled = engine.timeline_capability().is_ok()
            && !engine.subtitles_loading()
            && !engine.resuming()
            && engine.last_sink_frame().is_some()
            && (engine.is_paused() || engine.is_playing());
        subtitle_delay.set_sensitive(delay_enabled);
        reset_delay.set_sensitive(delay_enabled && engine.subtitle_delay() != 0.);
        let timeline_error = engine.timeline_capability().err();
        let timeline = timeline_error.is_none();
        step.set_sensitive(
            timeline
                && engine.is_paused()
                && !engine.step_in_progress()
                && !engine.resuming()
                && !engine.subtitles_loading(),
        );
        screenshot.set_sensitive(
            !screenshot_busy.get()
                && engine.last_sink_frame().is_some()
                && picture.paintable().is_some()
                && !engine.resuming(),
        );
        speed.set_tooltip_text(timeline_error.as_deref().or(Some("Playback speed")));
        seek.set_tooltip_text(timeline_error.as_deref());
        speed.set_sensitive(timeline && !opening_anchor);
        seek.set_sensitive(timeline && duration > 0. && !opening_anchor);
        let (a, b) = engine.repeat_markers();
        let marker = |value: Option<f64>| {
            value
                .map(|value| format!("{value:.3} s"))
                .unwrap_or_else(|| "—".into())
        };
        repeat_state.set_text(&format!("A {} · B {}", marker(a), marker(b)));
        mark_a.set_sensitive(
            timeline && !opening_anchor && (engine.is_playing() || engine.is_paused()),
        );
        mark_b.set_sensitive(
            timeline
                && !opening_anchor
                && a.is_some()
                && (engine.is_playing() || engine.is_paused()),
        );
        clear_repeat.set_sensitive(!opening_anchor && (a.is_some() || b.is_some()));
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

// These tests attach local callbacks to GLib's process-global default context.
#[cfg(test)]
static DEFAULT_CONTEXT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a private GTK display"]
    fn native_queue_caption_keeps_widget_identity_across_source_changes() {
        gtk::init().expect("GTK display");
        let queue = gtk::ListBox::new();
        let (expander, caption) = video_queue_expander(&queue);
        let window = gtk::Window::new();
        window.set_child(Some(&expander));
        window.present();
        let replacement_count = Rc::new(Cell::new(0));
        expander.connect_notify_local(Some("label-widget"), {
            let count = replacement_count.clone();
            move |_, _| count.set(count.get() + 1)
        });
        let label_count = Rc::new(Cell::new(0));
        caption.connect_notify_local(Some("label"), {
            let count = label_count.clone();
            move |_, _| count.set(count.get() + 1)
        });
        let parent = caption.parent().expect("caption is attached");
        let initial_child = expander.child().expect("queue content is attached");
        for (index, remote) in [false, true, false, true, false].into_iter().enumerate() {
            for _ in 0..128 {
                expander.set_sensitive(!remote);
                refresh_video_queue_caption(&caption, remote);
                assert_eq!(
                    expander.label_widget().as_ref(),
                    Some(caption.upcast_ref::<gtk::Widget>())
                );
                assert_eq!(caption.parent().as_ref(), Some(&parent));
                assert_eq!(expander.child().as_ref(), Some(&initial_child));
                assert_eq!(expander.is_sensitive(), !remote);
                assert_eq!(
                    expander.label().as_deref(),
                    Some(if remote {
                        "Local queue (inactive for network video)"
                    } else {
                        "Upcoming videos"
                    })
                );
                assert_eq!(replacement_count.get(), 0);
                assert_eq!(label_count.get(), index);
            }
        }
        println!("VIDEO_QUEUE_CAPTION 640 refreshes, 4 text changes, 0 widget replacements");
        window.close();
    }
}
