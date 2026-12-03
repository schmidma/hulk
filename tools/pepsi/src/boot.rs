use std::{fmt, process::Output};

use argument_parsers::RobotAddress;
use clap::{Args, Subcommand, ValueEnum};
use color_eyre::{
    Result,
    eyre::{WrapErr, bail, eyre},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    progress_indicator::{InlineMessage, ProgressIndicator},
    robot_connection::{
        LoginOptions, MountNamespace, RobotConnection, RootProgram, interruptible, quote,
        root_failure,
    },
};

const REMOTE: &str = include_str!("boot/remote.py");
pub(super) const CANONICAL_INITIALIZER: &str = include_str!("../../k1-setup/overlay-init");

#[derive(Subcommand)]
pub(super) enum Arguments {
    /// Show the running boot and the next boot selection
    Status {
        #[command(flatten)]
        options: RobotOptions,
    },
    /// Select a physical boot default without provisioning or rebooting
    SetDefault {
        #[arg(value_enum)]
        target: BootTarget,
        #[command(flatten)]
        options: RobotOptions,
    },
}

#[derive(Args)]
pub(super) struct RobotOptions {
    /// Robots to contact, e.g. 20w or 10.1.24.22
    #[arg(required = true)]
    robots: Vec<RobotAddress>,
    #[command(flatten)]
    login: LoginOptions,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum BootTarget {
    Primary,
    Hulks,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum BootMode {
    Base,
    Overlay,
}

#[derive(Debug, Deserialize)]
pub(super) struct BootState {
    pub mode: BootMode,
    pub boot_id: String,
    // deserialize_with leaves a nullable field required rather than defaulting it on omission.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub running_layer: Option<String>,
    pub root_writable: bool,
    pub backing_device: String,
    #[serde(rename = "default")]
    pub default_label: String,
}

impl fmt::Display for BootState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = match self.mode {
            BootMode::Base => "base",
            BootMode::Overlay => "overlay",
        };
        let layer = self.running_layer.as_deref().unwrap_or("none");
        let writable = if self.root_writable { "rw" } else { "ro" };
        write!(
            formatter,
            "Running: {mode} (layer: {layer}, root: {writable}, backing device: {}, boot ID: {}); physical boot default: {}",
            self.backing_device, self.boot_id, self.default_label
        )
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct BootStatus {
    #[serde(flatten)]
    pub state: BootState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub selected_layer: Option<String>,
    pub selection_error: Option<String>,
}

impl BootStatus {
    fn summary(&self) -> Result<String> {
        let state = &self.state;
        if let Some(error) = &self.selection_error {
            bail!("{state}; next HULKs layer: invalid ({error})");
        }
        let selected = self.selected_layer.as_deref().unwrap_or("none");
        Ok(format!("{state}; next HULKs layer: {selected}"))
    }
}

pub(super) async fn boot(arguments: Arguments) -> Result<()> {
    let (target, options) = match arguments {
        Arguments::Status { options } => (None, options),
        Arguments::SetDefault { target, options } => (Some(target), options),
    };
    let password = options.login.read_password()?;
    let password = password.as_deref();
    let operation = if target.is_some() {
        "Selecting physical boot default..."
    } else {
        "Inspecting boot configuration..."
    };
    interruptible(ProgressIndicator::new().try_map_tasks(
        options.robots,
        operation,
        |robot, _| async move {
            let mut connection = RobotConnection::new(robot.ip, password)?;
            let message = match target {
                None => status(&mut connection).await?.summary()?,
                Some(target) => set_default(&mut connection, target).await?,
            };
            Ok(InlineMessage(message))
        },
    ))
    .await
}

pub(super) async fn status(connection: &mut RobotConnection) -> Result<BootStatus> {
    request(connection, json!({"op": "status"})).await
}

async fn set_default(connection: &mut RobotConnection, target: BootTarget) -> Result<String> {
    let operation = set_default_request(target);
    match target {
        BootTarget::Primary => {
            // Returning to primary neither reads nor changes layer selection.
            let state: BootState = request(connection, operation).await?;
            Ok(state.to_string())
        }
        BootTarget::Hulks => {
            let status: BootStatus = request(connection, operation).await?;
            status.summary()
        }
    }
}

fn set_default_request(target: BootTarget) -> Value {
    match target {
        BootTarget::Primary => json!({"op": "set-default", "target": "primary"}),
        BootTarget::Hulks => json!({
            "op": "set-default",
            "target": "hulks",
            "initializer_sha256": format!("{:x}", Sha256::digest(CANONICAL_INITIALIZER.as_bytes())),
        }),
    }
}

pub(super) async fn cleanup_inactive(
    connection: &mut RobotConnection,
    expected_boot_id: &str,
    expected_running_layer: &str,
) -> Result<usize> {
    #[derive(Deserialize)]
    struct Cleanup {
        #[serde(flatten)]
        _status: BootStatus,
        removed: usize,
    }

    let cleanup: Cleanup = request(
        connection,
        json!({
            "op": "cleanup-inactive",
            "expected_boot_id": expected_boot_id,
            "expected_running_layer": expected_running_layer,
        }),
    )
    .await?;
    Ok(cleanup.removed)
}

async fn request<T: DeserializeOwned>(
    connection: &mut RobotConnection,
    operation: Value,
) -> Result<T> {
    let data =
        serde_json::to_vec(&operation).map_err(|_| eyre!("could not encode boot request"))?;
    let output = connection
        .root(MountNamespace::Private, RootProgram::Python(REMOTE), &data)
        .await
        .wrap_err("running boot helper")?;
    decode_response(output)
}

fn decode_response<T: DeserializeOwned>(output: Output) -> Result<T> {
    #[derive(Deserialize)]
    struct Failure {
        error: String,
        errno: Option<i32>,
    }

    if output.status.success() {
        return serde_json::from_slice(&output.stdout)
            .map_err(|_| eyre!("invalid boot helper response"));
    }
    let diagnostic = match serde_json::from_slice::<Failure>(&output.stdout) {
        Ok(Failure {
            error,
            errno: Some(errno),
        }) => format!("{error} (errno {errno})"),
        Ok(Failure { error, errno: None }) => error,
        Err(_) => format!(
            "boot helper failed ({}); noninteractive sudo is required",
            output.status
        ),
    };
    Err(root_failure(output.status, diagnostic))
}

/// Python prelude for callers that import the embedded `pepsi_boot` module.
pub(super) fn load_boot_module() -> String {
    format!(
        "import sys, types\nboot = types.ModuleType('pepsi_boot')\nsys.modules[boot.__name__] = boot\nexec({}, boot.__dict__)\n",
        python_string(REMOTE),
    )
}

fn python_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a string cannot fail")
}

const CHECK_WRITABLE_OVERLAY: &str = r#"try:
    layer, writable = boot.running_root()
    boot.require(layer and writable, 'a writable HULKs overlay is required')
except boot.Refused as error:
    sys.exit(str(error))
except Exception:
    sys.exit('could not verify running HULKs overlay')
"#;

/// Check the SSH session's running root without opening the physical boot selection.
pub(super) fn writable_overlay_check() -> String {
    let source = load_boot_module() + CHECK_WRITABLE_OVERLAY;
    format!("/usr/bin/python3 -I -c {}", quote(&source))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use clap::Parser;

    use super::*;

    #[test]
    fn boot_cli_requires_a_robot_and_a_known_target() {
        for arguments in [
            &["pepsi", "boot", "status"][..],
            &["pepsi", "boot", "set-default", "primary"],
            &["pepsi", "boot", "set-default", "rescue", "20"],
        ] {
            assert!(crate::Arguments::try_parse_from(arguments).is_err());
        }
        let parsed = crate::Arguments::try_parse_from([
            "pepsi",
            "boot",
            "set-default",
            "hulks",
            "20w",
            "10.1.24.20",
            "--password-stdin",
        ])
        .unwrap();
        let crate::Command::Boot(Arguments::SetDefault { target, options }) = parsed.command else {
            panic!("expected a boot target selection");
        };
        assert!(matches!(target, BootTarget::Hulks));
        assert_eq!(options.robots.len(), 2);
    }

    fn output(code: i32, stdout: impl AsRef<[u8]>) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_ref().to_vec(),
            stderr: b"unparsed transport output".to_vec(),
        }
    }

    #[test]
    fn status_distinguishes_invalid_absent_and_uninspected_selection() {
        let mut state = json!({
            "mode": "base",
            "boot_id": "12345678-9abc-4def-8123-456789abcdef",
            "running_layer": null,
            "root_writable": true,
            "backing_device": "179:2",
            "default": "rescue",
        });
        assert!(decode_response::<BootStatus>(output(0, state.to_string())).is_err());
        let base: BootState = decode_response(output(0, state.to_string())).unwrap();
        assert_eq!(base.default_label, "rescue");
        state["selected_layer"] = Value::Null;
        let base: BootStatus = decode_response(output(0, state.to_string())).unwrap();
        assert!(base.summary().unwrap().ends_with("next HULKs layer: none"));
        state["selection_error"] = json!("invalid layer selector");
        let invalid: BootStatus = decode_response(output(0, state.to_string())).unwrap();
        let error = invalid.summary().unwrap_err().to_string();
        assert!(error.contains("physical boot default: rescue"));
        assert!(error.contains("next HULKs layer: invalid (invalid layer selector)"));

        state["mode"] = json!("overlay");
        state["running_layer"] = json!("layer-A");
        state["selected_layer"] = json!("layer-B");
        state["selection_error"] = Value::Null;
        let overlay: BootStatus = decode_response(output(0, state.to_string())).unwrap();
        let summary = overlay.summary().unwrap();
        assert!(summary.contains("Running: overlay (layer: layer-A,"));
        assert!(summary.ends_with("next HULKs layer: layer-B"));
    }

    #[test]
    fn public_failure_preserves_diagnostic_without_dumping_raw_output() {
        for code in [1, 255] {
            let failure = output(
                code,
                r#"{"error":"extlinux publication incomplete; inspect status","errno":5}"#,
            );
            let diagnostic = decode_response::<BootStatus>(failure)
                .unwrap_err()
                .to_string();
            assert!(
                diagnostic.contains("extlinux publication incomplete; inspect status (errno 5)")
            );
            assert_eq!(diagnostic.contains("outcome unknown"), code == 255);
            assert!(!diagnostic.contains("unparsed"));
        }
        for code in [0, 1] {
            let error = decode_response::<BootStatus>(output(code, "unparsed request or output"))
                .unwrap_err()
                .to_string();
            assert!(error.starts_with(if code == 0 {
                "invalid boot helper response"
            } else {
                "boot helper failed"
            }));
            assert!(!error.contains("unparsed"));
        }
    }
}
