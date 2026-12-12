//! `cvenv config`.

use crate::config;
use crate::env::Backend;
use crate::runtime::apptainer_conf;
use crate::util::{expand, info, is_executable, stdout_is_tty, tilde};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand)]
pub(crate) enum ConfigAction {
    /// Show every setting, its value and where it comes from (the default)
    #[command(alias = "show")]
    List,
    /// Print the value of a setting
    Get { key: String },
    /// Change a setting (saved in the config file)
    Set {
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Remove a setting from the config file (back to its default)
    Unset { key: String },
}

/// What an unset key means here, and whether that was detected on this node (a tool found)
/// rather than a fixed default.
fn default_of(key: &str) -> (String, bool) {
    let found = |p: Option<PathBuf>| match p {
        Some(p) => (p.display().to_string(), true),
        None => ("(not found)".to_string(), false),
    };
    let fixed = |s: String| (s, false);
    match key {
        "apptainer" => found(Backend::Apptainer.locate_tool()),
        "squashfuse" => found(Backend::Squashfuse.locate_tool()),
        "pixi" => found(crate::runtime::find_pixi().ok()),
        "apptainer-conf" => found(
            Backend::Apptainer
                .locate_tool()
                .and_then(|a| apptainer_conf(&a)),
        ),
        // a built env keeps its backend
        "backend" => fixed(
            match (
                Backend::Apptainer.locate_tool(),
                Backend::Squashfuse.locate_tool(),
            ) {
                (Some(_), _) => "auto (new envs: apptainer on this node)".into(),
                (None, Some(_)) => "auto (new envs: squashfuse on this node)".into(),
                (None, None) => "auto (neither apptainer nor squashfuse found)".into(),
            },
        ),
        "compression" => fixed(crate::compression::auto_summary()),
        "mount-mode" => fixed({
            let shared = if crate::squash::systemd_user_runtime().is_some() {
                "systemd"
            } else {
                "direct"
            };
            if crate::privns::known_unsupported() {
                format!(
                    "auto ({} on this node: private mounts don't work here)",
                    shared
                )
            } else {
                format!("auto (private on this node; {} where that fails)", shared)
            }
        }),
        "store" => fixed(config::store_dir().display().to_string()),
        "rebuild-mode" => fixed("local".into()),
        "build-tmpdir" => fixed("/tmp".into()),
        "base-image" => fixed(crate::build::default_base_image()),
        "mount-timeout" => fixed(crate::squash::DEFAULT_MOUNT_TIMEOUT.to_string()),
        "mount-retention" => fixed(crate::squash::DEFAULT_MOUNT_RETENTION_DAYS.to_string()),
        "cache-retention" => fixed(crate::cache::DEFAULT_RETENTION_DAYS.to_string()),
        "mount-root" => fixed(crate::squash::mount_root().display().to_string()),
        "repo" => fixed(crate::update::DEFAULT_REPO.into()),
        _ => fixed("(none)".into()),
    }
}

/// A value as the listing shows it: paths with your home as `~`.
fn show(key: &str, v: &str) -> String {
    if config::PATH_KEYS.contains(&key) {
        tilde(Path::new(v))
    } else {
        v.to_string()
    }
}

/// `config get` of an unset key, for people: `(not set: none)`, not `(not set: (none))`.
fn not_set(default: &str) -> String {
    let d = default
        .strip_prefix('(')
        .and_then(|d| d.strip_suffix(')'))
        .unwrap_or(default);
    format!("(not set: {})", d)
}

/// A set tool path that cvenv can't use (it falls back to searching PATH).
fn broken(key: &str, v: &str) -> Option<&'static str> {
    let p = expand(v);
    match key {
        "apptainer" | "squashfuse" | "pixi" if !is_executable(&p) => Some("not executable"),
        // find_pixi skips shims
        "pixi" if crate::runtime::is_shim(&p) => Some("a cvenv shim"),
        "apptainer-conf" if !p.is_file() => Some("not found"),
        _ => None,
    }
}

/// Values cvenv would otherwise misread silently (`rebuild-mode = slurm1` acts as local; an
/// empty path becomes the current directory).
fn validate(key: &str, v: &str) -> Result<()> {
    let t = v.trim().to_lowercase();
    const CHOICE_KEYS: [&str; 7] = [
        "backend",
        "compression",
        "rebuild-mode",
        "mount-mode",
        "mount-timeout",
        "mount-retention",
        "cache-retention",
    ];
    if t.is_empty() && (config::PATH_KEYS.contains(&key) || CHOICE_KEYS.contains(&key)) {
        crate::bail_hint!(
            format!("`cvenv config unset {}` clears it", key),
            "{} can't be empty",
            key
        )
    }
    let ok = match key {
        "backend" => t == "auto" || crate::env::Backend::parse(&t).is_some(),
        "compression" => t == "auto" || crate::compression::Compression::parse(&t).is_some(),
        "rebuild-mode" => matches!(t.as_str(), "local" | "slurm"),
        "mount-mode" => matches!(t.as_str(), "auto" | "private" | "systemd" | "direct"),
        "mount-timeout" => t.parse::<u64>().is_ok(),
        // days, as seconds
        "mount-retention" | "cache-retention" => t
            .parse::<u64>()
            .is_ok_and(|d| d.checked_mul(86400).is_some()),
        _ => true,
    };
    if !ok {
        let expected = match key {
            "backend" => "auto, apptainer or squashfuse",
            "compression" => "auto, zstd, lz4 or gzip",
            "rebuild-mode" => "local or slurm",
            "mount-mode" => "auto, private, systemd or direct",
            _ => "a whole number (0 or more)",
        };
        bail!("invalid {} '{}': expected {}", key, v, expected);
    }
    Ok(())
}

