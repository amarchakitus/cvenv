//! Global configuration: env vars > ~/.config/cvenv/config.json > <repo>/etc/install.conf.

use crate::util::{expand, home, lock_file, read_json, write_json};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

/// (key, environment override, description)
pub const KEYS: &[(&str, &str, &str)] = &[
    (
        "store",
        "CVENV_STORE",
        "default directory in which new envs are created",
    ),
    (
        "backend",
        "CVENV_BACKEND",
        "image backend for builds: auto | apptainer | squashfuse",
    ),
    (
        "apptainer",
        "CVENV_APPTAINER",
        "apptainer (or singularity) executable",
    ),
    (
        "apptainer-conf",
        "CVENV_APPTAINER_CONF",
        "apptainer.conf (to detect site bind paths)",
    ),
    (
        "squashfuse",
        "CVENV_SQUASHFUSE",
        "squashfuse_ll (or squashfuse) executable",
    ),
    (
        "mount-timeout",
        "CVENV_MOUNT_TIMEOUT",
        "seconds an unused squashfuse mount stays (default 600)",
    ),
    (
        "mount-mode",
        "CVENV_MOUNT_MODE",
        "squashfuse mounts: auto (systemd if running) | systemd | direct",
    ),
    (
        "mount-root",
        "CVENV_MOUNT_ROOT",
        "where squashfuse images are mounted (default <store>/.cvenv-mnt)",
    ),
    (
        "mount-retention",
        "CVENV_MOUNT_RETENTION",
        "days before an old build's mount directory is removed (default 14)",
    ),
    (
        "pixi",
        "CVENV_PIXI",
        "pixi executable (also copied into images)",
    ),
    (
        "build-tmpdir",
        "CVENV_BUILD_TMPDIR",
        "node-local scratch dir for builds (default /tmp)",
    ),
    (
        "pixi-cache",
        "CVENV_PIXI_CACHE",
        "persistent package cache for builds",
    ),
    (
        "base-image",
        "CVENV_BASE_IMAGE",
        "default base image for Apptainer builds (default: the pinned pixi image)",
    ),
    (
        "build-apptainer-args",
        "CVENV_BUILD_APPTAINER_ARGS",
        "extra `apptainer build` arguments, e.g. --fakeroot (shell words)",
    ),
    (
        "rebuild-mode",
        "CVENV_REBUILD_MODE",
        "where `cvenv rebuild` builds: local | slurm",
    ),
    (
        "slurm-args",
        "CVENV_SLURM_ARGS",
        "sbatch arguments for `cvenv rebuild --slurm`",
    ),
    (
        "shared-install",
        "CVENV_SHARED_INSTALL",
        "dir others can read: shared envs' shims run a copy of cvenv kept there",
    ),
    (
        "repo",
        "CVENV_REPO",
        "GitHub repo that `cvenv self-update` installs releases from",
    ),
];

pub const PATH_KEYS: &[&str] = &[
    "store",
    "apptainer",
    "apptainer-conf",
    "squashfuse",
    "mount-root",
    "pixi",
    "build-tmpdir",
    "pixi-cache",
    "shared-install",
];

/// The `Keys:` section of `cvenv config --help`, from `KEYS`.
pub fn keys_help() -> String {
    let w = KEYS.iter().map(|k| k.0.len()).max().unwrap_or(0);
    let mut s = String::from("Keys:\n");
    for (k, _, desc) in KEYS {
        s.push_str(&format!("  {:<w$}  {}\n", k, desc, w = w));
    }
    s.push_str(
        "\nAn environment variable CVENV_<KEY> (e.g. CVENV_STORE) takes precedence over \
         the config file.\n\nExamples:\n  cvenv config\n  cvenv config get store\n  \
         cvenv config set slurm-args \"-p general --mem=32G\"\n  cvenv config unset mount-root",
    );
    crate::style::help(crate::style::enabled(1), &s)
}

pub fn key_env(key: &str) -> Option<&'static str> {
    KEYS.iter().find(|k| k.0 == key).map(|k| k.1)
}

