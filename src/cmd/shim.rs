//! Running a command through a shim, and the pip guards.

use crate::env::{env_for_shim_dir, warn_if_stale, Kind};
use crate::runtime::exec_in_container;
use anyhow::{bail, Result};
use std::path::Path;

pub(crate) fn is_pip(prog: &str) -> bool {
    prog == "pip"
        || prog == "pip3"
        || prog
            .strip_prefix("pip3.")
            .map(|v| v.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
}

pub(crate) fn shim_main(shim_dir: &Path, prog: &str, args: &[String]) -> Result<()> {
    let env = match env_for_shim_dir(shim_dir) {
        Some(e) => e,
        None => bail!(
            "{}: the env owning {} is not registered (moved or unregistered?)",
            prog,
            shim_dir.display()
        ),
    };
    if is_pip(prog)
        && args.first().map(|a| a == "install").unwrap_or(false)
        && std::env::var_os("CVENV_ALLOW_PIP").is_none()
    {
        let pkgs: Vec<&str> = args[1..]
            .iter()
            .map(String::as_str)
            .filter(|a| !a.starts_with('-'))
            .collect();
        if !env.is_pixi() {
            bail!(
                "`pip install` cannot modify the read-only image of the wrapped env '{}' (and would \
                 litter ~/.local).\n    Change the packages in the original {} and run `{}`.\n    \
                 (set CVENV_ALLOW_PIP=1 to run pip anyway)",
                env.name,
                if env.kind == Kind::Wrap { "image" } else { "installation" },
                env.rebuild_hint()
            );
        }
        bail!(
            "`pip install` cannot modify the read-only image (and would litter ~/.local).\n    \
             Use `cvenv add --pypi {}` and then `{}`.\n    (set CVENV_ALLOW_PIP=1 to run pip anyway)",
            pkgs.join(" "),
            env.rebuild_hint()
        );
    }
    if !env.built() {
        bail!(
            "env '{}' has not been built yet - run `{}`",
            env.name,
            env.rebuild_hint()
        );
    }
    if (prog == "pip" || prog == "pip3")
        && !env
            .meta()
            .map(|m| m.bins.iter().any(|b| b == prog))
            .unwrap_or(false)
    {
        if !env.is_pixi() {
            bail!(
                "the wrapped env '{}' has no {} (the shim only stops a host pip from installing \
                 into ~/.local)",
                env.name,
                prog
            );
        }
        bail!(
            "env '{}' has no {}. Add packages with `cvenv add --pypi PKG` (or `cvenv add pip`), then `{}`",
            env.name,
            prog,
            env.rebuild_hint()
        );
    }
    warn_if_stale(&env);
    let mut argv = vec![prog.to_string()];
    argv.extend(args.iter().cloned());
    exec_in_container(&env, &argv, "exec")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_detection() {
        assert!(is_pip("pip") && is_pip("pip3") && is_pip("pip3.12"));
        assert!(!is_pip("pipx") && !is_pip("pip3.x"));
    }
}
