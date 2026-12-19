use std::{env, fs, io, path::Path, process::Command, time::UNIX_EPOCH};

fn main() -> io::Result<()> {
    emit_build_metadata();
    let manifest = env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let dist = Path::new(&manifest).join("../../apps/web/dist");
    println!("cargo:rerun-if-changed={}", dist.display());
    let output = env::var_os("OUT_DIR").unwrap();
    let output = Path::new(&output);
    let mut assets = String::from("static EMBEDDED: &[(&str, &[u8])] = &[\n");
    if dist.join("index.html").is_file() {
        collect(&dist, &dist, &output.join("web"), &mut assets)?;
    }
    assets.push_str("];\n");
    fs::write(output.join("assets.rs"), assets)
}

fn emit_build_metadata() {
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

fn collect(root: &Path, dir: &Path, output: &Path, assets: &mut String) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect(root, &path, output, assets)?;
        } else if kind.is_file() {
            let relative = path.strip_prefix(root).unwrap();
            let url = relative.to_string_lossy().replace('\\', "/");
            let snapshot = output.join(relative);
            fs::create_dir_all(snapshot.parent().unwrap())?;
            fs::copy(&path, &snapshot)?;
            assets.push_str(&format!("({url:?}, include_bytes!({snapshot:?})),\n"));
        }
    }
    Ok(())
}