pub fn config_dir() -> PathBuf {
    if let Ok(d) = std::env::var("CVENV_CONFIG_DIR") {
        if !d.is_empty() {
            return expand(&d);
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("cvenv")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn registry_path() -> PathBuf {
    config_dir().join("registry.json")
}

/// The running cvenv binary (resolved).
pub fn exe_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| PathBuf::from("cvenv"))
}

/// Repository checkout containing the binary (`<repo>/bin/cvenv`), if any.
pub fn repo_dir() -> Option<PathBuf> {
    let exe = exe_path();
    let repo = exe.parent()?.parent()?.to_path_buf();
    if repo.join("etc").is_dir() || repo.join("Cargo.toml").is_file() {
        Some(repo)
    } else {
        None
    }
}

/// One shell word as written by `printf %q` (or by hand): '...', "...", $'...' (bash ANSI-C,
/// used for non-printable characters) and backslash escapes, possibly concatenated.
fn unquote_shell(v: &str) -> String {
    let v = v.trim();
    let mut out = String::new();
    let mut it = v.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match c {
            '$' if v[i + 1..].starts_with('\'') => {
                it.next(); // the opening quote
                let mut body = String::new();
                while let Some((_, c)) = it.next() {
                    match c {
                        '\'' => break,
                        '\\' => {
                            body.push('\\');
                            if let Some((_, n)) = it.next() {
                                body.push(n);
                            }
                        }
                        _ => body.push(c),
                    }
                }
                out.push_str(&unescape_ansi_c(&body));
            }
            '\'' => {
                for (_, c) in it.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    out.push(c);
                }
            }
            '"' => {
                while let Some((_, c)) = it.next() {
                    match c {
                        '"' => break,
                        '\\' => match it.peek() {
                            Some(&(_, n)) if "\"\\$`".contains(n) => {
                                out.push(n);
                                it.next();
                            }
                            _ => out.push('\\'),
                        },
                        _ => out.push(c),
                    }
                }
            }
            '\\' => {
                if let Some((_, n)) = it.next() {
                    out.push(n);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// The body of a bash `$'...'` string.
fn unescape_ansi_c(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        i += 2;
        match c {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'e' | b'E' => out.push(0x1b),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'0'..=b'7' => {
                // up to three octal digits
                let mut v = (c - b'0') as u32;
                let mut n = 1;
                while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            b'x' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 2 && i < b.len() && b[i].is_ascii_hexdigit() {
                    v = v * 16 + (b[i] as char).to_digit(16).unwrap_or(0);
                    i += 1;
                    n += 1;
                }
                if n == 0 {
                    out.extend_from_slice(b"\\x");
                } else {
                    out.push(v as u8);
                }
            }
            other => out.push(other), // \\ \' \" \?
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn install_conf() -> &'static BTreeMap<String, String> {
    static CONF: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    CONF.get_or_init(|| {
        let mut m = BTreeMap::new();
        if let Some(repo) = repo_dir() {
            if let Ok(s) = std::fs::read_to_string(repo.join("etc").join("install.conf")) {
                for line in s.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let line = line.strip_prefix("export ").unwrap_or(line);
                    if let Some((k, v)) = line.split_once('=') {
                        m.insert(k.trim().to_string(), unquote_shell(v));
                    }
                }
            }
        }
        m
    })
}

fn install_key(key: &str) -> String {
    format!("CVENV_INSTALL_{}", key.to_uppercase().replace('-', "_"))
}

pub fn load_config() -> Map<String, Value> {
    read_json(&config_path()).unwrap_or_default()
}

pub enum Source {
    Env(&'static str),
    Config,
    InstallConf,
}

pub fn value_with_source(key: &str) -> Option<(String, Source)> {
    if let Some(env) = key_env(key) {
        if let Ok(v) = std::env::var(env) {
            if !v.is_empty() {
                return Some((v, Source::Env(env)));
            }
        }
    }
    if let Some(Value::String(v)) = load_config().get(key) {
        if !v.is_empty() {
            return Some((v.clone(), Source::Config));
        }
    }
    install_conf()
        .get(&install_key(key))
        .filter(|v| !v.is_empty())
        .map(|v| (v.clone(), Source::InstallConf))
}

pub fn value(key: &str) -> Option<String> {
    value_with_source(key).map(|(v, _)| v)
}

pub fn store_dir() -> PathBuf {
    value("store")
        .map(|v| expand(&v))
        .unwrap_or_else(|| home().join(".cvenv").join("envs"))
}

pub fn set_value(key: &str, val: Option<&str>) -> Result<()> {
    let _l = lock_file(&config_dir().join("config.json.lock"), true, "the config")?;
    let mut cfg = load_config();
    match val {
        Some(v) => {
            cfg.insert(key.to_string(), Value::String(v.to_string()));
        }
        None => {
            cfg.remove(key);
        }
    }
    write_json(&config_path(), &cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_unquoting() {
        assert_eq!(unquote_shell("/plain/path"), "/plain/path");
        assert_eq!(unquote_shell("'/a b'"), "/a b");
        assert_eq!(unquote_shell("\"/a b\""), "/a b");
        assert_eq!(unquote_shell("/a\\ b"), "/a b");
        assert_eq!(unquote_shell("$'/x\\ty'"), "/x\ty");
        assert_eq!(unquote_shell("/a\\ b$'\\n'c"), "/a b\nc");
        assert_eq!(unquote_shell("$'caf\\303\\251'"), "caf\u{e9}");
        assert_eq!(unquote_shell("$'it\\'s'"), "it's");
        assert_eq!(unquote_shell("$'\\x41\\101'"), "AA");
    }
}
