use std::{
    fs::{self, OpenOptions, Permissions},
    io::{self, ErrorKind, IsTerminal, Read, Write},
    net::Ipv4Addr,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{ExitStatus, Output, Stdio},
    time::Duration,
};

use color_eyre::{
    Result,
    eyre::{WrapErr, ensure, eyre},
};
use nix::{
    sys::{
        signal::{Signal, killpg},
        stat::Mode,
        wait::{Id, WaitPidFlag, WaitStatus, waitid},
    },
    unistd::{Pid, mkfifo},
};
use tempfile::{Builder, TempDir};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    time::timeout,
};

// Stock booster login, also used in crates/robot/src/lib.rs and gammaray.rs.
pub(super) const FACTORY_PASSWORD: &str = "123456";
const MAX_PASSWORD_BYTES: usize = 255;
const MAX_INPUT: usize = 1024 * 1024;
const MAX_OUTPUT: usize = 8 * 1024 * 1024;
// Pass this launcher explicitly (also to rsync), never shadow ssh in PATH:
// an SSH invoked by ProxyCommand must not replace the destination client PID.
const SSH_LAUNCHER: &str = "#!/bin/sh\nexport PEPSI_CLIENT_PID=$$\nexec ssh \"$@\"\n";
const ASKPASS: &str = r#"#!/bin/sh
[ "$PPID" = "$PEPSI_CLIENT_PID" ] || exit 1
[ "$#" = 1 ] && [ -z "${SSH_ASKPASS_PROMPT:-}" ] || exit 1
case "$1" in
    "booster@pepsi-robot's password: "|"$PEPSI_LOGIN_PROMPT") ;;
    *) exit 1 ;;
esac
exec 3< "$PEPSI_LOGIN_FIFO" || exit 1
rm -- "$PEPSI_LOGIN_FIFO" || exit 1
IFS= read -r password <&3 || exit 1
printf '%s\n' "$password"
"#;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(clap::Args, Clone, Default)]
pub(super) struct LoginOptions {
    /// Read one UTF-8 SSH login password line from piped or redirected stdin; the producer must close stdin (EOF).
    #[arg(long)]
    password_stdin: bool,
}

impl LoginOptions {
    /// Read once before starting robot jobs; None selects the factory password.
    pub(super) fn read_password(&self) -> Result<Option<String>> {
        if !self.password_stdin {
            return Ok(None);
        }
        let stdin = io::stdin();
        ensure!(
            !stdin.is_terminal(),
            "--password-stdin requires piped or redirected input"
        );
        read_password_line(stdin.lock()).map(Some)
    }
}

fn read_password_line(input: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    // One optional LF, plus one byte to detect overlong input without reading to EOF.
    input
        .take((MAX_PASSWORD_BYTES + 2) as u64)
        .read_to_end(&mut bytes)
        .wrap_err("reading robot password")?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    let password = String::from_utf8(bytes).map_err(|_| eyre!("invalid robot login password"))?;
    validate_password(&password)?;
    Ok(password)
}

fn validate_password(password: &str) -> Result<()> {
    ensure!(
        !password.is_empty()
            && password.len() <= MAX_PASSWORD_BYTES
            && !password.contains(['\n', '\r', '\0']),
        "invalid robot login password"
    );
    Ok(())
}

/// Wrap the complete set of robot jobs after reading stdin, before spawning
/// transports. Dropping these futures cancels local jobs, not remote mutations.
pub(super) async fn interruptible(future: impl Future<Output = Result<()>>) -> Result<()> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        biased;
        _ = interrupt.recv() => Err(eyre!("interrupted; any in-flight remote command may have run")),
        _ = terminate.recv() => Err(eyre!("terminated; any in-flight remote command may have run")),
        result = future => result,
    }
}

enum UploadSource {
    DirectoryContents,
    File,
}

