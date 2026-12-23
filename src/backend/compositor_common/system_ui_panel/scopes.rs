//! A search scope replaces the launcher's headline. The label sheet, hover
//! effects and release targets use the same logical rectangles on every output.

use super::{Control, ControlStyle, PanelContents, Rect, Size, contains, max_content_width};
use crate::backend::api::{SystemUiButton, SystemUiButtonState};
use crate::backend::compositor_font as font;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LauncherScope {
    All,
    Apps,
    Windows,
    Settings,
    Scenes,
    Sessions,
}

impl LauncherScope {
    pub(crate) const ORDER: [Self; 6] = [
        Self::All,
        Self::Apps,
        Self::Windows,
        Self::Settings,
        Self::Scenes,
        Self::Sessions,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        let count = Self::ORDER.len();
        let index = Self::ORDER.iter().position(|&s| s == self).unwrap();
        Self::ORDER[(index + if backward { count - 1 } else { 1 }) % count]
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Apps => "Apps",
            Self::Windows => "Windows",
            Self::Settings => "Settings",
            Self::Scenes => "Scenes",
            Self::Sessions => "Sessions",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LauncherTabs {
    pub(crate) active: LauncherScope,
    pub(crate) px: f32,
    pub(crate) size: Size,
    widths: [f32; LauncherScope::ORDER.len()],
    compact: bool,
}

impl LauncherTabs {
    const GAP: f32 = 4.;

    pub(crate) fn new(
        active: LauncherScope,
        screen_width: f32,
        description: &str,
        font_px: f32,
    ) -> Option<Self> {
        let available = max_content_width(screen_width) as f32;
        let px = (font_px * 0.9).round().max(14.);
        let height = (font_px * 1.25).ceil().max(24.) + 2. * super::TEXT_PAD;
        if font::ui_line_height(description, px) + 2. * super::TEXT_PAD > height {
            return None;
        }
        let mut widths = LauncherScope::ORDER.map(|scope| {
            (font::measure_ui_text_width(scope.label(), description, px) as f32 + 20.).max(44.)
        });
        let mut width = widths.iter().sum::<f32>() + Self::GAP * (widths.len() - 1) as f32;
        let compact = width > available;
        if compact {
            // Keep the arrows stationary as the active provider changes.
            let middle = widths.into_iter().fold(0., f32::max);
            let edge = height.max(36.);
            widths = [edge, middle, edge, 0., 0., 0.];
            width = middle + 2. * (edge + Self::GAP);
        }
        (width <= available).then_some(Self {
            active,
            size: (width, height),
            px,
            widths,
            compact,
        })
    }

    pub(crate) fn buttons(
        self,
        [mut x, y]: [f32; 2],
    ) -> impl Iterator<Item = (LauncherScope, &'static str, Rect)> {
        self.widths
            .into_iter()
            .enumerate()
            .filter_map(move |(i, w)| {
                if w <= 0. {
                    return None;
                }
                let (scope, label) = if self.compact {
                    match i {
                        0 => (self.active.adjacent(true), "←"),
                        1 => (self.active, self.active.label()),
                        _ => (self.active.adjacent(false), "→"),
                    }
                } else {
                    let scope = LauncherScope::ORDER[i];
                    (scope, scope.label())
                };
                let rect = [x, y, w, self.size.1];
                x += w + Self::GAP;
                Some((scope, label, rect))
            })
    }

    /// Wait for the whole text sheet to be uploaded and to fit inside
    /// the animated card. Opening a panel must never arm a clipped tab.
    pub(crate) fn place(
        self,
        card: Rect,
        layout: &PanelContents,
        title: Size,
    ) -> Option<PlacedTabs> {
        let [x, y] = layout.title;
        let (w, h) = self.size;
        (layout.query_field.is_some()
            && (title.0 - w).abs() < 1.
            && (title.1 - h).abs() < 1.
            && x + w <= card[0] + card[2]
            && y + h <= card[1] + card[3])
            .then_some(PlacedTabs {
                tabs: self,
                origin: layout.title,
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PlacedTabs {
    tabs: LauncherTabs,
    origin: [f32; 2],
}

impl PlacedTabs {
    pub(super) fn hit(self, x: f32, y: f32) -> Option<LauncherScope> {
        self.tabs
            .buttons(self.origin)
            .find_map(|(scope, _, rect)| contains(rect, x, y).then_some(scope))
    }

    pub(crate) fn controls(
        self,
        style: &ControlStyle<'_>,
        state: SystemUiButtonState,
    ) -> impl Iterator<Item = Control> {
        self.tabs
            .buttons(self.origin)
            .filter_map(move |(scope, _, rect)| {
                let interaction = state.interaction(SystemUiButton::LauncherScope(scope));
                let selected = scope == self.tabs.active;
                (selected || interaction != xbar_core::components::Interaction::Rest)
                    .then(|| style.choice_button(rect, selected, interaction))
            })
    }
}
