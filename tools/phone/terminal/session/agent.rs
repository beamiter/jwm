//! An agent keeps one identity and one relay slot while following the board.
//! Each command gets a receipt keyed by its input line, independent of polls.
use super::{Client, RemoteResult, Request, Response, State, cli::line, draft, wire};
use serde::Serialize;
use std::io::{self, BufRead, Read};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::{thread, time::Duration};

const INTERVAL: Duration = Duration::from_millis(200);
type Command = Result<Request, &'static str>;

#[derive(Serialize)]
struct Snapshot<'a> {
    status: &'static str,
    #[serde(flatten)]
    state: &'a State,
}

#[derive(Serialize)]
struct Receipt<'a> {
    line: u64,
    #[serde(flatten)]
    response: &'a Response,
}

fn parse(bytes: &[u8]) -> Command {
    // No implicit submission, inferred turn, arbitrary key bytes, new target
    // or owner operation. The broker still checks the participant's grant.
    let request = serde_json::from_slice(bytes).map_err(|_| "invalid agent command")?;
    let allowed = match &request {
        Request::Propose { text, .. } => draft(text),
        Request::Resolve { .. } | Request::Focus { .. } => true,
        Request::History { cursor } => wire::valid_cursor(cursor),
        Request::Write { input, .. } => super::shared_input(input),
        _ => false,
    };
    allowed
        .then_some(request)
        .ok_or("unsupported or invalid agent command")
}

// Limit both the allocation and the number of pending requests. Discard
// the entire tail of an oversized line, even if it ends in a valid command.
fn read_command(input: &mut impl BufRead) -> io::Result<Option<Command>> {
    let mut bytes = Vec::new();
    let mut bounded = input.take((wire::MAX_REQUEST + 2) as u64);
    if bounded.read_until(b'\n', &mut bytes)? == 0 {
        return Ok(None);
    }
    if bytes.pop() != Some(b'\n') {
        input.skip_until(b'\n')?;
        return Ok(Some(Err("oversized or unterminated agent command")));
    }
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(&bytes);
    Ok(Some(if bytes.len() > wire::MAX_REQUEST {
        Err("oversized agent command")
    } else {
        parse(bytes)
    }))
}

pub(super) fn run(client: Client, initial: State) -> RemoteResult<()> {
    let (tx, rx) = mpsc::sync_channel(1);
    // A partial line must never block the live view or keep a revoked
    // connection open. Only the main thread touches the session or stdout.
    thread::Builder::new()
        .name("session-stdin".into())
        .spawn(move || {
            let mut input = io::stdin().lock();
            while let Some(command) = read_command(&mut input).transpose() {
                if tx.send(command).is_err() {
                    break;
                }
            }
        })?;
    follow(client, initial, Some(rx))
}

pub(super) fn watch(client: Client, initial: State) -> RemoteResult<()> {
    follow(client, initial, None)
}

fn act(
    client: &mut Client,
    state: &mut State,
    poller: &mut super::stream::Poller,
    number: u64,
    command: Command,
) -> RemoteResult<()> {
    let receipt = |response: &Response| {
        line(&Receipt {
            line: number,
            response,
        })
    };
    let request = match command {
        Ok(request) => request,
        Err(message) => return receipt(&Response::error(message)),
    };
    let history = matches!(request, Request::History { .. });
    match poller.act(client, state, request) {
        Ok(response @ Response::Error { .. }) => receipt(&response),
        Ok(response @ Response::History(_)) if history => receipt(&response),
        Ok(Response::Ok) if !history => receipt(&Response::Ok),
        _ => {
            // A lost response must not automatically retry the operation or
            // continue executing queued commands on an uncertain connection.
            receipt(&Response::error(
                "result unconfirmed, check the session before continuing",
            ))?;
            Err("session exchange failed".into())
        }
    }
}

