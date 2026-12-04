//! `cvenv config`.

use crate::config;
use crate::util::{expand, info};
use anyhow::{bail, Result};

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
                    None => (
                        if *k == "store" {
                            config::store_dir().display().to_string()
                        } else {
                            "(auto)".into()
                        },
                        "default".into(),
                    ),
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
                    println!("{}", v.unwrap_or_default());
                }
                "set" => {
                    let v = value
                        .ok_or_else(|| anyhow::anyhow!("usage: cvenv config set KEY VALUE"))?;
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
