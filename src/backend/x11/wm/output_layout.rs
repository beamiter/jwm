//! RandR position transport shared by x11rb and xcb.
use crate::backend::api::{OutputOps, OutputPlacement};
use crate::backend::error::BackendError;
use std::time::Duration;

fn position_args(layout: &[OutputPlacement]) -> Vec<String> {
    let mut args = Vec::with_capacity(layout.len() * 4);
    for entry in layout {
        args.extend([
            "--output".to_owned(),
            entry.name.clone(),
            "--pos".to_owned(),
            format!("{}x{}", entry.x, entry.y),
        ]);
    }
    args
}

pub(crate) fn apply(
    outputs: &dyn OutputOps,
    layout: &[OutputPlacement],
) -> Result<(), BackendError> {
    outputs.invalidate_output_cache();
    OutputPlacement::validate(layout, &OutputPlacement::active(outputs))?;
    let args = position_args(layout);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let output = crate::external_command::output_with_limits(
        "xrandr",
        &args,
        Duration::from_secs(5),
        64 * 1024,
    )
    .map_err(|err| BackendError::Message(format!("could not run xrandr: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = match stderr.trim().lines().next() {
        Some(line) => format!("xrandr: {}", line.chars().take(120).collect::<String>()),
        None => format!("xrandr exited with {}", output.status),
    };
    Err(BackendError::Message(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn randr_positions_preserve_output_names_and_do_not_request_modes() {
        let entries = [
            OutputPlacement {
                name: "eDP-1".into(),
                x: 2560,
                y: 180,
                width: 1920,
                height: 1080,
            },
            OutputPlacement {
                name: "DP-1".into(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];
        assert_eq!(
            position_args(&entries),
            [
                "--output", "eDP-1", "--pos", "2560x180", "--output", "DP-1", "--pos", "0x0"
            ]
        );
    }
}
