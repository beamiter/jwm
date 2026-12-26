//! Notification list, reading pane and controls in logical panel coordinates.
//! The label raster, interaction feedback and hits all use these same slots.

use super::{
    Control, ControlStyle, ListBands, PanelContents, Rect, card_pad, contains, max_content_width,
    ui_theme,
};
use crate::backend::api::{SystemUiButton, SystemUiButtonState};
use xbar_core::components::{DualPaneLayout, Interaction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeButton {
    QuietFor(u8),
    EndQuiet(u64),
    Urgent,
    Actionable,
    Group,
    Search,
    OnlySender(u32),
    LeaveSender,
    Read(u32),
    Expand(u32),
    Dismiss(u32),
    Clear(u32),
    Confirm(u32),
    Cancel(u32),
    Action(u32, usize),
}

/// Localized deadline and the matching button identities, rendered together.
#[derive(Clone, Debug, PartialEq)]
pub struct QuietHeader {
    pub(crate) bar: QuietBar,
    pub(crate) status: String,
}

/// The timer remains available on the compact list and even when the
/// inbox is empty. Its text, controls and release targets share one layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct QuietBar {
    pub(crate) size: super::Size,
    pub(crate) label_width: f32,
    origin: [f32; 2],
    until: Option<u64>,
}

impl QuietBar {
    const GAP: f32 = 5.;

    pub(crate) fn new(available: f32, font: f32, until: Option<u64>) -> Option<Self> {
        let width = available.min((font * 26.).max(420.));
        let height = (font + 11.).ceil().max(27.);
        let slot = (font * 3.1).ceil().max(46.);
        let controls = if until.is_some() {
            slot
        } else {
            (slot * 3. + 2. * Self::GAP).min(width * 0.72)
        };
        let label_width = width - controls - 8.;
        let minimum = if until.is_some() {
            6. * font
        } else {
            2.4 * font
        };
        (label_width >= minimum).then_some(Self {
            size: (width, height),
            label_width,
            origin: [0.; 2],
            until,
        })
    }

    pub(crate) fn buttons(self) -> impl Iterator<Item = (NoticeButton, &'static str, Rect)> {
        let [x, y] = self.origin;
        let (width, height) = self.size;
        let start = self.label_width + 8.;
        let remaining = width - start;
        let pitch = (remaining + Self::GAP) / 3.;
        let actions = [(15, "15m"), (30, "30m"), (60, "1h")];
        actions
            .into_iter()
            .enumerate()
            .filter_map(move |(i, (mins, label))| {
                if let Some(until) = self.until {
                    return (i == 0).then_some((
                        NoticeButton::EndQuiet(until),
                        "End",
                        [x + start, y, remaining, height],
                    ));
                }
                Some((
                    NoticeButton::QuietFor(mins),
                    label,
                    [x + start + i as f32 * pitch, y, pitch - Self::GAP, height],
                ))
            })
    }

    pub(crate) fn place(
        mut self,
        card: Rect,
        layout: &PanelContents,
        title: super::Size,
    ) -> Option<Self> {
        self.origin = layout.title;
        let (w, h) = self.size;
        ((title.0 - w).abs() < 1.
            && (title.1 - h).abs() < 1.
            && self.origin[0] + w <= card[0] + card[2]
            && self.origin[1] + h <= card[1] + card[3])
            .then_some(self)
    }