/// Trusted public source, passed in argv. Never interpolate secrets.
pub(super) enum RootProgram<'a> {
    Shell(&'a str),
    Python(&'a str),
}

pub(super) enum MountNamespace {
    Current,
    Private,
}

/// One sequential robot job. The alias denotes this robot, not its current IP.
/// No Debug: the connection owns the password.
pub(super) struct RobotConnection {
    address: Ipv4Addr,
    password: String,
    job: TempDir,
    pinned: bool,
}

impl RobotConnection {
    pub(super) fn new(address: Ipv4Addr, password: Option<&str>) -> Result<Self> {
        let password = password.unwrap_or(FACTORY_PASSWORD);
        validate_password(password)?;
        // Controlled path also needs no quoting in rsync's --rsh word parser
        // or token/variable expansion in OpenSSH's UserKnownHostsFile option.
        let job = Builder::new()
            .prefix("pepsi-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        for (name, script) in [("askpass", ASKPASS), ("ssh-client", SSH_LAUNCHER)] {
            let path = job.path().join(name);
            fs::write(&path, script)?;
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(job.path().join("known_hosts"))?;
        Ok(Self {
            address,
            password: password.to_owned(),
            job,
            pinned: false,
        })
    }

    pub(super) fn update_endpoint(&mut self, address: Ipv4Addr) {
        self.address = address;
    }

    /// Keep a private, single-use login FIFO alive for this ssh or rsync client.
    async fn run(&self, mut command: Command, input: &[u8]) -> Result<Output> {
        let call = Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(self.job.path())?;
        let fifo = call.path().join("login");
        mkfifo(&fifo, Mode::from_bits_truncate(0o600))?;
        // Linux O_RDWR on a FIFO does not need a peer. Rust opens it CLOEXEC;
        // this bounded line fits in an empty pipe, and never enters a child env.
        let mut writer = OpenOptions::new().read(true).write(true).open(&fifo)?;
        writeln!(writer, "{}", self.password)?;
        command
            .env("PEPSI_LOGIN_FIFO", fifo)
            .env("LC_ALL", "C")
            .env("DISPLAY", ":0")
            .env_remove("SSH_ASKPASS_PROMPT")
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("SSH_ASKPASS", self.job.path().join("askpass"))
            .env(
                "PEPSI_LOGIN_PROMPT",
                format!("booster@{}'s password: ", self.address),
            );
        capture(&mut command, input)
            .await
            .wrap_err("collecting robot transport result; command outcome unknown")
    }

    fn ssh_options(&self) -> Vec<String> {
        let mut options = [
            "-T",
            "-lbooster",
            "-oRemoteCommand=none",
            "-oSessionType=default",
            "-oStdinNull=no",
            "-oForkAfterAuthentication=no",
            "-oPermitLocalCommand=no",
            "-oAddKeysToAgent=no",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oTunnel=no",
            "-oLogLevel=ERROR",
            "-oHostKeyAlias=pepsi-robot",
            "-oGlobalKnownHostsFile=/dev/null",
            "-oKnownHostsCommand=none",
            "-oVerifyHostKeyDNS=no",
            "-oCheckHostIP=no",
            "-oUpdateHostKeys=no",
            "-oControlPath=none",
            "-oControlMaster=no",
            "-oControlPersist=no",
            "-oBatchMode=no",
            "-oPubkeyAuthentication=yes",
            "-oPreferredAuthentications=publickey,password",
            "-oPasswordAuthentication=yes",
            "-oNumberOfPasswordPrompts=1",
            "-oConnectTimeout=10",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=2",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        options.push(format!("-oHostName={}", self.address));
        options.push(format!(
            "-oUserKnownHostsFile={}/known_hosts",
            self.job.path().display()
        ));
        options.push(format!(
            "-oStrictHostKeyChecking={}",
            if self.pinned { "yes" } else { "accept-new" }
        ));
        options
    }

    fn ssh(&self, remote_command: &str) -> Command {
        let mut ssh = Command::new(self.job.path().join("ssh-client"));
        ssh.args(self.ssh_options())
            .arg(self.address.to_string())
            .arg(remote_command);
        ssh
    }

    // Only the read-only handshake gets accept-new, never a domain operation.
    async fn pin(&mut self) -> Result<()> {
        if !self.pinned {
            let output = timeout(HANDSHAKE_TIMEOUT, self.run(self.ssh("true"), b""))
                .await
                .wrap_err("SSH handshake timed out")??;
            ensure!(
                output.status.success(),
                "SSH handshake failed: {}",
                output.status
            );
            ensure!(
                fs::metadata(self.job.path().join("known_hosts"))?.len() > 0,
                "SSH did not record the host key"
            );
            self.pinned = true;
        }
        Ok(())
    }

    /// Run trusted public Bash source. Pass secrets via stdin, never in source/argv.
    pub(super) async fn shell(&mut self, source: &str, stdin: &[u8]) -> Result<Output> {
        ensure!(stdin.len() <= MAX_INPUT, "robot input too large");
        self.pin().await?;
        self.run(self.ssh(&format!("/bin/bash -c {}", quote(source))), stdin)
            .await
    }

    /// Requires factory noninteractive sudo. Stdin is
    /// configuration for the program, never a sudo password.
    pub(super) async fn root(
        &mut self,
        namespace: MountNamespace,
        program: RootProgram<'_>,
        data: &[u8],
    ) -> Result<Output> {
        ensure!(data.len() <= MAX_INPUT, "robot input too large");
        self.pin().await?;
        let ns = match namespace {
            MountNamespace::Current => "",
            MountNamespace::Private => "/usr/bin/unshare --mount --propagation private ",
        };
        let (interpreter, source) = match program {
            RootProgram::Shell(s) => ("/bin/bash -c", s),
            RootProgram::Python(s) => ("/usr/bin/python3 -I -c", s),
        };
        let command = format!("sudo -k -n {ns}{interpreter} {}", quote(source));
        self.run(self.ssh(&command), data).await
    }

    /// Copy the contents of a directory.
    pub(super) async fn upload(&mut self, local: &Path, remote: &str) -> Result<Output> {
        self.transfer(UploadSource::DirectoryContents, local, remote)
            .await
    }

    /// Transfer only this regular file, never its parent or neighboring files.
    pub(super) async fn upload_file(&mut self, local: &Path, remote: &str) -> Result<Output> {
        self.transfer(UploadSource::File, local, remote).await
    }

    async fn transfer(
        &mut self,
        source: UploadSource,
        local: &Path,
        remote: &str,
    ) -> Result<Output> {
        ensure!(
            remote.starts_with('/'),
            "expected absolute rsync destination"
        );
        ensure!(
            !remote.contains(['*', '?', '[', ']', '\\']),
            "rsync destination must be literal, without glob characters"
        );
        let local = local.canonicalize().wrap_err("resolving upload source")?;
        let destination = format!("{}:{remote}", self.address);
        let mut rsync = Command::new("rsync");
        let (source_path, destination) = match source {
            UploadSource::DirectoryContents => {
                ensure!(local.is_dir(), "upload source is not a directory");
                rsync.args(["--recursive", "--links"]);
                (local.join(""), format!("{destination}/"))
            }
            UploadSource::File => {
                ensure!(local.is_file(), "upload source is not a regular file");
                (local, destination)
            }
        };
        self.pin().await?;
        rsync
            .args(["--perms", "--times", "--secluded-args"])
            .arg(format!(
                "--rsh={}/ssh-client {}",
                self.job.path().display(),
                self.ssh_options().join(" ")
            ))
            .arg("--")
            .arg(source_path)
            .arg(destination);
        self.run(rsync, b"").await
    }
}

/// Keep the caller's public diagnostic even if SSH did not confirm the remote exit status.
pub(super) fn root_failure(status: ExitStatus, diagnostic: String) -> color_eyre::Report {
    match status.code() {
        None | Some(255) => {
            eyre!("{diagnostic}; lost SSH connection; root command outcome unknown")
        }
        _ => eyre!(diagnostic),
    }
}

pub(super) fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// Keep the leader waitable until after signaling its group. Reaping it first
// could reuse its PGID; waiting for EOF first can hang on a proxy's open pipes.
struct OwnedGroup {
    child: Child,
    leader: Option<Pid>,
    exited: tokio::signal::unix::Signal,
}

impl OwnedGroup {
    fn spawn(command: &mut Command) -> Result<Self> {
        // Install the listener even before spawn: an immediately exiting leader
        // must remain waitable, including if this process inherited SIGCHLD=IGN.
        let exited = signal(SignalKind::child())?;
        let child = command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .wrap_err("starting robot transport")?;
        let leader = Pid::from_raw(child.id().unwrap() as i32);
        Ok(Self {
            child,
            leader: Some(leader),
            exited,
        })
    }

    fn terminate(&mut self) {
        if let Some(pid) = self.leader.take() {
            let _ = killpg(pid, Signal::SIGKILL);
        }
    }

    async fn wait(&mut self) -> Result<ExitStatus> {
        // SIGCHLD may be coalesced with other jobs. Only inspect our own leader.
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG;
        while let Some(pid) = self.leader {
            match waitid(Id::Pid(pid), flags) {
                Ok(WaitStatus::StillAlive) => {
                    self.exited.recv().await;
                }
                Ok(_) => self.terminate(),
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    if e == nix::errno::Errno::ECHILD {
                        self.leader = None;
                    } // no longer ours to signal
                    return Err(e.into());
                }
            }
        }
        Ok(self.child.wait().await?)
    }
}

impl Drop for OwnedGroup {
    fn drop(&mut self) {
        self.terminate();
    }
}

async fn read_stdout(stream: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    stream
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_end(&mut buffer)
        .await?;
    ensure!(
        buffer.len() <= MAX_OUTPUT,
        "robot command output exceeded size limit"
    );
    Ok(buffer)
}

// Stderr is diagnostic. Keep a bounded prefix without losing a valid stdout reply.
async fn read_stderr(mut stream: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    (&mut stream)
        .take(MAX_OUTPUT as u64)
        .read_to_end(&mut buffer)
        .await?;
    tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    Ok(buffer)
}

async fn capture(command: &mut Command, input: &[u8]) -> Result<Output> {
    let mut group = OwnedGroup::spawn(command)?;
    let mut stdin = group.child.stdin.take().unwrap();
    let stdout = group.child.stdout.take().unwrap();
    let stderr = group.child.stderr.take().unwrap();
    let write = async move {
        // A refusal (e.g. sudo -n) may close stdin but still return a useful result.
        if let Err(e) = stdin.write_all(input).await
            && e.kind() != ErrorKind::BrokenPipe
        {
            return Err(e.into());
        }
        Ok(())
    };
    let pipes = async { tokio::try_join!(write, read_stdout(stdout), read_stderr(stderr)) };
    let wait = group.wait();
    tokio::pin!(pipes, wait);
    let (status, ((), stdout, stderr)) = tokio::select! {
        done = &mut pipes => {
            let data = done?;
            (wait.await?, data)
        }
        exit = &mut wait => {
            let status = exit?;
            // An escaped proxy can keep pipes open after the SSH client is gone.
            let data = timeout(DRAIN_TIMEOUT, pipes).await
                .wrap_err("transport pipes did not close after exit")??;
            (status, data)
        }
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_destination_client_can_claim_one_login_line() {
        let password = "test-'p$a ss";
        let address = Ipv4Addr::new(192, 0, 2, 5);
        let connection = RobotConnection::new(address, Some(password)).unwrap();
        let path = connection.job.path().join("askpass");
        for (path, mode) in [
            (connection.job.path().to_owned(), 0o700),
            (path.clone(), 0o700),
            (connection.job.path().join("known_hosts"), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        assert!(!fs::read_to_string(&path).unwrap().contains(password));
        let client = connection.job.path().join("ssh");
        fs::write(
            &client,
            r#"#!/bin/sh
set -eu
[ "$PEPSI_CLIENT_PID" = "$$" ]
[ "$(stat -c %a "$PEPSI_LOGIN_FIFO")" = 600 ]
[ "$(stat -c %a "${PEPSI_LOGIN_FIFO%/*}")" = 700 ]
[ -p "$PEPSI_LOGIN_FIFO" ]
# A ProxyCommand's nested SSH could receive exactly the same prompt.
sh -c '"$SSH_ASKPASS" "$PEPSI_LOGIN_PROMPT" && exit 1; exit 0'
for wrong in 'Enter passphrase for key' 'Host key confirmation?' 'PIN:'; do
    if "$SSH_ASKPASS" "$wrong"; then exit 1; fi
done
if SSH_ASKPASS_PROMPT=confirm "$SSH_ASKPASS" "$PEPSI_LOGIN_PROMPT"; then exit 1; fi
[ -p "$PEPSI_LOGIN_FIFO" ]
password=$("$SSH_ASKPASS" "$PEPSI_LOGIN_PROMPT")
for arg do case "$arg" in *"$password"*) exit 1 ;; esac; done
case "$(env)" in *"$password"*) exit 1 ;; esac
printf '%s\n' "$password"
[ ! -e "$PEPSI_LOGIN_FIFO" ]
if "$SSH_ASKPASS" "$PEPSI_LOGIN_PROMPT"; then exit 1; fi
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(client, Permissions::from_mode(0o700)).unwrap();
        let mut ssh = connection.ssh("true");
        ssh.env(
            "PATH",
            format!("{}:/usr/bin:/bin", connection.job.path().display()),
        );
        let out = timeout(Duration::from_secs(5), connection.run(ssh, b""))
            .await
            .unwrap()
            .unwrap();
        assert!(out.status.success());
        assert!(out.stdout == format!("{password}\n").as_bytes());
    }

    #[test]
    fn password_input_accepts_one_bounded_line_only() {
        let max = "x".repeat(MAX_PASSWORD_BYTES);
        assert_eq!(read_password_line(max.as_bytes()).unwrap(), max);
        assert_eq!(
            read_password_line(format!("{max}\n").as_bytes()).unwrap(),
            max
        );
        for invalid in [
            &b""[..],
            b"\n",
            b"x\ny\n",
            b"x\r\n",
            b"x\0y",
            b"x\xff",
            format!("{max}x\n").as_bytes(),
        ] {
            assert!(read_password_line(invalid).is_err());
        }
    }

    #[test]
    fn ssh_config_keeps_identity_and_proxy_but_not_hostname_override() {
        let address = Ipv4Addr::new(192, 0, 2, 1);
        let connection = RobotConnection::new(address, None).unwrap();
        let dir = connection.job.path();
        let fixture = dir.join("config");
        fs::write(&fixture, "Host 192.0.2.*\n HostName wrong\n IdentityFile /test/identity\n ProxyJump jump\n SendEnv *\nMatch final\n IdentityAgent /test/agent\n").unwrap();
        let options = connection.ssh_options();
        assert!(!options.iter().any(|o| o.starts_with("-F")));
        let out = std::process::Command::new("ssh")
            .args(["-G", "-F"])
            .arg(&fixture)
            .args(options)
            .arg(address.to_string())
            .output()
            .unwrap();
        assert!(out.status.success());
        let lines: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        for expected in [
            "identityfile /test/identity",
            "proxyjump jump",
            "identityagent /test/agent",
            "preferredauthentications publickey,password",
            "hostname 192.0.2.1",
        ] {
            assert!(lines.contains(&expected), "missing {expected}");
        }
        assert!(lines.contains(&"addkeystoagent false") || lines.contains(&"addkeystoagent no"));
    }

    #[test]
    fn reconnect_retains_job_key_store_alias_and_strict_verification() {
        let mut connection = RobotConnection::new(Ipv4Addr::new(192, 0, 2, 1), None).unwrap();
        assert!(
            connection
                .ssh_options()
                .iter()
                .any(|o| o == "-oStrictHostKeyChecking=accept-new")
        );
        connection.pinned = true;
        let options = connection.ssh_options();
        assert!(options.iter().any(|o| o == "-oStrictHostKeyChecking=yes"));
        assert!(options.iter().any(|o| o == "-oHostKeyAlias=pepsi-robot"));
        connection.update_endpoint(Ipv4Addr::new(192, 0, 2, 2));
        let new_options = connection.ssh_options();
        assert!(new_options.iter().any(|o| o == "-oHostName=192.0.2.2"));
        assert!(
            options
                .iter()
                .filter(|o| !o.starts_with("-oHostName="))
                .all(|o| new_options.contains(o))
        );
        assert!(
            connection
                .ssh("true")
                .as_std()
                .get_args()
                .any(|arg| arg == "192.0.2.2")
        );
    }

    #[tokio::test]
    async fn root_passes_only_request_bytes_to_private_python_and_preserves_output() {
        let mut connection = RobotConnection::new(Ipv4Addr::LOCALHOST, Some("login-only")).unwrap();
        connection.pinned = true;
        // Check the requested command, then run only its Python source locally, unprivileged.
        fs::write(
            connection.job.path().join("ssh-client"),
            r#"#!/usr/bin/env python3
import os, shlex, sys
cmd = shlex.split(sys.argv[-1])
assert cmd[:-1] == ['sudo', '-k', '-n', '/usr/bin/unshare', '--mount', '--propagation', 'private',
                    '/usr/bin/python3', '-I', '-c']
os.execl(sys.executable, sys.executable, '-I', '-c', cmd[-1])
"#,
        )
        .unwrap();
        let source = "import sys\nsys.stdout.buffer.write(sys.stdin.buffer.read())\nsys.stderr.write('lost connection\\n')\nsys.exit(255)";
        let data = b"private 'config'\0\n";
        let output = timeout(
            Duration::from_secs(5),
            connection.root(MountNamespace::Private, RootProgram::Python(source), data),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(output.status.code(), Some(255));
        assert_eq!(output.stdout, data);
        assert_eq!(output.stderr, b"lost connection\n");
    }

    #[tokio::test]
    async fn noninteractive_sudo_refusal_is_not_retried() {
        let mut connection = RobotConnection::new(Ipv4Addr::LOCALHOST, None).unwrap();
        connection.pinned = true;
        fs::write(
            connection.job.path().join("ssh-client"),
            r#"#!/bin/sh
for cmd do :; done
printf '%s\n' "$cmd" >> "$0.calls"
echo 'sudo: a password is required' >&2
exit 1
"#,
        )
        .unwrap();
        let output = connection
            .root(MountNamespace::Current, RootProgram::Shell("true"), b"")
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stderr, b"sudo: a password is required\n");
        assert_eq!(
            fs::read_to_string(connection.job.path().join("ssh-client.calls")).unwrap(),
            "sudo -k -n /bin/bash -c 'true'\n"
        );
    }

    #[tokio::test]
    async fn normal_proxy_children_lose_inherited_pipes_on_ssh_exit() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 30 & exit 7"]);
        let out = timeout(Duration::from_secs(2), capture(&mut command, b""))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(7));
    }

    #[tokio::test]
    async fn file_upload_only_sends_named_file_and_directory_upload_sends_contents() {
        let mut connection = RobotConnection::new(Ipv4Addr::new(192, 0, 2, 1), None).unwrap();
        connection.pinned = true;
        // Run rsync's actual receiver locally, without SSH or network access.
        fs::write(connection.job.path().join("ssh-client"), "#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != 192.0.2.1 ]; do shift; done\nshift || exit 1\nexec /bin/sh -c \"$*\"\n").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let file = source.join("update 'x5'");
        fs::create_dir(&source).unwrap();
        fs::write(&file, b"fw").unwrap();
        fs::write(source.join("neighbor"), b"other").unwrap();
        let dest = dir.path().join("dest with space");
        fs::create_dir(&dest).unwrap();
        let target = dest.join("renamed 'firmware'");
        let target = target.to_str().unwrap();
        for glob in ["*", "pep?i", "pe[p]si", r"escaped\*"] {
            let pattern = dest.join(glob);
            let pattern = pattern.to_str().unwrap();
            assert!(connection.upload_file(&file, pattern).await.is_err());
            assert!(connection.upload(&source, pattern).await.is_err());
        }
        assert!(connection.upload_file(&source, target).await.is_err());
        assert!(
            connection
                .upload_file(&file, target)
                .await
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read(target).unwrap(), b"fw");
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
        assert!(
            connection
                .upload(&source, dest.to_str().unwrap())
                .await
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read(dest.join("neighbor")).unwrap(), b"other");
        assert_eq!(fs::read(dest.join("update 'x5'")).unwrap(), b"fw");
    }
}
