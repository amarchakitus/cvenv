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
    // (`pip install --help` and `--version` change nothing)
    let info_only = args
        .iter()
        .skip(1)
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "-V" | "--version"));
    if is_pip(prog)
        && args.first().map(|a| a == "install").unwrap_or(false)
        && !info_only
        && std::env::var_os("CVENV_ALLOW_PIP").is_none()
    {
        // package names, not option values (-r FILE, -c FILE, -i URL, ...)
        let mut pkgs: Vec<&str> = vec![];
        let mut requirements = false;
        let mut it = args[1..].iter().map(String::as_str);
        while let Some(a) = it.next() {
            if matches!(a, "-r" | "--requirement") {
                requirements = true;
                it.next();
            } else if a.starts_with("--requirement=") || (a.starts_with("-r") && a.len() > 2) {
                requirements = true;
            } else if matches!(
                a,
                "-c" | "--constraint"
                    | "-i"
                    | "--index-url"
                    | "--extra-index-url"
                    | "-f"
                    | "--find-links"
                    | "-e"
                    | "--editable"
                    | "-t"
                    | "--target"
            ) {
                it.next();
            } else if !a.starts_with('-') {
                pkgs.push(a);
            }
        }
        if !env.is_pixi() {
            crate::bail_hint!(
                format!(
                    "change the packages in the original {}, then `{}` (CVENV_ALLOW_PIP=1 runs pip anyway)",
                    if env.kind == Kind::Wrap { "image" } else { "installation" },
                    env.rebuild_hint()
                ),
                "`pip install` can't change the read-only image of env '{}'",
                env.name
            );
        }
        let add = if requirements {
            "`cvenv init NAME --import requirements.txt` imports a requirements file into a new env; \
             or `cvenv add --pypi PKG...`"
                .to_string()
        } else if pkgs.is_empty() {
            "`cvenv add --pypi PKG`".to_string()
        } else {
            format!("`cvenv add --pypi {}`", pkgs.join(" "))
        };
        crate::bail_hint!(
            format!(
                "{}, then `{}` (CVENV_ALLOW_PIP=1 runs pip anyway)",
                add,
                env.rebuild_hint()
            ),
            "`pip install` can't change the read-only image of env '{}'",
            env.name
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
            bail!("env '{}' has no {}", env.name, prog);
        }
        crate::bail_hint!(
            format!(
                "`cvenv add pip` (or `cvenv add --pypi PKG`), then `{}`",
                env.rebuild_hint()
            ),
            "env '{}' has no {}",
            env.name,
            prog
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