    pub(crate) fn controls(
        self,
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> {
        self.buttons().map(move |(button, _, rect)| {
            let interaction = state.interaction(SystemUiButton::Notice(button));
            style.choice_button(rect, self.until.is_some(), interaction)
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NoticeRow {
    pub id: u32,
    pub app: String,
    pub title: String,
    pub age: String,
    pub urgency: u8,
    pub suppressed: bool,
    /// A collapsed stack carries the number of messages it represents.
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NoticeDetail {
    pub row: NoticeRow,
    pub body: String,
    pub actions: Vec<String>,
    pub cursor: usize,
    pub group_size: usize,
    pub expanded: bool,
    pub quiet: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NoticeBoard {
    pub rows: Vec<NoticeRow>,
    pub current: Option<NoticeDetail>,
    pub metrics: Metrics,
    pub searching: bool,
    pub scoped: bool,
    pub grouped: bool,
    pub confirming: bool,
    /// Whole-history counts, including messages in folded groups.
    pub urgent: usize,
    pub actionable: usize,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub list_width: f32,
    pub detail_width: f32,
    pub height: f32,
    pub pitch: f32,
    pub toolbar: [f32; 2],
    pub font: f32,
    pub capacity: usize,
}

impl Metrics {
    pub(crate) fn content_width(self) -> f32 {
        self.list_width + super::PickerPanes::GAP + self.detail_width
    }

    pub(crate) fn new(viewport: [f32; 2], font: f32, searching: bool, rows: usize) -> Option<Self> {
        let ui = ui_theme::palette();
        let available = ListBands {
            title: true,
            query: searching,
            preview_actions: false,
            hint: true,
        }
        .available_height(viewport[1], font, ui);
        let width = (max_content_width(viewport[0]) as f32).min((font * 52.).clamp(904., 1160.));
        let minimum = (font * 18.0).ceil().max(306.);
        if width < (font * 36.).max(620.) || available < minimum {
            return None;
        }
        let split =
            DualPaneLayout::compute([0., 0., width, minimum], super::PickerPanes::GAP, 0.44);
        let pitch = (font * 2.1 + 26. * ui.semantic_tokens().density)
            .round()
            .max(56.);
        let capacity = ((available - 5.) / pitch).floor().clamp(1., 10.) as usize;
        let height = (font * 20.5)
            .ceil()
            .max(344.)
            .min(available)
            .max(pitch * rows.min(capacity) as f32 + 4.);
        // Reserve a stable slot for each shortcut. A live notification
        // must not push Search or Group away from a waiting pointer.
        let toolbar = [(font * 25.6).ceil().max(408.), (font + 11.).ceil().max(27.)];
        Some(Self {
            list_width: split.list[2],
            detail_width: split.preview?[2],
            height,
            pitch,
            toolbar,
            font,
            capacity,
        })
    }

    pub(crate) fn toolbar_frame(self, card: Rect, frame: Rect) -> Rect {
        let [w, h] = self.toolbar;
        [
            frame[0] + frame[2] - w,
            card[1] + card_pad(card[2]) - 1.,
            w,
            h,
        ]
    }

    pub(crate) fn title_width(self) -> u32 {
        (self.content_width() - self.toolbar[0] - GAP).max(0.) as u32
    }
}

const PAD: f32 = 16.;
const GAP: f32 = 8.;
type Button = (NoticeButton, Rect, String);

impl NoticeBoard {
    // The action cursor changes the button fill, never the glyphs.
    pub(crate) fn same_detail(&self, other: &Self) -> bool {
        self.grouped == other.grouped
            && self.searching == other.searching
            && self.scoped == other.scoped
            && self.confirming == other.confirming
            && self.urgent == other.urgent
            && self.actionable == other.actionable
            && self.message == other.message
            && match (&self.current, &other.current) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.row == b.row
                        && a.body == b.body
                        && a.actions == b.actions
                        && a.group_size == b.group_size
                        && a.expanded == b.expanded
                        && a.quiet == b.quiet
                }
                _ => false,
            }
    }

    pub(crate) fn hint(&self) -> String {
        if self.confirming {
            return "Enter  clear this app    Esc  cancel".into();
        }
        if !self.message.is_empty() {
            return self.message.clone();
        }
        if self.scoped {
            return if self.current.as_ref().is_some_and(|d| !d.actions.is_empty()) {
                "Esc  back    Type to search    ← / →  action    Enter  invoke    Del  dismiss"
            } else if self.current.is_some() {
                "Esc  back    Type to search    Enter / Del  dismiss    Ctrl+U  clear filter"
            } else {
                "Esc  back    ↑ / ↓  select    Ctrl+U  clear filter"
            }
            .into();
        }
        if self.searching {
            return if self.current.as_ref().is_some_and(|d| !d.actions.is_empty()) {
                "← / →  action    Enter  invoke    Del  dismiss    Esc  end search"
            } else if self.current.is_some() {
                "Enter / Del  dismiss    Ctrl+U  clear filter    Esc  end search"
            } else {
                "↑ / ↓  select    Ctrl+U  clear filter    Esc  end search"
            }
            .into();
        }
        let mut hints = vec!["/  search"];
        if self.metrics.list_width > 375. {
            hints.extend(["U  urgent", "A  with actions"]);
        }
        hints.push(if self.grouped {
            "G  recent"
        } else {
            "G  group"
        });
        if let Some(d) = &self.current {
            if d.group_size > 1 {
                hints.push(if d.expanded {
                    "E  collapse"
                } else {
                    "E  expand"
                });
            }
            if !d.actions.is_empty() {
                hints.push("← / →  action");
            } else {
                hints.push("Enter  dismiss");
            }
            if d.quiet.is_some() {
                hints.push("M  unmute");
            } else if d.group_size > 0 {
                hints.push("M  mute 1h");
            }
        }
        if self.metrics.list_width > 375. {
            hints.push("C  clear all");
        }
        hints.push("Esc  close");
        hints.join("    ")
    }

    fn toolbar_slots(&self) -> impl Iterator<Item = (NoticeButton, Rect)> {
        use NoticeButton::*;
        let [w, h] = self.metrics.toolbar;
        let pitch = (w * 0.25).round();
        let group = 2. * pitch;
        let search = group + ((w - group) * 0.57).round();
        let browsing = !self.confirming && !self.searching;
        let urgent = if self.actionable > 0 { 0. } else { pitch };
        [
            (browsing && self.urgent > 0).then_some((Urgent, [urgent, 0., pitch - GAP, h])),
            (browsing && self.actionable > 0).then_some((Actionable, [pitch, 0., pitch - GAP, h])),
            browsing.then_some((Group, [group, 0., search - group - GAP, h])),
            (!self.confirming && !self.scoped).then_some((Search, [search, 0., w - search, h])),
            self.scoped
                .then_some((LeaveSender, [group, 0., w - group, h])),
        ]
        .into_iter()
        .flatten()
    }

    fn button_height(&self) -> f32 {
        (self.metrics.font + 15.).round().max(32.)
    }

    pub(crate) fn text_bottom(&self) -> f32 {
        let rows = self.current.as_ref().map_or(0, |detail| {
            if self.confirming {
                0
            } else {
                detail.actions.len().div_ceil(2)
            }
        });
        self.metrics.height - PAD - (1 + rows) as f32 * (self.button_height() + GAP)
    }

    // Share the header slot between raster, feedback and hit-testing.
    // Keep this browse-only action separate from dismiss and clear.
    pub(crate) fn sender_slot(&self) -> Option<(NoticeButton, Rect)> {
        let detail = self.current.as_ref()?;
        if self.confirming || self.scoped || detail.group_size == 0 {
            return None;
        }
        let w = (self.metrics.font * 7.0).ceil().max(112.);
        Some((
            NoticeButton::OnlySender(detail.row.id),
            [
                self.metrics.detail_width - PAD - w,
                PAD - 4.,
                w,
                self.metrics.toolbar[1],
            ],
        ))
    }

    fn detail_slots(&self) -> impl Iterator<Item = (NoticeButton, Rect)> + '_ {
        use NoticeButton::*;
        let h = self.button_height();
        let width = self.metrics.detail_width - PAD * 2.;
        let bottom = self.metrics.height - PAD - h;
        let actions = self.current.iter().flat_map(move |detail| {
            let id = detail.row.id;
            let footer = if self.confirming {
                [Some(Cancel(id)), Some(Confirm(id)), None]
            } else if !self.searching && detail.group_size > 1 {
                [Some(Expand(id)), Some(Clear(id)), Some(Dismiss(id))]
            } else {
                [Some(Dismiss(id)), None, None]
            };
            let count = footer.iter().flatten().count();
            let fw = (width + GAP) / count as f32 - GAP;
            let actions = if self.confirming {
                0
            } else {
                detail.actions.len()
            };
            let buttons = (0..actions).map(move |i| {
                let w = if i + 1 == actions && i % 2 == 0 {
                    width
                } else {
                    (width - GAP) * 0.5
                };
                (
                    Action(id, i),
                    [
                        PAD + (i % 2) as f32 * (w + GAP),
                        self.text_bottom() + GAP + (i / 2) as f32 * (h + GAP),
                        w,
                        h,
                    ],
                )
            });
            buttons.chain(
                footer
                    .into_iter()
                    .flatten()
                    .enumerate()
                    .map(move |(i, button)| (button, [PAD + i as f32 * (fw + GAP), bottom, fw, h])),
            )
        });
        self.sender_slot().into_iter().chain(actions)
    }

    pub(crate) fn toolbar_buttons(&self) -> impl Iterator<Item = Button> + '_ {
        self.toolbar_slots().map(|(button, rect)| {
            let label = match button {
                NoticeButton::Urgent => format!("Urgent  {}", self.urgent),
                NoticeButton::Actionable => format!("Actions  {}", self.actionable),
                NoticeButton::LeaveSender => "Back to results".into(),
                NoticeButton::Group if self.grouped => "Recent".into(),
                NoticeButton::Group => "Group by app".into(),
                _ if self.searching => "Done".into(),
                _ => "Search".into(),
            };
            (button, rect, label)
        })
    }

    pub(crate) fn detail_buttons(&self) -> impl Iterator<Item = Button> + '_ {
        use NoticeButton::*;
        self.detail_slots().map(|(button, rect)| {
            let detail = self
                .current
                .as_ref()
                .expect("detail slot requires a selection");
            let label = match button {
                Action(_, i) => format!("{}  {}", i + 1, detail.actions[i]),
                OnlySender(_) => "Only this app".into(),
                Expand(_) if detail.expanded => "Collapse".into(),
                Expand(_) => format!("Show {}", detail.group_size),
                Clear(_) => "Clear group".into(),
                Cancel(_) => "Cancel".into(),
                Confirm(_) => format!("Clear {}", detail.group_size),
                Dismiss(_) => "Dismiss".into(),
                _ => unreachable!("only card actions belong here"),
            };
            (button, rect, label)
        })
    }

    fn slots(&self, card: Rect, frame: Rect) -> impl Iterator<Item = (NoticeButton, Rect)> + '_ {
        let toolbar = self.metrics.toolbar_frame(card, frame);
        let at = |origin: Rect| {
            move |(button, [x, y, w, h]): (NoticeButton, Rect)| {
                (button, [x + origin[0], y + origin[1], w, h])
            }
        };
        self.toolbar_slots()
            .map(at(toolbar))
            .chain(self.detail_slots().map(at(frame)))
    }

    pub(crate) fn button_hit(
        &self,
        card: Rect,
        frame: Rect,
        x: f32,
        y: f32,
    ) -> Option<NoticeButton> {
        self.slots(card, frame)
            .find_map(|(button, rect)| contains(rect, x, y).then_some(button))
    }

    pub(crate) fn controls<'a>(
        &'a self,
        card: Rect,
        frame: Rect,
        style: &'a ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> + 'a {
        let ink = style.ui.hint_ink;
        let opacity = style.opacity;
        let bg = Control {
            rect: frame,
            radius: super::QUERY_RADIUS,
            fill: ui_theme::UiPalette::faded(style.ui.field, opacity * 0.76),
            stroke: Some(ui_theme::UiPalette::ink(ink, opacity * 0.18)),
        };
        let [r, g, b, _] = style.accent;
        let buttons = self.slots(card, frame).map(move |(button, rect)| {
            let interaction = state.interaction(SystemUiButton::Notice(button));
            match button {
                NoticeButton::Urgent => {
                    return ControlStyle {
                        accent: style.ui.urgency_critical(),
                        ..*style
                    }
                    .choice_button(rect, true, interaction);
                }
                NoticeButton::LeaveSender => return style.choice_button(rect, true, interaction),
                NoticeButton::Actionable
                | NoticeButton::Group
                | NoticeButton::Search
                | NoticeButton::OnlySender(_) => {
                    return style.choice_button(rect, false, interaction);
                }
                _ => {}
            }
            let focus = matches!(button, NoticeButton::Action(_, index)
                if self.current.as_ref().is_some_and(|d| d.cursor == index));
            let strength = match interaction {
                Interaction::Press => 0.24,
                Interaction::Hover => 0.14,
                _ => 0.,
            };
            let fill = if matches!(button, NoticeButton::Confirm(_)) {
                [0.90, 0.24, 0.18, (0.11 + strength) * opacity]
            } else if focus || strength > 0. {
                [
                    r,
                    g,
                    b,
                    (strength + if focus { 0.18 } else { 0. }) * opacity,
                ]
            } else {
                ui_theme::UiPalette::ink(ink, 0.065 * opacity)
            };
            let stroke = if focus {
                [r, g, b, 0.9 * opacity]
            } else {
                ui_theme::UiPalette::ink(ink, 0.2 * opacity)
            };
            Control {
                rect,
                radius: super::selection_radius(rect[3]),
                fill,
                stroke: Some(stroke),
            }
        });
        std::iter::once(bg).chain(buttons)
    }

    pub(crate) fn row_controls(
        &self,
        layout: &PanelContents,
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> Vec<Control> {
        let Some(right) = layout.list_right else {
            return vec![];
        };
        let mut out = Vec::with_capacity(self.rows.len() * 2);
        for (i, row) in self.rows.iter().enumerate() {
            let Some(([x, y], _)) = layout.row_origin(i) else {
                continue;
            };
            let top = y + super::TEXT_PAD + layout.row_height * i as f32;
            let left = x - layout.row_icons;
            let h = layout.row_height;
            let ink = |alpha| ui_theme::UiPalette::ink(style.ui.hint_ink, alpha * style.opacity);
            out.push(Control {
                rect: [left - 8., top + 2., right - left + 16., h - 4.],
                radius: super::selection_radius(h),
                fill: ui_theme::UiPalette::faded(style.ui.field, 0.54 * style.opacity),
                stroke: Some(ink(0.12)),
            });
            let accent = match row.urgency {
                2 => ui_theme::UiPalette::faded(style.ui.urgency_critical(), style.opacity),
                0 => ink(0.4),
                _ => ui_theme::UiPalette::faded(style.accent, 0.84 * style.opacity),
            };
            out.push(Control {
                rect: [left - 3., top + 12., 3., h - 24.],
                radius: 1.5,
                fill: accent,
                stroke: None,
            });
            let interaction = state.interaction(SystemUiButton::Notice(NoticeButton::Read(row.id)));
            if matches!(interaction, Interaction::Hover | Interaction::Press) {
                out.push(Control {
                    rect: [right - 30., top + (h - 30.) * 0.5, 30., 30.],
                    radius: 8.,
                    fill: ink(if interaction == Interaction::Press {
                        0.2
                    } else {
                        0.1
                    }),
                    stroke: None,
                });
            }
        }
        out
    }
}
