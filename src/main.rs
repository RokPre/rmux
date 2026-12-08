mod client;
mod config;
mod control;
mod input;
mod layout;
mod remote;
mod render;
mod runtime;
mod server;
mod vim;
mod row_state;
mod vim_control;

use config::Config;
use runtime::SessionPaths;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn debug_log(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let Some(path) = env::var_os("RMUX_DEBUG_LOG") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writeln!(
            file,
            "{}.{:03} pid={} {message}",
            timestamp.as_secs(),
            timestamp.subsec_millis(),
            std::process::id()
        );
    }
}
const USAGE: &str = "usage:
  rmux new SESSION [--detached] [--cwd DIRECTORY] [-- COMMAND [ARG...]]
  rmux new HOST:SESSION [--detached] [--cwd DIRECTORY] [-- COMMAND [ARG...]]
  rmux attach|kill SESSION|HOST:SESSION
  rmux ctl SESSION|HOST:SESSION status [--json]
  rmux ctl SESSION|HOST:SESSION new-buffer [--name NAME] [--cwd DIR] [--window ID | --hidden] [-- PROGRAM ARG...]
  rmux ctl SESSION|HOST:SESSION show-buffer --buffer ID [--window ID]
  rmux ctl SESSION|HOST:SESSION rename-buffer --buffer ID NAME
  rmux ctl SESSION|HOST:SESSION move-buffer --buffer ID left|right [COUNT]
  rmux ctl SESSION|HOST:SESSION split-vertical [--window ID] [--buffer ID]
  rmux ctl SESSION|HOST:SESSION split-horizontal [--window ID] [--buffer ID]
  rmux ctl SESSION|HOST:SESSION focus-window --window ID
  rmux ctl SESSION|HOST:SESSION move-window [--window ID] left|right|up|down
  rmux ctl SESSION|HOST:SESSION resize-window [--window ID] left|right|up|down [--step N]
  rmux ctl SESSION|HOST:SESSION equalize-windows
  rmux ctl SESSION|HOST:SESSION close-window --window ID [ID ...]
  rmux ctl SESSION|HOST:SESSION close-buffer [--buffer ID [ID ...]] [--name NAME [NAME ...] | --name=NAME]
  rmux ls [HOST|local|localhost]
  rmux --version
  rmux -v

HOST may be HOST or USER@HOST (via OpenSSH); ls defaults to local.";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub op: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub cols: u16,
    #[serde(default = "default_resize_step")]
    pub resize_step: u8,
    #[serde(default)]
    pub initial_attach_version: Option<u16>,
    #[serde(default)]
    pub state_revision_version: Option<u16>,
    #[serde(default)]
    pub resize_ack_version: Option<u16>,
    #[serde(default)]
    pub history_rows_version: Option<u16>,
    #[serde(default)]
    pub continuation_version: Option<u16>,
}

