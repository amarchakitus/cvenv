//! Working with an env: `add`, `remove`, `task` (pixi pass-through), `list`, `run`, `shell`.

use crate::diagnostics::info;
use crate::env::{Backend, Env, resolve_env, warn_if_stale};
use crate::runtime::{IMG_PIXI, exec_in_container, find_pixi};
use crate::{build, companion, env, runtime, squash};
use anyhow::{Result, bail};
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
fn split_env_opt(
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

/// Help text, styled like the rest (`style::help`).
fn print_help(text: &str) {
    print!(
        "{}",
        crate::style::help(crate::style::enabled(std::io::stdout()), text)
    );
}

fn host_pixi(args: &[String]) -> Result<bool> {
    let mut cmd = Command::new(find_pixi()?);
    cmd.args(args);
    for k in runtime::HOST_ENV_DROP {
        cmd.env_remove(k);
    }
    Ok(cmd.status()?.success())
}

/// `cvenv add --help` / `cvenv remove --help`.
pub(crate) fn add_remove_help(verb: &str) -> String {
    format!(
        "{what} the env's manifest (`pixi {v} --frozen`); `cvenv rebuild` applies it\n\
             \n\
             Usage: cvenv {v} [OPTIONS] SPEC...\n\
             \n\
             Options:\n  \
               -n, --env NAME|PATH  The env (default: this directory's env, else the active one)\n  \
               --pypi               PyPI packages instead of conda packages\n  \
               --feature FEATURE    The pixi feature to change\n  \
               ...                  Other `pixi {v}` options: `pixi {v} --help`\n\
             \n\
             Examples:\n  \
               cvenv {v} numpy 'scipy>=1.11'\n  \
               cvenv {v} --pypi requests\n  \
               cvenv {v} --feature cuda pytorch-gpu\n",
        what = if verb == "add" {
            "Add dependencies to"
        } else {
            "Remove dependencies from"
        },
        v = verb
    )
}

pub(crate) fn cmd_add_remove(verb: &str, argv: &[String]) -> Result<()> {
    let (name, rest) = split_env_opt(argv, false)?;
    // anywhere before `--` (`cvenv add --pypi --help`): no spec is spelled -h
    let help = rest
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "-h" || a == "--help");
    if rest.is_empty() || help {
        print_help(&add_remove_help(verb));
        return Ok(());
    }
    let e = resolve_env(name.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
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
        "updated {} (env '{}'); the image is unchanged until you run `{}`",
        e.manifest.display(),
        e.name,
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
    let e = resolve_env(name.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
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

/// `cvenv list --help`.
pub(crate) const LIST_HELP: &str = "List the packages in the env's image (for wrapped envs: the commands they expose)\n\
             \n\
             Usage: cvenv list [OPTIONS] [PATTERN]...\n\
             \n\
             Arguments:\n  \
               [PATTERN]...         Only entries containing one of these\n\
             \n\
             Options:\n  \
               -n, --env NAME|PATH  The env (default: this directory's env, else the active one)\n";

pub(crate) fn cmd_list(argv: &[String]) -> Result<()> {
    if wants_help(argv) {
        print_help(LIST_HELP);
        return Ok(());
    }
    let (name, rest) = split_env_opt(argv, false)?;
    let e = resolve_env(name.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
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
    let text = fs::read_to_string(&p).map_err(|_| {
        crate::diagnostics::hinted(
            format!("env '{}' has not been built yet", e.name),
            format!("build it with `{}`", e.rebuild_hint()),
        )
    })?;
    let pats: Vec<&String> = rest.iter().filter(|a| !a.starts_with('-')).collect();
    for (i, line) in text.lines().enumerate() {
        if i == 0 || pats.is_empty() || pats.iter().any(|p| line.contains(p.as_str())) {
            println!("{}", line);
        }
    }
    warn_if_stale(&e)?;
    Ok(())
}

/// `cvenv run --help` / `cvenv exec --help`.
pub(crate) fn run_help(verb: &str) -> String {
    let exec_mode = verb == "exec";
    format!(
        "{what}\n\
             \n\
             Usage: cvenv {v} [OPTIONS] [--] COMMAND [ARGS]...\n\
             \n\
             Arguments:\n  \
               COMMAND              {cmd}\n  \
               [ARGS]...            Its arguments\n\
             \n\
             Options:\n  \
               -n, --env NAME|PATH  The env (default: this directory's env, else the active one)\n\
             \n\
             Examples:\n  \
               cvenv {v} python train.py --lr 1e-3\n{more}",
        v = verb,
        what = if exec_mode {
            "Run a command in the env, never as a pixi task"
        } else {
            "Run a command, pixi task or quoted command line in the env"
        },
        cmd = if exec_mode {
            "A program in the env"
        } else {
            "A program, a pixi task, or one quoted command line (\"a && b\"),\n                       \
                 which pixi's task shell runs"
        },
        more = if exec_mode {
            ""
        } else {
            "  cvenv run test\n  cvenv run \"python a.py && python b.py\"\n"
        }
    )
}

pub(crate) fn cmd_run(verb: &str, argv: &[String]) -> Result<()> {
    let exec_mode = verb == "exec";
    if wants_help(argv) {
        print_help(&run_help(verb));
        return Ok(());
    }
    // (split_env_opt already consumed a `--` separator)
    let (name, mut rest) = split_env_opt(argv, true)?;
    if rest.is_empty() {
        bail!("usage: cvenv run [--env NAME] COMMAND [ARGS...]   (COMMAND may be a pixi task)");
    }
    let e = resolve_env(name.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
    if !e.built() {
        crate::bail_hint!(
            format!("build it with `{}`", e.rebuild_hint()),
            "env '{}' has not been built yet",
            e.name
        );
    }
    warn_if_stale(&e)?;
    if !exec_mode && e.is_pixi() {
        let task_env = companion::task_env(&e, &rest[0]);
        if let Some(tenv) = &task_env {
            // a broken graph (unknown task, cycle) is pixi's to report
            let nodes = companion::plan(&e, tenv, &rest[0], &rest[1..]).unwrap_or_default();
            if nodes.iter().any(|n| n.env != e.pixi_env) {
                return run_across_envs(&e, &nodes);
            }
            require_task_cache(&e, &nodes)?;
        }
        if task_env.is_some() || is_shell_string(&rest) {
            require_not_moved(&e)?;
            let mut argv = pixi_run_argv(&e, false)?;
            argv.extend(rest);
            rest = argv;
        }
    }
    exec_in_container(&e, &rest, "exec")
}

/// Images built by cvenv <= 0.6.3 have no place for pixi's task cache: a task pixi records
/// there would run, then fail.
fn require_task_cache(e: &Env, nodes: &[companion::Node]) -> Result<()> {
    let old = e.meta().is_some_and(|m| !m.task_cache);
    if let Some(n) = nodes.iter().find(|n| n.writes_cache).filter(|_| old) {
        crate::bail_hint!(
            format!("run `{}`", e.rebuild_hint()),
            "task '{}' has dependencies or inputs/outputs, which pixi records in a task cache; \
             the image of '{}' predates cvenv's place for that cache",
            n.task,
            e.name
        );
    }
    Ok(())
}

/// Where pixi keeps the task cache of `e`: the project's `.pixi/task-cache-v0` (its place
/// without detached-environments), else (not writable, e.g. another user's env) node-local
/// scratch.
fn task_cache_dir(e: &Env) -> Result<std::path::PathBuf> {
    let own = e.manifest_dir().join(".pixi").join(runtime::TASK_CACHE_DIR);
    // a bind spec can't hold `,` or `:`
    let bindable = !own.to_string_lossy().contains([',', ':']);
    if bindable && fs::create_dir_all(&own).is_ok() && crate::util::is_writable(&own) {
        return Ok(own);
    }
    let id = e.env_id().unwrap_or_else(|| e.name.clone());
    let d = build::build_tmp_root()?.join("task-cache").join(id);
    fs::create_dir_all(&d)?;
    Ok(d)
}

/// A writable task cache for pixi (see `Meta::task_cache`): squashfuse opens it on
/// TASK_CACHE_FD, apptainer binds it over the image's directory.
fn provide_task_cache(e: &Env) -> Result<()> {
    let Some(meta) = e.meta().filter(|m| m.task_cache) else {
        return Ok(());
    };
    let dir = task_cache_dir(e)?;
    if e.backend() == Backend::Squashfuse {
        use std::os::fd::AsRawFd;
        let f = fs::File::open(&dir)?;
        // the duplicate has no close-on-exec flag: pixi inherits it
        if unsafe { libc::dup2(f.as_raw_fd(), runtime::TASK_CACHE_FD) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    } else if let Some(inner) = meta
        .prefix
        .as_deref()
        .map(Path::new)
        .and_then(|p| p.parent()?.parent())
    {
        let mut binds = std::env::var("CVENV_BINDS").unwrap_or_default();
        if !binds.is_empty() {
            binds.push(',');
        }
        binds.push_str(&format!(
            "{}:{}",
            dir.display(),
            inner.join(runtime::TASK_CACHE_DIR).display()
        ));
        crate::util::set_var("CVENV_BINDS", binds);
    }
    Ok(())
}

fn require_not_moved(e: &Env) -> Result<()> {
    if let Some(old) = e.meta().and_then(|m| env::moved_from(e, &m)) {
        crate::bail_hint!(
            format!("run `{}`", e.rebuild_hint()),
            "pixi can't find the env in the image: it was built for {}, which has moved",
            old.display()
        );
    }
    Ok(())
}

/// What `pixi_run_argv` may set; each task starts from the user's own values.
const PIXI_RUN_VARS: &[&str] = &[
    "PIXI_HOME",
    "PIXI_CONFIG_FILE",
    "PIXI_NO_CONFIG",
    "CONDA_OVERRIDE_CUDA",
    "PIXI_CACHE_DIR",
    "CVENV_BINDS",
];

/// Run a task whose dependencies run in other pixi environments: each task alone
/// (`--skip-deps`), dependencies first, in the image of its pixi environment (the env's own,
/// or a companion env's). The last one replaces this process.
fn run_across_envs(e: &Env, nodes: &[companion::Node]) -> Result<()> {
    let user: Vec<(&str, Option<std::ffi::OsString>)> = PIXI_RUN_VARS
        .iter()
        .map(|k| (*k, std::env::var_os(k)))
        .collect();
    let runs: Vec<&companion::Node> = nodes.iter().filter(|n| n.has_cmd).collect();
    let registry = env::load_registry()?;
    let targets: Vec<Option<Env>> = runs
        .iter()
        .map(|n| (n.env != e.pixi_env).then(|| companion::companion_in(e, &n.env, &registry)))
        .collect();
    // all of them can run, before the first one does
    for (n, other) in runs.iter().zip(&targets) {
        let target = other.as_ref().unwrap_or(e);
        if !target.built() {
            crate::bail_hint!(
                format!("run `{}`", e.rebuild_hint()),
                "task '{}' runs in pixi environment '{}', which has no image yet",
                n.task,
                n.env
            );
        }
        require_not_moved(target)?;
        require_task_cache(target, std::slice::from_ref(*n))?;
    }
    for (i, (n, other)) in runs.iter().zip(&targets).enumerate() {
        let target = other.as_ref().unwrap_or(e);
        for (k, v) in &user {
            match v {
                Some(v) => crate::util::set_var(k, v),
                None => crate::util::remove_var(k),
            }
        }
        let mut argv = pixi_run_argv(target, true)?;
        argv.push(n.task.clone());
        argv.extend(n.args.iter().cloned());
        if i + 1 == runs.len() {
            return exec_in_container(target, &argv, "exec");
        }
        let st = runtime::run_in_container(target, &argv)?;
        if !st.success() {
            std::process::exit(st.code().unwrap_or(1));
        }
    }
    Ok(())
}

/// `cvenv run "a && b"`: one argument that is a command line, not a program (pixi runs it
/// with its deno_task_shell, as `pixi run "a && b"` does).
fn is_shell_string(rest: &[String]) -> bool {
    rest.len() == 1 && rest[0].contains(char::is_whitespace) && !Path::new(&rest[0]).exists()
}

/// The `pixi run` command (up to the task) that runs tasks of `e` from its image, and the
/// variables it needs. `skip_deps`: run the task alone, its dependencies already ran.
fn pixi_run_argv(e: &Env, skip_deps: bool) -> Result<Vec<String>> {
    let mut argv = if e.backend() == Backend::Squashfuse {
        // host pixi, pointed at the mounted env; --as-is: never install into the read-only image
        crate::util::set_var("PIXI_HOME", squash::task_pixi_home(e)?);
        // host settings that would override that PIXI_HOME's config
        crate::util::remove_var("PIXI_CONFIG_FILE");
        crate::util::remove_var("PIXI_NO_CONFIG");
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
    if std::env::var_os("CONDA_OVERRIDE_CUDA").is_none()
        && let Some(c) = env::cuda_requirement(e)
    {
        crate::util::set_var("CONDA_OVERRIDE_CUDA", c);
    }
    // pixi may touch its repodata cache: keep it on node-local disk, not $HOME
    if std::env::var_os("PIXI_CACHE_DIR").is_none() {
        crate::util::set_var(
            "PIXI_CACHE_DIR",
            build::build_tmp_root()?.join("pixi-run-cache"),
        );
    }
    provide_task_cache(e)?;
    Ok(argv)
}

/// `cvenv shell --help`.
pub(crate) const SHELL_HELP: &str = "Start an interactive bash in the env\n\
             \n\
             Usage: cvenv shell [OPTIONS] [ARGS]...\n\
             \n\
             Arguments:\n  \
               [ARGS]...            Arguments for bash\n\
             \n\
             Options:\n  \
               -n, --env NAME|PATH  The env (default: this directory's env, else the active one)\n";

pub(crate) fn cmd_shell(argv: &[String]) -> Result<()> {
    if wants_help(argv) {
        print_help(SHELL_HELP);
        return Ok(());
    }
    let (name, rest) = split_env_opt(argv, true)?;
    let e = resolve_env(name.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
    if !e.built() {
        crate::bail_hint!(
            format!("build it with `{}`", e.rebuild_hint()),
            "env '{}' has not been built yet",
            e.name
        );
    }
    warn_if_stale(&e)?;
    exec_in_container(&e, &rest, "shell")
}

fn require_pixi(e: &Env, verb: &str) -> Result<()> {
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
        // missing value for --env or -n is an error
        assert!(split_env_opt(&s(&["--env"]), false).is_err());
        assert!(split_env_opt(&s(&["-n"]), true).is_err());
        // when stop_at_positional=false, `--` stays in the remaining args
        let (n, r) = split_env_opt(&s(&["--env", "e", "--", "-x"]), false).unwrap();
        assert_eq!(n.as_deref(), Some("e"));
        assert_eq!(r, s(&["--", "-x"]));
    }

    #[test]
    fn shell_strings_go_to_pixi() {
        assert!(!is_shell_string(&[]));
        assert!(is_shell_string(&s(&["echo a && echo b"])));
        assert!(!is_shell_string(&s(&["python"])));
        assert!(!is_shell_string(&s(&["echo", "a b"]))); // a program and its arguments
        let d = crate::test_support::TempDir::new("sh space");
        assert!(!is_shell_string(&s(&[&d.display().to_string()]))); // a path with a space
    }

    #[test]
    fn help_flags_for_cvenv_or_the_command() {
        assert!(wants_help(&s(&["--help"])));
        assert!(wants_help(&s(&["--env", "x", "-h"])));
        assert!(wants_help(&s(&["-n", "x", "--help"])));
        assert!(wants_help(&s(&["--env=x", "-h"])));
        assert!(!wants_help(&s(&["python", "--help"])));
        assert!(!wants_help(&s(&["--", "--help"])));
        assert!(!wants_help(&s(&["--env", "--help"]))); // the env's name
    }
}
