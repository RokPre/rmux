mod client;
mod config;
mod input;
mod layout;
mod render;
mod runtime;
mod server;
mod vim;
mod vim_control;

use config::Config;
use runtime::SessionPaths;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
const USAGE: &str = "usage: rmux {new|up} NAME [--cwd DIRECTORY] [-- COMMAND [ARG...]] | rmux {attach|kill} NAME | rmux ls";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Request {
    pub op: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub cols: u16,
    #[serde(default = "default_resize_step")]
    pub resize_step: u8,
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
}

fn main() {
    if let Err(error) = run(env::args_os().skip(1).collect()) {
        debug_log(format_args!("process error: {error}"));
        eprintln!("rmux: {error}");
        std::process::exit(1);
    }
}

fn run(args: Vec<OsString>) -> Result<(), String> {
    if args.first().is_some_and(|arg| arg == "__serve") {
        return server::run_server(&args[1..]).map_err(|error| error.to_string());
    }

    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return Ok(());
    }

    if args.len() == 1 && (args[0] == "--version" || args[0] == "-v") {
        println!("rmux {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let (mode, name, remote, cwd, command) = parse_args(&args)?;
    if let Some(target) = remote {
        return Err(format!("remote sessions are not implemented: {target}"));
    }
    let paths = SessionPaths::new().map_err(|error| error.to_string())?;

    if mode == "ls" {
        for name in paths.live_sessions().map_err(|error| error.to_string())? {
            println!("{name}");
        }
        return Ok(());
    }

    let config = if mode == "kill" {
        None
    } else {
        Some(Config::load()?)
    };

    let name = name.expect("session commands require a name");
    let lock = paths.lock(&name).map_err(|error| error.to_string())?;
    let existing = paths.probe(&name).map_err(|error| error.to_string())?;

    match mode.as_str() {
        "new" if existing => return Err(format!("session already exists: {name}")),
        "attach" if !existing => return Err(format!("session does not exist: {name}")),
        "kill" if !existing => {
            return Err(format!(
                "session does not exist or cannot be reached: {name}"
            ));
        }
        "new" | "up" if !existing => {
            paths
                .remove_stale(&name)
                .map_err(|error| error.to_string())?;
            start_server(&name, &paths, cwd.as_deref(), &command)?;
        }
        _ => {}
    }

    if mode == "kill" {
        paths.kill(&name).map_err(|error| error.to_string())?;
        drop(lock);
        return Ok(());
    }

    drop(lock);
    client::attach(
        &paths,
        &name,
        config.expect("non-kill commands load config"),
    )
    .map_err(|error| error.to_string())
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
        return Ok(("ls".into(), None, remote, None, Vec::new()));
    }
    if !matches!(mode, "new" | "up" | "attach" | "kill") || args.len() < 2 {
        return Err(usage());
    }

    let Some(destination) = args[1].to_str() else {
        return Err("session destination must be valid UTF-8".into());
    };
    let (name, remote) = parse_destination(destination)?;

    let mut index = 2;
    let mut cwd = None;
    let mut command = Vec::new();
    match mode {
        "new" | "up" => {
            if args.get(index).is_some_and(|arg| arg == "--cwd") {
                cwd = Some(PathBuf::from(args.get(index + 1).ok_or_else(usage)?));
                index += 2;
            }
            if index < args.len() {
                if args[index] != "--" || index + 1 == args.len() {
                    return Err(usage());
                }
                command.extend_from_slice(&args[index + 1..]);
            }
        }
        _ if index != args.len() => return Err(usage()),
        _ => {}
    }

    Ok((mode.into(), Some(name), remote, cwd, command))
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
) -> Result<(), String> {
    if let Some(cwd) = cwd {
        let metadata = std::fs::metadata(cwd)
            .map_err(|error| format!("invalid working directory {}: {error}", cwd.display()))?;
        if !metadata.is_dir() {
            return Err(format!(
                "working directory is not a directory: {}",
                cwd.display()
            ));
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    let mut child = server
        .spawn()
        .map_err(|error| format!("could not create session: {error}"))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if paths.probe(name).map_err(|error| error.to_string())? {
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Err(format!(
                "could not create session: server exited with {status}"
            ));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("timed out waiting for session server".into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::{Response, parse_args, run, validate_name};
    use std::ffi::OsString;
    use std::path::PathBuf;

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
        let (mode, name, remote, cwd, command) = parse_args(&args).unwrap();
        assert_eq!(mode, "new");
        assert_eq!(name.as_deref(), Some("work"));
        assert_eq!(remote, None);
        assert_eq!(cwd.unwrap(), PathBuf::from("/tmp/project"));
        assert_eq!(command, ["sh", "-c", "echo hello"].map(OsString::from));
    }

    #[test]
    fn parses_remote_session_destinations() {
        for (destination, expected_target) in
            [("host:work", "host"), ("user@host:work", "user@host")]
        {
            let args = ["attach", destination].map(OsString::from);
            let (mode, name, remote, cwd, command) = parse_args(&args).unwrap();
            assert_eq!(mode, "attach");
            assert_eq!(name.as_deref(), Some("work"));
            assert_eq!(remote.as_deref(), Some(expected_target));
            assert!(cwd.is_none());
            assert!(command.is_empty());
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
    fn remote_operations_fail_closed_before_local_session_access() {
        let args = ["attach", "host:work"].map(OsString::from);
        let error = run(args.into()).unwrap_err();
        assert!(error.contains("remote sessions are not implemented"));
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
