use std::{path::Path, process::Output, time::Duration};

use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure},
};
use indicatif::ProgressBar;
use tokio::time::timeout;
use uuid::Uuid;

use crate::robot_connection::{MountNamespace, RobotConnection, RootProgram, quote, root_failure};

const INSTALLER: &str = include_str!("../install-hulks-bundle.sh");
const APP_PRESENCE: &str = r#"import os, sys
try:
    os.lstat(sys.argv[1])
except FileNotFoundError:
    print('absent')
else:
    print('present')
"#;
const PRESERVE: &str = include_str!("preserve-booster-config.sh");
const MANUFACTURER: &str = include_str!("manufacturer-services.sh");
const DISABLE_CAMERA_PUBLISHER: &str = "exec /nix/var/nix/profiles/hulks/bin/sshpass -d0 ssh -n -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o NumberOfPasswordPrompts=1 root@192.168.127.10 'systemctl disable --now cam_rectify_stream.service'";

fn checked(output: Output, action: &str) -> Result<Output> {
    ensure!(
        !matches!(output.status.code(), None | Some(255)),
        "{action}: transport lost; outcome unknown"
    );
    ensure!(
        output.status.success(),
        "{action} failed ({})",
        output.status
    );
    Ok(output)
}

async fn root(connection: &mut RobotConnection, program: &str, action: &str) -> Result<()> {
    let source = format!("set -eu\n{program}");
    let output = connection
        .root(MountNamespace::Current, RootProgram::Shell(&source), &[])
        .await
        .wrap_err_with(|| action.to_string())?;
    if !output.status.success() {
        return Err(root_failure(
            output.status,
            format!("{action} failed ({})", output.status),
        ));
    }
    Ok(())
}

/// Wait for systemd to acknowledge its timer, not for the reboot to finish.
/// A lost acknowledgment must never retry a potentially scheduled reboot.
pub(super) async fn request_reboot(connection: &mut RobotConnection) -> Result<()> {
    timeout(
        Duration::from_secs(60),
        root(
            connection,
            "exec systemd-run --unit=pepsi-reboot --on-active=2s --timer-property=AccuracySec=1s /bin/systemctl reboot",
            "requesting reboot timer (noninteractive sudo required)",
        ),
    )
    .await
    .wrap_err("reboot acknowledgment timed out; request outcome unknown")?
}

pub(super) async fn default_target(connection: &mut RobotConnection) -> Result<String> {
    let output = checked(
        connection.shell("systemctl get-default", &[]).await?,
        "reading fresh default target",
    )?;
    let target = std::str::from_utf8(&output.stdout)?.trim();
    ensure!(
        target.ends_with(".target")
            && target
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-@".contains(&c))
            && !target.starts_with('-'),
        "invalid systemd default target"
    );
    Ok(target.to_owned())
}

/// mkdir (not mkdir -p) is the exclusive allocation. An inherited destination,
/// including a symlink, must fail before rsync can consider skipping any bytes.
fn create_input_stage(stage: &str) -> String {
    format!(
        "umask 077\nmkdir -m 700 -- {} && mkdir -- {}",
        quote(stage),
        quote(&format!("{stage}/bundle"))
    )
}

pub(super) async fn provision(
    connection: &mut RobotConnection,
    hostname: &str,
    bundle: &Path,
    update_x5: Option<&Path>,
    password: &str,
    progress: &ProgressBar,
) -> Result<()> {
    progress.set_message("uploading offline runtime bundle");
    let stage = format!("/home/booster/.pepsi-inputs-{}", Uuid::new_v4());
    let remote_bundle = format!("{stage}/bundle");
    // Create the user's cache parents as booster, not as the root installer.
    let prepare = format!(
        "set -eu\nmkdir -p /home/booster/.cache/hulk\n{}",
        create_input_stage(&stage)
    );
    checked(
        connection.shell(&prepare, &[]).await?,
        "creating fresh private input stage",
    )?;
    checked(
        connection.upload(bundle, &remote_bundle).await?,
        "uploading runtime bundle",
    )?;
    progress.set_message("installing runtime into fresh overlay");
    root(
        connection,
        &format!("set -- {}\n{INSTALLER}", quote(&remote_bundle)),
        "installing runtime",
    )
    .await?;
    let directories = format!(
        r#"printf '%s\n' {} > /etc/hostname
install -d -o booster -g booster /home/booster/.cache/hulk/tensor-rt /home/booster/hulk /home/booster/hulk/logs
chown -R booster:booster /home/booster/.cache/hulk/tensor-rt"#,
        quote(hostname)
    );
    root(
        connection,
        &directories,
        "setting hostname and runtime directories",
    )
    .await?;
    if let Some(file) = update_x5 {
        progress.set_message("installing requested X5 update");
        let updater = format!("{stage}/update_x5");
        checked(
            connection.upload_file(file, &updater).await?,
            "uploading X5 updater",
        )?;
        root(
            connection,
            &format!("cd /home/booster\nexec {}", quote(&updater)),
            "executing X5 updater",
        )
        .await?;
    }
    // Do not race an installer/updater of unknown outcome by removing its inputs
    // on a lost connection. A failed stage is private to this (disposable) layer.
    let cleanup = format!(
        "set -eu\nstage={}\nfind \"$stage\" -type d -exec chmod u+w -- {{}} +\nrm -r -- \"$stage\"",
        quote(&stage),
    );
    checked(
        connection.shell(&cleanup, &[]).await?,
        "removing completed input stage",
    )?;
    progress.set_message("applying firewall and disabling replaced publishers");
    root(
        connection,
        "systemctl daemon-reload\nsystemctl reload-or-restart hulks-firewall",
        "applying firewall rules",
    )
    .await?;
    // The camera is external to the Jetson's overlay. Feed sshpass the camera
    // password over fd 0; ssh -n cannot forward it to the remote command.
    checked(
        connection
            .shell(
                DISABLE_CAMERA_PUBLISHER,
                format!("br{password}\n").as_bytes(),
            )
            .await?,
        "disabling X5 camera publisher",
    )?;
    root(
        connection,
        &format!("{PRESERVE}\n{MANUFACTURER}\nconfigure_manufacturer_services"),
        "applying Booster service configuration",
    )
    .await?;
    root(
        connection,
        "systemctl restart zenohd\nsystemctl restart zenoh-bridge-dds\nsystemctl start jetson-clocks-refresh.timer",
        "activating runtime infrastructure",
    ).await
}

