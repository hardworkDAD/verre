use std::{cmp::Ordering, path::PathBuf, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};

use crate::{
    error::RemoteError,
    tunnel::{HealthInfo, Target},
};

const MAX_PAYLOAD: u64 = 96 * 1024 * 1024;
const INSTALL_SCRIPT: &str = include_str!("ssh_install.sh");

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildVersion {
    pub version: String,
    pub build_timestamp: Option<u64>,
}

impl BuildVersion {
    pub fn current_package() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            build_timestamp: option_env!("VERRE_BUILD_TIMESTAMP")
                .and_then(|value| value.parse::<u64>().ok()),
        }
    }

    pub fn from_health(health: &HealthInfo) -> Self {
        Self {
            version: health.version.clone(),
            build_timestamp: health.build_timestamp,
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstallPayload {
    pub path: PathBuf,
    pub sha256: String,
    pub build: BuildVersion,
}

#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    pub replace_managed: bool,
    pub allow_downgrade: bool,
}

fn parse_semver_core(version: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = version.trim().trim_start_matches('v');
    let (core, has_prerelease) = match trimmed.split_once('-') {
        Some((core, _)) => (core, true),
        None => (trimmed.split('+').next()?, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch, !has_prerelease))
}

/// Compares two builds (`candidate` vs `existing`), checking semver first and falling back to
/// build timestamp when semver matches. Returns `None` when versions cannot be ordered safely.
pub fn compare_builds(candidate: &BuildVersion, existing: &BuildVersion) -> Option<Ordering> {
    let cand = parse_semver_core(&candidate.version)?;
    let exist = parse_semver_core(&existing.version)?;
    match cand.cmp(&exist) {
        Ordering::Equal => match (candidate.build_timestamp, existing.build_timestamp) {
            (Some(cand_ts), Some(exist_ts)) => Some(cand_ts.cmp(&exist_ts)),
            _ => Some(Ordering::Equal),
        },
        order => Some(order),
    }
}

/// Returns `true` when installing `candidate` over `existing` would downgrade a newer remote build.
pub fn is_downgrade(candidate: &BuildVersion, existing: &BuildVersion) -> bool {
    compare_builds(candidate, existing) == Some(Ordering::Less)
}

// The source is compiled into the app; only a validated numeric port, byte count, and hex digest
// are passed as parameters. No destinations or credentials are interpolated into the remote shell.
pub(crate) fn install_command(port: u16, hash: &str, size: usize, replace_managed: bool) -> String {
    let quoted = INSTALL_SCRIPT.replace('\'', "'\\''");
    let mode = if replace_managed {
        "replace"
    } else {
        "install"
    };
    format!("exec sh -c '{quoted}' sh {port} {hash} {size} {mode}")
}

pub async fn install_managed<F>(
    target: &Target,
    options: InstallOptions,
    resolve_payload: F,
) -> Result<(), RemoteError>
where
    F: FnOnce(&str) -> Result<InstallPayload, RemoteError>,
{
    let running_health = match target.check_health().await {
        Ok(health) if options.replace_managed => Some(health),
        Ok(_) => return Err(RemoteError::InstallAlreadyRunning),
        Err(RemoteError::PortClosed) => None,
        Err(error) => return Err(error),
    };

    let architecture = target.run_setup_probe().await?;
    let payload = resolve_payload(&architecture)?;
    if payload.sha256.len() != 64 || !payload.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RemoteError::InstallUnsupported);
    }

    if let Some(health) = &running_health {
        let remote_build = BuildVersion::from_health(health);
        if !options.allow_downgrade && is_downgrade(&payload.build, &remote_build) {
            tracing::warn!(
                destination = %target.destination(),
                remote_version = %remote_build.version,
                remote_build_ts = ?remote_build.build_timestamp,
                candidate_version = %payload.build.version,
                candidate_build_ts = ?payload.build.build_timestamp,
                "refusing to downgrade a newer remote Verre server"
            );
            return Err(RemoteError::InstallDowngrade);
        }
    }

    let mut binary = tokio::fs::File::open(&payload.path)
        .await
        .map_err(|_| RemoteError::InstallUnsupported)?;
    let size = binary
        .metadata()
        .await
        .map_err(|_| RemoteError::InstallUnsupported)?
        .len();
    if size == 0 || size > MAX_PAYLOAD {
        return Err(RemoteError::InstallUnsupported);
    }

    let launch = install_command(
        target.verre_port(),
        &payload.sha256,
        size as usize,
        options.replace_managed,
    );
    timeout(Duration::from_secs(150), async {
        let child = target
            .remote_command(&launch)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| RemoteError::InstallFailed)?;
        send_payload(child, &mut binary, size).await
    })
    .await
    .map_err(|_| RemoteError::InstallFailed)??;

    for _ in 0..10 {
        if target.check_health().await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Err(RemoteError::InstallNotReady)
}

