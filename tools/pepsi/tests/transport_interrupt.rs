use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::UnixListener,
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn process_signal_cancels_every_active_robot_job() {
    let fixture = tempfile::tempdir().unwrap();
    let ssh = fixture.path().join("ssh");
    fs::write(
        &ssh,
        r#"#!/usr/bin/env python3
import os, socket, time
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ['TEST_SOCKET'])
if os.fork() != 0:
    s.sendall(os.fsencode(os.environ['SSH_ASKPASS']) + b'\n')
time.sleep(10)  # Bounded even if the assertion fails; both processes hold the socket.
"#,
    )
    .unwrap();
    fs::set_permissions(ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let socket = fixture.path().join("ready");
    let listener = UnixListener::bind(&socket).unwrap();
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        let mut pepsi = Command::new(env!("CARGO_BIN_EXE_pepsi"))
            .args(["boot", "status", "192.0.2.1", "192.0.2.2"])
            .env("TEST_SOCKET", &socket)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", fixture.path().display()),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        timeout(Duration::from_secs(5), async {
            let mut active = Vec::new();
            for _ in 0..2 {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut helper = String::new();
                assert!(stream.read_line(&mut helper).await.unwrap() > 0);
                assert!(Path::new(helper.trim_end()).exists());
                active.push((stream, helper));
            }
            kill(Pid::from_raw(pepsi.id().unwrap() as i32), signal).unwrap();
            assert_eq!(pepsi.wait().await.unwrap().code(), Some(1));
            for (mut stream, helper) in active {
                assert_eq!(stream.read_to_end(&mut Vec::new()).await.unwrap(), 0);
                assert!(!Path::new(helper.trim_end()).parent().unwrap().exists());
            }
        })
        .await
        .expect("interrupt did not release all job processes and resources");
    }
}