fn default_resize_step() -> u8 {
    5
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Response {
    pub ok: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub start_time: u64,
    #[serde(default)]
    pub supports_resize_step: bool,
    #[serde(default)]
    pub supports_vim_protocol: bool,
    #[serde(default)]
    pub supports_input_ack: bool,
    #[serde(default)]
    pub initial_attach_version: Option<u16>,
    #[serde(default)]
    pub state_revision_version: Option<u16>,
    #[serde(default)]
    pub resize_ack_version: Option<u16>,
    #[serde(default)]
    pub history_rows_version: Option<u16>,
    #[serde(default)]
    pub continuation_version: Option<u16>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PrepareFailure {
    protocol: u8,
    error: String,
    may_exist: bool,
}

impl PrepareFailure {
    fn definite(error: impl Into<String>) -> Self {
        Self { protocol: 1, error: error.into(), may_exist: false }
    }

    fn uncertain(error: impl Into<String>) -> Self {
        Self { protocol: 1, error: error.into(), may_exist: true }
    }

    fn report(self, mode: &str, name: &str, target: Option<&str>) -> String {
        if mode != "new" || !self.may_exist {
            return self.error;
        }
        let check = match target {
            Some(target) => {
                let destination = format!("{target}:{name}");
                let destination = if destination.bytes().all(|byte|
                    byte.is_ascii_alphanumeric() || b"._-@:".contains(&byte)) {
                    destination
                } else {
                    format!("'{}'", destination.replace('\'', "'\\''"))
                };
                format!("rmux ctl {destination} status")
            }
            None => "rmux ls".into(),
        };
        format!("{}; session {name:?} may exist; check with `{check}`", self.error)
    }
}

impl From<String> for PrepareFailure {
    fn from(error: String) -> Self {
        Self::definite(error)
    }
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1).collect()) {
        Ok(status) => status,
        Err(error) => {
            debug_log(format_args!("process error: {error}"));
            eprintln!("rmux: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<OsString>) -> Result<ExitCode, String> {
    if args.first().is_some_and(|arg| arg == "__ctl") {
        let result = (|| {
            let name = args.get(1).and_then(|arg| arg.to_str())
                .ok_or("control session name must be valid UTF-8")?;
            validate_name(name)?;
            let paths = SessionPaths::new().map_err(|error| error.to_string())?;
            run_control(&paths, name, &args[2..])
        })();
        let (output, error) = match result {
            Ok(output) => (Some(output), None),
            Err(error) => (None, Some(error)),
        };
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(&mut stdout, &control::RemoteControlReply {
            protocol: 1, output, error,
        })
        .and_then(|()| stdout.write_all(b"\n").map_err(serde_json::Error::io))
        .map_err(|error| format!("could not report remote control result: {error}"))?;
        return Ok(ExitCode::SUCCESS);
    }

    if args.first().is_some_and(|arg| arg == "__prepare_v1") {
        let preparation = (|| {
            let (mode, name, cwd, command, term) = parse_prepare_args(&args[1..])?;
            let paths = SessionPaths::new().map_err(|error| error.to_string())?;
            let socket = prepare_session(
                &mode, &name, &paths, cwd.as_deref(), &command, term.as_deref(), None,
            )?;
            Ok::<_, PrepareFailure>((mode, name, socket))
        })();

        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        match preparation {
            Ok((mode, name, socket)) => {
                // Once prepared, even a failed reply can leave the session running.
                let reply = (|| {
                    stdout.write_all(remote::PREPARE_SUCCESS_V1)?;
                    stdout.write_all(socket.as_os_str().as_bytes())?;
                    stdout.write_all(b"\n")
                })();
                reply.map_err(|error| {
                    PrepareFailure::uncertain(format!("could not report remote socket path: {error}"))
                        .report(&mode, &name, None)
                })?;
                return Ok(ExitCode::SUCCESS);
            }
            Err(failure) => {
                // Send the failure to the SSH caller, then report it on stderr.
                let reply = serde_json::to_vec(&failure)
                    .map_err(|error| format!("could not encode remote prepare failure: {error}"))?;
                let reply_result = stdout.write_all(&reply).and_then(|()| stdout.write_all(b"\n"));
                let mode = args.get(1).and_then(|arg| arg.to_str()).unwrap_or("");
                let name = args.get(2).and_then(|arg| arg.to_str()).unwrap_or("");
                let message = failure.report(mode, name, None);
                return Err(match reply_result {
                    Ok(()) => message,
                    Err(error) => format!("{message}; could not report remote prepare failure: {error}"),
                });
            }
        }
    }

    if args.first().is_some_and(|arg| arg == "__serve") {
        return server::run_server(&args[1..])
            .map(|()| ExitCode::SUCCESS)
            .map_err(|error| error.to_string());
    }

    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }

    if args.len() == 1 && (args[0] == "--version" || args[0] == "-v") {
        println!("rmux {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }

    let (mode, name, remote, cwd, command, detached) = parse_args(&args)?;
    if let Some(target) = remote {
        let config = if matches!(mode.as_str(), "new" | "attach") && !detached {
            Some(Config::load()?)
        } else {
            None
        };
        if mode == "new" && !detached {
            client::validate_terminal().map_err(|error| error.to_string())?;
        }
        let cancellation = remote::Cancellation::install().map_err(|error| error.to_string())?;
        let ssh = remote::RemoteSsh::connect(&target, &cancellation)?;
        if matches!(mode.as_str(), "new" | "attach") {
            let name = name.expect("remote session commands require a name");
            let remote_socket = ssh
                .prepare_session(&mode, &name, cwd.as_deref(), &command, &cancellation)
                .map_err(|error| error.report(&mode, &name, Some(&target)))?;
            if detached {
                return Ok(ExitCode::SUCCESS);
            }
            let _forward = ssh.forward(&remote_socket, &cancellation)
                .map_err(|error| PrepareFailure::uncertain(error).report(&mode, &name, Some(&target)))?;
            client::attach_socket_cancellable(
                _forward.local_path(),
                &name,
                config.expect("attachment commands load config"),
                &cancellation,
            )
            .map_err(|error| PrepareFailure::uncertain(error.to_string()).report(&mode, &name, Some(&target)))?;
            return Ok(ExitCode::SUCCESS);
        }
        if mode == "ctl" {
            let mut argv = vec![
                OsString::from("rmux"),
                OsString::from("__ctl"),
                OsString::from(name.as_deref().expect("ctl requires a session name")),
            ];
            argv.extend(command);
            let output = match ssh.run_control(&argv, &cancellation) {
                Ok(output) => output,
                Err(error) => {
                    eprintln!("rmux: {}", error.message);
                    return Ok(ExitCode::from(error.exit_code));
                }
            };
            use std::io::Write;
            std::io::stdout().lock().write_all(output.as_bytes())
                .map_err(|error| format!("could not write control result: {error}"))?;
            return Ok(ExitCode::SUCCESS);
        }
        let remote_argv = remote::operation_argv(&mode, name.as_deref())?;
        let status = ssh.run(&remote_argv, &cancellation)?;
        return Ok(ExitCode::from(status.code().unwrap_or(1) as u8));
    }
    let paths = SessionPaths::new().map_err(|error| error.to_string())?;

    if mode == "ls" {
        for name in paths.live_sessions().map_err(|error| error.to_string())? {
            println!("{name}");
        }
        return Ok(ExitCode::SUCCESS);
    }

    if mode == "ctl" {
        let name = name.expect("ctl requires a session name");
        let output = run_control(&paths, &name, &command)?;
        use std::io::Write;
        std::io::stdout().lock().write_all(output.as_bytes())
            .map_err(|error| format!("could not write control result: {error}"))?;
        return Ok(ExitCode::SUCCESS);
    }

    let config = if mode == "kill" || detached {
        None
    } else {
        Some(Config::load()?)
    };

    let name = name.expect("session commands require a name");
    if mode == "kill" {
        let lock = paths.lock(&name).map_err(|error| error.to_string())?;
        let existing = paths.probe(&name).map_err(|error| error.to_string())?;
        if !existing {
            return Err(format!(
                "session does not exist or cannot be reached: {name}"
            ));
        }
        paths.kill(&name).map_err(|error| error.to_string())?;
        drop(lock);
        return Ok(ExitCode::SUCCESS);
    }

    if mode == "new" && !detached {
        client::validate_terminal().map_err(|error| error.to_string())?;
    }
    let cancellation = if mode == "new" {
        Some(remote::Cancellation::install().map_err(|error| error.to_string())?)
    } else {
        None
    };
    prepare_session(&mode, &name, &paths, cwd.as_deref(), &command, None, cancellation.as_ref())
        .map_err(|error| error.report(&mode, &name, None))?;
    if detached {
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(cancellation) = cancellation {
        let result = client::attach_socket_cancellable(
            &paths.socket_path(&name),
            &name,
            config.expect("non-kill commands load config"),
            &cancellation,
        );
        return match result {
            Err(_) if cancellation.is_interrupted() => Ok(ExitCode::SUCCESS),
            result => result.map(|()| ExitCode::SUCCESS)
                .map_err(|error| PrepareFailure::uncertain(error.to_string()).report(&mode, &name, None)),
        };
    }
    client::attach(
        &paths,
        &name,
        config.expect("non-kill commands load config"),
    )
    .map(|()| ExitCode::SUCCESS)
    .map_err(|error| PrepareFailure::uncertain(error.to_string()).report(&mode, &name, None))
}

fn run_control(paths: &SessionPaths, name: &str, command: &[OsString]) -> Result<String, String> {
    let output = match control::parse_action(command)? {
        control::Action::Status { json } => {
            let status = control::status(paths, name)?;
            if json {
                format!("{}\n", serde_json::to_string(&status)
                    .map_err(|error| format!("could not encode status: {error}"))?)
            } else {
                status.text()?
            }
        }
        control::Action::NewBuffer(args) => format!("{}\n", control::new_buffer(paths, name, &args)?),
        control::Action::ShowBuffer(args) => { control::show_buffer(paths, name, &args)?; String::new() }
        control::Action::RenameBuffer(args) => { control::rename_buffer(paths, name, &args)?; String::new() }
        control::Action::MoveBuffer(args) => { control::move_buffer(paths, name, &args)?; String::new() }
        control::Action::SplitVertical(args) => {
            format!("{}\n", control::split_window(paths, name, "split-vertical", &args)?)
        }
        control::Action::SplitHorizontal(args) => {
            format!("{}\n", control::split_window(paths, name, "split-horizontal", &args)?)
        }
        control::Action::FocusWindow(args) => { control::focus_window(paths, name, &args)?; String::new() }
        control::Action::MoveWindow(args) => { control::move_window(paths, name, &args)?; String::new() }
        control::Action::ResizeWindow(args) => { control::resize_window(paths, name, &args)?; String::new() }
        control::Action::EqualizeWindows => { control::equalize_windows(paths, name)?; String::new() }
        control::Action::CloseWindow(args) => { control::close_window(paths, name, &args)?; String::new() }
        control::Action::CloseBuffer(args) => { control::close_buffer(paths, name, &args)?; String::new() }
    };
    Ok(output)
}

fn parse_prepare_args(
    args: &[OsString],
) -> Result<
    (
        String,
        String,
        Option<PathBuf>,
        Vec<OsString>,
        Option<OsString>,
    ),
    String,
> {
    let mut args = args.to_vec();
    let mut term = None;
    let mut index = 2;
    while index < args.len() && args[index] != "--" {
        match args[index].to_str() {
            Some("--term") => {
                if term.is_some() || index + 1 == args.len() {
                    return Err("invalid remote prepare TERM".into());
                }
                term = Some(args.remove(index + 1));
                args.remove(index);
            }
            Some("--cwd") => index += 2,
            _ => index += 1,
        }
    }
    let (mode, name, remote, cwd, command, detached) = parse_args(&args)?;
    if remote.is_some() || detached || !matches!(mode.as_str(), "new" | "attach") {
        return Err("invalid remote prepare operation".into());
    }
    Ok((
        mode,
        name.expect("session commands require a name"),
        cwd,
        command,
        term,
    ))
}

fn prepare_session(
    mode: &str,
    name: &str,
    paths: &SessionPaths,
    cwd: Option<&std::path::Path>,
    command: &[OsString],
    term: Option<&std::ffi::OsStr>,
    cancellation: Option<&remote::Cancellation>,
) -> Result<PathBuf, PrepareFailure> {
    let lock = match cancellation {
        Some(cancellation) => paths.lock_cancellable(name, || cancellation.is_interrupted()),
        None => paths.lock(name),
    };
    let _lock = lock.map_err(|error| {
        if cancellation.is_some_and(remote::Cancellation::is_interrupted) {
            "interrupted".to_owned()
        } else {
            error.to_string()
        }
    })?;
    if cancellation.is_some_and(remote::Cancellation::is_interrupted) {
        return Err(PrepareFailure::definite("interrupted"));
    }
    let existing = paths.probe(name).map_err(|error| error.to_string())?;
    if session_creation_needed(mode, name, existing)? {
        paths
            .remove_stale(name)
            .map_err(|error| error.to_string())?;
        start_server(name, paths, cwd, command, term, cancellation)?;
    }
    Ok(paths.socket_path(name))
}

fn session_creation_needed(mode: &str, name: &str, existing: bool) -> Result<bool, String> {
    match mode {
        "new" if existing => Err(format!("session already exists: {name}")),
        "attach" if !existing => Err(format!("session does not exist: {name}")),
        "new" if !existing => Ok(true),
        "new" | "attach" => Ok(false),
        _ => Err("invalid remote prepare operation".into()),
    }
}

fn parse_args(
    args: &[OsString],
) -> Result<
    (
        String,
        Option<String>,
        Option<String>,
        Option<PathBuf>,
        Vec<OsString>,
        bool,
    ),
    String,
> {
    let usage = || format!("invalid arguments\n{USAGE}");
    let Some(mode) = args.first().and_then(|arg| arg.to_str()) else {
        return Err(usage());
    };

    if mode == "ls" {
        if args.len() > 2 {
            return Err(usage());
        }
        let remote = args
            .get(1)
            .map(|arg| arg.to_str().ok_or_else(usage))
            .transpose()?
            .and_then(|host| (!matches!(host, "local" | "localhost")).then(|| host.to_owned()));
        if let Some(target) = remote.as_deref() {
            validate_remote_target(target)?;
        }
        return Ok(("ls".into(), None, remote, None, Vec::new(), false));
    }
    if !matches!(mode, "new" | "attach" | "kill" | "ctl") || args.len() < 2 {
        return Err(usage());
    }

    let Some(destination) = args[1].to_str() else {
        return Err("session destination must be valid UTF-8".into());
    };
    let (name, remote) = parse_destination(destination)?;

    let mut index = 2;
    let mut cwd = None;
    let mut command = Vec::new();
    let mut detached = false;
    match mode {
        "new" => {
            while let Some(arg) = args.get(index) {
                if arg == "--cwd" && cwd.is_none() {
                    cwd = Some(PathBuf::from(args.get(index + 1).ok_or_else(usage)?));
                    index += 2;
                } else if arg == "--detached" && !detached {
                    detached = true;
                    index += 1;
                } else {
                    break;
                }
            }
            if index < args.len() {
                if args[index] != "--" || index + 1 == args.len() {
                    return Err(usage());
                }
                command.extend_from_slice(&args[index + 1..]);
            }
        }
        "ctl" => {
            control::parse_action(&args[index..]).map_err(|error| format!("{error}\n{USAGE}"))?;
            command.extend_from_slice(&args[index..]);
        }
        _ if index != args.len() => return Err(usage()),
        _ => {}
    }

    Ok((mode.into(), Some(name), remote, cwd, command, detached))
}

fn parse_destination(destination: &str) -> Result<(String, Option<String>), String> {
    if !destination.contains(':') {
        validate_name(destination)?;
        return Ok((destination.into(), None));
    }

    let invalid = || format!("invalid remote destination: {destination:?}");
    let (target, name) = destination.split_once(':').ok_or_else(invalid)?;
    if name.contains(':') {
        return Err(invalid());
    }
    validate_name(name).map_err(|_| invalid())?;

    validate_remote_target(target).map_err(|_| invalid())?;
    Ok((name.into(), Some(target.into())))
}
fn validate_remote_target(target: &str) -> Result<(), String> {
    let (user, host) = match target.split_once('@') {
        Some((user, host)) if !user.is_empty() => (Some(user), host),
        Some(_) => return Err(format!("invalid remote target: {target:?}")),
        None => (None, target),
    };
    if target.matches('@').count() > 1 {
        return Err(format!("invalid remote target: {target:?}"));
    }
    if let Some(user) = user {
        validate_remote_part(user, "user")?;
    }
    validate_remote_part(host, "host")
}

fn validate_remote_part(value: &str, kind: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || matches!(character, '/' | ':' | '@')
        })
    {
        return Err(format!("invalid remote {kind}: {value:?}"));
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains(':')
        || name.contains('@')
        || name.chars().any(char::is_control)
        || name.len() > 60
    {
        return Err(format!("invalid session name: {name:?}"));
    }
    Ok(())
}

fn start_server(
    name: &str,
    paths: &SessionPaths,
    cwd: Option<&std::path::Path>,
    command: &[OsString],
    term: Option<&std::ffi::OsStr>,
    cancellation: Option<&remote::Cancellation>,
) -> Result<(), PrepareFailure> {
    if let Some(cwd) = cwd {
        let metadata = std::fs::metadata(cwd)
            .map_err(|error| format!("invalid working directory {}: {error}", cwd.display()))?;
        if !metadata.is_dir() {
            return Err(format!(
                "working directory is not a directory: {}",
                cwd.display()
            ).into());
        }
    }

    let (cols, rows) = client::terminal_size();
    let mut server = Command::new(env::current_exe().map_err(|error| error.to_string())?);
    server
        .arg("__serve")
        .arg(name)
        .arg(paths.socket_path(name))
        .arg(rows.to_string())
        .arg(cols.to_string());
    if let Some(term) = term {
        server.env("TERM", term);
    }
    if let Some(cwd) = cwd {
        server.arg("--cwd").arg(cwd);
    }
    server.arg("--");
    if command.is_empty() {
        let shell = env::var_os("SHELL").unwrap_or_else(|| OsString::from("/bin/sh"));
        server.arg(shell).arg("-i");
    } else {
        server.args(command);
    }

    use std::os::unix::process::CommandExt;
    let stderr = if let Some(path) = env::var_os("RMUX_DEBUG_LOG") {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| format!("could not open RMUX_DEBUG_LOG: {error}"))?;
        server.env("RUST_BACKTRACE", "1");
        Stdio::from(file)
    } else {
        Stdio::null()
    };
    server
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    if cancellation.is_some_and(remote::Cancellation::is_interrupted) {
        return Err(PrepareFailure::definite("interrupted"));
    }
    let _child_reaping = server::ChildReapGuard::new()
        .map_err(|error| format!("could not retain session server identity: {error}"))?;
    let mut child = server
        .spawn()
        .map_err(|error| format!("could not create session: {error}"))?;
    let mut report = server::StartupReport::new(
        child.stdout.take().expect("server stdout was configured as a pipe"),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Err(error) = report.read() {
            return Err(cleanup_failed_start(&mut child, &mut report, error.to_string()));
        }
        if let Some(error) = report.failure().map(str::to_owned) {
            return Err(cleanup_failed_start(
                &mut child, &mut report,
                format!("session server failed before becoming ready: {error}"),
            ));
        }
        let ready = match paths.probe(name) {
            Ok(ready) => ready,
            Err(error) => return Err(cleanup_failed_start(&mut child, &mut report, error.to_string())),
        };
        if ready {
            if cancellation.is_some_and(remote::Cancellation::is_interrupted) {
                return Err(PrepareFailure::uncertain("interrupted"));
            }
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(PrepareFailure::uncertain(format!(
                    "session server exited with {status} before becoming ready; \
                     startup cleanup could not be verified and session processes may remain"
                )));
            }
            Ok(None) => {}
            Err(error) => return Err(cleanup_failed_start(&mut child, &mut report, error.to_string())),
        }
        if Instant::now() >= deadline {
            return Err(cleanup_failed_start(
                &mut child, &mut report, "timed out waiting for session server",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn cleanup_failed_start(
    child: &mut std::process::Child,
    report: &mut server::StartupReport,
    error: impl Into<String>,
) -> PrepareFailure {
    let error = error.into();
    // A previous orphaned server can still publish its PID record. Leave the
    // record in place rather than racing that publication with an unlink;
    // the next startup removes stale records under the name lock.
    let cleanup = server::terminate_starting_server(child, report);
    match cleanup {
        Ok(()) if report.spawned() => PrepareFailure::uncertain(format!(
            "{error}; startup cleanup cannot guarantee termination of all descendants; some processes may remain"
        )),
        Ok(()) => PrepareFailure::uncertain(error),
        Err(cleanup) => PrepareFailure::uncertain(format!(
            "{error}; startup cleanup failed: {cleanup}; session processes may remain"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{Response, parse_args, parse_prepare_args, session_creation_needed, validate_name};
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn uncertain_remote_creation_advice_targets_the_exact_ssh_session() {
        for (host, name) in [
            ("localhost", "work"),
            ("local", "work"),
            ("user@example.com", "work"),
            ("host'$(false)", "name with 'quotes'"),
        ] {
            let report = super::PrepareFailure::uncertain("connection lost")
                .report("new", name, Some(host));
            let command = report.split('`').nth(1).expect("recovery command");
            let script = format!("rmux() {{ printf '%s\\0' \"$@\"; }}; {command}");
            let output = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success());
            let args = output.stdout.split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| OsString::from(std::str::from_utf8(arg).unwrap()))
                .collect::<Vec<_>>();
            let (mode, parsed_name, target, _, action, _) = parse_args(&args).unwrap();
            assert_eq!(mode, "ctl");
            assert_eq!(parsed_name.as_deref(), Some(name));
            assert_eq!(target.as_deref(), Some(host));
            assert_eq!(action, [OsString::from("status")]);
        }
    }

    #[test]
    fn creation_advice_is_only_given_for_uncertain_creation() {
        assert_eq!(
            super::PrepareFailure::uncertain("lost").report("new", "work", None),
            "lost; session \"work\" may exist; check with `rmux ls`"
        );
        assert_eq!(super::PrepareFailure::definite("lost").report("new", "work", Some("host")), "lost");
        assert_eq!(super::PrepareFailure::uncertain("lost").report("attach", "work", Some("host")), "lost");
    }

    #[test]
    fn remote_prepare_accepts_new_and_preserves_cwd_command_and_term() {
        let args = [
            "new",
            "work",
            "--term",
            "xterm-256color",
            "--cwd",
            "/tmp/project",
            "--",
            "sh",
            "-c",
            "echo --term",
        ]
        .map(OsString::from);
        let (parsed_mode, name, cwd, command, term) = parse_prepare_args(&args).unwrap();
        assert_eq!(parsed_mode, "new");
        assert_eq!(name, "work");
        assert_eq!(cwd, Some(PathBuf::from("/tmp/project")));
        assert_eq!(command, ["sh", "-c", "echo --term"].map(OsString::from));
        assert_eq!(term, Some(OsString::from("xterm-256color")));

        let args = ["attach", "work"].map(OsString::from);
        let (mode, name, cwd, command, term) = parse_prepare_args(&args).unwrap();
        assert_eq!(mode, "attach");
        assert_eq!(name, "work");
        assert!(cwd.is_none());
        assert!(command.is_empty());
        assert!(term.is_none());
    }

    #[test]
    fn remote_prepare_does_not_parse_cwd_operand_as_term_option() {
        let args =
            ["new", "work", "--term", "xterm-256color", "--cwd", "--term"].map(OsString::from);
        let (_, _, cwd, _, term) = parse_prepare_args(&args).unwrap();
        assert_eq!(cwd, Some(PathBuf::from("--term")));
        assert_eq!(term, Some(OsString::from("xterm-256color")));
    }

    #[test]
    fn remote_prepare_rejects_remote_destinations_and_non_session_operations() {
        for args in [
            vec!["attach", "host:work"],
            vec!["kill", "work"],
            vec!["ls"],
            vec!["up", "work"],
            vec!["new", "work", "--detached"],
        ] {
            let args = args.into_iter().map(OsString::from).collect::<Vec<_>>();
            assert!(parse_prepare_args(&args).is_err());
        }
    }
    #[test]
    fn remote_prepare_preserves_new_and_attach_state_semantics() {
        assert!(session_creation_needed("new", "work", false).unwrap());
        assert!(!session_creation_needed("attach", "work", true).unwrap());
        assert_eq!(
            session_creation_needed("new", "work", true).unwrap_err(),
            "session already exists: work"
        );
        assert_eq!(
            session_creation_needed("attach", "work", false).unwrap_err(),
            "session does not exist: work"
        );
    }

    #[test]
    fn up_is_rejected_for_local_and_remote_sessions() {
        for destination in ["work", "host:work"] {
            let args = ["up", destination].map(OsString::from);
            assert!(parse_args(&args).is_err());
        }
        assert!(session_creation_needed("up", "work", false).is_err());
        assert!(session_creation_needed("up", "work", true).is_err());
    }

    #[test]
    fn parses_session_creation_and_preserves_command_arguments() {
        let args = [
            "new",
            "work",
            "--cwd",
            "/tmp/project",
            "--",
            "sh",
            "-c",
            "echo hello",
        ]
        .map(OsString::from);
        let (mode, name, remote, cwd, command, detached) = parse_args(&args).unwrap();
        assert_eq!(mode, "new");
        assert_eq!(name.as_deref(), Some("work"));
        assert_eq!(remote, None);
        assert_eq!(cwd.unwrap(), PathBuf::from("/tmp/project"));
        assert_eq!(command, ["sh", "-c", "echo hello"].map(OsString::from));
        assert!(!detached);
    }

    #[test]
    fn parses_detached_creation_options_in_either_order() {
        let args = ["new", "work", "--detached"].map(OsString::from);
        let (_, _, _, cwd, command, detached) = parse_args(&args).unwrap();
        assert!(detached);
        assert!(cwd.is_none());
        assert!(command.is_empty());

        for options in [
            ["--detached", "--cwd", "/tmp/work dir"],
            ["--cwd", "/tmp/work dir", "--detached"],
        ] {
            let args = ["new", "work"]
                .into_iter()
                .chain(options)
                .chain(["--", "program", "--detached", "--cwd", "two words", "--"])
                .map(OsString::from)
                .collect::<Vec<_>>();
            let (_, _, _, cwd, command, detached) = parse_args(&args).unwrap();
            assert!(detached);
            assert_eq!(cwd, Some(PathBuf::from("/tmp/work dir")));
            assert_eq!(
                command,
                ["program", "--detached", "--cwd", "two words", "--"].map(OsString::from)
            );
        }
    }

    #[test]
    fn detached_options_do_not_consume_command_arguments_or_cwd_operand() {
        use std::os::unix::ffi::OsStringExt;

        let mut args = ["new", "work", "--cwd", "--detached", "--", "program", "--detached"]
            .map(OsString::from)
            .to_vec();
        args.push(OsString::from_vec(vec![0xff, b'x']));
        let (_, _, _, cwd, command, detached) = parse_args(&args).unwrap();
        assert!(!detached);
        assert_eq!(cwd, Some(PathBuf::from("--detached")));
        assert_eq!(command, args[5..]);
    }

    #[test]
    fn rejects_invalid_detached_options() {
        for args in [
            vec!["new", "work", "--detached", "--detached"],
            vec!["new", "work", "--cwd", "/tmp", "--cwd", "/tmp"],
            vec!["new", "work", "--detached", "--cwd"],
            vec!["new", "work", "--detached", "--"],
            vec!["new", "work", "--detached", "--unknown"],
            vec!["attach", "work", "--detached"],
            vec!["kill", "work", "--detached"],
            vec!["ls", "local", "--detached"],
        ] {
            let parsed = args.iter().map(OsString::from).collect::<Vec<_>>();
            assert!(parse_args(&parsed).is_err(), "accepted {args:?}");
        }
    }

    #[test]
    fn parses_remote_session_destinations() {
        for (destination, expected_target) in
            [("host:work", "host"), ("user@host:work", "user@host")]
        {
            let args = ["attach", destination].map(OsString::from);
            let (mode, name, remote, cwd, command, detached) = parse_args(&args).unwrap();
            assert_eq!(mode, "attach");
            assert_eq!(name.as_deref(), Some("work"));
            assert_eq!(remote.as_deref(), Some(expected_target));
            assert!(cwd.is_none());
            assert!(command.is_empty());
            assert!(!detached);
        }
    }

    #[test]
    fn parses_local_and_remote_ls_targets() {
        for target in ["local", "localhost"] {
            let args = ["ls", target].map(OsString::from);
            assert_eq!(parse_args(&args).unwrap().2, None);
        }
        for target in ["host", "user@host"] {
            let args = ["ls", target].map(OsString::from);
            assert_eq!(parse_args(&args).unwrap().2.as_deref(), Some(target));
        }
    }

    #[test]
    fn rejects_malformed_and_option_like_remote_destinations() {
        for destination in [
            ":work",
            "host:",
            "user@@host:work",
            "user@:work",
            "-oProxyCommand=bad:work",
            "user@-host:work",
            "host:bad:name",
            "host:bad@name",
        ] {
            let args = ["attach", destination].map(OsString::from);
            assert!(parse_args(&args).is_err(), "accepted {destination:?}");
        }
    }

    #[test]
    fn rejects_unsafe_session_names() {
        for name in [
            "",
            ".",
            "..",
            "../bad",
            "bad:name",
            "bad@host",
            "bad\nname",
            "bad\u{1b}name",
        ] {
            assert!(validate_name(name).is_err(), "accepted {name:?}");
        }
    }
    #[test]
    fn older_server_responses_default_to_no_optional_capabilities() {
        let response: Response = serde_json::from_str(r#"{"ok":true,"name":"old"}"#).unwrap();
        assert!(!response.supports_resize_step);
        assert!(!response.supports_vim_protocol);
    }
}