pub(super) async fn verify(
    connection: &mut RobotConnection,
    normal_target: &str,
) -> Result<&'static str> {
    // sshd can become reachable while normal startup is still in progress. Do
    // not use is-system-running: unrelated failed factory units are expected.
    let source = format!(
        r#"set -eu
target={}
[[ $(systemctl get-default) == "$target" ]] || exit 20
for unit in "$target" multi-user.target hulks-firewall.service zenohd.service zenoh-bridge-dds.service jetson-clocks-refresh.timer; do
    until systemctl is-active --quiet "$unit"; do
        if (( SECONDS >= 90 )); then printf '%s\n' "$unit"; exit 21; fi
        sleep 1
    done
done
[[ $(systemctl is-enabled hulk.service) == enabled ]] || exit 22
app=/home/booster/hulk/bin/hulk_ros_z
presence=$(/usr/bin/python3 -I -c {} "$app") || exit 24
if [[ $presence == present ]]; then
    /usr/bin/launch-hulk --check && systemctl is-active --quiet hulk.service || exit 23
    printf 'installed\n'
elif [[ $presence == absent ]]; then
    printf 'absent\n'
else
    exit 24
fi"#,
        quote(normal_target),
        quote(APP_PRESENCE),
    );
    let output = timeout(Duration::from_secs(110), connection.shell(&source, &[]))
        .await
        .wrap_err("normal startup inspection timed out")??;
    let app = match output.status.code() {
        Some(0) if output.stdout == b"absent\n" => {
            "normal startup verified; HULK enabled (no application uploaded)"
        }
        Some(0) if output.stdout == b"installed\n" => {
            "normal startup verified; HULK enabled and installed application active"
        }
        Some(20) => bail!("systemd default target changed during provisioning"),
        Some(21) => {
            // Report only a recognized public unit, never raw SSH output.
            let unit = std::str::from_utf8(&output.stdout).unwrap_or("").trim();
            if [
                normal_target,
                "multi-user.target",
                "hulks-firewall.service",
                "zenohd.service",
                "zenoh-bridge-dds.service",
                "jetson-clocks-refresh.timer",
            ]
            .contains(&unit)
            {
                bail!("{unit} did not become active after reboot");
            }
            bail!("required infrastructure did not become active after reboot");
        }
        Some(22) => bail!("HULK service is not enabled"),
        Some(23) => bail!("HULK application is present but incompatible or not active"),
        Some(24) => bail!("could not inspect installed HULK application path"),
        _ => bail!("could not verify normal startup ({})", output.status),
    };
    timeout(
        Duration::from_secs(60),
        root(
            connection,
            &format!("{MANUFACTURER}\nwait_for_config"),
            "checking Booster supervisor readiness",
        ),
    )
    .await
    .wrap_err("Booster supervisor readiness inspection timed out")??;
    Ok(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        process::Command,
    };

    #[test]
    fn input_stage_is_private_and_never_reuses_existing_files() {
        let parent = tempfile::tempdir().unwrap();
        let stage = parent.path().join("stage");
        let create = || {
            Command::new("bash")
                .args(["-ec", &create_input_stage(stage.to_str().unwrap())])
                .output()
                .unwrap()
                .status
        };
        assert!(create().success());
        assert_eq!(
            fs::metadata(&stage).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(stage.join("update_x5"), "stale").unwrap();
        fs::write(stage.join("bundle/manifest.json"), "stale").unwrap();
        assert!(!create().success());
    }

    #[test]
    fn only_a_missing_application_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("hulk");
        let presence = |path: &Path| {
            Command::new("python3")
                .args(["-I", "-c", APP_PRESENCE])
                .arg(path)
                .output()
                .unwrap()
        };
        assert_eq!(presence(&app).stdout, b"absent\n");
        symlink("dangling", &app).unwrap();
        assert_eq!(presence(&app).stdout, b"present\n");
        fs::remove_file(&app).unwrap();
        fs::write(&app, "not a directory").unwrap();
        assert!(!presence(&app.join("child")).status.success());
        if fs::metadata(dir.path()).unwrap().uid() != 0 {
            let private = dir.path().join("private");
            fs::create_dir(&private).unwrap();
            fs::write(private.join("app"), "installed").unwrap();
            fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
            let inaccessible = presence(&private.join("app"));
            fs::set_permissions(private, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(!inaccessible.status.success());
        }
    }
}
