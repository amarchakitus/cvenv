//! `cvenv config`.

use crate::config;
use crate::util::{expand, info, stdout_is_tty};
use anyhow::{bail, Result};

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

/// What an unset key means.
fn default_of(key: &str) -> String {
    match key {
        "store" => config::store_dir().display().to_string(),
        "backend" => "auto (Apptainer if installed, else squashfuse)".into(),
        "rebuild-mode" => "local".into(),
        "build-tmpdir" => "/tmp".into(),
        "base-image" => crate::build::default_base_image(),
        "mount-timeout" => crate::squash::DEFAULT_MOUNT_TIMEOUT.to_string(),
        "mount-retention" => crate::squash::DEFAULT_MOUNT_RETENTION_DAYS.to_string(),
        "mount-mode" => "auto".into(),
        "mount-root" => crate::squash::mount_root().display().to_string(),
        "repo" => crate::update::DEFAULT_REPO.into(),
        "apptainer" | "apptainer-conf" | "squashfuse" | "pixi" => "(found automatically)".into(),
        "shared-install" => "(none: shared envs' shims run your own cvenv)".into(),
        _ => "(none)".into(),
    }
}

/// Values cvenv would otherwise misread silently (`rebuild-mode = slurm1` acts as local; an
/// empty path becomes the current directory).
fn validate(key: &str, v: &str) -> Result<()> {
    let t = v.trim().to_lowercase();
    const CHOICE_KEYS: [&str; 5] = [
        "backend",
        "rebuild-mode",
        "mount-mode",
        "mount-timeout",
        "mount-retention",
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
        "rebuild-mode" => matches!(t.as_str(), "local" | "slurm"),
        "mount-mode" => matches!(t.as_str(), "auto" | "systemd" | "direct"),
        "mount-timeout" => t.parse::<u64>().is_ok(),
        // days, as seconds
        "mount-retention" => t
            .parse::<u64>()
            .is_ok_and(|d| d.checked_mul(86400).is_some()),
        _ => true,
    };
    if !ok {
        let expected = match key {
            "backend" => "auto, apptainer or squashfuse",
            "rebuild-mode" => "local or slurm",
            "mount-mode" => "auto, systemd or direct",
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
            let rows: Vec<_> = config::KEYS
                .iter()
                .map(|(k, _, _)| {
                    let (val, src) = match config::value_with_source(k) {
                        Some((v, config::Source::Env(e))) => (v, format!("env {}", e)),
                        Some((v, config::Source::Config)) => (v, "config".into()),
                        Some((v, config::Source::InstallConf)) => (v, "install.conf".into()),
                        None => (default_of(k), "default".into()),
                    };
                    (*k, src, val)
                })
                .collect();
            print!(
                "{}",
                listing(
                    crate::style::enabled(1),
                    &config::config_path().display().to_string(),
                    &config::registry_path().display().to_string(),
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
                None if stdout_is_tty() => println!("(not set: {})", default_of(key)),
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
        assert!(validate("mount-mode", "fuse").is_err());
        assert!(validate("mount-timeout", "0").is_ok());
        assert!(validate("mount-timeout", "-1").is_err());
        assert!(validate("mount-timeout", "abc").is_err());
        assert!(validate("mount-retention", "0").is_ok());
        assert!(validate("mount-retention", "14").is_ok());
        assert!(validate("mount-retention", "-1").is_err());
        assert!(validate("mount-retention", &u64::MAX.to_string()).is_err());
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
