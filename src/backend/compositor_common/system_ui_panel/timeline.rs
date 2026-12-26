//! Logical positions for a dynamic wallpaper's time controls. The footer
//! bitmap, hover feedback and release map use the same 24 equal hour cells.
use super::{
    Control, ControlStyle, ListBands, PanelContents, Rect, Size, contains, max_content_width,
};
use crate::backend::api::{SystemUiButton, SystemUiButtonState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineAction {
    Hour(u8),
    Live,
    Speed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WallpaperTimeline {
    pub(crate) revision: u64,
    pub(crate) minute: u16,
    pub(crate) pinned: bool,
    pub(crate) day_minutes: u32,
    pub(crate) speed_shortcut: bool,
    pub(crate) width: f32,
    pub(crate) px: f32,
}

pub(crate) fn content_width(available: u32, size: f32, tabs: f32) -> u32 {
    available.min((size * 25.).clamp(440., 640.).max(tabs).ceil() as u32)
}

impl WallpaperTimeline {
    pub(crate) fn new(
        [w, h]: [f32; 2],
        font: f32,
        revision: u64,
        minute: u16,
        pinned: bool,
        day_minutes: u32,
    ) -> Option<Self> {
        let width = content_width(max_content_width(w), font, 0.) as f32;
        let px = (font * 0.85).round().max(14.);
        let strip = Self {
            revision,
            minute,
            pinned,
            day_minutes,
            speed_shortcut: true,
            width,
            px,
        };
        // Very short outputs retain the original one-line keyboard hint.
        (width >= (px * 15.).max(272.)
            && ListBands::wallpaper_capacity(h - strip.extra_height(font), font) >= 3)
            .then_some(strip)
    }

    pub(crate) fn header(self) -> f32 {
        (self.px + 14.).max(30.)
    }
    pub(crate) fn track(self) -> Rect {
        [0., self.header() + 10., self.width, 24.]
    }
    pub(crate) fn height(self) -> f32 {
        self.header() + 42. + self.px + 4.
    }
    pub(crate) fn extra_height(self, font: f32) -> f32 {
        self.height() - font.ceil() - 2. * super::TEXT_PAD
    }
    pub(crate) fn button(self, action: TimelineAction) -> Rect {
        let speed = (self.width * 0.4).min(self.px * 9.8);
        let live = self.px * 3.6;
        match action {
            TimelineAction::Live => [self.width - speed - live - 8., 0., live, self.header()],
            TimelineAction::Speed => [self.width - speed, 0., speed, self.header()],
            TimelineAction::Hour(i) => {
                let [_, y, w, h] = self.track();
                [i as f32 * w / 24., y - 5., w / 24., h + 10.]
            }
        }
    }

    pub(crate) fn place(
        self,
        card: Rect,
        layout: &PanelContents,
        sheet: Size,
    ) -> Option<PlacedTimeline> {
        let [x, y] = layout.hint?;
        ((sheet.0 - self.width).abs() < 1.
            && (sheet.1 - self.height()).abs() < 1.
            && x >= card[0]
            && y >= card[1]
            && x + self.width <= card[0] + card[2]
            && y + self.height() <= card[1] + card[3])
            .then_some(PlacedTimeline {
                strip: self,
                origin: [x, y],
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PlacedTimeline {
    strip: WallpaperTimeline,
    origin: [f32; 2],
}

impl PlacedTimeline {
    pub(super) fn hit(self, x: f32, y: f32) -> Option<(u64, TimelineAction)> {
        let x = x - self.origin[0];
        let y = y - self.origin[1];
        let action = if contains(self.strip.button(TimelineAction::Live), x, y) {
            TimelineAction::Live
        } else if contains(self.strip.button(TimelineAction::Speed), x, y) {
            TimelineAction::Speed
        } else {
            let [_, top, w, h] = self.strip.track();
            if !contains([0., top - 5., w, h + 10.], x, y) {
                return None;
            }
            TimelineAction::Hour(((x * 24. / w) as u8).min(23))
        };
        Some((self.strip.revision, action))
    }

    pub(crate) fn controls(
        self,
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> {
        let strip = self.strip;
        let hover = match state.hovered {
            Some(SystemUiButton::Timeline(id, action @ TimelineAction::Hour(_)))
                if id == strip.revision =>
            {
                Some(action)
            }
            _ => None,
        };
        [TimelineAction::Live, TimelineAction::Speed]
            .into_iter()
            .chain(hover)
            .map(move |action| {
                let [x, y, w, h] = strip.button(action);
                let interaction =
                    state.interaction(SystemUiButton::Timeline(strip.revision, action));
                style.choice_button(
                    [self.origin[0] + x, self.origin[1] + y, w, h],
                    action == TimelineAction::Live && !strip.pinned,
                    interaction,
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TimelineAction::*;

    #[test]
    fn only_hours_on_the_same_timeline_accept_drag_transfers() {
        let button = |action| SystemUiButton::Timeline(7, action);
        let start = button(Hour(18));
        let end = button(Hour(2));
        assert_eq!(start.release_target(Some(end)), Some(end));
        assert_eq!(
            start.release_target(Some(SystemUiButton::Timeline(8, Hour(2)))),
            None
        );
        assert_eq!(start.release_target(Some(button(Speed))), None);
        assert_eq!(button(Live).release_target(None), None);
        assert_eq!(
            button(Speed).release_target(Some(button(Speed))),
            Some(button(Speed))
        );
        let state = SystemUiButtonState {
            pressed: Some(start),
            hovered: Some(end),
        };
        assert_eq!(
            state.interaction(end),
            xbar_core::components::Interaction::Press
        );
    }

    #[test]
    fn tiny_outputs_keep_the_keyboard_hint() {
        let strip = |size| WallpaperTimeline::new(size, 18., 1, 0, false, 1440);
        assert!(strip([400., 570.]).is_some());
        assert!(strip([240., 570.]).is_none());
        assert!(strip([1280., 180.]).is_none());
    }
}
