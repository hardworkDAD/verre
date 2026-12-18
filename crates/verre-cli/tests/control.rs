#![cfg(target_os = "linux")]

use std::{
    net::SocketAddr,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};

async fn cli(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_verre"))
        .args(args)
        .env("VERRE_HOME", home)
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn invalid_arguments_do_not_start_or_open_a_service() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("must-not-exist");
    for args in [
        &["control", "wait", "example:one", "--timeout", "0"][..],
        &["serve", "--control-results"][..],
    ] {
        assert!(!cli(&home, args).await.status.success());
        assert!(!home.exists());
    }
}

#[tokio::test]
async fn read_and_wait_report_unavailable_service_without_opening_storage() {
    let temp = tempfile::tempdir().unwrap();
    for args in [
        &["control", "get", "acp:test"][..],
        &["control", "wait", "acp:test"][..],
        &["control", "read", "acp:test", "end"][..],
    ] {
        let r = cli(temp.path(), args).await;
        assert_eq!(r.status.code(), Some(1));
        assert!(r.stdout.is_empty());
        assert!(String::from_utf8_lossy(&r.stderr).contains("--local-control"));
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }
}

// Exercises the actual CLI/daemon and checks --control-results never widens the SSH socket.
#[tokio::test]
async fn private_socket_cli_keeps_read_separate_from_metadata() {
    use std::os::unix::fs::PermissionsExt;
    for allow in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_verre"));
        cmd.args(["serve", "--port", "0", "--local-control"]);
        if allow {
            cmd.arg("--control-results");
        }
        let mut child = cmd
            .env("VERRE_HOME", temp.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            BufReader::new(child.stdout.take().unwrap()).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let addr: SocketAddr = line
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap()
            .0
            .parse()
            .unwrap();
        let port = addr.port().to_string();
        let status = cli(temp.path(), &["control", "status", "--port", &port]).await;
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["apiVersion"],
            1
        );
        assert!(!temp.path().join(format!("ssh-{port}.sock")).exists());
        let read = cli(
            temp.path(),
            &["control", "--port", &port, "read", "absent:thread", "end"],
        )
        .await;
        assert_eq!(read.status.code(), Some(1));
        let err = String::from_utf8_lossy(&read.stderr);
        assert!(
            err.contains(if allow { "not resident" } else { "disabled" }),
            "{err}"
        );
        child.kill().await.unwrap();
    }
}