fn follow(
    mut client: Client,
    mut state: State,
    commands: Option<Receiver<io::Result<Command>>>,
) -> RemoteResult<()> {
    let mut number = 0;
    let mut poller = if commands.is_some() {
        super::stream::Poller::with_presence()
    } else {
        super::stream::Poller::default()
    };
    let mut changed = true;
    loop {
        if changed {
            if commands.is_some() {
                line(&Snapshot {
                    status: "state",
                    state: &state,
                })?;
            } else {
                line(&state)?;
            }
        }
        if let Some(rx) = &commands {
            match rx.recv_timeout(INTERVAL) {
                Ok(command) => {
                    number += 1;
                    act(&mut client, &mut state, &mut poller, number, command?)?;
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => (),
            }
        } else {
            thread::sleep(INTERVAL);
        }
        // Poll after every command, including history (which retires the
        // live write lease). Restore unchanged frames before emitting JSON.
        let mut next = match poller.poll(&mut client, &mut state)? {
            Response::State(next) => next,
            Response::Error { message } => return Err(message.into()),
            Response::Unchanged | Response::Busy => {
                changed = false;
                continue;
            }
            _ => return Err("unexpected poll response".into()),
        };
        if state.id != next.id
            || state.title != next.title
            || state.role != next.role
            || state.turn > next.turn
        {
            return Err("session changed during poll".into());
        }
        changed = next.frame.is_some()
            || next.turn != state.turn
            || next.members != state.members
            || next.focus != state.focus
            || next.presence != state.presence
            || next.proposals != state.proposals
            || next.role != state.role
            || next.title != state.title;
        if next.frame.is_none() {
            next.frame = state.frame.take();
        }
        state = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_and_bounded_actions_are_accepted() {
        let write = json!({"op":"write","turn":0,"generation":1,"alternate":false,
            "input":{"kind":"key","key":"enter"}});
        assert!(parse(write.to_string().as_bytes()).is_ok());
        let mut chord = write.clone();
        chord["input"] = json!({"kind":"chord","key":"left","shift":true});
        assert!(parse(chord.to_string().as_bytes()).is_ok());
        chord["input"]["key"] = json!("left;other");
        assert!(parse(chord.to_string().as_bytes()).is_err());
        assert!(parse(br#"{"op":"focus","acquire":true}"#).is_ok());
        assert!(parse(br#"{"op":"focus","acquire":false}"#).is_ok());
        for field in ["generation", "turn", "alternate"] {
            let mut incomplete = write.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(parse(incomplete.to_string().as_bytes()).is_err());
        }
        for invalid in [
            json!({"op":"list"}),
            json!({"op":"control","id":"any","action":{"kind":"resume"}}),
            json!({"op":"control","id":"any","action":{"kind":"extend","minutes":30}}),
            json!({"op":"focus"}),
            json!({"op":"focus","acquire":true,"holder":"someone else"}),
            json!({"op":"preview","pane":"any"}),
            json!({"op":"dismiss","id":"any","proposal":1}),
            json!({"op":"stop","id":"any"}),
            json!({"op":"poll","known":""}),
            json!({"op":"write","turn":0,"generation":1,"alternate":false,
                "input":{"kind":"text","text":"a\rb","submit":true}}),
            json!({"op":"write","turn":0,"generation":1,"alternate":false,
                "input":{"kind":"codex","action":{"name":"slash"}}}),
        ] {
            assert!(parse(invalid.to_string().as_bytes()).is_err());
        }
    }

    #[test]
    fn oversized_tail_is_never_an_action_and_eof_does_not_submit_partial_input() {
        let action = r#"{"op":"resolve","id":9}"#;
        let input = format!(
            "{}{action}\n{action}\r\n{action}",
            " ".repeat(wire::MAX_REQUEST + 2)
        );
        let mut reader = input.as_bytes();
        assert!(read_command(&mut reader).unwrap().unwrap().is_err());
        assert!(matches!(
            read_command(&mut reader),
            Ok(Some(Ok(Request::Resolve { id: 9 })))
        ));
        assert!(read_command(&mut reader).unwrap().unwrap().is_err());
        assert!(read_command(&mut reader).unwrap().is_none());
    }

    #[test]
    fn receipt_identifies_command_line_without_echoing_input() {
        let receipt = Receipt {
            line: 42,
            response: &Response::Ok,
        };
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            json!({"line":42,"status":"ok"})
        );
    }
}
