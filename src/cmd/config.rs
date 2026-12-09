//! `cvenv config`.

use crate::config;
use crate::util::{expand, info, stdout_is_tty};
use anyhow::{bail, Result};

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

pub(crate) fn cmd_config(
    action: Option<&str>,
    key: Option<&str>,
    value: Option<&str>,
) -> Result<()> {
    match action {
        None | Some("list") | Some("show") => {
            println!("config file : {}", config::config_path().display());
            println!("registry    : {}", config::registry_path().display());
            for (k, _, desc) in config::KEYS {
                let (val, src) = match config::value_with_source(k) {
                    Some((v, config::Source::Env(e))) => (v, format!("env {}", e)),
                    Some((v, config::Source::Config)) => (v, "config".into()),
                    Some((v, config::Source::InstallConf)) => (v, "install.conf".into()),
                    None => (default_of(k), "default".into()),
                };
                println!("{:<14} = {:<50} [{}]  # {}", k, val, src, desc);
            }
            Ok(())
        }
        Some(a @ ("get" | "set" | "unset")) => {
            let key = key.ok_or_else(|| {
                anyhow::anyhow!(
                    "usage: cvenv config {} KEY{}",
                    a,
                    if a == "set" { " VALUE" } else { "" }
                )
            })?;
            if config::key_env(key).is_none() {
                bail!(
                    "unknown key '{}'. Keys: {}",
                    key,
                    config::KEYS
                        .iter()
                        .map(|k| k.0)
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            match a {
                "get" => {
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
                "set" => {
                    let v = value
                        .ok_or_else(|| anyhow::anyhow!("usage: cvenv config set KEY VALUE"))?;
                    validate(key, v)?;
                    let v = if config::PATH_KEYS.contains(&key) {
                        expand(v).display().to_string()
                    } else {
                        v.to_string()
                    };
                    config::set_value(key, Some(&v))?;
                    info(&format!("{} = {}", key, v));
                    if key == "store" {
                        info(&format!("new envs will be created in {} (existing envs stay put; use `cvenv move`)", v));
                    }
                }
                _ => {
                    config::set_value(key, None)?;
                    info(&format!("unset {}", key));
                }
            }
            Ok(())
        }
        Some(other) => bail!("unknown config action '{}' (list, get, set, unset)", other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_values_are_checked() {
        assert!(validate("backend", "Squashfuse").is_ok());
        assert!(validate("backend", "bogus").is_err());
        assert!(validate("rebuild-mode", "slurm1").is_err());
        assert!(validate("rebuild-mode", "SLURM").is_ok());
        assert!(validate("mount-mode", "direct").is_ok());
        assert!(validate("mount-timeout", "-1").is_err());
        assert!(validate("mount-retention", "14").is_ok());
        for k in [
            "store",
            "backend",
            "rebuild-mode",
            "mount-mode",
            "mount-timeout",
        ] {
            assert!(validate(k, " ").is_err(), "{k}");
        }
        assert!(validate("slurm-args", "").is_ok());
    }
}
