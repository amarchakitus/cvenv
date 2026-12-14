//! Global configuration: env vars > ~/.config/cvenv/config.json > <repo>/etc/install.conf.

use crate::util::{expand, home, lock_file, read_json, write_json};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;

mod settings;
#[cfg(test)]
pub(crate) use settings::DEFAULT_MOUNT_RETENTION_DAYS;
pub(crate) use settings::{
    DEFAULT_CACHE_RETENTION_DAYS, KEYS, MountMode, RebuildMode, ValueKind, backend, build_tmpdir,
    mount_mode, mount_mode_in, mount_retention, mount_timeout, rebuild_mode, setting,
};

/// The `Keys:` section of `cvenv config --help`, from `KEYS`.
pub(crate) fn keys_help() -> String {
    let w = KEYS.iter().map(|k| k.key.len()).max().unwrap_or(0);
    let mut s = String::from("Keys:\n");
    for setting in KEYS {
        s.push_str(&format!(
            "  {:<w$}  {}\n",
            setting.key,
            setting.description(),
            w = w
        ));
    }
    s.push_str(
        "\nAn environment variable CVENV_<KEY> (e.g. CVENV_STORE) takes precedence over \
         the config file.\n\nExamples:\n  cvenv config\n  cvenv config get store\n  \
         cvenv config set slurm-args \"-p general --mem=32G\"\n  cvenv config unset mount-root",
    );
    crate::style::help(crate::style::enabled(std::io::stdout()), &s)
}

pub(crate) fn config_dir() -> PathBuf {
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

pub(crate) fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub(crate) fn registry_path() -> PathBuf {
    config_dir().join("registry.json")
}

/// The running cvenv binary (resolved).
pub(crate) fn exe_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .unwrap_or_else(|| PathBuf::from("cvenv"))
}

/// Repository checkout containing the binary (`<repo>/bin/cvenv`), if any.
pub(crate) fn repo_dir() -> Option<PathBuf> {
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
pub(crate) fn unquote_shell(v: &str) -> String {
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

fn parse_install_conf(text: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            m.insert(k.trim().to_string(), unquote_shell(v));
        }
    }
    m
}

fn install_conf() -> &'static BTreeMap<String, String> {
    static CONF: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    CONF.get_or_init(|| {
        repo_dir()
            .and_then(|repo| std::fs::read_to_string(repo.join("etc").join("install.conf")).ok())
            .map(|s| parse_install_conf(&s))
            .unwrap_or_default()
    })
}

fn install_key(key: &str) -> String {
    format!("CVENV_INSTALL_{}", key.to_uppercase().replace('-', "_"))
}

pub(crate) struct Snapshot(Map<String, Value>);

pub(crate) fn load_config() -> Snapshot {
    Snapshot(read_json(&config_path()).unwrap_or_default())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Env(&'static str),
    Config,
    InstallConf,
}

fn value_with_source_from(
    key: &str,
    env_lookup: impl Fn(&str) -> Option<String>,
    cfg: &Map<String, Value>,
    inst: &BTreeMap<String, String>,
) -> Option<(String, Source)> {
    if let Some(env) = setting(key).map(|s| s.env) {
        if let Some(v) = env_lookup(env) {
            if !v.is_empty() {
                return Some((v, Source::Env(env)));
            }
        }
    }
    if let Some(Value::String(v)) = cfg.get(key) {
        if !v.is_empty() {
            return Some((v.clone(), Source::Config));
        }
    }
    inst.get(&install_key(key))
        .filter(|v| !v.is_empty())
        .map(|v| (v.clone(), Source::InstallConf))
}

impl Snapshot {
    pub(crate) fn value_with_source(&self, key: &str) -> Option<(String, Source)> {
        value_with_source_from(key, |e| std::env::var(e).ok(), &self.0, install_conf())
    }

    pub(crate) fn value(&self, key: &str) -> Option<String> {
        self.value_with_source(key).map(|(v, _)| v)
    }

    pub(crate) fn store_dir(&self) -> PathBuf {
        self.value("store")
            .map(|v| expand(&v))
            .unwrap_or_else(|| home().join(".cvenv").join("envs"))
    }
}

pub(crate) fn value(key: &str) -> Option<String> {
    load_config().value(key)
}

pub(crate) fn store_dir() -> PathBuf {
    load_config().store_dir()
}

pub(crate) fn set_value(key: &str, val: Option<&str>) -> Result<()> {
    let _l = lock_file(&config_dir().join("config.json.lock"), true, "the config")?;
    let mut cfg: Map<String, Value> =
        crate::util::read_optional_json(&config_path())?.unwrap_or_default();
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
        assert_eq!(unquote_shell("\"a\\\"b\\$c\\n\""), "a\"b$c\\n");
        assert_eq!(unquote_shell("$'\\xz'"), "\\xz");
        assert_eq!(unquote_shell("''"), "");
    }

    #[test]
    fn install_conf_parsing() {
        let conf = parse_install_conf(
            "# comment\n\nexport CVENV_INSTALL_PIXI=/opt/pixi\n\
             CVENV_INSTALL_SLURM_ARGS=\"-p gpu --mem=32G\"\n\
             export CVENV_INSTALL_STORE='/lab/my envs'\n",
        );
        assert_eq!(conf["CVENV_INSTALL_PIXI"], "/opt/pixi");
        assert_eq!(conf["CVENV_INSTALL_SLURM_ARGS"], "-p gpu --mem=32G");
        assert_eq!(conf["CVENV_INSTALL_STORE"], "/lab/my envs");
    }

    #[test]
    fn value_precedence_and_empty_fallthrough() {
        let mut cfg = Map::new();
        cfg.insert("backend".into(), Value::String("squashfuse".into()));
        cfg.insert("store".into(), Value::String(String::new()));
        cfg.insert("mount-timeout".into(), Value::Number(60.into())); // non-string ignored
        let mut inst = BTreeMap::new();
        inst.insert("CVENV_INSTALL_BACKEND".into(), "apptainer".into());
        inst.insert("CVENV_INSTALL_STORE".into(), "/inst/store".into());
        inst.insert("CVENV_INSTALL_MOUNT_TIMEOUT".into(), "120".into());

        // env wins over config and install.conf
        assert_eq!(
            value_with_source_from(
                "backend",
                |k| (k == "CVENV_BACKEND").then(|| "apptainer".into()),
                &cfg,
                &inst,
            ),
            Some(("apptainer".into(), Source::Env("CVENV_BACKEND")))
        );
        // empty env falls through to config
        assert_eq!(
            value_with_source_from(
                "backend",
                |k| (k == "CVENV_BACKEND").then(String::new),
                &cfg,
                &inst,
            ),
            Some(("squashfuse".into(), Source::Config))
        );
        // empty config and non-string JSON fall through to install.conf
        assert_eq!(
            value_with_source_from("store", |_| None, &cfg, &inst),
            Some(("/inst/store".into(), Source::InstallConf))
        );
        assert_eq!(
            value_with_source_from("mount-timeout", |_| None, &cfg, &inst),
            Some(("120".into(), Source::InstallConf))
        );
        assert_eq!(
            value_with_source_from("unknown", |_| None, &cfg, &inst),
            None
        );
    }

    #[test]
    fn keys_are_unique() {
        let mut seen_keys = std::collections::BTreeSet::new();
        let mut seen_envs = std::collections::BTreeSet::new();
        for setting in KEYS {
            let (k, e) = (setting.key, setting.env);
            assert!(seen_keys.insert(k), "duplicate key {k}");
            assert!(seen_envs.insert(e), "duplicate env {e}");
        }
    }
}
