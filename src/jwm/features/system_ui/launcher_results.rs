//! Single-row responses replace the ranked list. Resolve them on a query
//! change so painting, pointer hit-testing and Enter all see the same action.

use super::{
    ControlKind, LaunchEntry, LauncherControl, LauncherReturn, LauncherRow, OverlayParts,
    SystemUiState,
};
use crate::backend::api::{
    CalculatorVisual, ClockAnswer, LauncherScope, MeetingAction, MoveDirection, PickerDetail,
    PinMove,
};
use crate::jwm::features::launcher::{AgentEntry, CalculationDetails, window_heading};
use crate::jwm::features::launcher::{QueryMode, format_conversion, format_result};
use crate::jwm::features::search_terms::{directional_control, pop_grapheme};
use crate::jwm::features::window_query::WindowFlags;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Clone, Debug)]
pub enum LauncherInline {
    Calculation {
        result: String,
        unit: Option<&'static str>,
        weekday: Option<chrono::Weekday>,
        visual: Option<Box<CalculatorVisual>>,
        meeting_minutes: i32,
        meeting_blocked: bool,
        detail: Option<Box<PickerDetail>>,
    },
    CalculatorHint(&'static str),
    Command(Vec<String>),
    CommandHint(&'static str),
}

enum MeetingStep {
    Minutes(i32),
    LocalDays(i32),
    Reset,
}

fn executable_file(program: &str) -> bool {
    Path::new(program)
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn meeting_text(rows: &[ClockAnswer]) -> String {
    rows.iter()
        .map(|row| {
            format!(
                "{} {} {}",
                row.city,
                row.time.format("%F %H:%M"),
                row.offset
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl LauncherInline {
    fn resolve(
        mode: &QueryMode,
        details: Option<CalculationDetails>,
        query: &str,
        entries: &[LaunchEntry],
        indexing: bool,
    ) -> Option<Self> {
        // Bind the explanation and copy value to the same edit. A paint,
        // hover or Enter never reparses an expression.
        let calculation = |result: String, unit: Option<&'static str>| Self::Calculation {
            detail: details.map(|details| {
                Box::new(PickerDetail {
                    category: details.heading,
                    title: unit.map_or_else(|| result.clone(), |unit| format!("{result} {unit}")),
                    caption: details.caption,
                    body: details.lines.join("\n"),
                    ..Default::default()
                })
            }),
            result,
            unit,
            meeting_minutes: 0,
            meeting_blocked: false,
            visual: match mode {
                QueryMode::WorldTime(answer) => {
                    Some(Box::new(CalculatorVisual::Clock(answer.clone())))
                }
                QueryMode::Contrast(answer) => Some(Box::new(CalculatorVisual::Contrast(*answer))),
                QueryMode::Meeting(rows) => Some(Box::new(CalculatorVisual::Meeting(rows.clone()))),
                _ => None,
            },
            weekday: match mode {
                QueryMode::Date(date) => Some(chrono::Datelike::weekday(date)),
                _ => None,
            },
        };
        match mode {
            QueryMode::Answer(value) => Some(calculation(format_result(*value), None)),
            QueryMode::Date(date) => Some(calculation(date.to_string(), None)),
            QueryMode::Contrast(answer) => Some(calculation(answer.copy_text(), None)),
            QueryMode::WorldTime(answer) => Some(calculation(
                format!("{} {}", answer.time.format("%F %H:%M"), answer.offset),
                None,
            )),
            QueryMode::Meeting(rows) => Some(calculation(meeting_text(rows), None)),
            QueryMode::DateSpan(days) => Some(calculation(
                days.to_string(),
                Some(if days.abs() == 1 { "day" } else { "days" }),
            )),
            QueryMode::WeekdaySpan(days) => Some(calculation(
                days.to_string(),
                Some(if days.abs() == 1 {
                    "weekday"
                } else {
                    "weekdays"
                }),
            )),
            QueryMode::Conversion { value, unit } => {
                Some(calculation(format_conversion(*value), Some(*unit)))
            }
            QueryMode::CalculatorHint(message) => Some(Self::CalculatorHint(message)),
            QueryMode::Search(_)
                if !crate::jwm::features::launcher::split_layout_rows(mode).is_empty() =>
            {
                None
            }
            QueryMode::Search(_) => command(query, indexing, |program| {
                if program.contains('/') {
                    return executable_file(program);
                }
                entries.iter().any(|entry| {
                    entry.command.first().is_some_and(|candidate| {
                        candidate == program
                            || Path::new(candidate).file_name() == Some(program.as_ref())
                    })
                })
            }),
            // Explicit providers and the restore picker always search, even
            // when their query contains a program name or shell punctuation.
            _ => None,
        }
    }

    pub(super) fn actionable(&self) -> bool {
        matches!(self, Self::Calculation { .. } | Self::Command(_))
    }

    pub(super) fn parts(&self, query: &str) -> OverlayParts {
        let shifted;
        let (title, item, hint) = match self {
            Self::Calculation {
                result,
                visual: Some(visual),
                meeting_minutes,
                meeting_blocked,
                ..
            } => match visual.as_ref() {
                CalculatorVisual::Clock(_) => (
                    "World clock",
                    format!("=  {result}"),
                    "Click/Enter  copy time    Esc  close",
                ),
                CalculatorVisual::Meeting(rows) => (
                    if *meeting_blocked {
                        "Plan unchanged  ·  Time unavailable"
                    } else if *meeting_minutes == 0 {
                        "Meeting planner"
                    } else {
                        let minutes = meeting_minutes.abs();
                        let sign = if *meeting_minutes < 0 { "-" } else { "+" };
                        let label = match (minutes / 60, minutes % 60) {
                            (0, m) => format!("{m} min"),
                            (h, 0) => format!("{h} h"),
                            (h, m) => format!("{h} h {m} min"),
                        };
                        shifted = format!("{sign}{label}  ·  Meeting planner");
                        &shifted
                    },
                    rows.iter()
                        .map(|row| format!("{} {}", row.city, row.short_time(&rows[0])))
                        .collect::<Vec<_>>()
                        .join(" · "),
                    "Enter  Copy all",
                ),
                CalculatorVisual::Contrast(answer) if answer.suggested_from.is_some() => (
                    "Text color",
                    format!("{result}  ·  {}  ·  {}", answer.result(), answer.summary()),
                    "Click/Enter  copy HEX    Esc  close",
                ),
                CalculatorVisual::Contrast(answer) => (
                    "Color contrast",
                    format!("{result}  ·  {}", answer.summary()),
                    "Click/Enter  copy ratio    Esc  close",
                ),
            },
            Self::Calculation {
                result,
                weekday: Some(weekday),
                ..
            } => (
                "\u{f1ec}  Calculator",
                format!("=  {result}  ·  {weekday}"),
                "Click/Enter  copy date    Esc  close",
            ),
            Self::Calculation {
                result, unit: None, ..
            } => (
                "\u{f1ec}  Calculator",
                format!("=  {result}"),
                "Click/Enter  copy    Esc  close",
            ),
            Self::Calculation {
                result,
                unit: Some(unit),
                ..
            } => (
                "\u{f1ec}  Calculator",
                format!("=  {result} {unit}"),
                "Click/Enter  copy number    Esc  close",
            ),
            Self::CalculatorHint(reason) => (
                if super::super::launcher::time_query_body(query).is_some() {
                    "World clock"
                } else if super::super::launcher::contrast_query_body(query).is_some() {
                    "Color contrast"
                } else {
                    "\u{f1ec}  Calculator"
                },
                format!("  {reason}"),
                "Ctrl+U  clear    Esc  close",
            ),
            Self::Command(_) => (
                "\u{f120}  Command",
                format!("\u{f120}  Run command  {}", query.trim()),
                "Click/Enter  run command    apps:  search apps    Esc  close",
            ),
            Self::CommandHint(reason) => (
                "\u{f120}  Command",
                format!("  {reason}"),
                "Ctrl+U  clear    Esc  close",
            ),
        };
        OverlayParts {
            title: title.into(),
            query: Some(query.into()),
            selected: self.actionable().then_some(0),
            items: vec![item],
            hint: hint.into(),
            ..Default::default()
        }
    }
}

/// Implicit commands need a known program and an argument. With an explicit
/// '>' a typo must never fall through to an unrelated search result.
fn command(
    query: &str,
    indexing: bool,
    available: impl FnOnce(&str) -> bool,
) -> Option<LauncherInline> {
    use crate::command_line::{CommandLineParseError, split_command_line};
    let trimmed = query.trim();
    let explicit = trimmed.strip_prefix('>');
    if explicit.is_none() && (trimmed.starts_with('/') || !trimmed.contains(char::is_whitespace)) {
        return None;
    }
    let hint = |message| explicit.map(|_| LauncherInline::CommandHint(message));
    let argv = match split_command_line(explicit.unwrap_or(trimmed)) {
        Ok(argv) => argv,
        Err(CommandLineParseError::UnterminatedQuote(_)) => {
            return hint("Close the quoted argument");
        }
        Err(CommandLineParseError::TrailingEscape) => return hint("Complete the trailing escape"),
        Err(CommandLineParseError::NulCharacter) => return hint("Invalid command"),
    };
    if explicit.is_none() && argv.len() < 2 {
        return None;
    }
    if !crate::command_line::valid_command_argv(&argv) {
        return hint("Type a program name and optional arguments");
    }
    if !available(&argv[0]) {
        return hint(if indexing && !argv[0].contains('/') {
            "Indexing applications…"
        } else {
            "Program not found or not executable"
        });
    }
    Some(LauncherInline::Command(argv))
}

/// The old provider remains alive during the refresh so the selected
/// identity can be compared without formatting a command for every row.
pub(super) enum RefreshSource<'a> {
    Edit,
    Catalog(&'a [LaunchEntry]),
    Sessions(&'a [AgentEntry]),
    // Existing row indices remain stable when an entry changes in place.
    Windows,
    Controls,
    Pins,
}

// Bound untrusted catalog fields before they reach the shared text rasterizer.
pub(crate) fn detail_line(value: &str, limit: usize) -> String {
    let mut chars = value.chars().take(limit.saturating_mul(2)).filter(|&ch| {
        !ch.is_control() && !directional_control(ch) && !matches!(ch, '\u{2028}' | '\u{2029}')
    });
    let mut out: String = chars.by_ref().take(limit).collect();
    if let Some(next) = chars.next() {
        out.push(next);
        pop_grapheme(&mut out);
        out.push('…');
    }
    out
}

impl LauncherControl {
    pub(super) fn row(&self) -> String {
        if self.value.is_empty() {
            format!("{}  ·  Control Center", self.title)
        } else {
            format!("{}  ·  {}", self.title, self.value)
        }
    }
}

impl SystemUiState {
    pub(crate) fn launcher_controls(&self) -> Vec<LauncherControl> {
        let Self::ControlCenter { entries, .. } = self else {
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|entry| entry.launcher_control())
            .collect()
    }

    /// A DND timer or IPC event changes the reading, never the search key.
    /// Update that one cached value without rebuilding or sorting the catalog.
    pub(crate) fn update_launcher_dnd(&mut self, enabled: bool) -> bool {
        let Self::Launcher {
            controls, matches, ..
        } = self
        else {
            return false;
        };
        let Some(dnd) = controls
            .iter_mut()
            .find(|c| c.kind == ControlKind::DoNotDisturb)
        else {
            return false;
        };
        let value = if enabled { "On" } else { "Off" };
        if dnd.value == value {
            return false;
        }
        dnd.value = value.into();
        matches.contains(&LauncherRow::Control(ControlKind::DoNotDisturb))
    }

    pub(crate) fn set_launcher_controls(&mut self, next: Vec<LauncherControl>) -> bool {
        let Self::Launcher {
            controls,
            query,
            selected,
            restore_targets: None,
            ..
        } = self
        else {
            return false;
        };
        if *controls == next {
            return false;
        }
        // The last device can disappear and reappear between edits. A
        // cleared selection still requires user input even after an empty list.
        let first_load = controls.is_empty() && *selected != usize::MAX;
        *controls = next;
        if crate::jwm::features::launcher::query_scope(query).0 == LauncherScope::Settings {
            self.refresh_launcher_matches(if first_load {
                RefreshSource::Edit
            } else {
                RefreshSource::Controls
            });
            true
        } else {
            false
        }
    }

    pub(crate) fn selected_launcher_control(&self) -> Option<ControlKind> {
        let Self::Launcher {
            matches,
            selected,
            inline: None,
            restore_targets: None,
            ..
        } = self
        else {
            return None;
        };
        match matches.get(*selected)? {
            LauncherRow::Control(kind) => Some(*kind),
            _ => None,
        }
    }

    /// Check availability again before moving the query out of the launcher.
    /// A disappearing device must never redirect Enter to the next tile.
    pub(crate) fn focus_launcher_control(
        &mut self,
        launcher: &mut Self,
        target: ControlKind,
    ) -> bool {
        let Self::ControlCenter {
            entries,
            selected,
            launcher_return,
            ..
        } = self
        else {
            return false;
        };
        let Some(index) = entries.iter().position(|e| e.kind == target) else {
            return false;
        };
        let Self::Launcher { query, usage, .. } = launcher else {
            return false;
        };
        *selected = index;
        *launcher_return = Some(Box::new(LauncherReturn {
            query: std::mem::take(query),
            control: target,
            usage: std::mem::take(usage),
        }));
        true
    }

    pub(crate) fn has_launcher_return(&self) -> bool {
        matches!(
            self,
            Self::ControlCenter {
                launcher_return: Some(_),
                ..
            }
        )
    }

    pub(crate) fn take_launcher_return(&mut self) -> Option<Box<LauncherReturn>> {
        let Self::ControlCenter {
            launcher_return, ..
        } = self
        else {
            return None;
        };
        launcher_return.take()
    }

    pub(crate) fn has_meeting(&self) -> bool {
        matches!(
            self,
            Self::Launcher {
                inline: Some(LauncherInline::Calculation { visual: Some(visual), .. }),
                restore_targets: None,
                ..
            } if matches!(visual.as_ref(), CalculatorVisual::Meeting(_))
        )
    }

    /// Keep the typed reference intact. Refreshes reuse this exact snapshot;
    /// editing the query builds a new calculation at its original instant.
    pub(crate) fn adjust_meeting(&mut self, action: MeetingAction, hour: bool) -> bool {
        let step = if hour { 60 } else { 15 };
        self.step_meeting(match action {
            MeetingAction::Earlier => MeetingStep::Minutes(-step),
            MeetingAction::Later => MeetingStep::Minutes(step),
            MeetingAction::Reset => MeetingStep::Reset,
        })
    }

    pub(crate) fn adjust_meeting_days(&mut self, days: i32) -> bool {
        self.step_meeting(MeetingStep::LocalDays(days))
    }

    fn step_meeting(&mut self, step: MeetingStep) -> bool {
        let Self::Launcher {
            inline:
                Some(LauncherInline::Calculation {
                    result,
                    visual: Some(visual),
                    meeting_minutes,
                    meeting_blocked,
                    ..
                }),
            restore_targets: None,
            ..
        } = self
        else {
            return false;
        };
        let CalculatorVisual::Meeting(rows) = visual.as_mut() else {
            return false;
        };
        let delta = match step {
            MeetingStep::Minutes(minutes) => Some(minutes),
            MeetingStep::LocalDays(days) => {
                rows.first().and_then(|row| row.meeting_day_minutes(days))
            }
            MeetingStep::Reset if *meeting_minutes == 0 => {
                return std::mem::take(meeting_blocked);
            }
            MeetingStep::Reset => Some(-*meeting_minutes),
        };
        // Keep all displayed cities and the copy target together on a gap,
        // fold or year limit. Only elapsed time is reversible with Home.
        if let Some(delta) = delta
            && let Some(next) = ClockAnswer::shift_meeting(rows, delta)
        {
            *result = meeting_text(&next);
            *meeting_minutes += delta;
            *rows = next;
            *meeting_blocked = false;
            true
        } else {
            !std::mem::replace(meeting_blocked, true)
        }
    }

    pub(crate) fn calculator_visual(&self) -> Option<CalculatorVisual> {
        let Self::Launcher {
            inline: Some(LauncherInline::Calculation { visual, .. }),
            restore_targets: None,
            ..
        } = self
        else {
            return None;
        };
        visual.as_deref().cloned()
    }

    /// Details follow the selected typed result without resolving icons or reading files.
    pub(crate) fn launcher_detail(&self) -> Option<PickerDetail> {
        if let Self::Launcher {
            inline: Some(LauncherInline::Calculation { detail, .. }),
            restore_targets: None,
            ..
        } = self
        {
            return detail.as_deref().cloned();
        }
        let Self::Launcher {
            entries,
            windows,
            sessions,
            scenes,
            controls,
            matches,
            selected,
            usage,
            inline: None,
            restore_targets: None,
            ..
        } = self
        else {
            return None;
        };
        const TITLE_LIMIT: usize = 120;
        let window_title;
        let (category, title, body, caption) = match matches.get(*selected)? {
            LauncherRow::App(index) => {
                let entry = entries.get(*index)?;
                let mut lines = Vec::new();
                if let Some(comment) = &entry.description {
                    lines.push(comment.clone());
                } else if let Some(id) = entry.desktop_id.as_deref().filter(|id| !id.contains('/'))
                {
                    lines.push(format!("App ID   {}", detail_line(id, 100)));
                }
                if let Some(class) = entry
                    .startup_wm_class
                    .as_deref()
                    .filter(|value| !value.contains('/'))
                {
                    lines.push(format!("Window class   {}", detail_line(class, 80)));
                }
                if entry.terminal {
                    lines.push("Opens in a terminal".into());
                }
                (
                    if usage
                        .pins
                        .contains(entry.desktop_id.as_deref(), &entry.name)
                    {
                        "Pinned application"
                    } else {
                        "Application"
                    },
                    entry.label(),
                    lines.join("\n"),
                    "Enter to open",
                )
            }
            LauncherRow::Window(index) => {
                let entry = windows.get(*index)?;
                window_title = window_heading(&entry.title, TITLE_LIMIT);
                let location = entry.workspace_label();
                let state = if entry.minimized {
                    "Minimized"
                } else if entry.visible {
                    "Visible"
                } else {
                    "On another workspace"
                };
                let mode = if entry.flags.contains(WindowFlags::FULLSCREEN) {
                    "Fullscreen"
                } else if entry.flags.contains(WindowFlags::PIP) {
                    "Picture in picture"
                } else if entry.flags.contains(WindowFlags::MAXIMIZED) {
                    "Maximized"
                } else if entry.flags.contains(WindowFlags::FLOATING) {
                    "Floating"
                } else {
                    "Tiled"
                };
                let mut body = format!("{location} · Display {}\n{state}", entry.monitor);
                if entry.flags.contains(WindowFlags::URGENT) {
                    body.push_str(" · Urgent");
                }
                body.push_str(" · ");
                body.push_str(mode);
                let class = detail_line(&entry.class, 36);
                if !class.is_empty() {
                    body.push_str(" · ");
                    body.push_str(&class);
                }
                ("Window", window_title.as_ref(), body, "Enter to focus")
            }
            LauncherRow::Control(kind) => {
                let control = controls.iter().find(|c| c.kind == *kind)?;
                let body = if control.value.is_empty() {
                    control.action.into()
                } else {
                    format!("{}\n{}", control.value, control.action)
                };
                (
                    "Control Center",
                    control.title,
                    body,
                    "Enter to show this control",
                )
            }
            LauncherRow::Setting(route) => {
                use crate::jwm::features::shell_hub::ShellHubRoute;
                let description = match route {
                    ShellHubRoute::Applications => {
                        "Search installed applications and open windows."
                    }
                    ShellHubRoute::Notifications => {
                        "Review notifications and their available actions."
                    }
                    ShellHubRoute::Clipboard => {
                        "Search copied text and images, pin items, and manage history."
                    }
                    ShellHubRoute::Calendar => "Browse the month and manage reminders.",
                    ShellHubRoute::Wallpaper => "Browse images and preview the desktop background.",
                    ShellHubRoute::Theme => {
                        "Preview appearance themes before keeping or saving a choice."
                    }
                    ShellHubRoute::AgentSessions => {
                        "Browse registered terminal sessions and reveal their terminals."
                    }
                    ShellHubRoute::RemoteControl => {
                        "Choose a computer for remote viewing and control."
                    }
                    ShellHubRoute::Music => "Browse your music library and control playback.",
                    ShellHubRoute::Video => "Browse your video library and open the player.",
                    ShellHubRoute::LiveActivities => {
                        "Review recording, sharing, agent sessions, media and focus modes."
                    }
                };
                (
                    "Setting",
                    route.label(),
                    format!(
                        "{description}\nShell Hub shortcut   {}",
                        route.shortcut().to_ascii_uppercase()
                    ),
                    "Enter to open",
                )
            }
            LauncherRow::SplitLayout(action) => (
                "Split layout",
                action.label(),
                action.description().into(),
                "Enter to apply",
            ),
            LauncherRow::Scene(index) => {
                let scene = scenes.get(*index)?;
                (
                    "Work scene",
                    scene.name.as_str(),
                    format!(
                        "{} display layouts\n{} applications · {} agent sessions\nReview layout and recovery actions before applying.",
                        scene.outputs.len(),
                        scene.applications.len(),
                        scene.sessions.len()
                    ),
                    "Enter to review scene",
                )
            }
            LauncherRow::Session(index) => {
                let session = sessions.get(*index)?;
                // Session titles can contain prompts and paths. Keep the preview to state.
                (
                    "Agent session",
                    session.status.as_str(),
                    if session.can_reveal {
                        "Terminal available"
                    } else {
                        "Terminal unavailable"
                    }
                    .into(),
                    if session.can_reveal {
                        "Enter to reveal"
                    } else {
                        ""
                    },
                )
            }
        };
        Some(PickerDetail {
            category,
            title: detail_line(title, TITLE_LIMIT),
            body,
            caption: caption.into(),
            ..Default::default()
        })
    }

    /// Keep scopes available when no results match. Inline responses and
    /// the minimized-window picker each have their own heading and actions.
    fn scoped_query(&self) -> Option<(LauncherScope, &str)> {
        match self {
            Self::Launcher {
                query,
                restore_targets: None,
                inline: None,
                ..
            } => Some(crate::jwm::features::launcher::query_scope(query)),
            _ => None,
        }
    }

    /// Resolve the painted row before changing the order. A keyboard pin
    /// requires a visible highlight. Removing a row from the Pinned scope
    /// leaves no active result until the user chooses another one.
    pub(crate) fn toggle_launcher_pin(
        &mut self,
        row: Option<usize>,
        save: impl FnOnce(&crate::jwm::features::launcher::AppPins) -> std::io::Result<()>,
    ) -> Result<bool, &'static str> {
        let Some(position) = (match row {
            Some(visual) => self.visible_row_target(visual),
            None => match self {
                Self::Launcher { selected, .. } => {
                    let selected = *selected;
                    self.pointer_list_slice()
                        .and_then(|slice| slice.selected(selected))
                        .map(|_| selected)
                }
                _ => None,
            },
        }) else {
            return Ok(false);
        };
        let Self::Launcher {
            selected,
            matches,
            entries,
            usage,
            inline: None,
            restore_targets: None,
            ..
        } = self
        else {
            return Ok(false);
        };
        let Some(LauncherRow::App(index)) = matches.get(position) else {
            return Ok(false);
        };
        let entry = &entries[*index];
        usage
            .pins
            .toggle(entry.desktop_id.as_deref(), &entry.name, save)?;
        *selected = position;
        self.resume_keyboard_viewport();
        self.refresh_launcher_matches(RefreshSource::Pins);
        Ok(true)
    }

    /// The two affected slots must still belong to the selected pin and
    /// its current neighbor. Hidden pins keep their slots while filtering.
    pub(crate) fn launcher_pin_moves(&self) -> Option<[Option<PinMove>; 2]> {
        let Self::Launcher {
            selected,
            matches,
            entries,
            usage,
            ..
        } = self
        else {
            return None;
        };
        if self.launcher_scope()? != LauncherScope::Pinned || matches.len() < 2 {
            return None;
        }
        self.pointer_list_slice()?.selected(*selected)?;
        let slot = |index: usize| -> Option<usize> {
            let LauncherRow::App(app) = matches.get(index)? else {
                return None;
            };
            let entry = entries.get(*app)?;
            usage
                .pins
                .position(entry.desktop_id.as_deref(), &entry.name)
        };
        let from = slot(*selected)?;
        Some(MoveDirection::ALL.map(|direction| {
            let to = slot(direction.neighbor(*selected, matches.len())?)?;
            (from != to).then_some(PinMove { from, to })
        }))
    }

    pub(crate) fn move_launcher_pin(
        &mut self,
        action: PinMove,
        save: impl FnOnce(&crate::jwm::features::launcher::AppPins) -> std::io::Result<()>,
    ) -> Result<bool, &'static str> {
        if !self
            .launcher_pin_moves()
            .is_some_and(|moves| moves.contains(&Some(action)))
        {
            return Ok(false);
        }
        let Self::Launcher { usage, .. } = self else {
            return Ok(false);
        };
        if !usage.pins.exchange(action.from, action.to, save)? {
            return Ok(false);
        }
        self.resume_keyboard_viewport();
        self.refresh_launcher_matches(RefreshSource::Pins);
        Ok(true)
    }

    pub(crate) fn launcher_scope(&self) -> Option<LauncherScope> {
        self.scoped_query().map(|(scope, _)| scope)
    }

    pub(crate) fn launcher_copy_title_target(
        &self,
    ) -> Option<(u64, crate::core::models::ClientKey)> {
        if !matches!(
            self,
            Self::Launcher {
                inline: None,
                restore_targets: None,
                ..
            }
        ) {
            return None;
        }
        let entry = self.selected_window_entry()?;
        (entry.title.len() <= crate::jwm::features::clipboard::MAX_TEXT_BYTES
            && !entry.title.trim().is_empty())
        .then_some((entry.id, entry.client_key?))
    }

    pub(crate) fn set_launcher_scope(&mut self, target: LauncherScope) -> bool {
        let Some((current, rest)) = self.scoped_query() else {
            return false;
        };
        let prefix = match target {
            LauncherScope::All => "",
            LauncherScope::Apps => "apps:",
            LauncherScope::Windows => "/",
            LauncherScope::Settings => "settings:",
            LauncherScope::Scenes => "scenes:",
            LauncherScope::Sessions => "sessions:",
            LauncherScope::Pinned => "pinned:",
        };
        if current == target || prefix.len() + rest.chars().count() > super::MAX_SHELL_QUERY_CHARS {
            return false;
        }
        let next = format!("{prefix}{rest}");
        if let Self::Launcher {
            query,
            query_history,
            ..
        } = self
        {
            query_history.replace(query, next);
        }
        self.refresh_matches();
        true
    }

    /// Footer and key dispatch share one parse of the original query. The
    /// caller checks the caret separately so hints also work during editing.
    pub(super) fn launcher_filter_suggestions(
        &self,
    ) -> Option<crate::jwm::features::window_query::FilterSuggestions> {
        let Self::Launcher {
            query,
            matches,
            inline: None,
            restore_targets: None,
            ..
        } = self
        else {
            return None;
        };
        if !matches.is_empty() {
            return None;
        }
        let (scope, rest) = crate::jwm::features::launcher::query_scope(query);
        if scope != LauncherScope::Windows {
            return None;
        }
        let mut suggestions = crate::jwm::features::window_query::FilterSuggestions::parse(rest)?;
        suggestions.shift(query.len() - rest.len());
        Some(suggestions)
    }

    /// Only an empty Windows result list at the end of its query can accept
    /// a filter suggestion. Tab otherwise keeps its result-navigation role.
    pub(crate) fn launcher_filter_completion(&self, last: bool) -> Option<String> {
        if self.search_cursor().is_some() {
            return None;
        }
        let suggestions = self.launcher_filter_suggestions()?;
        let query = self.search_query()?;
        suggestions
            .fits(query.chars().count(), last, super::MAX_SHELL_QUERY_CHARS)
            .then(|| suggestions.complete(query, last))
    }

    /// Apply the candidate prepared before configured bindings were checked.
    /// An intervening edit, selection or result refresh cancels that candidate.
    pub(crate) fn complete_launcher_filter(&mut self, expected: &str, next: String) -> bool {
        if self.search_cursor().is_some()
            || self.launcher_scope() != Some(LauncherScope::Windows)
            || next.chars().count() > super::MAX_SHELL_QUERY_CHARS
        {
            return false;
        }
        let Self::Launcher {
            query,
            query_history,
            matches,
            inline: None,
            restore_targets: None,
            ..
        } = self
        else {
            return false;
        };
        if query.as_str() != expected || !matches.is_empty() {
            return false;
        }
        query_history.replace(query, next);
        self.resume_keyboard_viewport();
        self.refresh_matches();
        true
    }

    /// Only ranked results have numbered actions. Inline commands, copied
    /// answers and restore previews keep their explicit confirmation step.
    pub(crate) fn launcher_shortcuts_enabled(&self) -> bool {
        matches!(
            self,
            Self::Launcher {
                inline: None,
                restore_targets: None,
                matches,
                ..
            } if !matches.is_empty()
        )
    }

    /// The first shortcut maps to the first fully visible result. Resolve
    /// against the current viewport even if the highlight scrolled offscreen.
    pub(crate) fn select_launcher_shortcut(&mut self, ordinal: usize) -> Option<bool> {
        if ordinal >= 9 || !self.launcher_shortcuts_enabled() {
            return None;
        }
        let slice = self.pointer_list_slice()?;
        let row = ordinal + usize::from(slice.fraction > 0.);
        // The extra texture row is clickable where visible, but has no
        // shortcut label. Never launch it from an unassigned digit.
        if row >= slice.visible {
            return None;
        }
        self.select_visible_row(row)
    }

    /// An explicit path may have disappeared since the preview was drawn.
    /// Invalidate it in place without falling through to a different row.
    pub(crate) fn invalidate_missing_launcher_path(&mut self) -> bool {
        let Some([program, ..]) = self.launcher_command() else {
            return false;
        };
        if !program.contains('/') || executable_file(program) {
            return false;
        }
        if let Self::Launcher { inline, .. } = self {
            *inline = Some(LauncherInline::CommandHint("Program no longer available"));
        }
        true
    }

    pub(super) fn refresh_launcher_matches(&mut self, source: RefreshSource) {
        let Self::Launcher {
            query,
            entries,
            windows,
            sessions,
            scenes,
            controls,
            matches,
            selected,
            usage,
            inline,
            indexing,
            restore_targets,
            ..
        } = self
        else {
            return;
        };
        use crate::jwm::features::launcher;

        let previous = matches.get(*selected).copied();
        let inactive = *selected == usize::MAX;
        let editing = matches!(source, RefreshSource::Edit);
        // A catalog refresh must not change an illustrated answer between
        // painting and copying it. Only edits resample the current time.
        if !editing
            && matches!(
                inline,
                Some(LauncherInline::Calculation {
                    visual: Some(_),
                    ..
                })
            )
        {
            return;
        }
        *selected = 0;
        let (mode, details) = if restore_targets.is_some() {
            (
                launcher::QueryMode::Restore(super::lowercase_key(query.trim())),
                None,
            )
        } else {
            launcher::parse_for_panel(query)
        };
        // A background refresh must not turn a highlighted search result
        // into an implicit command just because a program appeared.
        if editing || (previous.is_none() && !inactive && !matches!(source, RefreshSource::Windows))
        {
            let was_command = inline.is_some();
            *inline = LauncherInline::resolve(&mode, details, query, entries, *indexing);
            if was_command && !editing && inline.is_none() {
                *inline = Some(LauncherInline::CommandHint("Program no longer available"));
            }
        }
        if inline.is_some() {
            matches.clear();
            return;
        }
        // Resolve recency against one timestamp, only if a match needs it.
        let now = std::cell::OnceCell::new();
        *matches = launcher::rank_rows_with_controls(
            &mode,
            entries.as_ref(),
            windows,
            controls,
            |entry| launcher::AppFields {
                search: &entry.search,
                aliases: &entry.aliases,
                name: &entry.sort_key,
                desktop: entry.from_desktop_file,
            },
            |entry| {
                usage
                    .pins
                    .position(entry.desktop_id.as_deref(), &entry.name)
            },
            |entry| usage.score(&entry.name, *now.get_or_init(launcher::now_seconds)),
        );
        if restore_targets.is_none() {
            let mut session_rows = launcher::split_layout_rows(&mode);
            session_rows.extend(launcher::session_rows(&mode, sessions));
            session_rows.extend(launcher::scene_rows(&mode, scenes));
            if !session_rows.is_empty() {
                session_rows.extend(
                    matches
                        .iter()
                        .take(launcher::MAX_RESULTS.saturating_sub(session_rows.len())),
                );
                session_rows.truncate(launcher::MAX_RESULTS);
                *matches = session_rows;
            }
        }

        // A removed selection stays inactive through further refreshes,
        // even when a temporarily empty provider repopulates.
        if !editing && (previous.is_some() || inactive) {
            *selected = matches
                .iter()
                .position(|row| match (&source, previous, *row) {
                    (
                        RefreshSource::Catalog(old),
                        Some(LauncherRow::App(before)),
                        LauncherRow::App(after),
                    ) => {
                        let old = &old[before];
                        let new = &entries[after];
                        old.from_desktop_file == new.from_desktop_file
                            && old.desktop_id == new.desktop_id
                            && old.name == new.name
                            && old.command == new.command
                            && old.terminal == new.terminal
                    }
                    (
                        RefreshSource::Sessions(old),
                        Some(LauncherRow::Session(before)),
                        LauncherRow::Session(after),
                    ) => old[before].session_id == sessions[after].session_id,
                    _ => previous == Some(*row),
                })
                .unwrap_or(usize::MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_fields_are_bounded_and_cannot_add_lines() {
        assert_eq!(detail_line("Editor\n\r\tTools", 80), "EditorTools");
        assert_eq!(detail_line("中文应用程序", 4), "中文应用…");
        assert_eq!(detail_line("Editor", 6), "Editor");
        assert_eq!(detail_line("国际👩🏽‍💻助手", 4), "国际…");
        assert_eq!(detail_line("X\u{202e}Y\u{2069}Z", 5), "XYZ");
        assert!(SystemUiState::default().launcher_detail().is_none());
    }

    #[test]
    fn launcher_detail_distinguishes_long_window_paths_without_changing_the_target() {
        let mut state = launcher();
        let path = format!("/home/{}/chapter-2/report.txt", "folder/".repeat(60));
        if let SystemUiState::Launcher {
            selected, windows, ..
        } = &mut state
        {
            windows[0].title.clone_from(&path);
            *selected = 1;
        }
        let title = state.launcher_detail().unwrap().title;
        assert!(title.starts_with("report.txt · …"));
        assert!(title.ends_with("/chapter-2"));
        assert_eq!(state.selected_window_entry().unwrap().title, path);
    }

    fn launcher() -> SystemUiState {
        SystemUiState::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: vec![LaunchEntry::new(
                "Editor".into(),
                vec!["editor".into(), "/private/file".into()],
                true,
                None,
                "editor".into(),
            )]
            .into(),
            windows: vec![crate::jwm::features::launcher::WindowEntry {
                id: 1,
                client_key: None,
                title: "Document".into(),
                class: "Editor".into(),
                instance: String::new(),
                tag: Some(0),
                tag_mask: 1,
                flags: Default::default(),
                monitor: 0,
                visible: true,
                on_selected_monitor: true,
                minimized: false,
            }],
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: vec![LauncherRow::App(0), LauncherRow::Window(0)],
            selected: 0,
            usage: crate::jwm::features::launcher::UsageStore::parse(""),
            inline: None,
            indexing: false,
            restore_targets: None,
        }
    }

    #[test]
    fn launcher_control_reappearing_after_an_empty_list_needs_selection() {
        let control = LauncherControl {
            kind: ControlKind::Brightness,
            title: "Brightness",
            value: "80%".into(),
            action: "Adjust",
        };
        let mut state = launcher();
        for ch in "设置：亮度".chars() {
            state.push_char(ch);
        }
        assert!(state.set_launcher_controls(vec![control.clone()]));
        assert_eq!(
            state.selected_launcher_control(),
            Some(ControlKind::Brightness)
        );
        assert!(state.set_launcher_controls(Vec::new()));
        assert!(state.set_launcher_controls(vec![control]));
        assert!(state.selected_launcher_control().is_none());
        assert_eq!(state.overlay_parts().selected, None);
        state.move_selection(1);
        assert_eq!(
            state.selected_launcher_control(),
            Some(ControlKind::Brightness)
        );
    }

    #[test]
    fn launcher_detail_tracks_selection_and_excludes_commands() {
        let mut state = launcher();
        let app = state.launcher_detail().unwrap();
        assert_eq!(app.title, "Editor");
        assert_eq!(app.body, "Opens in a terminal");
        if let SystemUiState::Launcher { selected, .. } = &mut state {
            *selected = 1;
        }
        let window = state.launcher_detail().unwrap();
        assert_eq!(window.title, "Document");
        assert_eq!(
            window.body,
            "Workspace 1 · Display 0\nVisible · Tiled · Editor"
        );
        if let SystemUiState::Launcher { windows, .. } = &mut state {
            windows[0].tag_mask = 0b101;
            windows[0].flags = WindowFlags::URGENT | WindowFlags::FLOATING;
        }
        assert_eq!(
            state.launcher_detail().unwrap().body,
            "Workspaces 1, 3 · Display 0\nVisible · Urgent · Floating · Editor"
        );
        if let SystemUiState::Launcher { windows, .. } = &mut state {
            windows[0].tag = None;
        }
        assert!(
            state
                .launcher_detail()
                .unwrap()
                .body
                .contains("All workspaces")
        );
        if let SystemUiState::Launcher { inline, .. } = &mut state {
            *inline = Some(LauncherInline::Command(vec!["editor".into()]));
        }
        assert!(state.launcher_detail().is_none());
    }

    fn parse_direct_launcher_command(
        query: &str,
        available: impl FnOnce(&str) -> bool,
    ) -> Option<Vec<String>> {
        match command(query, false, available)? {
            LauncherInline::Command(argv) => Some(argv),
            _ => None,
        }
    }

    #[test]
    fn launcher_composite_command_preserves_quoted_arguments() {
        assert_eq!(
            parse_direct_launcher_command("flameshot gui --path '/tmp/capture area'", |program| {
                program == "flameshot"
            },),
            Some(vec![
                "flameshot".into(),
                "gui".into(),
                "--path".into(),
                "/tmp/capture area".into(),
            ])
        );
    }

    #[test]
    fn launcher_unknown_command_remains_a_search() {
        assert_eq!(
            parse_direct_launcher_command("not-a-program gui", |_| false),
            None
        );
    }

    #[test]
    fn explicit_command_prefix_allows_one_program() {
        assert_eq!(
            parse_direct_launcher_command("> flameshot", |program| program == "flameshot"),
            Some(vec!["flameshot".into()])
        );
        assert_eq!(
            parse_direct_launcher_command("flameshot", |program| program == "flameshot"),
            None
        );
    }
}
