//! Command resolution and process environment for mounted images.

use super::mount::ensure_mounted_for_command;
use super::mount_point;
use crate::diagnostics::info;
use crate::env::{Env, Kind, toml_to_string};
use crate::util::{is_executable, q};
use anyhow::{Result, anyhow, bail};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

/// Backstop against a command resolving back to a shim over and over (the direct case, e.g.
/// a stub's bin/ when the image is not mounted, is caught in `exec`); legitimate nesting
/// (`cvenv shell` -> script -> shim -> subprocess -> shim ...) stays well below the limit.
const DEPTH_VAR: &str = "_CVENV_SQUASH_DEPTH";
const MAX_DEPTH: u32 = 16;

/// Prepare a program or interactive shell in the mounted environment.
pub(crate) fn command(env: &Env, args: &[String], mode: &str) -> Result<Command> {
    let depth: u32 = std::env::var(DEPTH_VAR)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if depth >= MAX_DEPTH {
        crate::bail_hint!(
            format!(
                "check the image's mount with `cvenv info --env {}`",
                env.selector()
            ),
            "env '{}': the command keeps resolving back to a cvenv shim",
            env.name
        );
    }
    let meta = env.meta().ok_or_else(|| {
        anyhow!(
            "env '{}' has no build metadata - run `{}`",
            env.name,
            env.rebuild_hint()
        )
    })?;
    if let Some(mnt) = mount_point(env)? {
        ensure_mounted_for_command(env, &mnt)?;
    }
    let cfg = env.cfg();
    let mut penv: BTreeMap<String, String> = std::env::vars().collect();
    crate::runtime::drop_host_vars(env, &mut penv, false);
    let mut prepend: Vec<String> = vec![];
    let mut conda_activate: Option<PathBuf> = None;
    if env.kind == Kind::WrapInstall {
        let ip = meta.install_path.clone().unwrap_or_default();
        prepend.extend(
            meta.bin_dirs
                .iter()
                .map(|d| ip.join(d).display().to_string()),
        );
        if meta.conda {
            penv.insert("CONDA_PREFIX".into(), ip.display().to_string());
            conda_activate = Some(ip);
        }
    } else {
        penv.extend(meta.activation.clone());
        prepend.extend(meta.path_prepend.clone());
    }
    if let Some(t) = cfg.get("env").and_then(|v| v.as_table()) {
        for (k, v) in t {
            penv.insert(k.clone(), toml_to_string(v));
        }
    }
    penv.insert("CVENV_ENV".into(), env.name.clone());
    penv.insert("CVENV_IMAGE".into(), env.image().display().to_string());
    penv.insert(DEPTH_VAR.into(), (depth + 1).to_string());
    if cfg
        .get("isolate-user-site")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        penv.insert("PYTHONNOUSERSITE".into(), "1".into());
    }
    // pip can't write to the read-only image; never let it fall back to ~/.local
    if std::env::var_os("CVENV_ALLOW_PIP").is_none() {
        penv.insert("PIP_USER".into(), "0".into());
    }
    // another env's shims (it is active in this shell) must not stand in for commands this
    // env lacks; this env's own shim dir stays (its pip guards)
    let mut host_path = penv.get("PATH").cloned().unwrap_or_default();
    if let Some(other) = std::env::var_os("CVENV_SHIM_DIR").filter(|d| !d.is_empty()) {
        let other = PathBuf::from(other);
        if crate::util::normalize(&other) != crate::util::normalize(&env.shim_dir()) {
            host_path = crate::runtime::path_without(&host_path, &[other]);
        }
    }
    let mut path: Vec<String> = prepend.clone();
    path.extend(
        host_path
            .split(':')
            .filter(|p| !p.is_empty() && !prepend.iter().any(|x| x == p))
            .map(String::from),
    );
    penv.insert("PATH".into(), path.join(":"));

    let mut argv: Vec<String> = if mode == "shell" {
        penv.insert("PS1".into(), format!("({}) \\w \\$ ", env.name));
        let mut v = vec!["bash".to_string(), "--norc".into()];
        v.extend(args.iter().cloned());
        v
    } else {
        args.to_vec()
    };
    if argv.is_empty() {
        bail!("no command given");
    }
    let cmd = argv[0].clone();
    if !argv[0].contains('/') {
        if let Some(p) = meta.exec_paths.get(&argv[0]) {
            argv[0] = p.clone();
        }
    }
    // a command that should come from the image but resolves to a shim (e.g. the stub's
    // bin/ of a wrap-install env whose image is not mounted) would only call us again
    let resolved = if argv[0].contains('/') {
        Some(PathBuf::from(&argv[0]))
    } else {
        penv.get("PATH").and_then(|p| {
            std::env::split_paths(p)
                .map(|d| d.join(&argv[0]))
                .find(|c| is_executable(c))
        })
    };
    if let Some(r) = &resolved {
        let expected_in_image = meta.exec_paths.contains_key(&cmd)
            || meta
                .install_path
                .as_ref()
                .is_some_and(|ip| crate::util::is_under(r, ip));
        if expected_in_image && crate::runtime::is_shim(r) {
            crate::bail_hint!(
                format!(
                    "check the image's mount with `cvenv info --env {}`",
                    env.selector()
                ),
                "env '{}': {} resolves to a cvenv shim, not to the image's command",
                env.name,
                cmd
            );
        }
    }
    if let Some(ip) = conda_activate {
        // conda envs: run the packages' activate.d scripts like `conda activate` would
        let mut w = vec![
            "/bin/bash".to_string(),
            "-c".into(),
            format!(
                "for f in {}/etc/conda/activate.d/*.sh; do [ -f \"$f\" ] && . \"$f\"; done; exec \"$@\"",
                q(&ip.display().to_string())
            ),
            "cvenv-activate".into(),
        ];
        w.extend(argv);
        argv = w;
    }
    if std::env::var_os("CVENV_DEBUG").is_some() {
        info(&format!(
            "exec (squashfuse): {}",
            argv.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ")
        ));
    }
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().envs(&penv);
    Ok(c)
}
