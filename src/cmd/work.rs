//! Working with an env: `add`, `remove`, `task` (pixi pass-through), `list`, `run`, `shell`.

use crate::env::{resolve_env, warn_if_stale, Backend, Env};
use crate::runtime::{exec_in_container, find_pixi, IMG_PIXI};
use crate::util::info;
use crate::{build, env, runtime, squash};
use anyhow::{bail, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

/// `-h`/`--help` for cvenv itself: before `--` and before the first command word, skipping
/// `--env NAME` (`cvenv run python --help` and `cvenv run -- --help` are the command's).
fn wants_help(argv: &[String]) -> bool {
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return true,
            "--" => return false,
            "--env" | "-n" => {
                it.next();
            }
            a if !a.starts_with('-') => return false,
            _ => {}
        }
    }
    false
}

/// Extract `--env NAME` / `-n NAME` / `--env=NAME`. With `stop_at_positional`, only
/// options before the first positional argument are examined (for `run CMD ...`).
pub(crate) fn split_env_opt(
    argv: &[String],
    stop_at_positional: bool,
) -> Result<(Option<String>, Vec<String>)> {
    let mut name = None;
    let mut rest = vec![];
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if a == "--" {
            let from = if stop_at_positional { i + 1 } else { i };
            rest.extend(argv[from..].iter().cloned());
            break;
        }
        if a == "--env" || a == "-n" {
            name = Some(
                argv.get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("{} needs a value", a))?
                    .clone(),
            );
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("--env=") {
            name = Some(v.to_string());
            i += 1;
            continue;
        }
        if stop_at_positional && !a.starts_with('-') {
            rest.extend(argv[i..].iter().cloned());
            break;
        }
        rest.push(a.clone());
        i += 1;
    }
    Ok((name, rest))
}

pub(crate) fn host_pixi(args: &[String]) -> Result<bool> {
    let mut cmd = Command::new(find_pixi()?);
    cmd.args(args);
    for k in runtime::HOST_ENV_DROP {
        cmd.env_remove(k);
    }
    Ok(cmd.status()?.success())
}

pub(crate) fn cmd_add_remove(verb: &str, argv: &[String]) -> Result<()> {
    let (name, rest) = split_env_opt(argv, false)?;
    if rest.is_empty() || rest[0] == "-h" || rest[0] == "--help" {
        println!(
            "usage: cvenv {v} [--env NAME] [pixi {v} options] SPEC...\n\
             Edits the env's manifest only (`pixi {v} --frozen`); run `cvenv rebuild` to apply.\n\
             Examples: cvenv {v} numpy 'scipy>=1.11'   cvenv {v} --pypi requests   cvenv {v} --feature cuda pytorch-gpu",
            v = verb
        );
        return Ok(());
    }
    let e = resolve_env(name.as_deref(), true, true)?;
    require_pixi(&e, verb)?;
    squash::drop_pixi_envs_link(&e);
    let mut args = vec![
        verb.to_string(),
        "--manifest-path".into(),
        e.manifest.display().to_string(),
        "--frozen".into(),
    ];
    args.extend(rest);
    if !host_pixi(&args)? {
        std::process::exit(1);
    }
    info(&format!(
        "{} updated; the image is unchanged until you run `{}`",
        e.manifest.file_name().unwrap_or_default().to_string_lossy(),
        e.rebuild_hint()
    ));
    Ok(())
}

