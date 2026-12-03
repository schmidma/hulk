use std::{
    fmt::Write,
    num::NonZeroUsize,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    str,
    thread::available_parallelism,
};

use argument_parsers::RobotAddress;
use clap::Args;
use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure, eyre},
};
use indicatif::ProgressBar;
use repository::{Repository, team::Team};
use tokio::{
    fs,
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    select,
};

use crate::{
    boot,
    progress_indicator::ProgressIndicator,
    robot_connection::{FACTORY_PASSWORD, LoginOptions, RobotConnection, interruptible},
};

mod bundle;
mod fresh;
mod runtime;

#[derive(Args)]
pub struct Arguments {
    /// Replace the selected robot's layer with a fresh HULKs installation
    #[arg(required_unless_present = "prepare")]
    robots: Vec<RobotAddress>,

    /// Ensure the offline runtime bundle exists, but do not contact any robot
    #[arg(long, visible_alias = "vorbereit")]
    prepare: bool,

    /// Parallel compilation jobs per package during bundle preparation
    /// (defaults to the available CPUs minus two, at least one)
    #[arg(short, long, default_value_t = default_build_jobs())]
    jobs: NonZeroUsize,

    /// Build through Nix over SSH (defaults to REMOTE_WORKSPACE or .REMOTE_WORKSPACE)
    #[arg(long, num_args = 0..=1, value_name = "SSH_HOST", conflicts_with = "bundle")]
    remote: Option<Option<String>>,

    #[command(flatten)]
    login: LoginOptions,

    /// Install a prepared runtime bundle without building or downloading
    #[arg(long, conflicts_with = "prepare")]
    bundle: Option<PathBuf>,

    /// Optional executable X5 updater (only this file is uploaded)
    #[arg(short, long)]
    update_x5_file: Option<PathBuf>,
}

const WIFI_PASSWORD: &str = "HSL?!HSL?!";

fn default_build_jobs() -> NonZeroUsize {
    let cores = available_parallelism().unwrap_or(NonZeroUsize::MIN);
    NonZeroUsize::new(cores.get().saturating_sub(2)).unwrap_or(NonZeroUsize::MIN)
}

pub async fn gammaray(arguments: Arguments, repository: &Repository) -> Result<()> {
    let bundle = match arguments.bundle {
        Some(bundle) => {
            bundle::validate(&bundle, &repository.read_runtime_version().await?).await?
        }
        None => {
            let remote = match arguments.remote {
                Some(host) => Some(resolve_remote(repository, host).await?),
                None => None,
            };
            bundle::prepare(repository, arguments.jobs, remote.as_deref()).await?
        }
    };
    if arguments.prepare {
        return Ok(());
    }
    let update_x5 = match arguments.update_x5_file {
        Some(file) => {
            let file = fs::canonicalize(file)
                .await
                .wrap_err("resolving X5 updater")?;
            let meta = fs::metadata(&file).await?;
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o111 != 0,
                "X5 updater must be an executable regular file"
            );
            fs::File::open(&file).await.wrap_err("opening X5 updater")?;
            Some(file)
        }
        None => None,
    };
    let password = arguments.login.read_password()?;
    let password = password.as_deref().unwrap_or(FACTORY_PASSWORD);
    let team = repository.read_team_configuration().await?;
    interruptible(ProgressIndicator::new().try_map_tasks(
        arguments.robots,
        "Preparing fresh installation...",
        |robot, bar| gammaray_robot(robot, bar, password, update_x5.as_deref(), &team, &bundle),
    ))
    .await
}

async fn resolve_remote(repository: &Repository, host: Option<String>) -> Result<String> {
    let host = match host {
        Some(host) => host,
        None => {
            let workspace = match std::env::var("REMOTE_WORKSPACE") {
                Ok(value) if !value.is_empty() => value,
                Ok(_) | Err(std::env::VarError::NotPresent) => {
                    tokio::fs::read_to_string(repository.root.join(".REMOTE_WORKSPACE"))
                        .await
                        .wrap_err(
                            "--remote needs SSH_HOST, REMOTE_WORKSPACE, or .REMOTE_WORKSPACE",
                        )?
                }
                Err(error) => return Err(error).wrap_err("invalid REMOTE_WORKSPACE"),
            };
            let (host, path) = workspace.trim().split_once(':').ok_or_else(|| {
                eyre!("remote workspace must have the form user@host:path/to/repo")
            })?;
            if path.is_empty() {
                bail!("remote workspace path must not be empty");
            }
            host.to_owned()
        }
    };
    if !regex::Regex::new(r"^(?:[a-zA-Z0-9_][a-zA-Z0-9_.-]*@)?[a-zA-Z0-9_][a-zA-Z0-9_.-]*$")?
        .is_match(&host)
    {
        bail!("invalid remote SSH host {host:?}: expected [user@]hostname or an SSH alias");
    }
    Ok(host)
}