/// The `cvenv config` listing: the files, then one row per key (key, source, value), with the
/// value last so a long path doesn't push the other columns out of line. The keys' meanings
/// are in `cvenv config --help`. `on`: colors as in the help text (headers green, keys cyan).
fn listing(on: bool, config_file: &str, registry: &str, rows: &[(&str, String, String)]) -> String {
    use crate::style::{header, literal};
    let wk = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(3);
    let ws = rows.iter().map(|r| r.1.len()).max().unwrap_or(0).max(6);
    // pad before painting: escape codes would count towards the width
    let wf = wk.max("config file".len());
    let mut s = String::new();
    for (name, path) in [("config file", config_file), ("registry", registry)] {
        s.push_str(&format!(
            "{}  {}\n",
            header(on, &format!("{:<wf$}", name)),
            path
        ));
    }
    s.push_str(&format!(
        "\n{}  {}  {}\n",
        header(on, &format!("{:<wk$}", "KEY")),
        header(on, &format!("{:<ws$}", "SOURCE")),
        header(on, "VALUE")
    ));
    for (k, src, val) in rows {
        s.push_str(&format!(
            "{}  {:<ws$}  {}\n",
            literal(on, &format!("{:<wk$}", k)),
            src,
            val
        ));
    }
    s
}

pub(crate) fn cmd_config(action: Option<ConfigAction>) -> Result<()> {
    let key = match &action {
        None | Some(ConfigAction::List) => {
            let cfg = config::load_config();
            let rows: Vec<_> = config::KEYS
                .iter()
                .map(|(k, _, _)| {
                    let (val, src) = match config::value_with_source(k, &cfg) {
                        Some((v, src)) => {
                            let src = match src {
                                config::Source::Env(e) => format!("env {}", e),
                                config::Source::Config => "config".into(),
                                config::Source::InstallConf => "install.conf".into(),
                            };
                            // what `auto` means here, set or not
                            let auto = matches!(*k, "backend" | "mount-mode" | "compression")
                                && v.trim().eq_ignore_ascii_case("auto");
                            let v = if auto { default_of(k).0 } else { v };
                            match broken(k, &v) {
                                Some(why) => (format!("{} ({})", show(k, &v), why), src),
                                None => (show(k, &v), src),
                            }
                        }
                        None => match default_of(k) {
                            (v, true) => (show(k, &v), "detected".into()),
                            (v, false) => (show(k, &v), "default".into()),
                        },
                    };
                    (*k, src, val)
                })
                .collect();
            print!(
                "{}",
                listing(
                    crate::style::enabled(1),
                    &tilde(&config::config_path()),
                    &tilde(&config::registry_path()),
                    &rows
                )
            );
            return Ok(());
        }
        Some(ConfigAction::Get { key })
        | Some(ConfigAction::Set { key, .. })
        | Some(ConfigAction::Unset { key }) => key.as_str(),
    };
    if config::key_env(key).is_none() {
        crate::bail_hint!(
            "`cvenv config --help` lists the keys",
            "unknown key '{}'",
            key
        );
    }
    // the default mount root is under the store: changing one may move the other
    let old_root = (key == "store").then(crate::squash::mount_root);
    match action {
        Some(ConfigAction::Get { .. }) => {
            let v = if key == "store" {
                Some(config::store_dir().display().to_string())
            } else {
                config::value(key)
            };
            match v {
                Some(v) => println!("{}", v),
                // scripts get an empty line for an unset key, people the default
                None if stdout_is_tty() => println!("{}", not_set(&default_of(key).0)),
                None => println!(),
            }
        }
        Some(ConfigAction::Set { ref value, .. }) => {
            validate(key, value)?;
            let v = if config::PATH_KEYS.contains(&key) {
                expand(value).display().to_string()
            } else {
                value.to_string()
            };
            config::set_value(key, Some(&v))?;
            info(&format!("{} = {}", key, v));
            if key == "store" {
                info(&format!(
                    "new envs will be created in {} (existing envs stay put; use `cvenv move`)",
                    v
                ));
            }
        }
        _ => {
            config::set_value(key, None)?;
            info(&format!("unset {}", key));
        }
    }
    if let Some(old) = old_root {
        let new = crate::squash::mount_root();
        if new != old {
            info(&format!(
                "the mount root follows store: new squashfuse builds mount under {} \
                 (`cvenv config set mount-root {}` keeps the old one)",
                new.display(),
                crate::util::qp(&old)
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_lists_every_key() {
        let h = config::keys_help();
        for (k, env, _) in config::KEYS {
            assert!(h.contains(&format!("  {} ", k)), "{k}");
            // the CVENV_<KEY> rule in the help holds for every key
            assert_eq!(
                *env,
                format!("CVENV_{}", k.to_uppercase().replace('-', "_"))
            );
        }
    }

    #[test]
    fn listing_aligns_columns() {
        let rows = [
            ("store", "config".to_string(), "/a/b".to_string()),
            (
                "build-apptainer-args",
                "default".to_string(),
                "(none)".to_string(),
            ),
            ("pixi", "install.conf".to_string(), "/x/pixi".to_string()),
        ];
        let out = listing(false, "/c/config.json", "/c/registry.json", &rows);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "config file           /c/config.json");
        assert_eq!(lines[1], "registry              /c/registry.json");
        assert_eq!(lines[2], "");
        assert_eq!(lines[3], "KEY                   SOURCE        VALUE");
        assert_eq!(lines[4], "store                 config        /a/b");
        assert_eq!(lines[5], "build-apptainer-args  default       (none)");
        assert_eq!(lines[6], "pixi                  install.conf  /x/pixi");
        // colors don't move the columns
        let colored = listing(true, "/c/config.json", "/c/registry.json", &rows);
        assert_ne!(colored, out);
        let mut plain = colored.clone();
        while let Some(i) = plain.find('\x1b') {
            let j = i + plain[i..].find('m').unwrap();
            plain.replace_range(i..=j, "");
        }
        assert_eq!(plain, out);
    }

    #[test]
    fn unusable_tool_paths_are_flagged() {
        assert_eq!(
            broken("apptainer", "/no/such/apptainer"),
            Some("not executable")
        );
        assert_eq!(broken("pixi", "/no/such/pixi"), Some("not executable"));
        assert_eq!(broken("apptainer-conf", "/no/such.conf"), Some("not found"));
        assert_eq!(broken("squashfuse", "/bin/sh"), None);
        assert_eq!(broken("store", "/no/such/dir"), None);
        // an executable shim: find_pixi skips it
        let d = crate::test_support::TempDir::new("config-shim");
        crate::test_support::write_executable(&d.join("pixi"), "#!/bin/sh\n");
        let pixi = d.join("pixi").display().to_string();
        assert_eq!(broken("pixi", &pixi), None);
        std::os::unix::fs::symlink("/bin/true", d.join(crate::env::SHIM_LINK)).unwrap();
        assert_eq!(broken("pixi", &pixi), Some("a cvenv shim"));
        assert_eq!(broken("squashfuse", &pixi), None);
    }

    #[test]
    fn get_shows_defaults_without_nested_parentheses() {
        assert_eq!(not_set("(not found)"), "(not set: not found)");
        assert_eq!(not_set("(none)"), "(not set: none)");
        assert_eq!(not_set("/tmp"), "(not set: /tmp)");
        assert_eq!(
            not_set("auto (new envs: apptainer on this node)"),
            "(not set: auto (new envs: apptainer on this node))"
        );
    }

    #[test]
    fn config_values_are_checked() {
        assert!(validate("backend", "auto").is_ok());
        assert!(validate("backend", "apptainer").is_ok());
        assert!(validate("backend", "Squashfuse").is_ok());
        assert!(validate("backend", "bogus").is_err());
        assert!(validate("rebuild-mode", "local").is_ok());
        assert!(validate("rebuild-mode", "SLURM").is_ok());
        assert!(validate("rebuild-mode", "slurm1").is_err());
        assert!(validate("mount-mode", "auto").is_ok());
        assert!(validate("mount-mode", "systemd").is_ok());
        assert!(validate("mount-mode", "direct").is_ok());
        assert!(validate("mount-mode", "private").is_ok());
        assert!(validate("mount-mode", "fuse").is_err());
        assert!(validate("mount-timeout", "0").is_ok());
        assert!(validate("mount-timeout", "-1").is_err());
        assert!(validate("mount-timeout", "abc").is_err());
        assert!(validate("mount-retention", "0").is_ok());
        assert!(validate("mount-retention", "14").is_ok());
        assert!(validate("mount-retention", "-1").is_err());
        assert!(validate("mount-retention", &u64::MAX.to_string()).is_err());
        assert!(validate("cache-retention", "0").is_ok());
        assert!(validate("cache-retention", "30").is_ok());
        assert!(validate("cache-retention", "a month").is_err());
        for k in [
            "store",
            "mount-root",
            "shared-install",
            "backend",
            "rebuild-mode",
            "mount-mode",
            "mount-timeout",
            "mount-retention",
        ] {
            assert!(validate(k, " ").is_err(), "{k}");
        }
        assert!(validate("slurm-args", "").is_ok());
    }
}
