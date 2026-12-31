//! Semantic configuration diagnostics.
//!
//! TOML deserialization proves that a file has the expected shape, but it does
//! not catch unreachable shortcuts, unsafe ranges, or misspelled enum-like
//! values.  Keeping those checks here gives startup, `--check-config`, and live
//! reload one source of truth.

use super::{ArgumentConfig, Config, KeyConfig, RuleConfig};
use crate::core::layout::LayoutEnum;
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigDiagnosticLevel {
    Error,
    Warning,
}

impl fmt::Display for ConfigDiagnosticLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Error => f.write_str("error"),
            Self::Warning => f.write_str("warning"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConfigDiagnostic {
    pub level: ConfigDiagnosticLevel,
    pub path: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl ConfigDiagnostic {
    fn new(
        level: ConfigDiagnosticLevel,
        path: impl Into<String>,
        message: impl Into<String>,
        hint: Option<String>,
    ) -> Self {
        Self {
            level,
            path: path.into(),
            message: message.into(),
            hint,
        }
    }
}

impl fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}]: {}", self.level, self.path, self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ConfigDiagnostics {
    issues: Vec<ConfigDiagnostic>,
}

impl ConfigDiagnostics {
    #[must_use]
    pub fn issues(&self) -> &[ConfigDiagnostic] {
        &self.issues
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.issues.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.issues.len()
    }

    #[must_use]
    pub fn error_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.level == ConfigDiagnosticLevel::Error)
            .count()
    }

    #[must_use]
    pub fn warning_count(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.level == ConfigDiagnosticLevel::Warning)
            .count()
    }

    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.error_count() != 0
    }

    fn error(
        &mut self,
        path: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<Option<String>>,
    ) {
        self.issues.push(ConfigDiagnostic::new(
            ConfigDiagnosticLevel::Error,
            path,
            message,
            hint.into(),
        ));
    }

    fn warning(
        &mut self,
        path: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<Option<String>>,
    ) {
        self.issues.push(ConfigDiagnostic::new(
            ConfigDiagnosticLevel::Warning,
            path,
            message,
            hint.into(),
        ));
    }
}

impl fmt::Display for ConfigDiagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "configuration has {} error(s) and {} warning(s)",
            self.error_count(),
            self.warning_count()
        )?;
        for issue in &self.issues {
            write!(f, "\n  - {issue}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigDiagnostics {}

fn validate_f32_range(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    value: f32,
    min: f32,
    max: f32,
) {
    if !value.is_finite() {
        diagnostics.error(
            path,
            format!("value {value} is not finite"),
            Some(format!("use a number in [{min}, {max}]")),
        );
    } else if !(min..=max).contains(&value) {
        diagnostics.warning(
            path,
            format!("value {value} is outside the supported range [{min}, {max}]"),
            None,
        );
    }
}

fn require_f32_range(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    value: f32,
    min: f32,
    max: f32,
) {
    if !value.is_finite() || !(min..=max).contains(&value) {
        diagnostics.error(
            path,
            format!("value {value} is outside the required range [{min}, {max}]"),
            None,
        );
    }
}

fn require_f64_range(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    value: f64,
    min: f64,
    max: f64,
) {
    if !value.is_finite() || !(min..=max).contains(&value) {
        diagnostics.error(
            path,
            format!("value {value} must be finite and in the required range [{min}, {max}]"),
            None,
        );
    }
}

fn validate_positive_f32(diagnostics: &mut ConfigDiagnostics, path: &str, value: f32) {
    if !value.is_finite() || value <= 0.0 {
        diagnostics.error(
            path,
            format!("value {value} must be a finite positive number"),
            None,
        );
    }
}

fn validate_positive_f64(diagnostics: &mut ConfigDiagnostics, path: &str, value: f64) {
    if !value.is_finite() || value <= 0.0 {
        diagnostics.error(
            path,
            format!("value {value} must be a finite positive number"),
            None,
        );
    }
}

fn validate_nonnegative_f32(diagnostics: &mut ConfigDiagnostics, path: &str, value: f32) {
    if !value.is_finite() || value < 0.0 {
        diagnostics.error(
            path,
            format!("value {value} must be a finite non-negative number"),
            None,
        );
    }
}

fn validate_rgba(diagnostics: &mut ConfigDiagnostics, path: &str, rgba: [f32; 4]) {
    for (index, value) in rgba.into_iter().enumerate() {
        validate_f32_range(diagnostics, &format!("{path}[{index}]"), value, 0.0, 1.0);
    }
}

fn validate_choice(diagnostics: &mut ConfigDiagnostics, path: &str, value: &str, choices: &[&str]) {
    if !choices.contains(&value) {
        diagnostics.warning(
            path,
            format!("unknown value {value:?}"),
            Some(format!("expected one of: {}", choices.join(", "))),
        );
    }
}

fn validate_choice_ignore_ascii_case(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    value: &str,
    choices: &[&str],
) -> bool {
    let valid = choices
        .iter()
        .any(|choice| choice.eq_ignore_ascii_case(value));
    if !valid {
        diagnostics.warning(
            path,
            format!("unknown value {value:?}"),
            Some(format!("expected one of: {}", choices.join(", "))),
        );
    }
    valid
}

/// First axis error, shared by file diagnostics and hot overrides.
pub(super) fn wallpaper_rotation_axis_error(axis: &[f64; 3]) -> Option<&'static str> {
    if axis
        .iter()
        .any(|component| !component.is_finite() || !(-1.0..=1.0).contains(component))
    {
        return Some("rotation axis components must be finite numbers in -1..=1");
    }
    // Check components directly: squaring a valid subnormal axis underflows.
    if axis.iter().copied().map(f64::abs).fold(0.0, f64::max) == 0.0 {
        return Some("rotation axis must have at least one nonzero component");
    }
    None
}

/// First collection error, shared by file diagnostics and hot overrides.
pub(super) fn wallpaper_astronomy_bodies_error(
    bodies: &std::collections::BTreeMap<String, String>,
) -> Option<&'static str> {
    if bodies.len() > 128 {
        return Some("at most 128 connector assignments are allowed");
    }
    for (connector, body) in bodies {
        if connector.is_empty() || connector.len() > 256 || connector.contains('\0') {
            return Some("connector names must be nonempty, at most 256 bytes, and contain no NUL");
        }
        if !["earth", "moon"].contains(&body.as_str()) {
            return Some("body assignments must be earth or moon");
        }
    }
    None
}