pub(crate) fn cmd_task(argv: &[String]) -> Result<()> {
    let (name, mut rest) = split_env_opt(argv, false)?;
    // pixi's own help (`task --help`, `task SUB --help`) needs no env. Only there: later
    // arguments may belong to the task's command (`task add serve python -m http.server -h ::`)
    if rest
        .iter()
        .take(2)
        .take_while(|a| *a != "--")
        .any(|a| a == "-h" || a == "--help")
    {
        let mut args = vec!["task".to_string()];
        args.extend(rest.iter().cloned());
        if !host_pixi(&args)? {
            std::process::exit(1);
        }
        return Ok(());
    }
    let e = resolve_env(name.as_deref(), true, true)?;
    require_pixi(&e, "task")?;
    squash::drop_pixi_envs_link(&e);
    if rest.is_empty() {
        rest.push("list".into());
    }
    let mut args = vec![
        "task".to_string(),
        rest[0].clone(),
        "--manifest-path".into(),
        e.manifest.display().to_string(),
    ];
    args.extend(rest[1..].iter().cloned());
    if !host_pixi(&args)? {
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) fn cmd_list(argv: &[String]) -> Result<()> {
    if wants_help(argv) {
        println!(
            "usage: cvenv list [--env NAME|PATH] [PATTERN...]\n\
             Packages in the env's image (substring match); for wrapped envs, the commands they expose."
        );
        return Ok(());
    }
    let (name, rest) = split_env_opt(argv, false)?;
    let e = resolve_env(name.as_deref(), true, true)?;
    if !e.is_pixi() {
        // wrapped envs: list the exposed commands
        let meta = e
            .meta()
            .ok_or_else(|| anyhow::anyhow!("env '{}' has no metadata", e.name))?;
        let pats: Vec<&String> = rest.iter().filter(|a| !a.starts_with('-')).collect();
        println!("Commands exposed by {} env '{}':", e.kind.label(), e.name);
        for (n, p) in &meta.exec_paths {
            if pats.is_empty() || pats.iter().any(|x| n.contains(x.as_str())) {
                println!("  {:<24} {}", n, p);
            }
        }
        return Ok(());
    }
    let p = e.art().join("packages.txt");
    let text = fs::read_to_string(&p)
        .map_err(|_| anyhow::anyhow!("env '{}' has not been built yet", e.name))?;
    let pats: Vec<&String> = rest.iter().filter(|a| !a.starts_with('-')).collect();
    for (i, line) in text.lines().enumerate() {
        if i == 0 || pats.is_empty() || pats.iter().any(|p| line.contains(p.as_str())) {
            println!("{}", line);
        }
    }
    warn_if_stale(&e);
    Ok(())
}

pub(crate) fn cmd_run(argv: &[String], exec_mode: bool) -> Result<()> {
    if wants_help(argv) {
        let verb = if exec_mode { "exec" } else { "run" };
        println!(
            "usage: cvenv {v} [--env NAME|PATH] [--] COMMAND [ARGS...]\n{what}",
            v = verb,
            what = if exec_mode {
                "Runs COMMAND in the env (never as a pixi task)."
            } else {
                "Runs COMMAND in the env; a pixi task of that name runs as the task, and a \
                 single quoted command line (\"a && b\") runs in pixi's task shell \
                 (`cvenv exec` does neither)."
            }
        );
        return Ok(());
    }
    // (split_env_opt already consumed a `--` separator)
    let (name, mut rest) = split_env_opt(argv, true)?;
    if rest.is_empty() {
        bail!("usage: cvenv run [--env NAME] COMMAND [ARGS...]   (COMMAND may be a pixi task)");
    }
    let e = resolve_env(name.as_deref(), true, true)?;
    if !e.built() {
        bail!(
            "env '{}' has not been built yet - run `{}`",
            e.name,
            e.rebuild_hint()
        );
    }
    warn_if_stale(&e);
    if !exec_mode && e.is_pixi() {
        let is_task = env::tasks_for(&e, &e.pixi_env, crate::cmd::init::host_platform())
            .contains_key(&rest[0]);
        if is_task || is_shell_string(&rest) {
            if let Some(old) = e.meta().and_then(|m| env::moved_from(&e, &m)) {
                crate::bail_hint!(
                    format!("run `{}`", e.rebuild_hint()),
                    "pixi can't find the env in the image: it was built for {}, which has moved",
                    old.display()
                );
            }
            let mut argv = pixi_run_argv(&e, false)?;
            argv.extend(rest);
            rest = argv;
        }
    }
    exec_in_container(&e, &rest, "exec")
}

/// `cvenv run "a && b"`: one argument that is a command line, not a program (pixi runs it
/// with its deno_task_shell, as `pixi run "a && b"` does).
fn is_shell_string(rest: &[String]) -> bool {
    rest.len() == 1 && rest[0].contains(char::is_whitespace) && !Path::new(&rest[0]).exists()
}

/// The `pixi run` command (up to the task) that runs tasks of `e` from its image, and the
/// variables it needs. `skip_deps`: run the task alone, its dependencies already ran.
pub(crate) fn pixi_run_argv(e: &Env, skip_deps: bool) -> Result<Vec<String>> {
    let mut argv = if e.backend() == Backend::Squashfuse {
        // host pixi, pointed at the mounted env; --as-is: never install into the read-only image
        std::env::set_var("PIXI_HOME", squash::task_pixi_home(e)?);
        // host settings that would override that PIXI_HOME's config
        std::env::remove_var("PIXI_CONFIG_FILE");
        std::env::remove_var("PIXI_NO_CONFIG");
        vec![
            find_pixi()?.display().to_string(),
            "run".into(),
            "--as-is".into(),
        ]
    } else {
        // --as-is (= --frozen --no-install): never sync into the read-only image
        vec![IMG_PIXI.to_string(), "run".into(), "--as-is".into()]
    };
    if skip_deps {
        argv.push("--skip-deps".into());
    }
    let manifest = if e.backend() == Backend::Squashfuse {
        e.manifest.clone()
    } else {
        e.container_manifest()
    };
    argv.extend([
        "--manifest-path".into(),
        manifest.display().to_string(),
        "-e".into(),
        e.pixi_env.clone(),
    ]);
    // pixi re-checks [system-requirements] cuda; CPU-only nodes have no __cuda
    if std::env::var_os("CONDA_OVERRIDE_CUDA").is_none() {
        if let Some(c) = env::cuda_requirement(e) {
            std::env::set_var("CONDA_OVERRIDE_CUDA", c);
        }
    }
    // pixi may touch its repodata cache: keep it on node-local disk, not $HOME
    if std::env::var_os("PIXI_CACHE_DIR").is_none() {
        std::env::set_var(
            "PIXI_CACHE_DIR",
            build::build_tmp_root()?.join("pixi-run-cache"),
        );
    }
    Ok(argv)
}

pub(crate) fn cmd_shell(argv: &[String]) -> Result<()> {
    if wants_help(argv) {
        println!(
            "usage: cvenv shell [--env NAME|PATH] [ARGS...]\n\
             Starts an interactive bash in the env; ARGS go to bash."
        );
        return Ok(());
    }
    let (name, rest) = split_env_opt(argv, true)?;
    let e = resolve_env(name.as_deref(), true, true)?;
    if !e.built() {
        bail!(
            "env '{}' has not been built yet - run `{}`",
            e.name,
            e.rebuild_hint()
        );
    }
    warn_if_stale(&e);
    exec_in_container(&e, &rest, "shell")
}

pub(crate) fn require_pixi(e: &Env, verb: &str) -> Result<()> {
    if !e.is_pixi() {
        crate::bail_hint!(
            format!("its settings are in {}", e.manifest.display()),
            "`cvenv {}` needs a pixi env; '{}' is a {} env",
            verb,
            e.name,
            e.kind.label()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn env_option_parsing() {
        let (n, r) = split_env_opt(&s(&["--pypi", "--env", "foo", "requests"]), false).unwrap();
        assert_eq!(n.as_deref(), Some("foo"));
        assert_eq!(r, s(&["--pypi", "requests"]));
        // for `run`, options after the command belong to the command
        let (n, r) = split_env_opt(&s(&["-n", "foo", "python", "--env", "x"]), true).unwrap();
        assert_eq!(n.as_deref(), Some("foo"));
        assert_eq!(r, s(&["python", "--env", "x"]));
        let (n, r) = split_env_opt(&s(&["--env=bar", "--", "-c", "1"]), true).unwrap();
        assert_eq!(n.as_deref(), Some("bar"));
        assert_eq!(r, s(&["-c", "1"]));
        // only the first `--` is the separator
        let (_, r) = split_env_opt(&s(&["--", "--", "foo"]), true).unwrap();
        assert_eq!(r, s(&["--", "foo"]));
    }

    #[test]
    fn shell_strings_go_to_pixi() {
        assert!(is_shell_string(&s(&["echo a && echo b"])));
        assert!(!is_shell_string(&s(&["python"])));
        assert!(!is_shell_string(&s(&["echo", "a b"]))); // a program and its arguments
        let d = std::env::temp_dir().join(format!("cvenv-test-sh {}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        assert!(!is_shell_string(&s(&[&d.display().to_string()]))); // a path with a space
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn help_flags_for_cvenv_or_the_command() {
        assert!(wants_help(&s(&["--help"])));
        assert!(wants_help(&s(&["--env", "x", "-h"])));
        assert!(!wants_help(&s(&["python", "--help"])));
        assert!(!wants_help(&s(&["--", "--help"])));
        assert!(!wants_help(&s(&["--env", "--help"]))); // the env's name
    }
}
