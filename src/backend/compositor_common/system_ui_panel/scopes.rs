//! Search scopes share the picker's title slot. The label sheet, hover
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
    Pinned,
}

impl LauncherScope {
    pub(crate) const ORDER: [Self; 7] = [
        Self::All,
        Self::Apps,
        Self::Windows,
        Self::Settings,
        Self::Scenes,
        Self::Sessions,
        Self::Pinned,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        adjacent(&Self::ORDER, self, backward)
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Apps => "Apps",
            Self::Windows => "Windows",
            Self::Settings => "Settings",
            Self::Scenes => "Scenes",
            Self::Sessions => "Sessions",
            Self::Pinned => "Pinned",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardScope {
    All,
    Pinned,
    Links,
    Images,
    Multiline,
    Colors,
    Text,
    Unpinned,
}

impl ClipboardScope {
    pub(crate) const ORDER: [Self; 8] = [
        Self::All,
        Self::Pinned,
        Self::Links,
        Self::Images,
        Self::Multiline,
        Self::Colors,
        Self::Text,
        Self::Unpinned,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        adjacent(&Self::ORDER, self, backward)
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Pinned => "Pinned",
            Self::Links => "Links",
            Self::Images => "Images",
            Self::Multiline => "Multiline",
            Self::Colors => "Colors",
            Self::Text => "Text",
            Self::Unpinned => "Unpinned",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppearanceScope {
    All,
    Themes,
    Text,
    Density,
    Surfaces,
    Motion,
    Effects,
}

impl AppearanceScope {
    pub(crate) const ORDER: [Self; 7] = [
        Self::All,
        Self::Themes,
        Self::Text,
        Self::Density,
        Self::Surfaces,
        Self::Motion,
        Self::Effects,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        adjacent(&Self::ORDER, self, backward)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Themes => "Themes",
            Self::Text => "Text",
            Self::Density => "Density",
            Self::Surfaces => "Surfaces",
            Self::Motion => "Motion",
            Self::Effects => "Effects",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WallpaperScope {
    #[default]
    All,
    Images,
    Scenes,
    Display,
    Motion,
}

impl WallpaperScope {
    pub(crate) const ORDER: [Self; 5] = [
        Self::All,
        Self::Images,
        Self::Scenes,
        Self::Display,
        Self::Motion,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        adjacent(&Self::ORDER, self, backward)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Images => "Images",
            Self::Scenes => "Scenes",
            Self::Display => "Display",
            Self::Motion => "Motion",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutScope {
    All,
    Windows,
    Workspaces,
    Layouts,
    Apps,
    System,
    Gestures,
}

impl ShortcutScope {
    pub(crate) const ORDER: [Self; 7] = [
        Self::All,
        Self::Windows,
        Self::Workspaces,
        Self::Layouts,
        Self::Apps,
        Self::System,
        Self::Gestures,
    ];

    pub(crate) fn adjacent(self, backward: bool) -> Self {
        adjacent(&Self::ORDER, self, backward)
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Windows => "Windows",
            Self::Workspaces => "Workspaces",
            Self::Layouts => "Layouts",
            Self::Apps => "Apps",
            Self::System => "System",
            Self::Gestures => "Gestures",
        }
    }
}

fn adjacent<T: Copy + Eq>(order: &[T], current: T, backward: bool) -> T {
    let index = order.iter().position(|&s| s == current).unwrap();
    let step = if backward { order.len() - 1 } else { 1 };
    order[(index + step) % order.len()]
}

/// Keep the owning picker in every hit, including shared labels like All.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchScope {
    Launcher(LauncherScope),
    Clipboard(ClipboardScope),
    Appearance(AppearanceScope),
    Wallpaper(WallpaperScope),
    Shortcuts(ShortcutScope),
}

impl SearchScope {
    const CAPACITY: usize = {
        const fn larger(a: usize, b: usize) -> usize {
            if a > b { a } else { b }
        }
        larger(
            larger(LauncherScope::ORDER.len(), ClipboardScope::ORDER.len()),
            larger(
                larger(AppearanceScope::ORDER.len(), WallpaperScope::ORDER.len()),
                ShortcutScope::ORDER.len(),
            ),
        )
    };

    fn at(self, index: usize) -> Option<Self> {
        match self {
            Self::Launcher(_) => LauncherScope::ORDER.get(index).copied().map(Self::Launcher),
            Self::Clipboard(_) => ClipboardScope::ORDER
                .get(index)
                .copied()
                .map(Self::Clipboard),
            Self::Wallpaper(_) => WallpaperScope::ORDER
                .get(index)
                .copied()
                .map(Self::Wallpaper),
            Self::Appearance(_) => AppearanceScope::ORDER
                .get(index)
                .copied()
                .map(Self::Appearance),
            Self::Shortcuts(_) => ShortcutScope::ORDER
                .get(index)
                .copied()
                .map(Self::Shortcuts),
        }
    }

    fn adjacent(self, backward: bool) -> Self {
        match self {
            Self::Launcher(s) => Self::Launcher(s.adjacent(backward)),
            Self::Clipboard(s) => Self::Clipboard(s.adjacent(backward)),
            Self::Appearance(s) => Self::Appearance(s.adjacent(backward)),
            Self::Wallpaper(s) => Self::Wallpaper(s.adjacent(backward)),
            Self::Shortcuts(s) => Self::Shortcuts(s.adjacent(backward)),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Launcher(s) => s.label(),
            Self::Clipboard(s) => s.label(),
            Self::Appearance(s) => s.label(),
            Self::Wallpaper(s) => s.label(),
            Self::Shortcuts(s) => s.label(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SearchTabs {
    pub(crate) active: SearchScope,
    pub(crate) px: f32,
    pub(crate) size: Size,
    widths: [f32; SearchScope::CAPACITY],
    compact: bool,
}

impl SearchTabs {
    const GAP: f32 = 4.;

    pub(crate) fn new(
        active: SearchScope,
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
        let mut widths = [0.; SearchScope::CAPACITY];
        let mut width = 0.;
        for (i, slot) in widths.iter_mut().enumerate() {
            let Some(scope) = active.at(i) else { break };
            *slot =
                (font::measure_ui_text_width(scope.label(), description, px) as f32 + 20.).max(44.);
            width += *slot + if i == 0 { 0. } else { Self::GAP };
        }
        let compact = width > available;
        if compact {
            // Keep the arrows stationary as the active scope changes.
            let middle = widths.into_iter().fold(0., f32::max);
            let edge = height.max(36.);
            widths.fill(0.);
            widths[..3].copy_from_slice(&[edge, middle, edge]);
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
    ) -> impl Iterator<Item = (SearchScope, &'static str, Rect)> {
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
                    let scope = self.active.at(i)?;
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
    tabs: SearchTabs,
    origin: [f32; 2],
}

impl PlacedTabs {
    pub(super) fn hit(self, x: f32, y: f32) -> Option<SearchScope> {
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
                let interaction = state.interaction(SystemUiButton::SearchScope(scope));
                let selected = scope == self.tabs.active;
                (selected || interaction != xbar_core::components::Interaction::Rest)
                    .then(|| style.choice_button(rect, selected, interaction))
            })
    }
}