pub(super) fn wallpaper_rotation_paths_error(
    paths: &[String],
    require_nonempty: bool,
) -> Option<(Option<usize>, String)> {
    if paths.len() > super::MAX_WALLPAPER_ROTATION_PATHS {
        return Some((
            None,
            format!(
                "collection has {} entries; use at most {}",
                paths.len(),
                super::MAX_WALLPAPER_ROTATION_PATHS
            ),
        ));
    }
    if require_nonempty && paths.is_empty() {
        return Some((
            None,
            "daily rotation requires at least one wallpaper path".into(),
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let error = if path.trim().is_empty() {
            Some("wallpaper path must not be empty".into())
        } else if path.contains('\0') {
            Some("wallpaper path must not contain a NUL character".into())
        } else if path.len() > super::MAX_WALLPAPER_ROTATION_PATH_BYTES {
            Some(format!(
                "wallpaper path exceeds {} bytes",
                super::MAX_WALLPAPER_ROTATION_PATH_BYTES
            ))
        } else if !seen.insert(path.as_str()) {
            Some("wallpaper path duplicates an earlier collection entry".into())
        } else {
            None
        };
        if let Some(error) = error {
            return Some((Some(index), error));
        }
    }
    None
}

fn canonical_modifier(value: &str) -> Option<&'static str> {
    match value {
        "Mod1" | "Alt" => Some("Alt"),
        "Mod2" => Some("Mod2"),
        "Mod3" => Some("Mod3"),
        "Mod4" | "Super" | "Win" => Some("Super"),
        "Mod5" => Some("Mod5"),
        "Control" | "Ctrl" => Some("Control"),
        "Shift" => Some("Shift"),
        "Lock" | "CapsLock" => Some("CapsLock"),
        _ => None,
    }
}

fn canonical_chord(modifiers: &[String], key: &str) -> String {
    let key = Config::canonical_key_name(key);
    let mut canonical = modifiers
        .iter()
        .filter_map(|modifier| canonical_modifier(modifier))
        // `Jwm::clean_mask` deliberately removes lock state before shortcut
        // dispatch.  Treating CapsLock as part of the diagnostic identity
        // would therefore miss collisions that are identical at runtime.
        .filter(|modifier| *modifier != "CapsLock")
        .collect::<Vec<_>>();
    canonical.sort_unstable();
    canonical.dedup();
    if canonical.is_empty() {
        key.to_string()
    } else {
        format!("{}+{key}", canonical.join("+"))
    }
}

fn validate_modifiers(diagnostics: &mut ConfigDiagnostics, path: &str, modifiers: &[String]) {
    let mut seen = Vec::new();
    for (index, modifier) in modifiers.iter().enumerate() {
        let Some(canonical) = canonical_modifier(modifier) else {
            diagnostics.error(
                format!("{path}[{index}]"),
                format!("unknown modifier {modifier:?}"),
                Some("use Alt, Super, Control, Shift, CapsLock, or Mod1..Mod5".into()),
            );
            continue;
        };
        if canonical == "CapsLock" {
            diagnostics.warning(
                format!("{path}[{index}]"),
                format!("modifier {modifier:?} is ignored when matching shortcuts"),
                Some("lock state is normalized away; remove this modifier".into()),
            );
            continue;
        }
        if seen.contains(&canonical) {
            diagnostics.warning(
                format!("{path}[{index}]"),
                format!("modifier {modifier:?} is duplicated"),
                None,
            );
        } else {
            seen.push(canonical);
        }
    }
}

fn validate_spawn_argument(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    argument: &ArgumentConfig,
) -> bool {
    match argument {
        ArgumentConfig::String(command) => match crate::command_line::split_command_line(command) {
            Ok(command)
                if command
                    .first()
                    .is_some_and(|program| !program.trim().is_empty()) =>
            {
                true
            }
            Ok(_) => {
                diagnostics.error(
                    path,
                    "spawn requires a non-empty command program",
                    Some("example: \"alacritty --title 'work shell'\"".into()),
                );
                false
            }
            Err(error) => {
                diagnostics.error(
                    path,
                    format!("spawn command cannot be parsed: {error}"),
                    Some("balance quotes and escapes; no shell is involved".into()),
                );
                false
            }
        },
        ArgumentConfig::StringVec(command)
            if command.iter().any(|argument| argument.contains('\0')) =>
        {
            diagnostics.warning(
                path,
                "spawn command array contains a NUL character; this binding will be ignored",
                Some("remove NUL characters from every argument".into()),
            );
            false
        }
        ArgumentConfig::StringVec(command)
            if command
                .first()
                .is_some_and(|program| !program.trim().is_empty()) =>
        {
            true
        }
        _ => {
            diagnostics.error(
                path,
                "spawn requires a non-empty command string or array",
                Some("examples: \"alacritty\" or [\"alacritty\", \"--option\"]".into()),
            );
            false
        }
    }
}

fn validate_finite_argument(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    argument: &ArgumentConfig,
) -> bool {
    let ArgumentConfig::Float(value) = argument else {
        return true;
    };
    if value.is_finite() {
        return true;
    }
    diagnostics.error(
        path,
        format!("floating-point argument {value} is not finite"),
        Some("use a finite numeric value".into()),
    );
    false
}

fn validate_binding_argument(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    function: &str,
    argument: &ArgumentConfig,
) -> bool {
    if !validate_finite_argument(diagnostics, path, argument) {
        return false;
    }
    if Config::binding_argument_type_is_valid(function, argument) {
        return function != "spawn" || validate_spawn_argument(diagnostics, path, argument);
    }
    let (expected, example) = Config::binding_argument_expectation(function);
    diagnostics.warning(
        path,
        format!("{function} requires a {expected} argument; this binding will be ignored"),
        Some(format!(
            "set argument = {example} using a {expected} TOML number"
        )),
    );
    false
}

pub(super) fn validate_binding(
    config: &Config,
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    binding: &KeyConfig,
) -> bool {
    validate_modifiers(diagnostics, &format!("{path}.modifier"), &binding.modifier);
    let key_is_known = config.parse_keysym(&binding.key).is_some();
    if !key_is_known {
        diagnostics.warning(
            format!("{path}.key"),
            format!(
                "unknown key {:?}; this binding will be ignored",
                binding.key
            ),
            None,
        );
    }
    let function_is_known = config.parse_function(&binding.function).is_some();
    if !function_is_known {
        diagnostics.warning(
            format!("{path}.function"),
            format!(
                "unknown function {:?}; this binding will be ignored",
                binding.function
            ),
            None,
        );
    }
    let argument_is_valid = validate_binding_argument(
        diagnostics,
        &format!("{path}.argument"),
        &binding.function,
        &binding.argument,
    );

    // These are the same gates used by `Config::convert_key_config`.
    // Invalid entries never reach the runtime binding list and therefore
    // cannot shadow a generated tag shortcut.
    key_is_known && function_is_known && argument_is_valid
}

fn validate_time(diagnostics: &mut ConfigDiagnostics, path: &str, value: &str) {
    let valid = value.split_once(':').is_some_and(|(hour, minute)| {
        hour.parse::<u8>().is_ok_and(|hour| hour < 24)
            && minute.parse::<u8>().is_ok_and(|minute| minute < 60)
            && hour.len() == 2
            && minute.len() == 2
    });
    if !valid {
        diagnostics.warning(
            path,
            format!("invalid time {value:?}"),
            Some("use 24-hour HH:MM format".into()),
        );
    }
}

fn window_rule_has_matcher(rule: &RuleConfig) -> bool {
    !rule.class.is_empty() || !rule.instance.is_empty() || !rule.name.is_empty()
}

/// Whether every value admitted by `later` is also admitted by `earlier` for
/// one of the runtime rule matcher's substring-constrained fields.
///
/// An empty earlier pattern is a wildcard. Otherwise the later pattern must
/// contain it: any attribute containing the later pattern then necessarily
/// contains the earlier one as well. A non-empty earlier pattern cannot cover
/// a later wildcard because the later rule also admits attributes without it.
fn window_rule_field_covers(earlier: &str, later: &str) -> bool {
    earlier.is_empty() || (!later.is_empty() && later.contains(earlier))
}

/// Prove that the first-match runtime semantics make `later` unreachable.
/// All three fields are conjunctive, so coverage must hold independently for
/// class, instance, and name. All-empty rules are excluded because the runtime
/// matcher explicitly rejects them instead of treating them as match-all.
fn window_rule_covers(earlier: &RuleConfig, later: &RuleConfig) -> bool {
    window_rule_has_matcher(earlier)
        && window_rule_has_matcher(later)
        && window_rule_field_covers(&earlier.class, &later.class)
        && window_rule_field_covers(&earlier.instance, &later.instance)
        && window_rule_field_covers(&earlier.name, &later.name)
}

fn validate_touchpad_options(
    diagnostics: &mut ConfigDiagnostics,
    path: &str,
    options: &super::input::TouchpadOptions,
) {
    if let Some(speed) = options.accel_speed {
        require_f64_range(
            diagnostics,
            &format!("{path}.accel_speed"),
            speed,
            -1.0,
            1.0,
        );
    }
    for (field, value, choices) in [
        (
            "click_method",
            &options.click_method,
            &["button_areas", "clickfinger"][..],
        ),
        (
            "scroll_method",
            &options.scroll_method,
            &["two_finger", "edge", "none"][..],
        ),
        (
            "accel_profile",
            &options.accel_profile,
            &["adaptive", "flat"][..],
        ),
        (
            "send_events",
            &options.send_events,
            &["enabled", "disabled", "disabled_on_external_mouse"][..],
        ),
    ] {
        if let Some(value) = value
            && !choices.contains(&value.as_str())
        {
            diagnostics.error(
                format!("{path}.{field}"),
                format!("unknown value {value:?}"),
                Some(format!("use one of: {}", choices.join(", "))),
            );
        }
    }
}

impl Config {
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn diagnostics(&self) -> ConfigDiagnostics {
        let mut diagnostics = ConfigDiagnostics::default();
        let mut scene_names = std::collections::HashSet::new();
        if self.inner.workscenes.len() > 128 {
            diagnostics.error("workscenes", "at most 128 named scenes are supported", None);
        }
        for (index, scene) in self.inner.workscenes.iter().enumerate() {
            let path = format!("workscenes[{index}]");
            if scene.name.trim().is_empty()
                || scene.name.len() > 256
                || scene.name.chars().any(char::is_control)
                || !scene_names.insert(&scene.name)
            {
                diagnostics.error(format!("{path}.name"), "scene name must be unique, nonempty, and at most 256 bytes without control characters", None);
            }
            if scene.outputs.len() > 64
                || scene.sessions.len() > 128
                || scene.applications.len() > 128
            {
                diagnostics.error(
                    &path,
                    "scene exceeds bounded output/session/application limits",
                    None,
                );
            }
            let mut outputs = std::collections::HashSet::new();
            for (slot, output) in scene.outputs.iter().enumerate() {
                if !(1..=32).contains(&output.tag) {
                    diagnostics.error(
                        format!("{path}.outputs[{slot}].tag"),
                        "scene tag must be in 1..=32",
                        None,
                    );
                }
                if !outputs.insert(&output.output) {
                    diagnostics.error(
                        format!("{path}.outputs[{slot}].output"),
                        "an output may be assigned only once per scene",
                        None,
                    );
                }
                if !output.layout.is_empty() && LayoutEnum::from_name(&output.layout).is_none() {
                    diagnostics.error(
                        format!("{path}.outputs[{slot}].layout"),
                        "unknown layout",
                        None,
                    );
                }
            }
        }
        let behavior = &self.inner.behavior;
        let layout = &self.inner.layout;

        validate_touchpad_options(
            &mut diagnostics,
            "input.touchpad",
            &self.inner.input.touchpad,
        );
        for (index, rule) in self.inner.input.touchpad_rules.iter().enumerate() {
            let path = format!("input.touchpad_rules[{index}]");
            validate_touchpad_options(&mut diagnostics, &path, &rule.settings);
            for (field, value) in [("name", &rule.name), ("identifier", &rule.identifier)] {
                if value.as_ref().is_some_and(|value| value.trim().is_empty()) {
                    diagnostics.error(format!("{path}.{field}"), "device selector is empty", None);
                }
            }
        }

        if !(1..=31).contains(&layout.tags_length) {
            diagnostics.error(
                "layout.tags_length",
                format!(
                    "{} cannot be represented by JWM's 32-bit tag mask",
                    layout.tags_length
                ),
                Some("use a value from 1 through 31".into()),
            );
        }
        require_f32_range(&mut diagnostics, "layout.m_fact", layout.m_fact, 0.05, 0.95);

        // Per-tag layouts are usually written by JWM, but the file is a file:
        // a hand-written entry that names a layout that does not exist, or a
        // tag that does not exist, would otherwise be dropped in silence.
        for (index, entry) in layout.tags.iter().enumerate() {
            let path = format!("layout.tags[{index}]");
            if entry.tag > layout.tags_length {
                diagnostics.warning(
                    format!("{path}.tag"),
                    format!(
                        "tag {} is outside the {} configured tags",
                        entry.tag, layout.tags_length
                    ),
                    Some("tags are numbered from 1; 0 is the all-tags view".into()),
                );
            }
            for (field, name) in [("layout", &entry.layout), ("alt", &entry.alt)] {
                if !name.is_empty() && LayoutEnum::from_name(name).is_none() {
                    diagnostics.warning(
                        format!("{path}.{field}"),
                        format!("unknown layout {name:?}"),
                        Some(format!(
                            "available: {}",
                            LayoutEnum::all()
                                .iter()
                                .map(|layout| layout.0)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                    );
                }
            }
            if let Some(m_fact) = entry.m_fact {
                require_f32_range(
                    &mut diagnostics,
                    &format!("{path}.m_fact"),
                    m_fact,
                    0.05,
                    0.95,
                );
            }
        }
        if self.inner.appearance.border_px > i32::MAX as u32 {
            diagnostics.error(
                "appearance.border_px",
                "value cannot be represented by the signed geometry pipeline",
                Some(format!("use at most {}", i32::MAX)),
            );
        } else if self.inner.appearance.border_px > 64 {
            diagnostics.warning(
                "appearance.border_px",
                format!(
                    "{}px is unusually large and may leave no client area",
                    self.inner.appearance.border_px
                ),
                None,
            );
        }
        if self.inner.appearance.gap_px > i32::MAX as u32 {
            diagnostics.error(
                "appearance.gap_px",
                "value cannot be represented by the signed geometry pipeline",
                Some(format!("use at most {}", i32::MAX)),
            );
        } else if self.inner.appearance.gap_px > super::MAX_LAYOUT_GAP_PX.cast_unsigned() {
            diagnostics.warning(
                "appearance.gap_px",
                format!(
                    "{}px exceeds the {}px layout gap limit and will be clamped to it",
                    self.inner.appearance.gap_px,
                    super::MAX_LAYOUT_GAP_PX
                ),
                Some(format!(
                    "use a value from 0 to {}",
                    super::MAX_LAYOUT_GAP_PX
                )),
            );
        }
        if self.inner.appearance.cursor_size > super::MAX_CURSOR_SIZE {
            diagnostics.warning(
                "appearance.cursor_size",
                format!(
                    "{}px exceeds the safe backend limit and will be clamped to {}px",
                    self.inner.appearance.cursor_size,
                    super::MAX_CURSOR_SIZE
                ),
                Some("use a value in the 24-128 range (0 = follow the environment)".into()),
            );
        }
        if self.inner.status_bar.show_bar && self.inner.appearance.status_bar_height <= 0 {
            diagnostics.error(
                "appearance.status_bar_height",
                format!(
                    "{} must be greater than zero",
                    self.inner.appearance.status_bar_height
                ),
                None,
            );
        }
        if self.inner.appearance.status_bar_padding < 0 {
            diagnostics.warning(
                "appearance.status_bar_padding",
                format!(
                    "{} is negative and may place the bar outside the output",
                    self.inner.appearance.status_bar_padding
                ),
                None,
            );
        }
        if layout.n_master == 0 {
            diagnostics.warning(
                "layout.n_master",
                "zero disables the master area",
                Some("use 1 for the conventional master/stack layout".into()),
            );
        } else if layout.n_master > i32::MAX as u32 {
            diagnostics.error(
                "layout.n_master",
                "value cannot be represented by the signed layout pipeline",
                Some(format!("use at most {}", i32::MAX)),
            );
        } else if layout.n_master > super::MAX_N_MASTER {
            diagnostics.warning(
                "layout.n_master",
                format!(
                    "{} masters is unusually large; interactive commands cap at {}",
                    layout.n_master,
                    super::MAX_N_MASTER
                ),
                Some(format!("use at most {}", super::MAX_N_MASTER)),
            );
        }

        for (path, value, min, max) in [
            ("behavior.active_opacity", behavior.active_opacity, 0.0, 1.0),
            (
                "behavior.inactive_opacity",
                behavior.inactive_opacity,
                0.0,
                1.0,
            ),
            (
                "behavior.blur_temporal_mix_ratio",
                behavior.blur_temporal_mix_ratio,
                0.0,
                1.0,
            ),
            ("behavior.fade_in_step", behavior.fade_in_step, 0.0, 1.0),
            ("behavior.fade_out_step", behavior.fade_out_step, 0.0, 1.0),
            ("behavior.corner_radius", behavior.corner_radius, 0.0, 64.0),
            (
                "behavior.border_glow_radius",
                behavior.border_glow_radius,
                0.0,
                crate::backend::compositor_common::window_glow::MAX_WINDOW_GLOW_RADIUS,
            ),
            (
                "behavior.border_glow_intensity",
                behavior.border_glow_intensity,
                0.0,
                crate::backend::compositor_common::window_glow::MAX_WINDOW_GLOW_INTENSITY,
            ),
            (
                "behavior.motion_trail_opacity",
                behavior.motion_trail_opacity,
                0.0,
                1.0,
            ),
            ("behavior.inactive_dim", behavior.inactive_dim, 0.0, 1.0),
            (
                "behavior.shadow_inactive_opacity",
                behavior.shadow_inactive_opacity,
                0.0,
                1.0,
            ),
            (
                "behavior.inactive_desaturate",
                behavior.inactive_desaturate,
                0.0,
                1.0,
            ),
            (
                "behavior.border_gradient_angle",
                behavior.border_gradient_angle,
                -360.0,
                360.0,
            ),
            (
                "behavior.border_gradient_speed",
                behavior.border_gradient_speed,
                -720.0,
                720.0,
            ),
        ] {
            validate_f32_range(&mut diagnostics, path, value, min, max);
        }
        if behavior.fading {
            for (path, value) in [
                ("behavior.fade_in_step", behavior.fade_in_step),
                ("behavior.fade_out_step", behavior.fade_out_step),
            ] {
                if value.is_finite() && value <= 0.0 {
                    diagnostics.error(
                        path,
                        "fade step must be greater than zero while fading is enabled",
                        Some("disable behavior.fading or use a positive step".into()),
                    );
                }
            }
        }

        for (path, value) in [
            ("behavior.shadow_radius", behavior.shadow_radius),
            ("behavior.border_width", behavior.border_width),
            ("behavior.border_glow_radius", behavior.border_glow_radius),
            (
                "behavior.border_glow_intensity",
                behavior.border_glow_intensity,
            ),
            (
                "behavior.annotation_line_width",
                behavior.annotation_line_width,
            ),
        ] {
            validate_nonnegative_f32(&mut diagnostics, path, value);
        }
        if behavior.hdr_enabled {
            validate_positive_f32(
                &mut diagnostics,
                "behavior.hdr_peak_nits",
                behavior.hdr_peak_nits,
            );
        } else {
            validate_nonnegative_f32(
                &mut diagnostics,
                "behavior.hdr_peak_nits",
                behavior.hdr_peak_nits,
            );
        }
        if behavior.magnifier_enabled {
            validate_positive_f32(
                &mut diagnostics,
                "behavior.magnifier_radius",
                behavior.magnifier_radius,
            );
            validate_positive_f32(
                &mut diagnostics,
                "behavior.magnifier_zoom",
                behavior.magnifier_zoom,
            );
        } else {
            validate_nonnegative_f32(
                &mut diagnostics,
                "behavior.magnifier_radius",
                behavior.magnifier_radius,
            );
            validate_nonnegative_f32(
                &mut diagnostics,
                "behavior.magnifier_zoom",
                behavior.magnifier_zoom,
            );
        }

        // Time-based effects must never receive zero, negative, or non-finite
        // durations.  Those values otherwise lead to divisions by zero or an
        // invalid `Duration::from_secs_f32` in a render loop.
        for (path, value, enabled) in [
            (
                "behavior.particle_lifetime",
                behavior.particle_lifetime,
                behavior.particle_effects,
            ),
            (
                "behavior.ripple_duration",
                behavior.ripple_duration,
                behavior.ripple_on_open,
            ),
        ] {
            if enabled {
                validate_positive_f32(&mut diagnostics, path, value);
            } else {
                validate_nonnegative_f32(&mut diagnostics, path, value);
            }
            if value.is_finite() && value > 30.0 {
                diagnostics.warning(
                    path,
                    format!("{value}s exceeds the supported maximum 30s and will be clamped"),
                    Some("use at most 30 seconds".into()),
                );
            }
        }
        for (path, value, enabled) in [
            (
                "behavior.genie_duration_ms",
                behavior.genie_duration_ms,
                behavior.genie_minimize,
            ),
            (
                "behavior.focus_highlight_duration_ms",
                behavior.focus_highlight_duration_ms,
                behavior.focus_highlight,
            ),
            (
                "behavior.wallpaper_crossfade_duration_ms",
                behavior.wallpaper_crossfade_duration_ms,
                behavior.wallpaper_crossfade,
            ),
        ] {
            if enabled && value == 0 {
                diagnostics.error(path, "duration must be greater than zero", None);
            } else if value > 30_000 {
                diagnostics.warning(
                    path,
                    format!("{value}ms exceeds the supported maximum 30000ms and will be clamped"),
                    Some("use at most 30000 milliseconds".into()),
                );
            }
        }

        for (path, value, enabled, min, max) in [
            (
                "behavior.tilt_perspective",
                behavior.tilt_perspective,
                behavior.window_tilt,
                100.0,
                10_000.0,
            ),
            (
                "behavior.tilt_speed",
                behavior.tilt_speed,
                behavior.window_tilt,
                0.1,
                100.0,
            ),
            (
                "behavior.wobbly_stiffness",
                behavior.wobbly_stiffness,
                behavior.wobbly_windows,
                0.1,
                10_000.0,
            ),
            (
                "behavior.wobbly_damping",
                behavior.wobbly_damping,
                behavior.wobbly_windows,
                0.1,
                1_000.0,
            ),
            (
                "behavior.wobbly_restore_stiffness",
                behavior.wobbly_restore_stiffness,
                behavior.wobbly_windows,
                0.1,
                10_000.0,
            ),
        ] {
            if enabled {
                validate_positive_f32(&mut diagnostics, path, value);
            } else {
                validate_nonnegative_f32(&mut diagnostics, path, value);
            }
            validate_f32_range(&mut diagnostics, path, value, min, max);
        }
        for (path, value, min, max) in [
            ("behavior.tilt_amount", behavior.tilt_amount, 0.0, 0.35),
            (
                "behavior.ripple_amplitude",
                behavior.ripple_amplitude,
                0.0,
                0.1,
            ),
            (
                "behavior.particle_gravity",
                behavior.particle_gravity,
                -10_000.0,
                10_000.0,
            ),
            (
                "behavior.window_animation_scale",
                behavior.window_animation_scale,
                0.1,
                2.0,
            ),
            (
                "behavior.tab_bar_height",
                behavior.tab_bar_height,
                1.0,
                256.0,
            ),
            // The same range `set_config` refuses and the dim stage falls
            // back from; the checker must not be the one path that is silent.
            ("behavior.idle_dim_level", behavior.idle_dim_level, 0.0, 1.0),
        ] {
            validate_f32_range(&mut diagnostics, path, value, min, max);
        }
        {
            use crate::jwm::features::idle::MIN_LOCK_SECS;
            let lock_secs = behavior.idle_lock_secs;
            if (1..MIN_LOCK_SECS).contains(&lock_secs) {
                diagnostics.warning(
                    "behavior.idle_lock_secs",
                    format!(
                        "{lock_secs}s is below the {MIN_LOCK_SECS}s floor and the session \
                         will lock after {MIN_LOCK_SECS}s instead"
                    ),
                    Some(format!(
                        "use 0 to switch idle locking off, or at least {MIN_LOCK_SECS}"
                    )),
                );
            }
        }

        for (path, value, supported_max) in [
            ("behavior.tilt_grid", behavior.tilt_grid, 64),
            (
                "behavior.wobbly_grid_size",
                behavior.wobbly_grid_size,
                crate::backend::compositor_common::effects::MAX_WOBBLY_SUBDIVISIONS,
            ),
            (
                "behavior.motion_trail_frames",
                behavior.motion_trail_frames,
                64,
            ),
            ("behavior.particle_count", behavior.particle_count, 4096),
        ] {
            if value > supported_max {
                diagnostics.warning(
                    path,
                    format!(
                        "{value} exceeds the supported maximum {supported_max} and will be clamped"
                    ),
                    Some(format!("use at most {supported_max}")),
                );
            }
        }
        if behavior.tilt_grid == 0 {
            diagnostics.warning(
                "behavior.tilt_grid",
                "zero subdivisions will be clamped to one",
                Some("use at least 1".into()),
            );
        }
        if behavior.wobbly_grid_size == 0 {
            diagnostics.warning(
                "behavior.wobbly_grid_size",
                "zero subdivisions will be clamped to one",
                Some("use at least 1".into()),
            );
        }
        if !behavior.gesture_swipe.is_empty() {
            validate_positive_f64(
                &mut diagnostics,
                "behavior.gesture_swipe_threshold",
                behavior.gesture_swipe_threshold,
            );
        }

        for (path, color) in [
            ("behavior.shadow_color", behavior.shadow_color),
            (
                "behavior.border_color_focused",
                behavior.border_color_focused,
            ),
            (
                "behavior.border_color_unfocused",
                behavior.border_color_unfocused,
            ),
            ("behavior.border_glow_color", behavior.border_glow_color),
            (
                "behavior.border_gradient_color_a",
                behavior.border_gradient_color_a,
            ),
            (
                "behavior.border_gradient_color_b",
                behavior.border_gradient_color_b,
            ),
            ("behavior.edge_glow_color", behavior.edge_glow_color),
            ("behavior.attention_color", behavior.attention_color),
            ("behavior.pip_border_color", behavior.pip_border_color),
            ("behavior.snap_preview_color", behavior.snap_preview_color),
            (
                "behavior.focus_highlight_color",
                behavior.focus_highlight_color,
            ),
            ("behavior.annotation_color", behavior.annotation_color),
        ] {
            validate_rgba(&mut diagnostics, path, color);
        }

        if behavior.blur_strength > 5 {
            diagnostics.warning(
                "behavior.blur_strength",
                format!("{} exceeds the supported maximum 5", behavior.blur_strength),
                None,
            );
        }
        if behavior.recording_fps == 0 || behavior.recording_fps > 240 {
            diagnostics.warning(
                "behavior.recording_fps",
                format!(
                    "{} is outside [1, 240] and will be clamped while recording",
                    behavior.recording_fps
                ),
                Some("use a value from 1 through 240".into()),
            );
        }
        if behavior.recording_max_height != 0 && behavior.recording_max_height < 64 {
            diagnostics.warning(
                "behavior.recording_max_height",
                format!(
                    "{} is too small to encode and will be ignored; recording will use the captured height",
                    behavior.recording_max_height
                ),
                Some("use 0 for native resolution, or at least 64".into()),
            );
        }
        if behavior.recording_quality > 51 {
            diagnostics.warning(
                "behavior.recording_quality",
                format!(
                    "{} is outside the encoder QP range [0, 51]",
                    behavior.recording_quality
                ),
                None,
            );
        }
        if behavior.audio_recording_sample_rate == 0 {
            diagnostics.warning(
                "behavior.audio_recording_sample_rate",
                "sample rate will be clamped when audio recording starts",
                Some("48000 is a widely supported value".into()),
            );
        }
        if !matches!(behavior.audio_recording_channels, 1 | 2) {
            diagnostics.warning(
                "behavior.audio_recording_channels",
                format!(
                    "{} is unsupported and will be clamped when audio recording starts",
                    behavior.audio_recording_channels
                ),
                Some("use 1 or 2".into()),
            );
        }
        if behavior.vrr_enabled
            && (behavior.vrr_min_fps == 0 || behavior.vrr_max_fps < behavior.vrr_min_fps)
        {
            diagnostics.error(
                "behavior.vrr_min_fps",
                format!(
                    "invalid VRR range {}..{}",
                    behavior.vrr_min_fps, behavior.vrr_max_fps
                ),
                Some("minimum must be positive and no greater than maximum".into()),
            );
        }

        if !self.inner.appearance.ui_density.is_finite()
            || !(0.8..=1.25).contains(&self.inner.appearance.ui_density)
        {
            diagnostics.error(
                "appearance.ui_density",
                "density must be in 0.8..=1.25",
                None,
            );
        }
        if !self.inner.appearance.ui_surface_opacity.is_finite()
            || !(0.85..=1.0).contains(&self.inner.appearance.ui_surface_opacity)
        {
            diagnostics.error(
                "appearance.ui_surface_opacity",
                "surface alpha multiplier must be in 0.85..=1.0",
                None,
            );
        }
        if self.inner.appearance.system_ui_font.trim().is_empty()
            || self.inner.appearance.system_ui_font.len() > 1024
            || self
                .inner
                .appearance
                .system_ui_font
                .chars()
                .any(char::is_control)
        {
            diagnostics.error(
                "appearance.system_ui_font",
                "font must contain 1..=1024 bytes without control characters",
                None,
            );
        }
        validate_choice_ignore_ascii_case(
            &mut diagnostics,
            "appearance.ui_theme",
            &self.inner.appearance.ui_theme,
            super::KNOWN_UI_THEMES,
        );
        validate_choice(
            &mut diagnostics,
            "behavior.vsync_method",
            &behavior.vsync_method,
            &["global", "oml_sync_control", "present"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.tone_mapping_method",
            &behavior.tone_mapping_method,
            &["none", "reinhard", "aces"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.transition_mode",
            &behavior.transition_mode,
            &[
                "none",
                "slide",
                "cube",
                "fade",
                "flip",
                "zoom",
                "stack",
                "blinds",
                "coverflow",
                "helix",
                "portal",
                "book",
            ],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.window_animation_style",
            &behavior.window_animation_style,
            &["scale", "fade", "slide"],
        );
        validate_choice_ignore_ascii_case(
            &mut diagnostics,
            "behavior.new_client_position",
            &behavior.new_client_position,
            &["master", "tail", "after_focused"],
        );
        validate_choice_ignore_ascii_case(
            &mut diagnostics,
            "behavior.client_moveresize",
            &behavior.client_moveresize,
            &["always", "floating-only", "never"],
        );
        if !["off", "astronomy", "solar-system"].contains(&behavior.wallpaper_effect.as_str()) {
            diagnostics.error(
                "behavior.wallpaper_effect",
                format!(
                    "unknown effect {:?}; expected off, astronomy or solar-system",
                    behavior.wallpaper_effect
                ),
                None,
            );
        }
        if !super::astronomy::ASTRONOMY_LAYOUTS
            .contains(&behavior.wallpaper_astronomy_layout.as_str())
        {
            diagnostics.error(
                "behavior.wallpaper_astronomy_layout",
                "expected span, mirror, independent, per-output, or earth-moon",
                None,
            );
        }
        if !super::astronomy::is_scene(&behavior.wallpaper_astronomy_scene) {
            diagnostics.error(
                "behavior.wallpaper_astronomy_scene",
                "expected a supported celestial body, solar-system, or galaxy",
                None,
            );
        }
        if let Some(error) = super::astronomy::outputs_error(&behavior.wallpaper_astronomy_outputs)
        {
            diagnostics.error("behavior.wallpaper_astronomy_outputs", error, None);
        }
        if !["scientific", "illustrative"]
            .contains(&behavior.wallpaper_astronomy_presentation.as_str())
        {
            diagnostics.error(
                "behavior.wallpaper_astronomy_presentation",
                "expected scientific or illustrative (solar distances remain compressed)",
                None,
            );
        }
        if !super::astronomy::GALAXY_GUIDES.contains(&behavior.wallpaper_galaxy_guide.as_str()) {
            diagnostics.error(
                "behavior.wallpaper_galaxy_guide",
                "expected atlas, lines or off",
                None,
            );
        }
        if !["ephemeris", "illustrative"].contains(&behavior.wallpaper_solar_orbit_mode.as_str()) {
            diagnostics.error(
                "behavior.wallpaper_solar_orbit_mode",
                "expected ephemeris or illustrative",
                None,
            );
        }
        require_f64_range(
            &mut diagnostics,
            "behavior.wallpaper_solar_time_scale",
            behavior.wallpaper_solar_time_scale,
            0.0,
            1_000_000.0,
        );
        require_f64_range(
            &mut diagnostics,
            "behavior.wallpaper_solar_time_offset_days",
            behavior.wallpaper_solar_time_offset_days,
            -19000.0,
            8500.0,
        );
        for (key, view) in [
            (
                "behavior.wallpaper_earth_view",
                &behavior.wallpaper_earth_view,
            ),
            (
                "behavior.wallpaper_moon_view",
                &behavior.wallpaper_moon_view,
            ),
        ] {
            if !["fixed", "rotating"].contains(&view.as_str()) {
                diagnostics.error(key, "expected fixed or rotating", None);
            }
        }
        for (key, degrees, limit) in [
            (
                "behavior.wallpaper_earth_latitude",
                behavior.wallpaper_earth_latitude,
                90.0,
            ),
            (
                "behavior.wallpaper_earth_longitude",
                behavior.wallpaper_earth_longitude,
                180.0,
            ),
            (
                "behavior.wallpaper_earth_roll",
                behavior.wallpaper_earth_roll,
                180.0,
            ),
            (
                "behavior.wallpaper_moon_latitude",
                behavior.wallpaper_moon_latitude,
                90.0,
            ),
            (
                "behavior.wallpaper_moon_longitude",
                behavior.wallpaper_moon_longitude,
                180.0,
            ),
            (
                "behavior.wallpaper_moon_roll",
                behavior.wallpaper_moon_roll,
                180.0,
            ),
        ] {
            require_f64_range(&mut diagnostics, key, degrees, -limit, limit);
        }
        for (key, axis) in [
            (
                "behavior.wallpaper_earth_rotation_axis",
                &behavior.wallpaper_earth_rotation_axis,
            ),
            (
                "behavior.wallpaper_moon_rotation_axis",
                &behavior.wallpaper_moon_rotation_axis,
            ),
        ] {
            if let Some(error) = wallpaper_rotation_axis_error(axis) {
                diagnostics.error(key, error, None);
            }
        }
        if !["system", "configured"].contains(&behavior.wallpaper_astronomy_timezone.as_str()) {
            diagnostics.error(
                "behavior.wallpaper_astronomy_timezone",
                "expected system or configured",
                None,
            );
        }
        if !(-12..=14).contains(&behavior.wallpaper_timezone_offset_hours) {
            diagnostics.error(
                "behavior.wallpaper_timezone_offset_hours",
                "expected integer UTC offset in -12..14 hours",
                None,
            );
        }
        for (key, path) in [
            (
                "behavior.wallpaper_earth_texture",
                &behavior.wallpaper_earth_texture,
            ),
            (
                "behavior.wallpaper_moon_texture",
                &behavior.wallpaper_moon_texture,
            ),
        ] {
            if path.contains('\0') || path.len() > super::MAX_WALLPAPER_ROTATION_PATH_BYTES {
                diagnostics.error(key, "invalid or oversized texture path", None);
            }
        }
        if let Some(error) = wallpaper_astronomy_bodies_error(&behavior.wallpaper_astronomy_bodies)
        {
            diagnostics.error("behavior.wallpaper_astronomy_bodies", error, None);
        }
        if !behavior.wallpaper_solar_spin_speed.is_finite()
            || !(0.0..=10000.0).contains(&behavior.wallpaper_solar_spin_speed)
        {
            diagnostics.error(
                "behavior.wallpaper_solar_spin_speed",
                "expected finite self-spin multiplier in 0..=10000",
                None,
            );
        }
        if behavior.wallpaper_sky_rotation_minutes > 525600 {
            diagnostics.error(
                "behavior.wallpaper_sky_rotation_minutes",
                "expected integer rotation period in 0..=525600 minutes",
                None,
            );
        }
        for (key, minutes) in [
            (
                "behavior.wallpaper_heic_day_minutes",
                behavior.wallpaper_heic_day_minutes,
            ),
            (
                "behavior.wallpaper_earth_rotation_minutes",
                behavior.wallpaper_earth_rotation_minutes,
            ),
            (
                "behavior.wallpaper_moon_rotation_minutes",
                behavior.wallpaper_moon_rotation_minutes,
            ),
        ] {
            if !(1..=525600).contains(&minutes) {
                diagnostics.error(
                    key,
                    "expected integer rotation period in 1..=525600 minutes",
                    None,
                );
            }
        }
        if !["off", "daily"].contains(&behavior.wallpaper_rotation.as_str()) {
            diagnostics.error(
                "behavior.wallpaper_rotation",
                format!(
                    "unknown mode {:?}; expected off or daily",
                    behavior.wallpaper_rotation
                ),
                None,
            );
        }
        if let Some((index, error)) = wallpaper_rotation_paths_error(
            &behavior.wallpaper_rotation_paths,
            behavior.wallpaper_rotation == "daily",
        ) {
            diagnostics.error(
                index.map_or_else(
                    || "behavior.wallpaper_rotation_paths".into(),
                    |index| format!("behavior.wallpaper_rotation_paths[{index}]"),
                ),
                error,
                None,
            );
        }

        validate_choice_ignore_ascii_case(
            &mut diagnostics,
            "behavior.wallpaper_mode",
            &behavior.wallpaper_mode,
            &["fill", "fit", "stretch", "center"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.colorblind_mode",
            &behavior.colorblind_mode,
            &["", "deuteranopia", "protanopia", "tritanopia"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.recording_encoder",
            &behavior.recording_encoder,
            &["auto", "nvenc", "vaapi", "software"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.audio_recording_backend",
            &behavior.audio_recording_backend,
            &["auto", "direct", "ffmpeg"],
        );
        validate_choice(
            &mut diagnostics,
            "behavior.audio_recording_format",
            &behavior.audio_recording_format,
            &["wav", "flac", "opus", "mp3"],
        );
        validate_choice(
            &mut diagnostics,
            "animation.easing",
            &self.inner.animation.easing,
            &[
                "linear",
                "ease-in",
                "ease-out",
                "ease-in-out",
                "bounce",
                "elastic",
                "spring",
            ],
        );
        if let Some(curve) = &self.inner.animation.layout_easing {
            validate_choice(
                &mut diagnostics,
                "animation.layout_easing",
                curve,
                &[
                    "spring",
                    "linear",
                    "ease-in",
                    "ease-out",
                    "ease-in-out",
                    "bounce",
                    "elastic",
                ],
            );
        }
        validate_choice(
            &mut diagnostics,
            "animation.speed",
            &self.inner.animation.speed,
            &["slow", "normal", "fast", "instant"],
        );
        validate_time(
            &mut diagnostics,
            "behavior.night_light_start",
            &behavior.night_light_start,
        );
        validate_time(
            &mut diagnostics,
            "behavior.night_light_end",
            &behavior.night_light_end,
        );
        for (field, command) in [
            ("suspend_command", &behavior.suspend_command),
            ("hibernate_command", &behavior.hibernate_command),
            ("reboot_command", &behavior.reboot_command),
            ("shutdown_command", &behavior.shutdown_command),
        ] {
            let path = format!("behavior.{field}");
            match crate::command_line::split_command_line(command) {
                Ok(argv) if argv.first().is_none_or(|program| program.trim().is_empty()) => {
                    diagnostics.warning(
                        path,
                        "session action has no command program and cannot run",
                        Some(
                            "configure a direct argv command; shell operators are not evaluated"
                                .into(),
                        ),
                    );
                }
                Err(error) => diagnostics.warning(
                    path,
                    format!("session command cannot be parsed: {error}"),
                    Some(
                        "balance quotes and escapes; the command is parsed without a shell".into(),
                    ),
                ),
                Ok(_) => {}
            }
        }

        if self.inner.status_bar.show_bar && self.inner.status_bar.name.trim().is_empty() {
            diagnostics.warning(
                "status_bar.name",
                "status bar is enabled but its executable name is empty",
                Some("set status_bar.show_bar=false or provide an executable".into()),
            );
        }

        if let Err(error) = self.desktop_shell_config().validate() {
            diagnostics.error("desktop_shell", error, None);
        }

        if self.inner.status_bar.monitors.len() > 128 {
            diagnostics.error(
                "status_bar.monitors",
                "at most 128 output placements are allowed",
                None,
            );
        }
        let mut bar_monitors = std::collections::HashSet::new();
        for (index, placement) in self.inner.status_bar.monitors.iter().enumerate() {
            let path = format!("status_bar.monitors[{index}].monitor");
            if placement.monitor < 0 {
                diagnostics.error(path, "monitor IDs must be nonnegative", None);
            } else if !bar_monitors.insert(placement.monitor) {
                diagnostics.error(path, "duplicate status bar monitor placement", None);
            }
        }

        validate_modifiers(
            &mut diagnostics,
            "keybindings.modkey",
            std::slice::from_ref(&self.inner.keybindings.modkey),
        );
        let mut runtime_chords: HashMap<String, (usize, &str)> = HashMap::new();
        for (index, binding) in self.inner.keybindings.keys.iter().enumerate() {
            let path = format!("keybindings.keys[{index}]");
            let reaches_runtime = validate_binding(self, &mut diagnostics, &path, binding);
            let chord = canonical_chord(&binding.modifier, &binding.key);
            if reaches_runtime {
                if let Some((previous_index, previous_function)) = runtime_chords.get(&chord) {
                    diagnostics.warning(
                        path,
                        format!(
                            "shortcut {chord} is already assigned to {previous_function:?} at keybindings.keys[{previous_index}]; {:?} is unreachable",
                            binding.function
                        ),
                        Some("assign a unique modifier/key combination".into()),
                    );
                } else {
                    runtime_chords.insert(chord, (index, &binding.function));
                }
            }
        }

        // The chord leader runs before single-key dispatch. Unlike other
        // bindings its raw modifier mask must equal the cleaned event mask,
        // so a leader requiring CapsLock can never shadow another shortcut.
        let chord_config = &self.inner.keybindings.chord;
        let leader = (!chord_config.leader_key.is_empty()
            && !chord_config
                .leader_modifier
                .iter()
                .any(|modifier| canonical_modifier(modifier) == Some("CapsLock")))
        .then(|| canonical_chord(&chord_config.leader_modifier, &chord_config.leader_key));

        // `Config::get_keys` appends four bindings for each of keys 1..9
        // after the configured bindings. Dispatch selects the first match, so
        // a configured collision silently makes the generated tag action
        // unreachable. Compare using the same lock-free modifier identity as
        // runtime dispatch, including aliases such as Mod1/Alt.
        let generated_tag_variants: &[(&[&str], &str)] = &[
            (&[], "view"),
            (&["Control"], "toggleview"),
            (&["Shift"], "tag"),
            (&["Control", "Shift"], "toggletag"),
        ];
        for tag_index in 0..self.tags_length().min(9) {
            let key = (tag_index + 1).to_string();
            for (extra_modifiers, generated_function) in generated_tag_variants {
                let mut modifiers = vec![self.inner.keybindings.modkey.clone()];
                modifiers.extend(
                    extra_modifiers
                        .iter()
                        .map(|modifier| (*modifier).to_string()),
                );
                let chord = canonical_chord(&modifiers, &key);
                if let Some((index, configured_function)) = runtime_chords.get(&chord) {
                    diagnostics.warning(
                        format!("keybindings.keys[{index}]"),
                        format!(
                            "shortcut {chord} assigned to {configured_function:?} shadows JWM's generated {generated_function:?} shortcut for tag {}; the generated action is unreachable",
                            tag_index + 1
                        ),
                        Some(
                            "move this binding or change keybindings.modkey so tag shortcuts remain reachable"
                                .into(),
                        ),
                    );
                } else if leader.as_ref() == Some(&chord) {
                    diagnostics.warning(
                        "keybindings.chord.leader_key",
                        format!(
                            "chord leader {chord} shadows JWM's generated {generated_function:?} shortcut for tag {}",
                            tag_index + 1
                        ),
                        Some("change the leader or keybindings.modkey to keep the tag shortcut reachable".into()),
                    );
                }
            }
        }

        if !chord_config.leader_key.is_empty() {
            validate_modifiers(
                &mut diagnostics,
                "keybindings.chord.leader_modifier",
                &chord_config.leader_modifier,
            );
            if self.parse_keysym(&chord_config.leader_key).is_none() {
                diagnostics.warning(
                    "keybindings.chord.leader_key",
                    format!("unknown key {:?}", chord_config.leader_key),
                    None,
                );
            }
            if chord_config.timeout_ms < super::MIN_CHORD_TIMEOUT_MS {
                diagnostics.warning(
                    "keybindings.chord.timeout_ms",
                    format!(
                        "{}ms is too short for reliable input",
                        chord_config.timeout_ms
                    ),
                    Some(format!("use at least {}ms", super::MIN_CHORD_TIMEOUT_MS)),
                );
            } else if chord_config.timeout_ms > super::MAX_CHORD_TIMEOUT_MS {
                diagnostics.warning(
                    "keybindings.chord.timeout_ms",
                    format!(
                        "{}ms exceeds the runtime chord timeout limit",
                        chord_config.timeout_ms
                    ),
                    Some(format!(
                        "the runtime will use at most {}ms",
                        super::MAX_CHORD_TIMEOUT_MS
                    )),
                );
            }
            if let Some(leader) = leader
                && let Some((index, function)) = runtime_chords.get(&leader)
            {
                diagnostics.warning(
                    "keybindings.chord.leader_key",
                    format!(
                        "chord leader {leader} shadows {function:?} at keybindings.keys[{index}]"
                    ),
                    None,
                );
            }
            let mut sequence_keys: HashMap<String, usize> = HashMap::new();
            for (index, binding) in chord_config.bindings.iter().enumerate() {
                let path = format!("keybindings.chord.bindings[{index}]");
                let reaches_runtime = validate_binding(self, &mut diagnostics, &path, binding);
                let chord = canonical_chord(&binding.modifier, &binding.key);
                if reaches_runtime {
                    if let Some(previous) = sequence_keys.get(&chord) {
                        diagnostics.warning(
                            path,
                            format!(
                                "sequence key {chord} duplicates keybindings.chord.bindings[{previous}]"
                            ),
                            None,
                        );
                    } else {
                        sequence_keys.insert(chord, index);
                    }
                }
            }
        }

        let mut mouse_shortcuts = HashMap::new();
        for (index, button) in self.inner.mouse_bindings.buttons.iter().enumerate() {
            let path = format!("mouse_bindings.buttons[{index}]");
            validate_modifiers(
                &mut diagnostics,
                &format!("{path}.modifier"),
                &button.modifier,
            );
            let target_known = matches!(button.click_type.as_str(), "ClkClientWin" | "ClkRootWin");
            if !target_known {
                diagnostics.warning(
                    format!("{path}.click_type"),
                    format!("unknown click target {:?}", button.click_type),
                    None,
                );
            }
            if button.button == 0 {
                diagnostics.warning(
                    format!("{path}.button"),
                    "mouse button 0 is not a button; this binding will be ignored".to_string(),
                    Some("use a button number from 1 through 5, or 8/9 for side buttons".into()),
                );
            } else if button.button > 5 {
                diagnostics.warning(
                    format!("{path}.button"),
                    format!(
                        "mouse button {} works on the x11rb and Wayland backends only; XCB skips it",
                        button.button
                    ),
                    Some("buttons 1 through 5 work on every backend".into()),
                );
            }
            let function_known = self.parse_function(&button.function).is_some();
            if !function_known {
                diagnostics.warning(
                    format!("{path}.function"),
                    format!("unknown function {:?}", button.function),
                    None,
                );
            }
            let argument_valid = validate_binding_argument(
                &mut diagnostics,
                &format!("{path}.argument"),
                &button.function,
                &button.argument,
            );
            // Only converted buttons participate in first-match dispatch.
            if target_known && button.button != 0 && function_known && argument_valid {
                let chord = canonical_chord(&button.modifier, &format!("Button{}", button.button));
                let first = mouse_shortcuts
                    .entry((&button.click_type, chord))
                    .or_insert(index);
                if *first != index {
                    diagnostics.warning(
                        path,
                        format!("mouse binding is unreachable because mouse_bindings.buttons[{first}] matches the same target, button and modifiers first"),
                        Some("change the target, button or modifiers, or remove the duplicate".into()),
                    );
                }
            }
        }

        let tag_count = layout.tags_length;
        let tag_mask = (1..=31)
            .contains(&tag_count)
            .then(|| (1usize << tag_count) - 1);
        for (index, rule) in self.inner.rules.iter().enumerate() {
            if !window_rule_has_matcher(rule) {
                diagnostics.warning(
                    format!("rules[{index}]"),
                    "class, instance, and name are all empty, so this rule can never match",
                    Some("set at least one of class, instance, or name".into()),
                );
            }
            if tag_mask.is_some_and(|mask| rule.tags & !mask != 0) {
                diagnostics.warning(
                    format!("rules[{index}].tags"),
                    format!(
                        "mask 0x{:x} references tags beyond tags_length={tag_count}",
                        rule.tags
                    ),
                    None,
                );
            }
            if rule.monitor < -1 {
                diagnostics.warning(
                    format!("rules[{index}].monitor"),
                    format!("{} must be -1 or a non-negative index", rule.monitor),
                    None,
                );
            }
        }

        // Runtime applies the first matching window rule and stops. Report a
        // later rule only when substring-constraint containment proves that an
        // earlier rule accepts every window the later rule could accept.
        for (later_index, later) in self.inner.rules.iter().enumerate() {
            if !window_rule_has_matcher(later) {
                continue;
            }
            if let Some((earlier_index, _)) = self.inner.rules[..later_index]
                .iter()
                .enumerate()
                .find(|(_, earlier)| window_rule_covers(earlier, later))
            {
                diagnostics.warning(
                    format!("rules[{later_index}]"),
                    format!(
                        "rule is unreachable because rules[{earlier_index}] matches every window this rule can match and is evaluated first"
                    ),
                    Some(
                        "remove the duplicate, move this rule earlier, or narrow the earlier rule"
                            .into(),
                    ),
                );
            }
        }

        for (index, wallpaper) in behavior.wallpaper_tags.iter().enumerate() {
            if wallpaper.tag as usize >= tag_count {
                diagnostics.warning(
                    format!("behavior.wallpaper_tags[{index}].tag"),
                    format!("{} is outside tags_length={tag_count}", wallpaper.tag),
                    None,
                );
            }
            if wallpaper.monitor < -1 {
                diagnostics.warning(
                    format!("behavior.wallpaper_tags[{index}].monitor"),
                    format!("{} must be -1 or a non-negative index", wallpaper.monitor),
                    None,
                );
            }
            if !wallpaper.mode.is_empty() {
                validate_choice_ignore_ascii_case(
                    &mut diagnostics,
                    &format!("behavior.wallpaper_tags[{index}].mode"),
                    &wallpaper.mode,
                    &["fill", "fit", "stretch", "center"],
                );
            }
        }
        for (index, wallpaper) in behavior.wallpaper_monitors.iter().enumerate() {
            if !wallpaper.mode.is_empty() {
                validate_choice_ignore_ascii_case(
                    &mut diagnostics,
                    &format!("behavior.wallpaper_monitors[{index}].mode"),
                    &wallpaper.mode,
                    &["fill", "fit", "stretch", "center"],
                );
            }
        }

        for (index, rule) in behavior.scrolling_column_width_rules.iter().enumerate() {
            let path = format!("behavior.scrolling_column_width_rules[{index}]");
            let Some((factor, pattern)) = rule.split_once(':') else {
                diagnostics.warning(
                    path,
                    format!("rule {rule:?} must use factor:pattern syntax"),
                    None,
                );
                continue;
            };
            if !factor
                .trim()
                .parse::<f32>()
                .is_ok_and(|factor| factor.is_finite() && factor > 0.0)
            {
                diagnostics.warning(
                    path.clone(),
                    format!("rule {rule:?} has an invalid width factor"),
                    None,
                );
            }
            if pattern.trim().is_empty() {
                diagnostics.warning(path, format!("rule {rule:?} has an empty pattern"), None);
            }
        }

        let mut swipe_shortcuts = HashMap::new();
        for (index, gesture) in behavior.gesture_swipe.iter().enumerate() {
            let path = format!("behavior.gesture_swipe[{index}]");
            let fingers_valid = (3..=5).contains(&gesture.fingers);
            if !fingers_valid {
                diagnostics.warning(
                    format!("{path}.fingers"),
                    format!("{} is outside the supported range [3, 5]", gesture.fingers),
                    None,
                );
            }
            let direction_valid = validate_choice_ignore_ascii_case(
                &mut diagnostics,
                &format!("{path}.direction"),
                &gesture.direction,
                &["left", "right", "up", "down"],
            );
            // Gesture arguments pass through JSON. Non-finite numbers would
            // become null and could silently trigger an IPC default action.
            validate_finite_argument(
                &mut diagnostics,
                &format!("{path}.argument"),
                &gesture.argument,
            );
            // Both preview and dispatch look up the first matching swipe
            // before checking the action, even if that action is unknown.
            if fingers_valid && direction_valid {
                let first = swipe_shortcuts
                    .entry((gesture.fingers, gesture.direction.to_ascii_lowercase()))
                    .or_insert(index);
                if *first != index {
                    diagnostics.warning(
                        &path,
                        format!("swipe is unreachable because behavior.gesture_swipe[{first}] matches the same finger count and direction first"),
                        Some("change the finger count or direction, or remove the duplicate".into()),
                    );
                }
            }
            if gesture.function.trim().is_empty() {
                diagnostics.warning(
                    format!("{path}.function"),
                    "gesture function is empty and will be ignored",
                    None,
                );
            } else if !crate::ipc::is_known_command(&gesture.function) {
                diagnostics.warning(
                    format!("{path}.function"),
                    format!(
                        "unknown IPC command {:?}; this gesture will be ignored",
                        gesture.function
                    ),
                    None,
                );
            }
        }

        diagnostics
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touchpad_policy_rejects_invalid_ranges_and_modes() {
        let mut config = Config::default();
        config.inner.input.touchpad.accel_speed = Some(f64::NAN);
        config.inner.input.touchpad.click_method = Some("typo".into());
        config
            .inner
            .input
            .touchpad_rules
            .push(super::super::input::TouchpadRule {
                name: Some(" ".into()),
                settings: super::super::input::TouchpadOptions {
                    send_events: Some("off".into()),
                    ..Default::default()
                },
                ..Default::default()
            });
        let diagnostics = config.diagnostics();
        for expected in [
            "input.touchpad.accel_speed",
            "input.touchpad.click_method",
            "input.touchpad_rules[0].name",
            "input.touchpad_rules[0].send_events",
        ] {
            assert!(
                diagnostics.issues().iter().any(|issue| {
                    issue.path == expected && issue.level == ConfigDiagnosticLevel::Error
                }),
                "missing {expected}: {diagnostics}"
            );
        }
    }

    fn binding(modifiers: &[&str], key: &str, function: &str) -> KeyConfig {
        KeyConfig {
            modifier: modifiers
                .iter()
                .map(|modifier| (*modifier).to_string())
                .collect(),
            key: key.to_string(),
            function: function.to_string(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn window_rule(class: &str, instance: &str, name: &str) -> RuleConfig {
        RuleConfig {
            class: class.into(),
            instance: instance.into(),
            name: name.into(),
            tags: 1,
            is_floating: false,
            monitor: -1,
        }
    }

    fn has_unreachable_rule_diagnostic(diagnostics: &ConfigDiagnostics, index: usize) -> bool {
        diagnostics.issues().iter().any(|issue| {
            issue.path == format!("rules[{index}]") && issue.message.contains("unreachable")
        })
    }

    #[test]
    fn idle_keys_are_checked_the_way_set_config_and_the_runtime_read_them() {
        use crate::jwm::features::idle::MIN_LOCK_SECS;

        let mut config = Config::default();
        config.inner.behavior.idle_dim_level = 1.5;
        config.inner.behavior.idle_lock_secs = 1;
        let diagnostics = config.diagnostics();

        let dim = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.path == "behavior.idle_dim_level")
            .expect(
                "an out-of-range idle_dim_level is refused by set_config; the checker must say so",
            );
        assert_eq!(dim.level, ConfigDiagnosticLevel::Warning);

        let lock = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.path == "behavior.idle_lock_secs")
            .expect("a lock timeout below the floor is raised at runtime; the checker must say so");
        assert_eq!(lock.level, ConfigDiagnosticLevel::Warning);
        assert!(lock.message.contains(&MIN_LOCK_SECS.to_string()));

        // Off, at the floor, and in range are all quiet.
        for (dim_level, lock_secs) in [(0.35, 0), (0.0, MIN_LOCK_SECS), (1.0, 600)] {
            let mut config = Config::default();
            config.inner.behavior.idle_dim_level = dim_level;
            config.inner.behavior.idle_lock_secs = lock_secs;
            assert!(
                !config
                    .diagnostics()
                    .issues()
                    .iter()
                    .any(|issue| issue.path.starts_with("behavior.idle_")),
                "idle_dim_level={dim_level} idle_lock_secs={lock_secs} should be quiet"
            );
        }
    }

    #[test]
    fn layout_gap_above_the_runtime_ceiling_is_reported_and_clamped() {
        let mut config = Config::default();
        config.inner.appearance.gap_px = 150;
        assert_eq!(config.layout_gap(), crate::config::MAX_LAYOUT_GAP_PX);
        let diagnostics = config.diagnostics();
        let gap = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.path == "appearance.gap_px")
            .expect("a gap the layouts clamp must be reported");
        assert_eq!(gap.level, ConfigDiagnosticLevel::Warning);
        assert!(gap.message.contains("100px"));

        config.inner.appearance.gap_px = 100;
        assert_eq!(config.layout_gap(), 100);
        assert!(
            !config
                .diagnostics()
                .issues()
                .iter()
                .any(|issue| issue.path == "appearance.gap_px")
        );
    }

    #[test]
    fn all_empty_window_rule_reports_that_runtime_will_never_match_it() {
        let mut config = Config::default();
        config.inner.rules = vec![window_rule("", "", "")];

        let diagnostics = config.diagnostics();
        let issue = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.path == "rules[0]")
            .expect("missing all-empty window rule diagnostic");
        assert_eq!(issue.level, ConfigDiagnosticLevel::Warning);
        assert!(issue.message.contains("class, instance, and name"));
        assert!(issue.message.contains("never match"));
        assert!(!has_unreachable_rule_diagnostic(&diagnostics, 0));
    }

    #[test]
    fn duplicate_window_rule_is_unreachable_after_the_first_match() {
        let mut config = Config::default();
        config.inner.rules = vec![
            window_rule("Firefox", "Navigator", "Private"),
            window_rule("Firefox", "Navigator", "Private"),
        ];

        let diagnostics = config.diagnostics();
        let issue = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.path == "rules[1]" && issue.message.contains("rules[0]"))
            .expect("missing duplicate rule shadow diagnostic");
        assert!(issue.message.contains("unreachable"));
        assert!(issue.message.contains("every window"));
    }

    #[test]
    fn broader_window_rule_provably_shadows_a_later_narrower_rule() {
        let mut config = Config::default();
        config.inner.rules = vec![
            window_rule("Fire", "", ""),
            window_rule("Firefox", "Navigator", "Private Browsing"),
        ];

        let diagnostics = config.diagnostics();
        assert!(has_unreachable_rule_diagnostic(&diagnostics, 1));
    }

    #[test]
    fn narrower_or_orthogonal_earlier_rule_does_not_report_shadowing() {
        let mut config = Config::default();
        config.inner.rules = vec![
            // Narrow before broad: windows matching "Fire" need not contain
            // "Firefox", so the later rule remains reachable.
            window_rule("Firefox", "", ""),
            window_rule("Fire", "", ""),
            // A required earlier name cannot cover a later name wildcard even
            // though the class constraint is broader.
            window_rule("Chrom", "", "Dialog"),
            window_rule("Chrome", "", ""),
        ];

        let diagnostics = config.diagnostics();
        assert!(!has_unreachable_rule_diagnostic(&diagnostics, 1));
        assert!(!has_unreachable_rule_diagnostic(&diagnostics, 3));
    }

    #[test]
    fn keypad_page_aliases_collide_only_with_the_same_keypad_chord() {
        for (alias, key, plain) in [
            ("KP_Prior", "KP_Page_Up", "Page_Up"),
            ("KP_Next", "KP_Page_Down", "Page_Down"),
        ] {
            let mut config = Config::default();
            config.inner.keybindings.keys = vec![
                binding(&["Ctrl"], alias, "app_launcher"),
                binding(&["Control"], key, "notification_center"),
                binding(&["Control"], plain, "app_launcher"),
            ];
            let diagnostics = config.diagnostics();
            assert!(diagnostics.issues().iter().any(|issue| {
                issue.path == "keybindings.keys[1]"
                    && issue.message.contains("unreachable")
                    && issue.message.contains(&format!("Control+{key}"))
            }));
            assert!(!diagnostics.issues().iter().any(|issue| {
                issue.path == "keybindings.keys[2]" && issue.message.contains("unreachable")
            }));
        }
    }

    #[test]
    fn lock_modifiers_are_reported_as_ignored_and_collide_with_the_lock_free_chord() {
        for lock_modifier in ["CapsLock", "Lock"] {
            let mut config = Config::default();
            config.inner.keybindings.keys = vec![
                binding(&[], "x", "quit"),
                binding(&[lock_modifier], "x", "restart"),
            ];

            let diagnostics = config.diagnostics();
            assert!(diagnostics.issues().iter().any(|issue| {
                issue.path == "keybindings.keys[1].modifier[0]"
                    && issue.message.contains("ignored when matching shortcuts")
            }));
            assert!(diagnostics.issues().iter().any(|issue| {
                issue.path == "keybindings.keys[1]" && issue.message.contains("unreachable")
            }));
        }
    }

    #[test]
    fn configured_binding_reports_generated_tag_shortcut_it_shadows() {
        let mut config = Config::default();
        config.inner.keybindings.keys = vec![binding(&["Alt"], "1", "quit")];

        let diagnostics = config.diagnostics();
        let collision = diagnostics
            .issues()
            .iter()
            .find(|issue| issue.message.contains("generated \"view\" shortcut"))
            .expect("missing generated tag shortcut collision");
        assert_eq!(collision.path, "keybindings.keys[0]");
        assert!(collision.message.contains("Alt+1"));
        assert!(collision.message.contains("tag 1"));
        assert!(collision.message.contains("unreachable"));
    }

    #[test]
    fn only_reachable_chord_leaders_shadow_generated_tag_shortcuts() {
        let mut config = Config::default();
        config.inner.keybindings.keys.clear();
        config.inner.keybindings.modkey = "Mod1".into();
        config.inner.keybindings.chord.leader_key = "2".into();
        config.inner.keybindings.chord.leader_modifier = vec!["Ctrl".into(), "Alt".into()];
        let reports_collision = |config: &Config| {
            config.diagnostics().issues().iter().any(|issue| {
                issue.path == "keybindings.chord.leader_key"
                    && issue
                        .message
                        .contains("generated \"toggleview\" shortcut for tag 2")
            })
        };
        assert!(reports_collision(&config));
        config
            .inner
            .keybindings
            .chord
            .leader_modifier
            .push("Lock".into());
        assert!(!reports_collision(&config));
        config.inner.keybindings.chord.leader_modifier.pop();
        config.inner.layout.tags_length = 1;
        assert!(!reports_collision(&config));
    }

    #[test]
    fn mouse_collision_uses_the_first_valid_binding_for_each_target() {
        let mut config = Config::default();
        let mut first = config.inner.mouse_bindings.buttons[0].clone();
        first.modifier = vec!["Mod1".into(), "Ctrl".into()];
        let mut invalid = first.clone();
        invalid.function = "setmfact".into();
        invalid.argument = ArgumentConfig::Int(1);
        let mut duplicate = first.clone();
        duplicate.function = "zoom".into();
        duplicate.modifier = vec!["Control".into(), "Lock".into(), "Alt".into()];
        let mut root = first.clone();
        root.click_type = "ClkRootWin".into();
        let mut right = first.clone();
        right.button = 3;
        config.inner.mouse_bindings.buttons = vec![invalid, first, root, right, duplicate];
        assert_eq!(config.get_buttons().len(), 4);
        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        let collisions: Vec<_> = diagnostics
            .issues()
            .iter()
            .filter(|issue| issue.message.contains("mouse binding is unreachable"))
            .collect();
        assert_eq!(collisions.len(), 1, "{diagnostics}");
        assert_eq!(collisions[0].path, "mouse_bindings.buttons[4]");
        assert!(collisions[0].message.contains("mouse_bindings.buttons[1]"));
    }

    #[test]
    fn swipe_collision_tracks_the_first_selector_even_if_its_command_is_unknown() {
        let mut config = Config::default();
        let swipe = |fingers, direction: &str, function: &str| crate::config::GestureSwipeConfig {
            fingers,
            direction: direction.into(),
            function: function.into(),
            argument: ArgumentConfig::Int(1),
        };
        config.inner.behavior.gesture_swipe = vec![
            swipe(3, "Left", "typo"),
            swipe(4, "left", "loopview"),
            swipe(3, "right", "loopview"),
            swipe(3, "LEFT", "loopview"),
            swipe(3, "left", "minimize"),
        ];
        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        let collisions: Vec<_> = diagnostics
            .issues()
            .iter()
            .filter(|issue| issue.message.contains("swipe is unreachable"))
            .map(|issue| {
                assert!(issue.message.contains("behavior.gesture_swipe[0]"));
                issue.path.as_str()
            })
            .collect();
        assert_eq!(
            collisions,
            ["behavior.gesture_swipe[3]", "behavior.gesture_swipe[4]"]
        );
    }

    #[test]
    fn loading_rejects_non_finite_swipe_arguments_before_ipc_can_default_them() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let mut config = Config::default();
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            config.inner.behavior.gesture_swipe[0].argument = ArgumentConfig::Float(value);
            config.save_to_file(&path).unwrap();
            let Err(crate::config::ConfigError::Validation(diagnostics)) =
                Config::load_from_file(&path)
            else {
                panic!("expected validation failure for {value}");
            };
            assert!(
                diagnostics.issues().iter().any(|issue| {
                    issue.path == "behavior.gesture_swipe[0].argument"
                        && issue.level == ConfigDiagnosticLevel::Error
                        && issue.message.contains("not finite")
                }),
                "{diagnostics}"
            );
        }
        config.inner.behavior.gesture_swipe[0].argument = ArgumentConfig::Int(-1);
        config.save_to_file(&path).unwrap();
        Config::load_from_file(&path).unwrap();
    }

    #[test]
    fn invalid_bindings_do_not_participate_in_runtime_shadow_diagnostics() {
        let malformed = |key: &str| KeyConfig {
            modifier: vec!["Alt".into()],
            key: key.into(),
            function: "spawn".into(),
            argument: ArgumentConfig::String("terminal 'unfinished".into()),
        };
        let mut config = Config::default();
        config.inner.keybindings.keys = vec![
            malformed("F8"),
            binding(&["Alt"], "F8", "quit"),
            malformed("F9"),
        ];
        config.inner.keybindings.chord.leader_modifier = vec!["Alt".into()];
        config.inner.keybindings.chord.leader_key = "F9".into();
        config.inner.keybindings.chord.bindings =
            vec![malformed("b"), binding(&["Alt"], "b", "restart")];

        let diagnostics = config.diagnostics();
        assert_eq!(diagnostics.error_count(), 3);
        assert!(!diagnostics.issues().iter().any(|issue| {
            issue.path == "keybindings.keys[1]" && issue.message.contains("unreachable")
        }));
        assert!(!diagnostics.issues().iter().any(|issue| {
            issue.path == "keybindings.chord.leader_key" && issue.message.contains("shadows")
        }));
        assert!(
            !diagnostics
                .issues()
                .iter()
                .any(|issue| issue.message.contains("sequence key")
                    && issue.message.contains("duplicates"))
        );
    }

    #[test]
    fn non_finite_shortcut_arguments_are_configuration_errors() {
        let mut config = Config::default();
        let mut key = binding(&["Alt"], "F8", "setcfact");
        key.argument = ArgumentConfig::Float(f32::NAN);
        config.inner.keybindings.keys = vec![key];
        config.inner.mouse_bindings.buttons[0].argument = ArgumentConfig::Float(f32::INFINITY);

        let diagnostics = config.diagnostics();

        for path in [
            "keybindings.keys[0].argument",
            "mouse_bindings.buttons[0].argument",
        ] {
            assert!(diagnostics.issues().iter().any(|issue| {
                issue.path == path
                    && issue.level == ConfigDiagnosticLevel::Error
                    && issue.message.contains("not finite")
            }));
        }
    }

    #[test]
    fn malformed_session_commands_are_reported_before_the_menu_uses_them() {
        let mut config = Config::default();
        config.inner.behavior.suspend_command = "locker --message 'unfinished".into();
        config.inner.behavior.reboot_command = "   ".into();
        config.inner.behavior.hibernate_command = "\"\" --argument".into();
        config.inner.behavior.shutdown_command = "locker --message 'safe words'".into();

        let diagnostics = config.diagnostics();
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.path == "behavior.suspend_command" && issue.message.contains("cannot be parsed")
        }));
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.path == "behavior.reboot_command" && issue.message.contains("no command")
        }));
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.path == "behavior.hibernate_command" && issue.message.contains("no command")
        }));
        assert!(
            !diagnostics
                .issues()
                .iter()
                .any(|issue| issue.path == "behavior.shutdown_command")
        );
    }
    #[test]
    fn workscenes_reject_duplicate_names_invalid_tags_and_unknown_layouts() {
        let mut config = Config::default();
        config.inner.workscenes[0].outputs[0].tag = 0;
        config.inner.workscenes[0].outputs[0].layout = "unknown-layout".into();
        config.inner.workscenes[1].name = config.inner.workscenes[0].name.clone();
        let diagnostics = config.diagnostics();
        for path in [
            "workscenes[0].outputs[0].tag",
            "workscenes[0].outputs[0].layout",
            "workscenes[1].name",
        ] {
            assert!(diagnostics.issues().iter().any(|issue| issue.path == path));
        }
    }
}
