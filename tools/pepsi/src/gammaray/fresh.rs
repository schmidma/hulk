use std::{net::Ipv4Addr, time::Duration};

use color_eyre::{
    Result,
    eyre::{ContextCompat, WrapErr, ensure, eyre},
};
use repository::team::Robot;
use robot::Network;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use super::WIFI_PASSWORD;
use crate::{
    boot::{self, BootMode, BootStatus},
    robot_connection::{MountNamespace, RobotConnection, RootProgram, quote, root_failure},
};

// Capture SSH_CONNECTION as the login user, not after sudo. The server address
// need not be the IP requested by the caller.
const PROBE: &str = r#"import ipaddress, json, os, platform, re, sys, uuid
from pathlib import Path
if platform.machine() != 'aarch64' or not re.search(r'# R36 .*REVISION: 4\.3,', Path('/etc/nv_tegra_release').read_text()):
    sys.exit(1)
serial = Path('/sys/firmware/devicetree/base/serial-number').read_bytes().rstrip(b'\x00\n')
if not re.fullmatch(rb'[0-9]{1,32}', serial):
    sys.exit(1)
_, _, server, _ = os.environ['SSH_CONNECTION'].split()
print(json.dumps(dict(serial=serial.decode(), boot_id=str(uuid.UUID(Path('/proc/sys/kernel/random/boot_id').read_text().strip())),
                      server=str(ipaddress.IPv4Address(server)))))
"#;

#[derive(Deserialize)]
pub(super) struct Identity {
    pub serial: String,
    pub boot_id: String,
    server: Ipv4Addr,
}

/// None means SSH is unavailable. A *successful connection* to an unsupported
/// platform or with malformed identity is never treated as a boot in progress.
async fn probe(connection: &mut RobotConnection) -> Result<Option<Identity>> {
    let source = format!("exec /usr/bin/python3 -I -c {}", quote(PROBE));
    let output = connection.shell(&source, &[]).await?;
    if output.status.code() == Some(255) {
        ensure!(
            !String::from_utf8_lossy(&output.stderr).contains("Host key verification failed"),
            "pinned robot host key verification failed"
        );
        return Ok(None);
    }
    ensure!(
        output.status.success(),
        "cannot verify ARM64 L4T 36.4.3 platform, robot identity and SSH IPv4 endpoint ({})",
        output.status
    );
    Ok(Some(
        serde_json::from_slice(&output.stdout).wrap_err("invalid robot identity")?,
    ))
}

pub(super) async fn identify(connection: &mut RobotConnection) -> Result<Identity> {
    timeout(Duration::from_secs(30), probe(connection))
        .await
        .wrap_err("initial SSH identity probe timed out")??
        .ok_or_else(|| eyre!("initial SSH identity probe unavailable"))
}

#[derive(Deserialize)]
struct Prepared {
    #[serde(flatten)]
    status: BootStatus,
    reconnect_ipv4: Ipv4Addr,
}

async fn bootstrap(connection: &mut RobotConnection, request: Value) -> Result<Prepared> {
    let source = boot::load_boot_module() + include_str!("bootstrap.py");
    let data = serde_json::to_vec(&request)?;
    let output = connection
        .root(MountNamespace::Private, RootProgram::Python(&source), &data)
        .await?;
    // Only the helper's public success value / failure diagnostic is printable,
    // never echo its private request or raw transport streams.
    if output.status.success() {
        serde_json::from_slice(&output.stdout)
            .map_err(|_| eyre!("invalid bootstrap response; inspect boot status"))
    } else {
        #[derive(Deserialize)]
        struct Failure {
            error: String,
        }
        let diagnostic = match serde_json::from_slice::<Failure>(&output.stdout) {
            Ok(failure) => failure.error,
            Err(_) => format!("bootstrap failed ({}); inspect boot status", output.status),
        };
        Err(root_failure(output.status, diagnostic))
    }
}