async fn gammaray_robot(
    address: RobotAddress,
    bar: ProgressBar,
    password: &str,
    update_x5: Option<&Path>,
    team: &Team,
    bundle: &Path,
) -> Result<&'static str> {
    let mut connection = RobotConnection::new(address.ip, Some(password))?;
    let initial = fresh::identify(&mut connection).await?;
    let mut matching = team
        .robots
        .iter()
        .filter(|robot| robot.id == initial.serial);
    let robot = matching
        .next()
        .ok_or_else(|| eyre!("serial {} not found in team.toml", initial.serial))?;
    ensure!(
        matching.next().is_none(),
        "ambiguous robot serial in team.toml"
    );
    ensure!(
        (2..=99).contains(&robot.number)
            && !robot.hostname.is_empty()
            && robot.hostname.len() <= 63
            && robot
                .hostname
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "invalid robot number or hostname in team.toml"
    );
    bar.set_prefix(format!("[{address} {}]", robot.hostname));
    let (layer, endpoint) =
        fresh::prepare(&mut connection, &initial, team.team_number, robot).await?;

    let result = async {
        bar.set_message(format!(
            "rebooting into fresh layer {layer}; reconnecting at {endpoint}"
        ));
        runtime::request_reboot(&mut connection)
            .await
            .wrap_err_with(|| {
                format!("layer {layer} selected; first reboot request at {address}")
            })?;
        connection.update_endpoint(endpoint);
        let boot1 = fresh::after_reboot(&mut connection, &initial.boot_id, &initial.serial, &layer)
            .await
            .wrap_err_with(|| {
                format!("checking first reboot at {endpoint}; expected layer {layer}")
            })?;
        let normal_target = runtime::default_target(&mut connection).await?;
        bar.set_message("removing inactive overlay layers");
        boot::cleanup_inactive(&mut connection, &boot1, &layer).await?;
        runtime::provision(
            &mut connection,
            &robot.hostname,
            bundle,
            update_x5,
            password,
            &bar,
        )
        .await?;

        bar.set_message("rebooting to verify normal startup");
        runtime::request_reboot(&mut connection)
            .await
            .wrap_err("second reboot request")?;
        let boot2 = fresh::after_reboot(&mut connection, &boot1, &initial.serial, &layer)
            .await
            .wrap_err("checking second reboot")?;
        ensure!(
            boot2 != initial.boot_id,
            "second reboot returned to original boot ID"
        );
        runtime::verify(&mut connection, &normal_target).await
    }
    .await;
    result.wrap_err_with(|| format!("fresh layer {layer} was selected; expected reconnect address {endpoint}; no rollback performed"))
}

pub trait CommandExt {
    async fn ssh_with_log(&mut self, prefix: &str, progress_bar: &ProgressBar) -> Result<()>;

    async fn rsync_with_log(&mut self, name: &str, progress_bar: &ProgressBar) -> Result<()>;

    async fn run_with_log(
        &mut self,
        name: &str,
        progress_bar: &ProgressBar,
        line_delimiter: u8,
    ) -> Result<()>;
}

impl CommandExt for Command {
    async fn ssh_with_log(&mut self, name: &str, progress_bar: &ProgressBar) -> Result<()> {
        self.run_with_log(name, progress_bar, b'\n').await
    }

    async fn rsync_with_log(&mut self, name: &str, progress_bar: &ProgressBar) -> Result<()> {
        self.run_with_log(name, progress_bar, b'\r').await
    }

    async fn run_with_log(
        &mut self,
        name: &str,
        progress_bar: &ProgressBar,
        line_delimiter: u8,
    ) -> Result<()> {
        progress_bar.set_message(name.to_string());
        self.stdout(Stdio::piped());
        self.stderr(Stdio::piped());
        let mut process = self.spawn().unwrap();
        let mut stdout_lines = BufReader::new(process.stdout.take().unwrap()).split(line_delimiter);
        let mut stderr_lines = BufReader::new(process.stderr.take().unwrap()).split(b'\n');
        let mut stdout = String::new();
        let mut stderr = String::new();

        loop {
            select! {
                Ok(Some(buffer)) = stdout_lines.next_segment() => {
                    if let Ok(text) = str::from_utf8(&buffer) {
                        writeln!(&mut stdout, "{text}")?;
                        let message = if name.is_empty() {
                            text.to_string()
                        } else {
                            format!("{name}: {text}")
                        };
                        progress_bar.set_message(message);
                        if line_delimiter == b'\n' {
                            progress_bar.println(text);
                        }
                    }
                }
                Ok(Some(buffer)) = stderr_lines.next_segment() => {
                    if let Ok(text) = str::from_utf8(&buffer) {
                        writeln!(&mut stderr, "{text}")?;
                        progress_bar.println(text);
                    }
                }
                else => break,
            }
        }

        match process.wait().await?.code() {
            Some(0) => Ok(()),
            Some(code) => bail!(
                "{name}: process exited with error code {code}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ),
            None => bail!("process was killed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    #[test]
    fn offline_commands_need_no_signing_keys() -> color_eyre::Result<()> {
        crate::Arguments::try_parse_from(["pepsi", "gammaray", "--prepare"])?;
        crate::Arguments::try_parse_from([
            "pepsi",
            "gammaray",
            "42",
            "--password-stdin",
            "--bundle",
            "runtime-bundle",
        ])?;
        for obsolete in [
            "--clean",
            "--no-clean",
            "--sauber",
            "--password=unsafe",
            "-punsafe",
        ] {
            assert!(
                crate::Arguments::try_parse_from(["pepsi", "gammaray", "42", obsolete]).is_err()
            );
        }
        Ok(())
    }
}
