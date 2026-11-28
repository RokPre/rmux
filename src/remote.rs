use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::{Command, ExitStatus};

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

/// Reuse one dispatcher for multiple commands; OpenSSH multiplexing remains user-configurable.
pub(crate) struct RemoteSsh {
    target: String,
}

impl RemoteSsh {
    pub(crate) fn new(target: &str) -> Self {
        Self {
            target: target.to_owned(),
        }
    }

    pub(crate) fn command(&self, remote_argv: &[OsString]) -> Result<Command, String> {
        let remote_command = encode_shell_command(remote_argv)?;
        let mut ssh = Command::new("ssh");
        ssh.arg("--").arg(&self.target).arg(remote_command);
        Ok(ssh)
    }

    pub(crate) fn run(&self, remote_argv: &[OsString]) -> Result<ExitStatus, String> {
        self.command(remote_argv)?
            .status()
            .map_err(|error| format!("could not start ssh: {error}"))
    }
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
    use super::{RemoteSsh, encode_shell_command, operation_argv};
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;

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
    fn ssh_command_uses_one_quoted_remote_command_and_system_ssh() {
        let ssh = RemoteSsh::new("user@host");
        let command = ssh.command(&operation_argv("ls", None).unwrap()).unwrap();
        assert_eq!(command.get_program(), "ssh");
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                OsStr::new("--"),
                OsStr::new("user@host"),
                OsStr::new("'rmux' 'ls'")
            ]
        );
    }
}
