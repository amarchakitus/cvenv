//! `cvenv config`.

use crate::config::{self, ValueKind};
use crate::diagnostics::info;
use crate::util::{expand, is_executable, tilde};
use anyhow::Result;
use std::io::IsTerminal;
use std::path::Path;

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
        /// Don't test slurm-args with `sbatch --test-only`
        #[arg(long)]
        no_check: bool,
    },
    /// Remove a setting from the config file (back to its default)
    Unset { key: String },
}

/// A value as the listing shows it: paths with your home as `~`.
fn show(kind: ValueKind, v: &str) -> String {
    if kind == ValueKind::Path {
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
                .map(|setting| {
                    let (k, kind) = (setting.key, setting.kind);
                    let (val, src) = match cfg.value_with_source(k) {
                        Some((v, src)) => {
                            let src = match src {
                                config::Source::Env(e) => format!("env {}", e),
                                config::Source::Config => "config".into(),
                                config::Source::InstallConf => "install.conf".into(),
                            };
                            // what `auto` means here, set or not
                            let auto =
                                kind.supports_auto() && v.trim().eq_ignore_ascii_case("auto");
                            let v = if auto {
                                setting.default_description(&cfg).0
                            } else {
                                v
                            };
                            match broken(k, &v) {
                                Some(why) => (format!("{} ({})", show(kind, &v), why), src),
                                None => (show(kind, &v), src),
                            }
                        }
                        None => match setting.default_description(&cfg) {
                            (v, true) => (show(kind, &v), "detected".into()),
                            (v, false) => (show(kind, &v), "default".into()),
                        },
                    };
                    (k, src, val)
                })
                .collect();
            print!(
                "{}",
                listing(
                    crate::style::enabled(std::io::stdout()),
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
    let Some(setting) = config::setting(key) else {
        crate::bail_hint!(
            "`cvenv config --help` lists the keys",
            "unknown key '{}'",
            key
        );
    };
    // the default mount root is under the store: changing one may move the other
    let old_root = (key == "store" && !matches!(action, Some(ConfigAction::Get { .. })))
        .then(crate::squash::mount_root);
    match action {
        Some(ConfigAction::Get { .. }) => {
            let cfg = config::load_config();
            let v = if key == "store" {
                Some(cfg.store_dir().display().to_string())
            } else {
                cfg.value(key)
            };
            match v {
                Some(v) => println!("{}", v),
                // scripts get an empty line for an unset key, people the default
                None if std::io::stdout().is_terminal() => {
                    println!("{}", not_set(&setting.default_description(&cfg).0))
                }
                None => println!(),
            }
        }
        Some(ConfigAction::Set {
            ref value,
            no_check,
            ..
        }) => {
            setting.validate(value)?;
            let v = if setting.kind == ValueKind::Path {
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
            if key == "slurm-args" && !no_check {
                crate::batch::check_slurm_args(&v);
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
        for setting in config::KEYS {
            let (k, env) = (setting.key, setting.env);
            assert!(h.contains(&format!("  {} ", k)), "{k}");
            // the CVENV_<KEY> rule in the help holds for every key
            assert_eq!(env, format!("CVENV_{}", k.to_uppercase().replace('-', "_")));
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
}
