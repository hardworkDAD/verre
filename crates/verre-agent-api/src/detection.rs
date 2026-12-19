use std::{
    env, fs,
    path::{Component, Path, PathBuf},
};

pub fn search_directories() -> Vec<PathBuf> {
    let mut dirs: Vec<_> = env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .filter(|path| path.is_absolute())
        .collect();
    if let Some(home) = env::home_dir() {
        dirs.extend([
            home.join(".local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            home.join(".npm-global/bin"),
            home.join(".bun/bin"),
            home.join(".cargo/bin"),
            home.join(".local/share/pnpm"),
            home.join("Library/pnpm"),
        ]);
        for (variable, default, suffix) in [
            ("NVM_BIN", "", ""),
            ("FNM_MULTISHELL_PATH", "", "bin"),
            ("BUN_INSTALL", ".bun", "bin"),
            ("CARGO_HOME", ".cargo", "bin"),
            ("NPM_CONFIG_PREFIX", ".npm-global", "bin"),
            ("PNPM_HOME", "", ""),
        ] {
            if let Some(root) = env::var_os(variable)
                .map(PathBuf::from)
                .or_else(|| (!default.is_empty()).then(|| home.join(default)))
            {
                dirs.push(if suffix.is_empty() {
                    root
                } else {
                    root.join(suffix)
                });
            }
        }
        let nvm = env_path("NVM_DIR")
            .or_else(|| env_path("XDG_CONFIG_HOME").map(|root| root.join("nvm")))
            .unwrap_or_else(|| home.join(".nvm"));
        dirs.push(nvm.join("current/bin"));
        dirs.extend(nvm_default_bin(&nvm));
        let fnm = env_path("FNM_DIR")
            .or_else(|| env_path("XDG_DATA_HOME").map(|root| root.join("fnm")))
            .unwrap_or_else(|| {
                home.join(if cfg!(target_os = "macos") {
                    "Library/Application Support/fnm"
                } else {
                    ".local/share/fnm"
                })
            });
        for root in [fnm, home.join(".fnm")] {
            dirs.push(root.join("aliases/default/bin"));
            dirs.push(root.join("aliases/default/installation/bin"));
        }
        let volta = env_path("VOLTA_HOME").unwrap_or_else(|| home.join(".volta"));
        dirs.push(volta.join("bin"));
        dirs.extend(volta_default_bin(&volta));
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(appdata.join("npm"));
        }
        if let Some(local) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            dirs.push(local.join("pnpm"));
        }
        dirs.extend(windows_registry_path_dirs());
    }
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(dirs.len());
    for path in dirs {
        if !path.is_absolute() {
            continue;
        }
        let key = {
            let raw = path.to_string_lossy();
            let trimmed = raw.trim_end_matches(['\\', '/']);
            #[cfg(windows)]
            {
                trimmed.to_ascii_lowercase()
            }
            #[cfg(not(windows))]
            {
                trimmed.to_owned()
            }
        };
        if seen.insert(key) {
            unique.push(path);
        }
    }
    unique
}

#[cfg(windows)]
pub fn windows_registry_path_dirs() -> Vec<PathBuf> {
    use winreg::{enums::*, RegKey};

    let mut dirs = Vec::new();
    for (hive, subkey) in [
        (HKEY_CURRENT_USER, r"Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        let Ok(key) = RegKey::predef(hive).open_subkey_with_flags(subkey, KEY_READ) else {
            continue;
        };
        let Ok(raw) = key.get_value::<String, _>("Path") else {
            continue;
        };
        for entry in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let expanded = expand_windows_env(entry);
            let path = PathBuf::from(expanded);
            if path.is_absolute() {
                dirs.push(path);
            }
        }
    }
    dirs
}

#[cfg(windows)]
fn expand_windows_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty() {
                if let Ok(value) = env::var(name) {
                    out.push_str(&value);
                } else {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
            }
            rest = &after[end + 1..];
        } else {
            out.push('%');
            rest = after;
            break;
        }
    }
    out.push_str(rest);
    out
}

fn env_path(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn nvm_default_bin(root: &Path) -> Option<PathBuf> {
    let aliases = root.join("alias");
    let mut value = fs::read_to_string(aliases.join("default")).ok()?;
    for _ in 0..8 {
        let alias = value.trim();
        let prefix = alias.trim_start_matches('v');
        let latest = matches!(alias, "node" | "stable");
        if latest || prefix.starts_with(|prefix: char| prefix.is_ascii_digit()) {
            return fs::read_dir(root.join("versions/node"))
                .ok()?
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name();
                    let version = name.to_str()?.strip_prefix('v')?;
                    let numbers = version
                        .split('.')
                        .map(str::parse::<u64>)
                        .collect::<Result<Vec<_>, _>>()
                        .ok()?;
                    (latest
                        || version == prefix
                        || version
                            .strip_prefix(prefix)
                            .is_some_and(|rest| rest.starts_with('.')))
                    .then(|| (numbers, entry.path()))
                })
                .max()
                .map(|(_, path)| path.join("bin"));
        }
        if alias.is_empty()
            || !Path::new(alias)
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return None;
        }
        value = fs::read_to_string(aliases.join(alias)).ok()?;
    }
    None
}

fn volta_default_bin(root: &Path) -> Option<PathBuf> {
    let platform: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("tools/user/platform.json")).ok()?).ok()?;
    let version = platform["node"]["runtime"].as_str()?;
    if !version.split('.').all(|part| part.parse::<u64>().is_ok()) {
        return None;
    }
    Some(root.join("tools/image/node").join(version).join("bin"))
}

/// A command another app puts on PATH to start or install an agent, rather than the agent itself:
/// VS Code's `bin/copilot-shim/copilot`, which offers to install GitHub Copilot CLI when it is
/// missing.
pub fn launcher(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|folder| folder.eq_ignore_ascii_case("copilot-shim"))
}

pub fn usable(path: &Path) -> bool {
    if launcher(path) {
        return false;
    }
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

#[test]
fn vs_code_copilot_launcher_is_not_the_agent() {
    assert!(launcher(Path::new(
        "C:/Apps/Microsoft VS Code/bin/copilot-shim/copilot.exe"
    )));
    assert!(!usable(Path::new(
        "/usr/share/code/bin/copilot-shim/copilot"
    )));
    assert!(!launcher(Path::new("/usr/local/bin/copilot")));
}
