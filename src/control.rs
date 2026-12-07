use std::ffi::OsString;
use std::fmt::Write as FmtWrite;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::layout::{Axis, Direction, LayoutSnapshot, WindowNode};
use crate::runtime::SessionPaths;

#[derive(Serialize)]
struct ControlRequest<'a, T> {
    op: &'static str,
    name: &'a str,
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a T>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ControlResponse {
    pub(crate) ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<StatusSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct StatusSnapshot {
    pub(crate) session: String,
    pub(crate) attached_clients: usize,
    pub(crate) layout: LayoutSnapshot,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RemoteControlReply {
    pub(crate) protocol: u8,
    pub(crate) output: Option<String>,
    pub(crate) error: Option<String>,
}

pub(crate) enum Action {
    Status { json: bool },
    NewBuffer(NewBufferArgs),
    ShowBuffer(ShowBufferArgs),
    RenameBuffer(RenameBufferArgs),
    MoveBuffer(MoveBufferArgs),
    SplitVertical(SplitWindowArgs),
    SplitHorizontal(SplitWindowArgs),
    FocusWindow(FocusWindowArgs),
    MoveWindow(MoveWindowArgs),
    ResizeWindow(ResizeWindowArgs),
    EqualizeWindows,
    CloseWindow(CloseWindowArgs),
    CloseBuffer(CloseBufferArgs),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct NewBufferArgs {
    pub(crate) name: Option<String>,
    pub(crate) cwd: Option<Vec<u8>>,
    pub(crate) window: Option<u64>,
    pub(crate) hidden: bool,
    pub(crate) command: Vec<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ShowBufferArgs {
    pub(crate) buffer: u64,
    pub(crate) window: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RenameBufferArgs {
    pub(crate) buffer: u64,
    pub(crate) name: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct MoveBufferArgs {
    pub(crate) buffer: u64,
    pub(crate) right: bool,
    pub(crate) count: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SplitWindowArgs {
    pub(crate) window: Option<u64>,
    pub(crate) buffer: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct FocusWindowArgs {
    pub(crate) window: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct MoveWindowArgs {
    pub(crate) window: Option<u64>,
    pub(crate) direction: Direction,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ResizeWindowArgs {
    pub(crate) window: Option<u64>,
    pub(crate) direction: Direction,
    pub(crate) step: u8,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CloseWindowArgs {
    pub(crate) windows: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CloseBufferArgs {
    pub(crate) buffers: Vec<u64>,
    pub(crate) names: Vec<String>,
}

pub(crate) fn parse_action(args: &[OsString]) -> Result<Action, String> {
    match args.first().and_then(|arg| arg.to_str()) {
        Some("status") => match &args[1..] {
            [] => Ok(Action::Status { json: false }),
            [flag] if flag == "--json" => Ok(Action::Status { json: true }),
            _ => Err("status accepts only --json".into()),
        },
        Some("new-buffer") => {
            let mut parsed = NewBufferArgs {
                name: None,
                cwd: None,
                window: None,
                hidden: false,
                command: Vec::new(),
            };
            let mut index = 1;
            while index < args.len() {
                match args[index].to_str() {
                    Some("--") if index + 1 < args.len() => {
                        parsed.command = args[index + 1..]
                            .iter().map(|arg| arg.as_os_str().as_bytes().to_vec()).collect();
                        break;
                    }
                    Some("--name") if parsed.name.is_none() => {
                        let name = args.get(index + 1).and_then(|arg| arg.to_str())
                            .ok_or("new-buffer --name requires a UTF-8 name")?;
                        if name.chars().any(char::is_control) {
                            return Err("buffer name cannot contain control characters".into());
                        }
                        parsed.name = Some(name.to_owned());
                        index += 2;
                    }
                    Some("--cwd") if parsed.cwd.is_none() => {
                        let cwd = args.get(index + 1).ok_or("new-buffer --cwd requires a directory")?;
                        parsed.cwd = Some(cwd.as_os_str().as_bytes().to_vec());
                        index += 2;
                    }
                    Some("--window") if parsed.window.is_none() && !parsed.hidden => {
                        let id = args.get(index + 1).and_then(|arg| arg.to_str())
                            .and_then(|arg| arg.parse::<u64>().ok())
                            .filter(|id| *id != 0)
                            .ok_or("new-buffer --window requires a positive window ID")?;
                        parsed.window = Some(id);
                        index += 2;
                    }
                    Some("--hidden") if !parsed.hidden && parsed.window.is_none() => {
                        parsed.hidden = true;
                        index += 1;
                    }
                    _ => return Err(
                        "new-buffer accepts [--name NAME] [--cwd DIR] [--window ID | --hidden] [-- PROGRAM ARG...]".into()
                    ),
                }
            }
            Ok(Action::NewBuffer(parsed))
        }
        Some("show-buffer") => {
            let mut buffer = None;
            let mut window = None;
            let mut index = 1;
            while index < args.len() {
                let target = match args[index].to_str() {
                    Some("--buffer") if buffer.is_none() => &mut buffer,
                    Some("--window") if window.is_none() => &mut window,
                    _ => return Err("show-buffer requires --buffer ID [--window ID]".into()),
                };
                *target = Some(
                    args.get(index + 1)
                        .and_then(|arg| arg.to_str())
                        .and_then(|arg| arg.parse::<u64>().ok())
                        .filter(|id| *id != 0)
                        .ok_or("show-buffer requires positive buffer and window IDs")?,
                );
                index += 2;
            }
            Ok(Action::ShowBuffer(ShowBufferArgs {
                buffer: buffer.ok_or("show-buffer requires --buffer ID")?,
                window,
            }))
        }
        Some("rename-buffer") => {
            if args.len() != 4 || args[1] != "--buffer" {
                return Err("rename-buffer requires --buffer ID NAME".into());
            }
            let buffer = args[2]
                .to_str()
                .and_then(|arg| arg.parse::<u64>().ok())
                .filter(|id| *id != 0)
                .ok_or("rename-buffer requires a positive buffer ID")?;
            let name = args[3].to_str().ok_or("buffer name must be valid UTF-8")?;
            if name.chars().any(char::is_control) {
                return Err("buffer name cannot contain control characters".into());
            }
            Ok(Action::RenameBuffer(RenameBufferArgs {
                buffer,
                name: name.to_owned(),
            }))
        }
        Some("move-buffer") => {
            if !(4..=5).contains(&args.len()) || args[1] != "--buffer" {
                return Err("move-buffer requires --buffer ID left|right [COUNT]".into());
            }
            let buffer = args[2]
                .to_str()
                .and_then(|arg| arg.parse::<u64>().ok())
                .filter(|id| *id != 0)
                .ok_or("move-buffer requires a positive buffer ID")?;
            let right = match args[3].to_str() {
                Some("left") => false,
                Some("right") => true,
                _ => return Err("move-buffer direction must be left or right".into()),
            };
            let count = match args.get(4) {
                None => 1,
                Some(value) => value
                    .to_str()
                    .and_then(|arg| arg.parse::<u64>().ok())
                    .ok_or("move-buffer count must be a nonnegative integer")?,
            };
            Ok(Action::MoveBuffer(MoveBufferArgs {
                buffer,
                right,
                count,
            }))
        }
        Some(action @ ("split-vertical" | "split-horizontal")) => {
            let mut parsed = SplitWindowArgs {
                window: None,
                buffer: None,
            };
            let mut index = 1;
            while index < args.len() {
                let target = match args[index].to_str() {
                    Some("--window") if parsed.window.is_none() => &mut parsed.window,
                    Some("--buffer") if parsed.buffer.is_none() => &mut parsed.buffer,
                    _ => return Err(format!("{action} accepts [--window ID] [--buffer ID]")),
                };
                *target = Some(
                    args.get(index + 1)
                        .and_then(|arg| arg.to_str())
                        .and_then(|arg| arg.parse::<u64>().ok())
                        .filter(|id| *id != 0)
                        .ok_or_else(|| format!("{action} requires positive IDs"))?,
                );
                index += 2;
            }
            if action == "split-vertical" {
                Ok(Action::SplitVertical(parsed))
            } else {
                Ok(Action::SplitHorizontal(parsed))
            }
        }
        Some("focus-window") => {
            if args.len() != 3 || args[1] != "--window" {
                return Err("focus-window requires --window ID".into());
            }
            let window = args[2]
                .to_str()
                .and_then(|arg| arg.parse::<u64>().ok())
                .filter(|id| *id != 0)
                .ok_or("focus-window requires a positive window ID")?;
            Ok(Action::FocusWindow(FocusWindowArgs { window }))
        }
        Some("move-window") => {
            let mut window = None;
            let mut direction = None;
            let mut index = 1;
            while index < args.len() {
                match args[index].to_str() {
                    Some("--window") if window.is_none() => {
                        window = Some(
                            args.get(index + 1)
                                .and_then(|arg| arg.to_str())
                                .and_then(|arg| arg.parse::<u64>().ok())
                                .filter(|id| *id != 0)
                                .ok_or("move-window requires a positive window ID")?,
                        );
                        index += 2;
                    }
                    Some(value) if direction.is_none() => {
                        direction = Some(
                            Direction::from_name(value)
                                .ok_or("move-window direction must be left, right, up or down")?,
                        );
                        index += 1;
                    }
                    _ => return Err("move-window accepts [--window ID] left|right|up|down".into()),
                }
            }
            Ok(Action::MoveWindow(MoveWindowArgs {
                window,
                direction: direction.ok_or("move-window requires a direction")?,
            }))
        }
        Some("resize-window") => {
            let mut window = None;
            let mut direction = None;
            let mut step = None;
            let mut index = 1;
            while index < args.len() {
                match args[index].to_str() {
                    Some("--window") if window.is_none() => {
                        window = Some(
                            args.get(index + 1)
                                .and_then(|arg| arg.to_str())
                                .and_then(|arg| arg.parse::<u64>().ok())
                                .filter(|id| *id != 0)
                                .ok_or("resize-window requires a positive window ID")?,
                        );
                        index += 2;
                    }
                    Some("--step") if step.is_none() => {
                        step = Some(
                            args.get(index + 1)
                                .and_then(|arg| arg.to_str())
                                .and_then(|arg| arg.parse::<u8>().ok())
                                .filter(|step| (1..=50).contains(step))
                                .ok_or("resize-window step must be between 1 and 50")?,
                        );
                        index += 2;
                    }
                    Some(value) if direction.is_none() => {
                        direction = Some(
                            Direction::from_name(value)
                                .ok_or("resize-window direction must be left, right, up or down")?,
                        );
                        index += 1;
                    }
                    _ => {
                        return Err(
                            "resize-window accepts [--window ID] left|right|up|down [--step N]"
                                .into(),
                        );
                    }
                }
            }
            Ok(Action::ResizeWindow(ResizeWindowArgs {
                window,
                direction: direction.ok_or("resize-window requires a direction")?,
                step: step.unwrap_or(5),
            }))
        }
        Some("equalize-windows") => {
            if args.len() != 1 {
                return Err("equalize-windows accepts no arguments".into());
            }
            Ok(Action::EqualizeWindows)
        }
        Some("close-window") => {
            let mut windows = Vec::new();
            let mut index = 1;
            while index < args.len() {
                if args[index] != "--window" {
                    return Err("close-window requires --window ID [ID ...]".into());
                }
                index += 1;
                let start = index;
                while index < args.len() && args[index] != "--window" {
                    let id = args[index]
                        .to_str()
                        .and_then(|arg| arg.parse::<u64>().ok())
                        .filter(|id| *id != 0)
                        .ok_or("close-window requires positive window IDs")?;
                    windows.push(id);
                    index += 1;
                }
                if index == start {
                    return Err("close-window requires at least one ID after --window".into());
                }
            }
            if windows.is_empty() {
                return Err("close-window requires --window ID [ID ...]".into());
            }
            Ok(Action::CloseWindow(CloseWindowArgs { windows }))
        }
        Some("close-buffer") => {
            let mut buffers = Vec::new();
            let mut names = Vec::new();
            let is_option = |arg: &OsString| {
                arg == "--buffer" || arg == "--name"
                    || arg.to_str().is_some_and(|value| value.starts_with("--name="))
            };
            let mut index = 1;
            while index < args.len() {
                match args[index].to_str() {
                    Some("--buffer") => {
                        index += 1;
                        let start = index;
                        while index < args.len() && !is_option(&args[index]) {
                            buffers.push(args[index].to_str()
                                .and_then(|value| value.parse::<u64>().ok())
                                .filter(|id| *id != 0)
                                .ok_or("close-buffer requires positive buffer IDs")?);
                            index += 1;
                        }
                        if index == start {
                            return Err("close-buffer requires at least one ID after --buffer".into());
                        }
                    }
                    Some("--name") => {
                        index += 1;
                        let start = index;
                        while index < args.len() && !is_option(&args[index]) {
                            names.push(args[index].to_str()
                                .ok_or("buffer name must be valid UTF-8")?.to_owned());
                            index += 1;
                        }
                        if index == start {
                            return Err("close-buffer requires at least one name after --name".into());
                        }
                    }
                    Some(value) if value.starts_with("--name=") => {
                        names.push(value["--name=".len()..].to_owned());
                        index += 1;
                    }
                    _ => return Err(
                        "close-buffer requires --buffer ID [ID ...] and/or --name NAME [NAME ...]".into()
                    ),
                }
            }
            if buffers.is_empty() && names.is_empty() {
                return Err("close-buffer requires at least one buffer ID or name".into());
            }
            Ok(Action::CloseBuffer(CloseBufferArgs { buffers, names }))
        }
        _ => Err("ctl requires a supported action; see --help".into()),
    }
}

fn exchange<T: Serialize>(
    paths: &SessionPaths,
    name: &str,
    action: &'static str,
    args: Option<&T>,
) -> Result<ControlResponse, String> {
    let mut stream = UnixStream::connect(paths.socket_path(name))
        .map_err(|error| format!("cannot reach session {name:?}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))))
        .map_err(|error| format!("cannot configure session {name:?} connection: {error}"))?;
    let unknown = |reason: &str| {
        format!(
            "{action} request to session {name:?}: outcome unknown ({reason}); request was not retried"
        )
    };
    let request = ControlRequest {
        op: "ctl",
        name,
        action,
        args,
    };
    serde_json::to_writer(&mut stream, &request)
        .and_then(|()| stream.write_all(b"\n").map_err(serde_json::Error::io))
        .map_err(|error| unknown(&format!("could not send request: {error}")))?;

    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| unknown(&format!("could not read reply: {error}")))?;
    if !line.ends_with('\n') {
        return Err(unknown("reply was lost or incomplete"));
    }
    let mut deserializer = serde_json::Deserializer::from_str(&line);
    // A live split tree can exceed serde_json's default nesting limit.
    deserializer.disable_recursion_limit();
    let response = ControlResponse::deserialize(&mut deserializer)
        .and_then(|response| deserializer.end().map(|()| response))
        .map_err(|error| unknown(&format!("invalid reply: {error}")))?;
    if !response.ok {
        let reason = match response.error.as_str() {
            "unknown request" => {
                "server does not support control requests; it may be an older rmux version"
            }
            "" => "server rejected the request without an explanation",
            reason => reason,
        };
        return Err(format!(
            "{action} request to session {name:?} failed: {reason}"
        ));
    }
    Ok(response)
}

pub(crate) fn status(paths: &SessionPaths, name: &str) -> Result<StatusSnapshot, String> {
    let response = exchange::<()>(paths, name, "status", None)?;
    let unknown = |reason: &str| {
        format!(
            "status request to session {name:?}: outcome unknown ({reason}); request was not retried"
        )
    };
    let snapshot = response
        .status
        .ok_or_else(|| unknown("reply contained no status"))?;
    if snapshot.session != name {
        return Err(unknown("reply has a different session name"));
    }
    Ok(snapshot)
}

pub(crate) fn new_buffer(
    paths: &SessionPaths,
    name: &str,
    args: &NewBufferArgs,
) -> Result<u64, String> {
    exchange(paths, name, "new-buffer", Some(args))?
        .id
        .ok_or_else(|| format!(
            "new-buffer request to session {name:?}: outcome unknown (reply contained no buffer ID); request was not retried"
        ))
}

pub(crate) fn show_buffer(
    paths: &SessionPaths,
    name: &str,
    args: &ShowBufferArgs,
) -> Result<(), String> {
    exchange(paths, name, "show-buffer", Some(args)).map(|_| ())
}

pub(crate) fn rename_buffer(
    paths: &SessionPaths,
    name: &str,
    args: &RenameBufferArgs,
) -> Result<(), String> {
    exchange(paths, name, "rename-buffer", Some(args)).map(|_| ())
}

pub(crate) fn move_buffer(
    paths: &SessionPaths,
    name: &str,
    args: &MoveBufferArgs,
) -> Result<(), String> {
    exchange(paths, name, "move-buffer", Some(args)).map(|_| ())
}

pub(crate) fn split_window(
    paths: &SessionPaths,
    name: &str,
    action: &'static str,
    args: &SplitWindowArgs,
) -> Result<u64, String> {
    exchange(paths, name, action, Some(args))?
        .id
        .ok_or_else(|| format!(
            "{action} request to session {name:?}: outcome unknown (reply contained no window ID); request was not retried"
        ))
}

pub(crate) fn focus_window(
    paths: &SessionPaths,
    name: &str,
    args: &FocusWindowArgs,
) -> Result<(), String> {
    exchange(paths, name, "focus-window", Some(args)).map(|_| ())
}

pub(crate) fn move_window(
    paths: &SessionPaths,
    name: &str,
    args: &MoveWindowArgs,
) -> Result<(), String> {
    exchange(paths, name, "move-window", Some(args)).map(|_| ())
}

pub(crate) fn resize_window(
    paths: &SessionPaths,
    name: &str,
    args: &ResizeWindowArgs,
) -> Result<(), String> {
    exchange(paths, name, "resize-window", Some(args)).map(|_| ())
}

pub(crate) fn equalize_windows(paths: &SessionPaths, name: &str) -> Result<(), String> {
    exchange::<()>(paths, name, "equalize-windows", None).map(|_| ())
}

pub(crate) fn close_window(
    paths: &SessionPaths,
    name: &str,
    args: &CloseWindowArgs,
) -> Result<(), String> {
    exchange(paths, name, "close-window", Some(args)).map(|_| ())
}

pub(crate) fn close_buffer(
    paths: &SessionPaths,
    name: &str,
    args: &CloseBufferArgs,
) -> Result<(), String> {
    exchange(paths, name, "close-buffer", Some(args)).map(|_| ())
}

impl StatusSnapshot {
    pub(crate) fn text(&self) -> Result<String, String> {
        let mut output = String::new();
        writeln!(output, "Session: {:?}", self.session).unwrap();
        writeln!(output, "Attached clients: {}", self.attached_clients).unwrap();
        writeln!(output, "Buffers (in order):").unwrap();
        for id in &self.layout.buffers {
            let name = self
                .layout
                .buffer_names
                .get(id)
                .ok_or_else(|| format!("status reply has no name for buffer {id}"))?;
            writeln!(output, "  {id}: {name:?}").unwrap();
        }
        writeln!(output, "Layout:").unwrap();
        render_tree(&mut output, &self.layout.tree, 1);
        writeln!(output, "Focused window: {}", self.layout.focused_window).unwrap();
        match self.layout.active_buffer {
            Some(id) => writeln!(output, "Active buffer: {id}").unwrap(),
            None => writeln!(output, "Active buffer: none").unwrap(),
        }
        Ok(output)
    }
}

fn render_tree(output: &mut String, node: &WindowNode, depth: usize) {
    let indent = "  ".repeat(depth);
    match node {
        WindowNode::Window { id, buffer } => {
            writeln!(output, "{indent}window {id}: buffer {buffer}").unwrap();
        }
        WindowNode::Split {
            axis,
            ratio,
            first,
            second,
        } => {
            let axis = match axis {
                Axis::Vertical => "vertical",
                Axis::Horizontal => "horizontal",
            };
            writeln!(output, "{indent}split {axis}: {ratio}%").unwrap();
            render_tree(output, first, depth + 1);
            render_tree(output, second, depth + 1);
        }
    }
}
