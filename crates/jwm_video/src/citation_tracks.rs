//! Explicit embedded track selection for a scoped Notes capture.
use gtk::prelude::*;
use jwm_video::Engine;

pub(super) fn show(parent: &gtk::ApplicationWindow, engine: &Engine, generation: u64) {
    let dialog = gtk::Window::builder()
        .title("Citation tracks")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(520)
        .default_height(380)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let choices = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&choices)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let result = gtk::Label::new(None);
    result.set_wrap(true);
    let done = gtk::Button::with_label("Done selecting citation tracks");
    let window = dialog.downgrade();
    done.connect_clicked(move |_| {
        if let Some(window) = window.upgrade() {
            window.close();
        }
    });
    content.append(&scroll);
    content.append(&result);
    content.append(&done);
    dialog.set_child(Some(&content));

    match engine.verified_media_timeline(generation) {
        Ok(_) => {
            for (kind, tracks, selected) in [
                (
                    "Audio",
                    engine.audio_tracks(),
                    Some(engine.selected_audio()),
                ),
                (
                    "Subtitle",
                    engine.subtitle_tracks(),
                    engine.selected_subtitle(),
                ),
            ] {
                let selection = gtk::Label::new(None);
                let describe = move |index: Option<i32>| {
                    index.filter(|value| *value >= 0).map_or_else(
                        || format!("{kind}: no active track"),
                        |index| format!("{kind}: track {} selected", index + 1),
                    )
                };
                selection.set_text(&describe(selected));
                selection.set_xalign(0.);
                choices.append(&selection);
                for (ordinal, title) in tracks.into_iter().enumerate() {
                    let Ok(index) = i32::try_from(ordinal) else {
                        break;
                    };
                    let button =
                        gtk::Button::with_label(&format!("{kind} {}: {title}", ordinal + 1));
                    let (result, engine, selection) =
                        (result.clone(), engine.clone(), selection.clone());
                    button.connect_clicked(move |_| {
                        let selected = engine.verified_media_timeline(generation).and_then(|_| {
                            if kind == "Audio" {
                                engine.select_audio(index)?;
                                Ok(Some(engine.selected_audio()))
                            } else {
                                engine.select_subtitle(Some(index))?;
                                Ok(engine.selected_subtitle())
                            }
                        });
                        match selected {
                            Ok(actual) => {
                                result.set_text("");
                                selection.set_text(&describe(actual));
                            }
                            Err(error) => result.set_text(&error),
                        }
                    });
                    choices.append(&button);
                }
            }
        }
        Err(error) => result.set_text(&error),
    }
    dialog.present();
}
