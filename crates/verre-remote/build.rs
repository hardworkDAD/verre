use std::{env, process::Command, time::UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-env-changed=VERRE_BUILD_TIMESTAMP");
    println!("cargo:rerun-if-env-changed=VERRE_GIT_SHA");

    let timestamp = env::var("VERRE_BUILD_TIMESTAMP")
        .ok()
        .or_else(|| env::var("SOURCE_DATE_EPOCH").ok())
        .filter(|value| value.parse::<u64>().is_ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs().to_string())
                .unwrap_or_default()
        });
    if !timestamp.is_empty() {
        println!("cargo:rustc-env=VERRE_BUILD_TIMESTAMP={timestamp}");
    }

    let sha = env::var("VERRE_GIT_SHA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let output = Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        })
        .unwrap_or_default();
    if !sha.is_empty() {
        println!("cargo:rustc-env=VERRE_GIT_SHA={sha}");
    }
}
