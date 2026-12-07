use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileTypeExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const PREPARE_SUCCESS_V1: &[u8] = b"rmux-prepare-v1 ok ";

pub(crate) fn operation_argv(mode: &str, name: Option<&str>) -> Result<Vec<OsString>, String> {
    match mode {
        "ls" => Ok(vec![OsString::from("rmux"), OsString::from("ls")]),
        "kill" => Ok(vec![
            OsString::from("rmux"),
            OsString::from("kill"),
            OsString::from(name.ok_or_else(|| "kill requires a name".to_owned())?),
        ]),
        _ => Err(format!("remote {mode} is not implemented")),
    }
}

pub(crate) fn prepare_argv(
    mode: &str,
    name: &str,
    cwd: Option<&std::path::Path>,
    command: &[OsString],
    term: Option<&OsStr>,
) -> Result<Vec<OsString>, String> {
    if !matches!(mode, "new" | "attach") {
        return Err(format!("remote {mode} is not implemented"));
    }
    let mut argv = vec!["rmux".into(), "__prepare_v1".into(), mode.into(), name.into()];
    if let Some(term) = term.filter(|term| !term.is_empty()) {
        argv.push("--term".into());
        argv.push(term.to_owned());
    }
    if let Some(cwd) = cwd {
        argv.push("--cwd".into());
        argv.push(cwd.as_os_str().to_owned());
    }
    if !command.is_empty() {
        argv.push("--".into());
        argv.extend_from_slice(command);
    }
    Ok(argv)
}

/// Signal state shared by setup and the attached client.

pub(crate) struct Cancellation {
    interrupted: Arc<AtomicBool>,
}

impl Cancellation {
    pub(crate) fn install() -> std::io::Result<Self> {
        let interrupted = Arc::new(AtomicBool::new(false));
        for signal in [
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
            signal_hook::consts::SIGINT,
        ] {
            signal_hook::flag::register(signal, Arc::clone(&interrupted))?;
        }
        Ok(Self { interrupted })
    }

    pub(crate) fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    fn check(&self) -> Result<(), String> {
        if self.is_interrupted() {
            Err("interrupted".into())
        } else {
            Ok(())
        }
    }
}

pub(crate) fn run_cancelled(
    command: &mut Command,
    cancellation: &Cancellation,
) -> Result<ExitStatus, String> {
    cancellation.check()?;
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    wait_child(&mut child, cancellation)
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn terminate_master(child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_)) | Err(_) => return,
        Ok(None) => {}
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let graceful_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < graceful_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    }
    let _ = child.kill();
    let forced_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < forced_deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn wait_child(child: &mut Child, cancellation: &Cancellation) -> Result<ExitStatus, String> {
    loop {
        if cancellation.is_interrupted() {
            terminate_child(child);
            return Err("interrupted".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                terminate_child(child);
                return Err(format!("could not wait for ssh process: {error}"));
            }
        }
    }
}

fn bounded_status(command: &mut Command, limit: Duration) {
    let Ok(mut child) = command.spawn() else {
        return;
    };
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    terminate_child(&mut child);
}

fn cancelled_output(command: &mut Command, cancellation: &Cancellation) -> Result<Output, crate::PrepareFailure> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| crate::PrepareFailure::definite(format!("could not run remote prepare: {error}")))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::BufReader::new(stdout), &mut bytes);
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::BufReader::new(stderr), &mut bytes);
        bytes
    });
    let status = wait_child(&mut child, cancellation)
        .map_err(|error| crate::PrepareFailure::uncertain(format!("could not run remote prepare: {error}")))?;
    Ok(Output {
        status,
        stdout: stdout_reader.join().unwrap_or_default(),
        stderr: stderr_reader.join().unwrap_or_default(),
    })
}

#[derive(Debug)]
pub(crate) struct ControlError {
    pub(crate) message: String,
    pub(crate) exit_code: u8,
}

impl ControlError {
    fn new(message: String, exit_code: u8) -> Self {
        Self { message, exit_code }
    }
}

