use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use verre_remote::{preferred_local_port, HealthInfo, RemoteError, Target, TunnelStatus};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-N" || arg == "-W") {
        fake_ssh(&args);
        return;
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--ignored" | "--list"))
    {
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_tests());
}

async fn run_tests() {
    test_tunnel_startup_multiplex_reconnect_and_cancel().await;
    test_port_closed_fast_detection().await;
    println!("fake_tunnel passed: single tunnel startup, reconnect on same port, cancellation, port closed");
}

async fn test_tunnel_startup_multiplex_reconnect_and_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let state_file = temp.path().join("crash_once.marker");
    env::set_var("FAKE_SSH_CRASH_ONCE_FILE", &state_file);
    env::remove_var("FAKE_SSH_REFUSE");

    let destination = "verre-fake-reconnect-host";
    let remote_port = 47600;
    let expected_port = preferred_local_port(destination, remote_port);
    let target =
        Target::with_ssh_binary(destination.into(), remote_port, env::current_exe().unwrap())
            .unwrap();

    let handle = target.start_tunnel().await.unwrap();
    assert_eq!(handle.address().port(), expected_port);
    assert_eq!(
        handle.health(),
        &HealthInfo {
            version: "0.7.4".into(),
            build_timestamp: Some(1_797_600_000),
            git_commit: Some("deadbeef1234".into()),
        }
    );

    let mut status = handle.status();
    assert_eq!(
        *status.borrow(),
        TunnelStatus::Connected {
            local_addr: handle.address()
        }
    );

    // Trigger a deterministic crash of the first ssh child and verify supervisor reconnects
    // on the exact same local port.
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let _ = client
        .get(format!("http://{}/crash", handle.address()))
        .send()
        .await;

    tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_reconnecting = false;
        loop {
            status.changed().await.unwrap();
            match *status.borrow() {
                TunnelStatus::Reconnecting { attempt } if attempt >= 1 => {
                    saw_reconnecting = true;
                }
                TunnelStatus::Connected { local_addr } if saw_reconnecting => {
                    assert_eq!(local_addr, handle.address());
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("tunnel should reconnect on the same local port");

    // Verify multiple concurrent requests succeed over the single reconnected tunnel.
    let url = format!("http://{}/api/health", handle.address());
    let (r1, r2, r3) = tokio::join!(
        client.get(&url).send(),
        client.get(&url).send(),
        client.get(&url).send()
    );
    for resp in [r1, r2, r3] {
        let resp = resp.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
    }

    // Stop cleanly and assert supervisor reaches Stopped.
    handle.stop();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if *status.borrow() == TunnelStatus::Stopped {
                break;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("tunnel should stop cleanly on cancel");
}

async fn test_port_closed_fast_detection() {
    env::remove_var("FAKE_SSH_CRASH_ONCE_FILE");
    env::set_var("FAKE_SSH_REFUSE", "1");
    let target = Target::with_ssh_binary(
        "verre-fake-refuse-host".into(),
        47601,
        env::current_exe().unwrap(),
    )
    .unwrap();
    let error = target.start_tunnel().await.err().expect("expected error");
    assert_eq!(error, RemoteError::PortClosed);
    assert_eq!(error.into_ui_message(), "SSH_VERRE_PORT_CLOSED");
    env::remove_var("FAKE_SSH_REFUSE");
}

fn fake_ssh(args: &[String]) {
    let forward = args
        .windows(2)
        .find_map(|pair| (pair[0] == "-L").then(|| pair[1].as_str()))
        .expect("expected -L forward argument");
    let parts: Vec<&str> = forward.split(':').collect();
    assert_eq!(parts.len(), 4, "unexpected -L format: {forward}");
    let local_port: u16 = parts[1].parse().unwrap();

    let refuse = env::var("FAKE_SSH_REFUSE").ok().as_deref() == Some("1");
    let crash_once = env::var("FAKE_SSH_CRASH_ONCE_FILE").ok().map(PathBuf::from);
    let should_crash = crash_once.as_ref().is_some_and(|path| {
        if path.exists() {
            false
        } else {
            let _ = fs::write(path, b"1");
            true
        }
    });

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async move {
            let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, local_port);
            let listener = TcpListener::bind(addr).await.unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    if should_crash && request.starts_with("GET /crash ") {
                        std::process::exit(255);
                    }
                    if refuse {
                        eprintln!(
                            "channel 2: open failed: connect failed: Connection refused"
                        );
                        return;
                    }
                    let body = r#"{"ok":true,"version":"0.7.4","buildTimestamp":1797600000,"gitCommit":"deadbeef1234"}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
}
