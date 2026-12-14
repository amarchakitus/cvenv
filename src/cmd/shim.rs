//! Running a command through a shim, and the pip guards.

use crate::env::{Kind, env_for_shim_dir, warn_if_stale};
use crate::runtime::exec_in_container;
use anyhow::{Result, bail};
use std::path::Path;

fn is_pip(prog: &str) -> bool {
    prog == "pip"
        || prog == "pip3"
        || prog
            .strip_prefix("pip3.")
            .map(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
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
        let (pkgs, requirements) = pip_install_packages(&args[1..]);
        if !env.is_pixi() {
            crate::bail_hint!(
                format!(
                    "change the packages in the original {}, then `{}` (CVENV_ALLOW_PIP=1 runs pip anyway)",
                    if env.kind == Kind::Wrap {
                        "image"
                    } else {
                        "installation"
                    },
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
        crate::bail_hint!(
            format!("build it with `{}`", env.rebuild_hint()),
            "env '{}' has not been built yet",
            env.name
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
    warn_if_stale(&env)?;
    let mut argv = vec![prog.to_string()];
    argv.extend(args.iter().cloned());
    exec_in_container(&env, &argv, "exec")
}

/// `pip install` options that take a value (pip 25), as separate words or `--opt=value`.
const PIP_VALUE_OPTS: &[&str] = &[
    "-c",
    "--constraint",
    "-e",
    "--editable",
    "-t",
    "--target",
    "--platform",
    "--python-version",
    "--implementation",
    "--abi",
    "--root",
    "--prefix",
    "--src",
    "--upgrade-strategy",
    "-C",
    "--config-settings",
    "--global-option",
    "--no-binary",
    "--only-binary",
    "--progress-bar",
    "--root-user-action",
    "--report",
    "-i",
    "--index-url",
    "--extra-index-url",
    "-f",
    "--find-links",
    "--log",
    "--proxy",
    "--retries",
    "--timeout",
    "--exists-action",
    "--trusted-host",
    "--cert",
    "--client-cert",
    "--cache-dir",
    "--keyring-provider",
    "--use-feature",
    "--use-deprecated",
    "--python",
    "--group",
    "--log-file",
    "--local-log",
    "--resume-retries",
    "--build-constraint",
    "--uploaded-prior-to",
];

/// The package arguments of `pip install ARGS` (not option values: -r FILE, -i URL,
/// --no-binary :all:, ...), and whether a requirements file was given.
fn pip_install_packages(args: &[String]) -> (Vec<&str>, bool) {
    let mut pkgs = vec![];
    let mut requirements = false;
    let mut it = args.iter().map(String::as_str);
    while let Some(a) = it.next() {
        if matches!(a, "-r" | "--requirement") {
            requirements = true;
            it.next();
        } else if a.starts_with("--requirement=") || (a.starts_with("-r") && a.len() > 2) {
            requirements = true;
        } else if PIP_VALUE_OPTS.contains(&a) {
            it.next();
        } else if !a.starts_with('-') && !a.starts_with(':') {
            pkgs.push(a);
        }
    }
    (pkgs, requirements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pip_detection() {
        assert!(is_pip("pip") && is_pip("pip3") && is_pip("pip3.12"));
        assert!(!is_pip("pipx") && !is_pip("pip3.x") && !is_pip("pip3."));
    }

    #[test]
    fn pip_install_package_arguments() {
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let a = v("--no-binary :all: -i https://x/simple numpy --only-binary=:none: scipy>=1");
        assert_eq!(pip_install_packages(&a), (vec!["numpy", "scipy>=1"], false));
        let a = v("--log-file /l --resume-retries 3 --build-constraint b.txt rich");
        assert_eq!(pip_install_packages(&a), (vec!["rich"], false));
        let a = v("-r req.txt --target /t six");
        assert_eq!(pip_install_packages(&a), (vec!["six"], true));
        let a = v("--requirement=req.txt -U --no-deps");
        assert_eq!(pip_install_packages(&a), (Vec::<&str>::new(), true));
        let a = v("-rreq.txt -e .");
        assert_eq!(pip_install_packages(&a), (Vec::<&str>::new(), true));
        let a = v("--editable . :ignored pytest");
        assert_eq!(pip_install_packages(&a), (vec!["pytest"], false));
    }
}