pub(super) async fn prepare(
    connection: &mut RobotConnection,
    identity: &Identity,
    team_number: u8,
    robot: &Robot,
) -> Result<(String, Ipv4Addr)> {
    let request = json!({
        "expected_boot_id": identity.boot_id,
        "initializer": boot::CANONICAL_INITIALIZER,
        "expected_serial": identity.serial,
        "ssh_server_ip": identity.server,
        "team_number": team_number,
        "robot_number": robot.number,
        "team_ssids": Network::all().map(|ssid| ssid.to_string()),
        "team_psk": WIFI_PASSWORD,
    });
    let prepared = bootstrap(connection, request)
        .await
        .wrap_err("preparing and selecting fresh layer; inspect boot status on failure")?;
    let selected = prepared
        .status
        .selected_layer
        .wrap_err("prepare did not return a selected layer; inspect boot status")?;
    ensure!(
        prepared.status.state.boot_id == identity.boot_id
            && prepared.status.selection_error.is_none()
            && prepared.status.state.default_label == "HULKs"
            && Some(selected.as_str()) != prepared.status.state.running_layer.as_deref(),
        "fresh selection was not confirmed; inspect boot status"
    );
    Ok((selected, prepared.reconnect_ipv4))
}

fn verify_running(
    identity: &Identity,
    status: &BootStatus,
    previous_id: &str,
    serial: &str,
    layer: &str,
) -> Result<()> {
    ensure!(
        identity.serial == serial,
        "robot serial changed after reboot"
    );
    ensure!(
        status.state.boot_id == identity.boot_id && identity.boot_id != previous_id,
        "new boot ID not confirmed"
    );
    ensure!(
        status.state.mode == BootMode::Overlay
            && status.state.root_writable
            && status.state.running_layer.as_deref() == Some(layer)
            && status.selected_layer.as_deref() == Some(layer)
            && status.selection_error.is_none()
            && status.state.default_label == "HULKs",
        "expected running and selected writable layer {layer} with HULKs boot default; found {status:?}"
    );
    Ok(())
}

pub(super) async fn after_reboot(
    connection: &mut RobotConnection,
    previous_id: &str,
    serial: &str,
    layer: &str,
) -> Result<String> {
    timeout(Duration::from_secs(180), async {
        loop {
            sleep(Duration::from_secs(2)).await;
            let identity = match timeout(Duration::from_secs(20), probe(connection)).await {
                Err(_) | Ok(Ok(None)) => continue,
                Ok(Ok(Some(identity))) => identity,
                Ok(Err(error)) => return Err(error),
            };
            ensure!(
                identity.serial == serial,
                "robot serial changed while reconnecting"
            );
            if identity.boot_id == previous_id {
                continue;
            }
            // Once the new kernel is reachable, it must already have the right
            // root. Never poll a wrong boot until another one happens to match.
            let status = timeout(Duration::from_secs(30), boot::status(connection))
                .await
                .wrap_err("new boot inspection timed out")??;
            verify_running(&identity, &status, previous_id, serial, layer)?;
            return Ok(identity.boot_id);
        }
    })
    .await
    .wrap_err("timed out waiting for a confirmed reboot; inspect boot status")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_reboots_require_a_new_matching_boot_and_pair() {
        for (old, new) in [("factory", "fresh"), ("fresh", "provisioned")] {
            let identity = Identity {
                boot_id: new.into(),
                serial: "123".into(),
                server: Ipv4Addr::LOCALHOST,
            };
            let status = json!({"mode":"overlay", "root_writable":true, "default":"HULKs", "boot_id":new, "running_layer":"layer-new", "selected_layer":"layer-new", "backing_device":"179:2"});
            let verify = |state: Value, previous, serial| {
                verify_running(
                    &identity,
                    &serde_json::from_value(state).unwrap(),
                    previous,
                    serial,
                    "layer-new",
                )
            };
            assert!(verify(status.clone(), old, "123").is_ok());
            assert!(verify(status.clone(), new, "123").is_err());
            assert!(verify(status.clone(), old, "456").is_err());
            for (key, wrong) in [
                ("mode", json!("base")),
                ("root_writable", json!(false)),
                ("running_layer", json!("other")),
                ("selected_layer", Value::Null),
                ("default", json!("primary")),
                ("boot_id", json!("raced")),
                ("selection_error", json!("invalid selector")),
            ] {
                let mut invalid = status.clone();
                invalid[key] = wrong;
                assert!(
                    verify(invalid, old, "123").is_err(),
                    "accepted invalid {key}"
                );
            }
        }
    }
}