fn run_control_command(
    command: &mut Command,
    cancellation: &Cancellation,
    timeout: Duration,
) -> Result<String, ControlError> {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    cancellation.check().map_err(|error|
        ControlError::new(format!("could not send remote control request: {error}"), 1))?;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn()
        .map_err(|error| ControlError::new(format!("could not send remote control request: {error}"), 1))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let deadline = Instant::now() + timeout;
    let unknown = |reason: &str, exit_code: u8| {
        ControlError::new(
            format!("remote control outcome unknown ({reason}); request was not retried"),
            exit_code,
        )
    };
    let mut status = None;
    let mut bytes = Vec::new();
    let mut eof = false;
    let result = loop {
        match child.try_wait() {
            Ok(Some(exit)) => status = Some(exit),
            Ok(None) => {}
            Err(error) => break Err(unknown(&format!("could not wait for ssh: {error}"), 1)),
        }
        let exit_code = status.and_then(|exit: ExitStatus| exit.code())
            .filter(|code| (1..=255).contains(code)).unwrap_or(1) as u8;
        if eof && status.is_some() {
            break Err(unknown("remote reply was lost or incomplete", exit_code));
        }
        if cancellation.is_interrupted() {
            break Err(unknown("interrupted", exit_code));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break Err(unknown("ssh transport timed out", exit_code));
        }
        if eof {
            thread::sleep(remaining.min(Duration::from_millis(20)));
            continue;
        }
        let mut fd = libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let wait_ms = remaining.as_millis().clamp(1, 20) as libc::c_int;
        let ready = unsafe { libc::poll(&mut fd, 1, wait_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err(unknown(&format!("could not read remote reply: {error}"), exit_code));
        }
        if ready == 0 {
            continue;
        }
        let mut chunk = [0; 8192];
        match stdout.read(&mut chunk) {
            Ok(0) => eof = true,
            Ok(count) => {
                let newline = chunk[..count].iter().position(|byte| *byte == b'\n');
                let end = newline.map_or(count, |index| index + 1);
                if bytes.len() + end > 8 * 1024 * 1024 {
                    break Err(unknown("remote reply was too large", exit_code));
                }
                bytes.extend_from_slice(&chunk[..end]);
                if newline.is_none() {
                    if bytes.len() == 8 * 1024 * 1024 {
                        break Err(unknown("remote reply was too large", exit_code));
                    }
                    continue;
                }
                let reply: crate::control::RemoteControlReply = match serde_json::from_slice(&bytes) {
                    Ok(reply) => reply,
                    Err(error) => break Err(unknown(&format!("invalid remote reply: {error}"), exit_code)),
                };
                if reply.protocol != 1 {
                    break Err(unknown("unsupported remote reply protocol", exit_code));
                }
                break match (reply.output, reply.error) {
                    (Some(output), None) => Ok(output),
                    (None, Some(error)) => Err(ControlError::new(error, 1)),
                    _ => Err(unknown("invalid remote reply", exit_code)),
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(unknown(&format!("could not read remote reply: {error}"), exit_code)),
        }
    };
    terminate_child(&mut child);
    result
}

/// One authenticated OpenSSH control connection, private to this invocation.
pub(crate) struct RemoteSsh {
    target: String,
    socket: PathBuf,
    directory: PathBuf,
    master: Child,
}

pub(crate) struct RemoteForward {
    target: String,
    master_socket: PathBuf,
    local_path: PathBuf,
    remote_path: PathBuf,
    local_directory: PathBuf,
}

impl RemoteForward {
    pub(crate) fn local_path(&self) -> &std::path::Path {
        &self.local_path
    }
}

impl Drop for RemoteForward {
    fn drop(&mut self) {
        if let Ok(spec) = forward_spec(&self.local_path, &self.remote_path) {
            let mut cancel = control_forward_command(
                &self.target,
                &self.master_socket,
                "cancel",
                &spec,
                &self.local_path,
                &self.remote_path,
            );
            cancel
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            bounded_status(&mut cancel, Duration::from_millis(500));
        }
        let _ = fs::remove_dir_all(&self.local_directory);
    }
}

impl RemoteSsh {
    pub(crate) fn connect(target: &str, cancellation: &Cancellation) -> Result<Self, String> {
        cancellation.check()?;
        let (directory, socket) = private_control_socket()?;
        let master = master_command(target, &socket)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                let _ = fs::remove_dir_all(&directory);
                format!("could not start ssh authentication: {error}")
            })?;
        let mut ssh = Self {
            target: target.to_owned(),
            socket,
            directory,
            master,
        };
        loop {
            cancellation.check()?;
            if ssh.socket.exists() {
                return Ok(ssh);
            }
            if let Some(status) = ssh
                .master
                .try_wait()
                .map_err(|error| format!("could not check ssh authentication: {error}"))?
            {
                return Err(format!("ssh authentication failed ({status})"));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    /// Build a remote command that reuses the authenticated connection.
    pub(crate) fn command(&self, remote_argv: &[OsString]) -> Result<Command, String> {
        remote_command(&self.target, &self.socket, remote_argv)
    }
    pub(crate) fn run(
        &self,
        remote_argv: &[OsString],
        cancellation: &Cancellation,
    ) -> Result<ExitStatus, String> {
        run_cancelled(&mut self.command(remote_argv)?, cancellation)
            .map_err(|error| format!("could not run ssh command: {error}"))
    }

    pub(crate) fn run_control(
        &self,
        remote_argv: &[OsString],
        cancellation: &Cancellation,
    ) -> Result<String, ControlError> {
        let mut command = self.command(remote_argv)
            .map_err(|error| ControlError::new(format!("could not send remote control request: {error}"), 1))?;
        run_control_command(&mut command, cancellation, Duration::from_secs(10))
    }

    pub(crate) fn prepare_session(
        &self,
        mode: &str,
        name: &str,
        cwd: Option<&std::path::Path>,
        command: &[OsString],
        cancellation: &Cancellation,
    ) -> Result<PathBuf, crate::PrepareFailure> {
        cancellation.check()?;
        let term = std::env::var_os("TERM").filter(|term| !term.is_empty());
        let argv = prepare_argv(mode, name, cwd, command, term.as_deref())?;
        let output = cancelled_output(&mut self.command(&argv)?, cancellation)?;
        parse_prepare_reply(&output)
    }

    pub(crate) fn forward(
        &self,
        remote_path: &std::path::Path,
        cancellation: &Cancellation,
    ) -> Result<RemoteForward, String> {
        cancellation.check()?;
        let (local_directory, local_path) = private_forward_socket()?;
        let spec = match forward_spec(&local_path, remote_path) {
            Ok(spec) => spec,
            Err(error) => {
                let _ = fs::remove_dir_all(&local_directory);
                return Err(error);
            }
        };
        let forward = RemoteForward {
            target: self.target.clone(),
            master_socket: self.socket.clone(),
            local_path,
            local_directory,
            remote_path: remote_path.to_owned(),
        };
        let mut request = control_forward_command(
            &forward.target,
            &forward.master_socket,
            "forward",
            &spec,
            &forward.local_path,
            &forward.remote_path,
        );
        request
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let status = run_cancelled(&mut request, cancellation)
            .map_err(|error| format!("could not request ssh socket forwarding: {error}"))?;
        if !status.success() {
            return Err(format!("ssh socket forwarding failed ({status})"));
        }
        let ready_by = Instant::now() + Duration::from_secs(5);
        loop {
            cancellation.check()?;
            if fs::symlink_metadata(&forward.local_path)
                .is_ok_and(|metadata| metadata.file_type().is_socket())
            {
                return Ok(forward);
            }
            if Instant::now() >= ready_by {
                return Err("ssh forwarding socket did not become ready".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
fn master_command(target: &str, socket: &std::path::Path) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-M")
        .arg("-N")
        .arg("-S")
        .arg(socket)
        .arg("-o")
        .arg("ForkAfterAuthentication=no")
        .arg("-o")
        .arg("ControlPersist=no")
        .arg("-o")
        .arg("ClearAllForwardings=yes")
        .arg("--")
        .arg(target);
    ssh
}

fn remote_command(
    target: &str,
    socket: &std::path::Path,
    remote_argv: &[OsString],
) -> Result<Command, String> {
    let remote_command = encode_shell_command(remote_argv)?;
    let mut ssh = Command::new("ssh");
    ssh.arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ProxyCommand=false")
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ForkAfterAuthentication=no")
        .arg("-o")
        .arg("ClearAllForwardings=yes")
        .arg("-T")
        .arg("-S")
        .arg(socket)
        .arg("--")
        .arg(target)
        .arg(remote_command);
    Ok(ssh)
}

fn control_exit_command(target: &str, socket: &std::path::Path) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ForkAfterAuthentication=no")
        .arg("-S")
        .arg(socket)
        .arg("-O")
        .arg("exit")
        .arg("--")
        .arg(target);
    ssh
}

fn private_forward_socket() -> Result<(PathBuf, PathBuf), String> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let root = PathBuf::from("/tmp");
    for _ in 0..100 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = root.join(format!("rmux-forward-{}-{id}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => return Ok((directory.clone(), directory.join("s"))),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("could not create forwarding directory: {error}")),
        }
    }
    Err("could not allocate a unique forwarding directory".into())
}

fn forward_spec(local: &std::path::Path, remote: &std::path::Path) -> Result<OsString, String> {
    for path in [local.as_os_str().as_bytes(), remote.as_os_str().as_bytes()] {
        if path.is_empty() || path.iter().any(|byte| matches!(byte, b':' | b'\n' | 0)) {
            return Err(
                "socket path cannot be represented in OpenSSH forwarding syntax (colon, newline, or NUL)"
                    .into(),
            );
        }
    }
    Ok(OsString::from("${RMUX_LOCAL_SOCKET}:${RMUX_REMOTE_SOCKET}"))
}

fn escape_forward_path(path: &std::path::Path) -> OsString {
    let mut escaped = Vec::with_capacity(path.as_os_str().as_bytes().len());
    for &byte in path.as_os_str().as_bytes() {
        escaped.push(byte);
        if byte == b'%' || byte == b'\\' {
            escaped.push(byte);
        }
    }
    OsString::from_vec(escaped)
}

fn control_forward_command(
    target: &str,
    socket: &std::path::Path,
    operation: &str,
    spec: &OsStr,
    local_path: &std::path::Path,
    remote_path: &std::path::Path,
) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-F")
        .arg("/dev/null")
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ProxyCommand=false")
        .arg("-o")
        .arg("ForkAfterAuthentication=no")
        .arg("-S")
        .arg(socket)
        .arg("-O")
        .arg(operation)
        .arg("-L")
        .arg(spec)
        .arg("--")
        .arg(target)
        .env("RMUX_LOCAL_SOCKET", escape_forward_path(local_path))
        .env("RMUX_REMOTE_SOCKET", escape_forward_path(remote_path));
    ssh
}

impl Drop for RemoteSsh {
    fn drop(&mut self) {
        // Stop only this invocation's local OpenSSH master; the remote rmux server persists.
        let mut exit = control_exit_command(&self.target, &self.socket);
        exit.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        bounded_status(&mut exit, Duration::from_millis(500));
        terminate_master(&mut self.master);
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn parse_prepare_reply(output: &Output) -> Result<PathBuf, crate::PrepareFailure> {
    if let Some(reply) = output.stdout.strip_suffix(b"\n") {
        if let Ok(failure) = serde_json::from_slice::<crate::PrepareFailure>(reply) {
            if failure.protocol == 1 {
                return Err(failure);
            }
            return Err(crate::PrepareFailure::uncertain(
                "remote prepare returned an unsupported failure reply",
            ));
        }
    }
    if !output.status.success() {
        return Err(crate::PrepareFailure::uncertain(prepare_failure(output.status, &output.stderr)));
    }
    let reply = output.stdout.strip_prefix(PREPARE_SUCCESS_V1).ok_or_else(|| {
        crate::PrepareFailure::uncertain("remote prepare returned a missing or unsupported success reply")
    })?;
    let path = reply.strip_suffix(b"\n")
        .ok_or_else(|| crate::PrepareFailure::uncertain("remote prepare returned an incomplete socket path"))?;
    if path.is_empty() || path.contains(&b'\n') || path.contains(&0) {
        return Err(crate::PrepareFailure::uncertain("remote prepare returned an invalid socket path"));
    }
    Ok(PathBuf::from(OsString::from_vec(path.to_vec())))
}

fn prepare_failure(status: ExitStatus, stderr: &[u8]) -> String {
    let diagnostic = String::from_utf8_lossy(stderr);
    let diagnostic = diagnostic.trim();
    if diagnostic.is_empty() {
        format!("remote prepare failed ({status})")
    } else {
        format!("remote prepare failed ({status}): {diagnostic}")
    }
}

fn private_control_socket() -> Result<(PathBuf, PathBuf), String> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let root = PathBuf::from("/tmp");
    for _ in 0..100 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let directory = root.join(format!("rmux-ssh-{}-{id}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => return Ok((directory.clone(), directory.join("c"))),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("could not create ssh control directory: {error}")),
        }
    }
    Err("could not allocate a unique ssh control directory".into())
}

fn encode_shell_command(argv: &[OsString]) -> Result<OsString, String> {
    if argv.is_empty() {
        return Err("remote command must not be empty".into());
    }

    let mut encoded = Vec::new();
    for (index, arg) in argv.iter().enumerate() {
        let bytes = arg.as_os_str().as_bytes();
        if bytes.contains(&0) {
            return Err("remote command arguments cannot contain NUL".into());
        }
        if index != 0 {
            encoded.push(b' ');
        }
        encoded.push(b'\'');
        for &byte in bytes {
            if byte == b'\'' {
                encoded.extend_from_slice(b"'\\''");
            } else {
                encoded.push(byte);
            }
        }
        encoded.push(b'\'');
    }
    Ok(OsString::from_vec(encoded))
}

#[cfg(test)]
mod tests {
    use super::{Cancellation, encode_shell_command, operation_argv, run_cancelled};
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn control_transport_requires_framed_acknowledgement_and_classifies_failures() {
        let cancellation = Cancellation { interrupted: Arc::new(AtomicBool::new(false)) };
        let timeout = Duration::from_secs(2);
        let run = |script: &str| {
            super::run_control_command(Command::new("/bin/sh").arg("-c").arg(script),
                                       &cancellation, timeout)
        };
        assert_eq!(run(r#"printf '%s\n' '{"protocol":1,"output":"42\n","error":null}'"#).unwrap(), "42\n");
        assert_eq!(
            run(r#"printf '{"protocol":1,"output":null,"error":"rejected"}\n'"#).unwrap_err().message,
            "rejected"
        );
        for script in [
            "exit 0",
            r#"printf '{"protocol":1,"output":"","error":null}'"#,
            r#"printf '{"protocol":2,"output":"","error":null}\n'"#,
            r#"printf '{"protocol":1,"output":"","error":"bad"}\n'"#,
        ] {
            let error = run(script).unwrap_err().message;
            assert!(error.contains("outcome unknown"), "{error}");
            assert!(error.contains("not retried"), "{error}");
        }
        let mut too_large = Command::new("/bin/true");
        too_large.arg("x".repeat(200_000));
        let error = super::run_control_command(&mut too_large, &cancellation, timeout).unwrap_err().message;
        assert!(error.contains("could not send remote control request"), "{error}");
        assert!(!error.contains("outcome unknown"), "{error}");
    }

    #[test]
    fn control_transport_accepts_complete_reply_before_ssh_exits() {
        let cancellation = Cancellation { interrupted: Arc::new(AtomicBool::new(false)) };
        let start = Instant::now();
        let mut success = Command::new("/bin/sh");
        success.arg("-c").arg(
            r#"printf '{"protocol":1,"output":"%s' "$$"; sleep 0.05; printf '","error":null}\n'; exec /bin/sleep 30"#,
        );
        let pid: libc::pid_t = super::run_control_command(
            &mut success, &cancellation, Duration::from_secs(5),
        ).unwrap().parse().unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "ssh process was not reaped");
        assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));

        let start = Instant::now();
        let mut rejected = Command::new("/bin/sh");
        rejected.arg("-c").arg(
            r#"printf '{"protocol":1,"output":null,"error":"rejected"}\n'; exec /bin/sleep 30"#,
        );
        let error = super::run_control_command(
            &mut rejected, &cancellation, Duration::from_secs(5),
        ).unwrap_err();
        assert_eq!(error.message, "rejected");
        assert!(start.elapsed() < Duration::from_secs(3));

        let mut exited = Command::new("/bin/sh");
        exited.arg("-c").arg(r#"printf '{"protocol":1,"output":"ok","error":null}\n'; exit 255"#);
        assert_eq!(super::run_control_command(
            &mut exited, &cancellation, Duration::from_secs(2),
        ).unwrap(), "ok");
        let mut failed = Command::new("/bin/sh");
        failed.arg("-c").arg("exit 255");
        let error = super::run_control_command(
            &mut failed, &cancellation, Duration::from_secs(2),
        ).unwrap_err();
        assert!(error.message.contains("outcome unknown"));
        assert_eq!(error.exit_code, 255);
    }

    #[test]
    fn control_transport_enforces_reply_limit_before_ssh_exits() {
        let cancellation = Cancellation { interrupted: Arc::new(AtomicBool::new(false)) };
        let script = r#"
import sys, time
prefix = b'{"protocol":1,"output":"'
suffix = b'","error":null}\n'
size = int(sys.argv[1])
sys.stdout.buffer.write(prefix + b'x' * (size - len(prefix) - len(suffix)) + suffix)
sys.stdout.buffer.flush()
time.sleep(30)
"#;
        for size in [8 * 1024 * 1024, 8 * 1024 * 1024 + 1] {
            let mut command = Command::new("python3");
            command.arg("-c").arg(script).arg(size.to_string());
            let result = super::run_control_command(&mut command, &cancellation, Duration::from_secs(8));
            if size == 8 * 1024 * 1024 {
                let output = result.unwrap();
                assert_eq!(output.len(), size - b"{\"protocol\":1,\"output\":\"".len() - b"\",\"error\":null}\n".len());
                assert!(output.bytes().all(|byte| byte == b'x'));
            } else {
                let error = result.unwrap_err().message;
                assert!(error.contains("too large") && error.contains("outcome unknown"), "{error}");
            }
        }

        let mut incomplete = Command::new("/bin/sh");
        incomplete.arg("-c").arg(r#"printf '{"protocol":1,"output":"ok","error":null}'; exec /bin/sleep 30"#);
        let error = super::run_control_command(
            &mut incomplete, &cancellation, Duration::from_millis(100),
        ).unwrap_err().message;
        assert!(error.contains("timed out") && error.contains("outcome unknown"), "{error}");
    }

    #[test]
    fn control_transport_times_out_without_consuming_stdin() {
        let cancellation = Cancellation { interrupted: Arc::new(AtomicBool::new(false)) };
        let mut silent = Command::new("/bin/sleep");
        silent.arg("30");
        let start = Instant::now();
        let error = super::run_control_command(&mut silent, &cancellation, Duration::from_millis(80))
            .unwrap_err().message;
        assert!(error.contains("timed out") && error.contains("outcome unknown"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(2));

        let mut check_stdin = Command::new("/bin/sh");
        check_stdin.arg("-c").arg(
            r#"if read line; then exit 3; else printf '{"protocol":1,"output":"ok","error":null}\n'; fi"#,
        );
        assert_eq!(super::run_control_command(&mut check_stdin, &cancellation, Duration::from_secs(2))
            .unwrap(), "ok");
    }

    #[test]
    fn cancellable_child_wait_terminates_local_process() {
        let interrupted = Arc::new(AtomicBool::new(false));
        let cancellation = Cancellation {
            interrupted: Arc::clone(&interrupted),
        };
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            interrupted.store(true, Ordering::Release);
        });
        let start = Instant::now();
        let result = run_cancelled(Command::new("/bin/sleep").arg("30"), &cancellation);
        signal.join().unwrap();
        assert_eq!(result.unwrap_err(), "interrupted");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn shell_encoding_preserves_argument_boundaries_and_empty_arguments() {
        let args =
            ["rmux", "kill", "", "two words", "a'b; $(touch /tmp/pwned)"].map(OsString::from);
        assert_eq!(
            encode_shell_command(&args).unwrap(),
            "'rmux' 'kill' '' 'two words' 'a'\\''b; $(touch /tmp/pwned)'"
        );
    }

    #[test]
    fn shell_encoding_preserves_arbitrary_unix_bytes() {
        let args = [OsString::from_vec(vec![b'a', 0x80, b'\'', 0xff])];
        assert_eq!(
            encode_shell_command(&args).unwrap().as_encoded_bytes(),
            b"'a\x80'\\''\xff'"
        );
    }

    #[test]
    fn shell_executes_encoded_arguments_without_expansion() {
        let args = vec![
            OsString::from("printf"),
            OsString::from("%s\\0"),
            OsString::from(""),
            OsString::from("two words"),
            OsString::from("a'b; $(printf injected)"),
            OsString::from_vec(vec![0x80, 0xff]),
        ];
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(encode_shell_command(&args).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            b"\0two words\0a'b; $(printf injected)\0\x80\xff\0"
        );
    }

    #[test]
    fn shell_encoding_rejects_nul_and_empty_commands() {
        assert!(encode_shell_command(&[]).is_err());
        assert!(encode_shell_command(&[OsString::from_vec(vec![b'a', 0, b'b'])]).is_err());
    }
    #[test]
    fn prepare_failure_includes_remote_diagnostics() {
        let status = std::process::Command::new("/bin/false").status().unwrap();
        let expected = format!("remote prepare failed ({status}): session already exists");
        assert_eq!(
            super::prepare_failure(status.clone(), b"session already exists\n"),
            expected
        );
        assert!(super::prepare_failure(status, b"").starts_with("remote prepare failed ("));
    }

    #[test]
    fn prepare_reply_preserves_socket_path_bytes() {
        use std::os::unix::process::ExitStatusExt;

        let path = b"/tmp/path \xff\t.sock";
        let mut stdout = super::PREPARE_SUCCESS_V1.to_vec();
        stdout.extend_from_slice(path);
        stdout.push(b'\n');
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout,
            stderr: Vec::new(),
        };
        assert_eq!(
            super::parse_prepare_reply(&output).unwrap(),
            PathBuf::from(OsString::from_vec(path.to_vec()))
        );
    }

    #[test]
    fn remote_list_and_kill_dispatch_to_rmux_commands() {
        assert_eq!(
            operation_argv("ls", None).unwrap(),
            ["rmux", "ls"].map(OsString::from)
        );
        assert_eq!(
            operation_argv("kill", Some("my session")).unwrap(),
            ["rmux", "kill", "my session"].map(OsString::from)
        );
        assert!(operation_argv("attach", Some("work")).is_err());
    }

    #[test]
    fn prepare_arguments_preserve_path_command_and_term_arguments() {
        let command = vec![OsString::from_vec(vec![b'a', 0x80, b'\''])];
        let term = OsStr::new("xterm; $(touch /tmp/not-created)");
        let argv = super::prepare_argv(
            "new",
            "a name",
            Some(std::path::Path::new("/tmp/a b")),
            &command,
            Some(term),
        )
        .unwrap();
        assert_eq!(
            argv,
            vec![
                "rmux".into(),
                "__prepare_v1".into(),
                "new".into(),
                "a name".into(),
                "--term".into(),
                term.to_owned(),
                "--cwd".into(),
                "/tmp/a b".into(),
                "--".into(),
                command[0].clone(),
            ]
        );
        assert!(
            !super::prepare_argv("new", "work", None, &[], None)
                .unwrap()
                .contains(&OsString::from("--term"))
        );
        assert!(
            !super::prepare_argv("new", "work", None, &[], Some(OsStr::new("")))
                .unwrap()
                .contains(&OsString::from("--term"))
        );
        assert!(super::prepare_argv("up", "work", None, &[], None).is_err());
        let encoded = encode_shell_command(&[
            OsString::from("printf"),
            OsString::from("%s"),
            term.to_owned(),
        ])
        .unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(encoded)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.as_slice(), term.as_encoded_bytes());
    }

    #[test]
    fn forwarding_spec_only_rejects_unrepresentable_delimiters() {
        assert_eq!(
            super::forward_spec(
                std::path::Path::new("/tmp/local"),
                std::path::Path::new("/tmp/remote"),
            )
            .unwrap(),
            OsString::from("${RMUX_LOCAL_SOCKET}:${RMUX_REMOTE_SOCKET}")
        );
        for path in ["/tmp/a:b", "/tmp/a\nb"] {
            assert!(
                super::forward_spec(
                    std::path::Path::new("/tmp/local"),
                    std::path::Path::new(path),
                )
                .is_err()
            );
        }
        for path in ["/tmp/a,b", "/tmp/a\\b", "/tmp/a$HOME{slot}"] {
            assert!(
                super::forward_spec(
                    std::path::Path::new("/tmp/local"),
                    std::path::Path::new(path),
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn ssh_parser_preserves_percent_and_shell_metacharacters_in_socket_paths() {
        let local = std::path::Path::new("/tmp/rmux%h$HOME{local}\\slash");
        let remote = std::path::Path::new("/tmp/remote%n${remote}");
        let spec = super::forward_spec(local, remote).unwrap();
        let output = std::process::Command::new("ssh")
            .arg("-G")
            .arg("-F")
            .arg("/dev/null")
            .arg("-L")
            .arg(spec)
            .arg("rmux-test-host")
            .env("RMUX_LOCAL_SOCKET", super::escape_forward_path(local))
            .env("RMUX_REMOTE_SOCKET", super::escape_forward_path(remote))
            .output()
            .unwrap();
        assert!(output.status.success());
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.lines().any(|line| {
            line == "localforward /tmp/rmux%h$HOME{local}\\slash /tmp/remote%n${remote}"
        }));
    }

    #[test]
    fn ssh_commands_preserve_config_and_fail_closed_without_the_master() {
        let socket = PathBuf::from("/tmp/rmux-test/c");
        let master = super::master_command("user@alias", &socket);
        assert_eq!(
            master.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-M"),
                OsStr::new("-N"),
                OsStr::new("-S"),
                socket.as_os_str(),
                OsStr::new("-o"),
                OsStr::new("ForkAfterAuthentication=no"),
                OsStr::new("-o"),
                OsStr::new("ControlPersist=no"),
                OsStr::new("-o"),
                OsStr::new("ClearAllForwardings=yes"),
                OsStr::new("--"),
                OsStr::new("user@alias"),
            ]
        );

        let command =
            super::remote_command("user@alias", &socket, &operation_argv("ls", None).unwrap())
                .unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsStr::new("-o"),
                OsStr::new("BatchMode=yes"),
                OsStr::new("-o"),
                OsStr::new("ProxyCommand=false"),
                OsStr::new("-o"),
                OsStr::new("ControlMaster=no"),
                OsStr::new("-o"),
                OsStr::new("ForkAfterAuthentication=no"),
                OsStr::new("-o"),
                OsStr::new("ClearAllForwardings=yes"),
                OsStr::new("-T"),
                OsStr::new("-S"),
                socket.as_os_str(),
                OsStr::new("--"),
                OsStr::new("user@alias"),
                OsStr::new("'rmux' 'ls'"),
            ]
        );
    }

    #[test]
    fn forwarding_control_client_ignores_user_ssh_forwards() {
        let spec = super::forward_spec(
            std::path::Path::new("/tmp/local"),
            std::path::Path::new("/tmp/remote"),
        )
        .unwrap();
        let command = super::control_forward_command(
            "user@alias",
            std::path::Path::new("/private/master"),
            "forward",
            &spec,
            std::path::Path::new("/tmp/local"),
            std::path::Path::new("/tmp/remote"),
        );
        let args = command.get_args().collect::<Vec<_>>();
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("-F"), OsStr::new("/dev/null")])
        );
        assert!(
            !args
                .iter()
                .any(|arg| *arg == OsStr::new("ClearAllForwardings=no"))
        );
        assert!(args.windows(2).any(|pair| pair
            == [
                OsStr::new("-L"),
                OsStr::new("${RMUX_LOCAL_SOCKET}:${RMUX_REMOTE_SOCKET}")
            ]));
        assert!(
            args.windows(2)
                .any(|pair| pair == [OsStr::new("-S"), OsStr::new("/private/master")])
        );
    }

    #[test]
    fn control_directory_is_private_and_unique() {
        use std::os::unix::fs::PermissionsExt;
        let (directory_a, socket_a) = super::private_control_socket().unwrap();
        let (directory_b, socket_b) = super::private_control_socket().unwrap();
        assert_ne!(socket_a, socket_b);
        assert_eq!(
            std::fs::metadata(&directory_a)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        std::fs::remove_dir_all(directory_a).unwrap();
        std::fs::remove_dir_all(directory_b).unwrap();
    }
}