async fn send_payload(
    mut child: tokio::process::Child,
    binary: &mut tokio::fs::File,
    size: u64,
) -> Result<(), RemoteError> {
    let mut stdin = child.stdin.take().ok_or(RemoteError::InstallFailed)?;
    let stdout = child.stdout.take().ok_or(RemoteError::InstallFailed)?;
    let send = async {
        tokio::io::copy(&mut binary.take(size), &mut stdin).await?;
        stdin.shutdown().await
    };
    let read = async {
        let mut marker = Vec::new();
        stdout.take(128).read_to_end(&mut marker).await?;
        Ok::<_, std::io::Error>(marker)
    };
    let (sent, marker, status) = tokio::join!(send, read, child.wait());
    let status = status.map_err(|_| RemoteError::InstallFailed)?;
    match status.code() {
        Some(0) if sent.is_ok() && marker.is_ok_and(|m| m == b"verre-installed-v1\n") => Ok(()),
        Some(23 | 24) => Err(RemoteError::InstallUnsupported),
        Some(25) => Err(RemoteError::InstallUserService),
        Some(26) => Err(RemoteError::InstallExists),
        Some(27) => Err(RemoteError::InstallVerifyFailed),
        Some(28) => Err(RemoteError::InstallNotReady),
        Some(29) => Err(RemoteError::InstallLinger),
        Some(30) => Err(RemoteError::InstallBusy),
        _ => Err(RemoteError::InstallFailed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downgrade_guard_compares_semver_and_build_timestamp() {
        let v074_old = BuildVersion {
            version: "0.7.4".into(),
            build_timestamp: Some(1_700_000_000),
        };
        let v074_new = BuildVersion {
            version: "0.7.4".into(),
            build_timestamp: Some(1_700_005_000),
        };
        let v075 = BuildVersion {
            version: "0.7.5".into(),
            build_timestamp: Some(1_699_000_000),
        };
        let v074_no_ts = BuildVersion {
            version: "0.7.4".into(),
            build_timestamp: None,
        };

        assert!(is_downgrade(&v074_old, &v074_new));
        assert!(!is_downgrade(&v074_new, &v074_old));
        assert!(!is_downgrade(&v074_new, &v074_new));
        assert!(is_downgrade(&v074_new, &v075));
        assert!(!is_downgrade(&v075, &v074_new));
        // Missing build timestamps on equal semver are treated as equal (never block legacy servers).
        assert!(!is_downgrade(&v074_old, &v074_no_ts));
        assert!(!is_downgrade(&v074_no_ts, &v074_new));
    }

    #[test]
    fn prerelease_sorts_before_release_of_same_version() {
        let rc = BuildVersion {
            version: "0.8.0-rc.1".into(),
            build_timestamp: Some(2_000),
        };
        let rel = BuildVersion {
            version: "0.8.0".into(),
            build_timestamp: Some(1_000),
        };
        assert!(is_downgrade(&rc, &rel));
        assert!(!is_downgrade(&rel, &rc));
    }
}
