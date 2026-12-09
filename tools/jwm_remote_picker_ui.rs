//! Small desktop dialogs using the desktop's existing dialog utilities.

use jwm::remote::RemoteResult;
use std::io::{self, Write};
use std::process::{Command, Output, Stdio};

/// Return the selected row, preserving the caller's ordering and identity.
pub fn choose(title: &str, rows: &[String]) -> RemoteResult<Option<usize>> {
    validate_text(title)?;
    if rows.is_empty() {
        return Ok(None);
    }
    if rows.len() > 520 {
        return Err(invalid("remote picker supports at most 520 rows").into());
    }
    for row in rows {
        validate_text(row)?;
    }
    let mut dialog = Command::new("zenity");
    dialog.args([
        "--list",
        "--title",
        title,
        "--width=1000",
        "--height=520",
        "--column=ID",
        "--column=Remote computer",
        "--hide-column=1",
        "--print-column=1",
        "--ok-label=Select",
        "--cancel-label=Cancel",
        "--no-markup",
        "--",
    ]);
    for (index, row) in rows.iter().enumerate() {
        dialog.arg(index.to_string()).arg(row);
    }
    match dialog.output() {
        Ok(output) if output.status.success() => {
            return selected_index(&output.stdout, rows.len()).map_err(Into::into);
        }
        Ok(output) if cancelled(&output) => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let indexed: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| format!("{}  {row}", index + 1))
        .collect();
    let output = dmenu(title, &indexed.join("\n"))?;
    if cancelled(&output) {
        return Ok(None);
    }
    ensure_success(&output)?;
    let value = output_text(&output.stdout)?;
    // dmenu allows arbitrary typing. Only an exact displayed row selects a target.
    indexed
        .iter()
        .position(|row| row == value)
        .map(Some)
        .ok_or_else(|| invalid("select one of the displayed remote computers").into())
}

/// Ask for a bounded single-line value. Escape or Cancel returns `None`.
pub fn prompt(title: &str, initial: &str) -> RemoteResult<Option<String>> {
    validate_text(title)?;
    validate_text(initial)?;
    let output = Command::new("zenity")
        .args([
            "--entry",
            "--title",
            title,
            "--width=620",
            "--text",
            title,
            "--entry-text",
            initial,
            "--no-markup",
        ])
        .output();
    let output = match output {
        Ok(output) if output.status.success() || cancelled(&output) => output,
        Ok(_) => dmenu(title, initial)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => dmenu(title, initial)?,
        Err(error) => return Err(error.into()),
    };
    if cancelled(&output) {
        return Ok(None);
    }
    ensure_success(&output)?;
    let value = output_text(&output.stdout)?.trim();
    validate_text(value)?;
    Ok(Some(value.to_owned()))
}

fn dmenu(title: &str, input: &str) -> io::Result<Output> {
    let mut child = Command::new("dmenu")
        .args(["-i", "-l", "14", "-p", title])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "remote picker requires zenity or dmenu in the desktop PATH",
                )
            } else {
                error
            }
        })?;
    let written = child
        .stdin
        .take()
        .expect("piped picker input")
        .write_all(input.as_bytes());
    // Closing the dialog before consuming its input is ordinary cancellation.
    if let Err(error) = written
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    child.wait_with_output()
}

fn cancelled(output: &Output) -> bool {
    let diagnostic = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    output.status.code() == Some(1)
        && !diagnostic.contains("cannot open display")
        && !diagnostic.contains("can't open display")
}

fn ensure_success(output: &Output) -> io::Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "remote picker could not open a desktop dialog; run it in the graphical session",
        ))
    }
}

fn output_text(output: &[u8]) -> io::Result<&str> {
    if output.len() > 4096 {
        return Err(invalid("remote picker response is too long"));
    }
    std::str::from_utf8(output)
        .map(|text| text.trim_end_matches(['\r', '\n']))
        .map_err(|_| invalid("remote picker returned invalid UTF-8"))
}

fn selected_index(output: &[u8], row_count: usize) -> io::Result<Option<usize>> {
    let value = output_text(output)?;
    if value.is_empty() {
        return Ok(None);
    }
    let index = value
        .parse::<usize>()
        .map_err(|_| invalid("remote picker returned an invalid selection"))?;
    if index >= row_count {
        return Err(invalid(
            "remote picker selection is outside the displayed rows",
        ));
    }
    Ok(Some(index))
}

fn validate_text(text: &str) -> io::Result<()> {
    if text.len() > 2048 || text.chars().any(char::is_control) {
        return Err(invalid("remote picker text must be a bounded single line"));
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_row_requires_a_valid_in_range_index() {
        assert_eq!(selected_index(b"2\n", 3).unwrap(), Some(2));
        assert_eq!(selected_index(b"\n", 3).unwrap(), None);
        assert!(selected_index(b"3\n", 3).is_err());
        assert!(selected_index(b"-1\n", 3).is_err());
        assert!(selected_index(b"0\n1\n", 3).is_err());
        assert!(selected_index(&[255], 3).is_err());
    }

    #[test]
    fn rows_cannot_inject_additional_menu_lines() {
        assert!(validate_text("192.0.2.10  TCP reachable  recently connected").is_ok());
        assert!(validate_text("192.0.2.10\nRefresh").is_err());
        assert!(validate_text("host\0").is_err());
        assert!(validate_text(&"a".repeat(2049)).is_err());
    }
}
