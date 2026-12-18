use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 64;
const MAX_DEPTH: usize = 8;
const MAX_ALIASES: usize = 200;

#[tauri::command]
pub(crate) async fn list_ssh_aliases(window: tauri::WebviewWindow) -> Result<Vec<String>, String> {
    super::require_local_window(&window)?;
    tauri::async_runtime::spawn_blocking(|| {
        let home = dirs::home_dir().ok_or_else(|| io::Error::other("No local home directory"))?;
        aliases_in(&home.join(".ssh"))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

fn aliases_in(directory: &Path) -> io::Result<Vec<String>> {
    let root = match directory.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error),
    };
    let mut scanner = Scanner {
        directory,
        root,
        visited: HashSet::new(),
        aliases: BTreeMap::new(),
    };
    scanner.scan(&directory.join("config"), 0)?;
    Ok(scanner.aliases.into_values().collect())
}

struct Scanner<'a> {
    directory: &'a Path,
    root: PathBuf,
    visited: HashSet<PathBuf>,
    aliases: BTreeMap<String, String>,
}

impl Scanner<'_> {
    fn scan(&mut self, path: &Path, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH || self.visited.len() >= MAX_FILES {
            return Ok(());
        }
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if depth != 0 || error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !path.starts_with(&self.root) || !fs::metadata(&path)?.is_file() {
            return if depth == 0 {
                Err(io::Error::other(
                    "SSH config is not a regular file inside .ssh",
                ))
            } else {
                Ok(())
            };
        }
        if !self.visited.insert(path.clone()) {
            return Ok(());
        }

        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(io::Error::other(
                "SSH config exceeds the alias scan size limit",
            ));
        }

        for line in String::from_utf8_lossy(&bytes)
            .trim_start_matches('\u{feff}')
            .lines()
        {
            let line = line.trim_start();
            let end = line
                .find(|ch: char| ch.is_ascii_whitespace() || ch == '=')
                .unwrap_or(line.len());
            let (directive, args) = line.split_at(end);
            let is_host = directive.eq_ignore_ascii_case("host");
            if !is_host && !directive.eq_ignore_ascii_case("include") {
                continue;
            }
            let args = args
                .trim_start()
                .strip_prefix('=')
                .unwrap_or(args.trim_start());
            for value in arguments(args) {
                if is_host {
                    if self.aliases.len() < MAX_ALIASES
                        && value.len() <= 253
                        && crate::ssh::valid_destination_part(&value)
                    {
                        self.aliases
                            .entry(value.to_ascii_lowercase())
                            .or_insert(value);
                    }
                } else {
                    self.scan_include(&value, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    fn scan_include(&mut self, value: &str, depth: usize) -> io::Result<()> {
        if depth > MAX_DEPTH || self.visited.len() >= MAX_FILES {
            return Ok(());
        }
        // OpenSSH resolves relative Includes against the user SSH directory, not the including file.
        let path = Path::new(value);
        let relative = if path.is_absolute() {
            match path
                .strip_prefix(self.directory)
                .or_else(|_| path.strip_prefix(&self.root))
            {
                Ok(relative) => relative,
                Err(_) => return Ok(()),
            }
        } else if let Ok(relative) = path.strip_prefix("~/.ssh") {
            relative
        } else {
            path
        };
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            || relative.to_string_lossy().contains("**")
        {
            return Ok(());
        }
        if !relative.to_string_lossy().contains(['*', '?', '[']) {
            return self.scan(&self.directory.join(relative), depth);
        }
        let Some(directory) = self.directory.to_str() else {
            return Ok(());
        };
        let pattern = Path::new(&glob::Pattern::escape(directory)).join(relative);
        let Some(pattern) = pattern.to_str() else {
            return Ok(());
        };
        let options = glob::MatchOptions {
            require_literal_separator: true,
            require_literal_leading_dot: true,
            ..glob::MatchOptions::new()
        };
        if let Ok(matches) = glob::glob_with(pattern, options) {
            for path in matches.take(MAX_FILES).flatten() {
                // A broad glob should not open keys or known_hosts next to the config.
                if path.extension().is_some_and(|ext| ext == "conf")
                    || path
                        .file_name()
                        .is_some_and(|name| name == "config" || name == "ssh_config")
                {
                    self.scan(&path, depth)?;
                }
            }
        }
        Ok(())
    }
}

fn arguments(line: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut value = String::new();
    let mut quote = None;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek().is_some_and(|next| {
                matches!(next, '"' | '\'' | '#') || next.is_ascii_whitespace()
            }) =>
            {
                value.push(chars.next().expect("peeked"));
            }
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            '"' | '\'' if quote == Some(ch) => quote = None,
            '#' if quote.is_none() => break,
            ch if ch.is_ascii_whitespace() && quote.is_none() => {
                if !value.is_empty() {
                    values.push(std::mem::take(&mut value));
                }
            }
            ch => value.push(ch),
        }
    }
    if quote.is_some() {
        return vec![];
    }
    if !value.is_empty() {
        values.push(value);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "verre-ssh-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(root.join(".ssh/conf.d")).unwrap();
            Self(root)
        }

        fn put(&self, name: &str, data: &str) {
            fs::write(self.0.join(name), data).unwrap();
        }

        fn aliases(&self) -> io::Result<Vec<String>> {
            aliases_in(&self.0.join(".ssh"))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn lists_literal_aliases_only_and_never_evaluates_match() {
        let fixture = Fixture::new();
        fixture.put(".ssh/config", "\u{feff}hOsT = build \"prod\" *.example !neg host? [group] -bad\r\n  HostName private.example\r\n  IdentityFile private_key\r\n# Host hidden\nHost PROD safe-name # ignored\nMatch exec \"not-a-command-to-run\"\nHost extra user@host\nHost \"broken\n");
        assert_eq!(
            fixture.aliases().unwrap(),
            ["build", "extra", "prod", "safe-name"]
        );
    }

    #[test]
    fn follows_local_includes_and_ignores_cycles_and_outside_paths() {
        let fixture = Fixture::new();
        fixture.put(
            ".ssh/config",
            "Include conf.d/* \"conf.d/file with spaces\" missing ../outside\nHost root\n",
        );
        fixture.put(
            ".ssh/conf.d/a.conf",
            "Include config ~/.ssh/conf.d/b.conf\nHost alpha\n",
        );
        fixture.put(".ssh/conf.d/b.conf", "Host beta\n");
        fixture.put(".ssh/conf.d/file with spaces", "Host gamma\n");
        fixture.put(".ssh/conf.d/.hidden.conf", "Host hidden\n");
        fixture.put(".ssh/conf.d/id_ed25519", "Host not-a-config\n");
        fixture.put("outside", "Host outside\n");
        assert_eq!(
            fixture.aliases().unwrap(),
            ["alpha", "beta", "gamma", "root"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_include_symlinks_outside_ssh() {
        let fixture = Fixture::new();
        fixture.put(".ssh/config", "Include conf.d/*\nHost local\n");
        fixture.put("outside", "Host outside\n");
        std::os::unix::fs::symlink(
            fixture.0.join("outside"),
            fixture.0.join(".ssh/conf.d/link.conf"),
        )
        .unwrap();
        assert_eq!(fixture.aliases().unwrap(), ["local"]);
    }

    #[test]
    fn handles_missing_and_oversized_config() {
        let fixture = Fixture::new();
        assert!(fixture.aliases().unwrap().is_empty());
        fixture.put(".ssh/config", &"#".repeat(MAX_CONFIG_BYTES as usize + 1));
        assert!(fixture.aliases().is_err());
    }
}
