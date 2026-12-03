//! cvenv - pixi environments packed into single-file images.
//!
//! Every env is an ordinary pixi workspace (pixi.toml + pixi.lock). Instead of
//! materialising the environment on the shared filesystem (tens of thousands of
//! files), `cvenv rebuild` installs it into one image file: an Apptainer image (.sif),
//! or - where Apptainer is unavailable - a SquashFS image mounted with squashfuse.
//! Activation puts a directory of shims (python, jupyter, ...) on PATH; each shim
//! runs the command from the image (inside the container, or from the mount point)
//! with the host environment and working directory passed through. The shims are
//! symlinks to this binary, which dispatches on argv[0].

mod build;
mod config;
mod env;
mod runtime;
mod share;
mod squash;
mod update;
mod util;
mod wrap;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use env::{
    env_for_shim_dir, find_manifest, load_registry, resolve_env, staleness, update_registry,
    valid_name, warn_if_stale, Backend, Env, Kind, Record, SHIM_LINK,
};
use runtime::{exec_in_container, find_pixi, gpu_flags, IMG_PIXI};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use util::{
    die, expand, human_size, info, is_under, now_iso, remove_tree, stdin_is_tty, stdout_is_tty,
    warn,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Usage guide for AI agents, compiled into the binary (`cvenv agent-guide`).
const AGENT_GUIDE: &str = include_str!("../docs/AGENTS.md");

const HELP: &str = "\
cvenv - pixi environments in single-file images (Apptainer or squashfuse)

Environment management
  init NAME [--path DIR] [--manifest FILE] [--import FILE] [-c CH] [--cuda VER] [PKG...]
                          create (or adopt) a pixi workspace and register it;
                          --import takes an environment.yml or requirements.txt
  init DIR [--name NAME] [--vcs git|none] [...]
                          same for a project directory (e.g. `.`): pixi.toml and a
                          git repo there, the images in <store>/NAME
  wrap NAME IMAGE [--link] [--bin-dir DIR] [--command CMD]
                          use an existing container (file.sif, docker://, oras://...)
  wrap-install NAME DIR [--base-image IMG] [--bin-dir REL] [--replace] [--backend B]
                          squash an existing installation (e.g. a conda env) into
                          one file, mounted back at its original path
  register PATH [--name NAME]
                          add an existing (e.g. shared) env directory to your registry
  share NAME [--world] [--group GRP] | --private
                          make an env usable by your group (or everyone); kept
                          across rebuilds until `share NAME --private`
  envs                    list registered envs and their build status
  info [--env NAME]       details about an env
  move NAME DEST          relocate an env directory
  unregister NAME [--delete [--yes]]
                          forget an env (optionally deleting its files)
  config [list|get|set|unset] [KEY] [VALUE]
                          settings (store, backend, apptainer, pixi, build-tmpdir, ...)

Working with an env (uses the active env unless --env NAME|PATH is given)
  activate [NAME]         put the env's commands on PATH in this shell
  deactivate              undo activate
  add [pixi add args]     add dependencies to the manifest (no build)
  remove [pixi remove args]
                          remove dependencies from the manifest (no build)
  rebuild [--update] [--no-cache] [--incremental] [--backend B] [--slurm [--wait] [--slurm-args ARGS] | --local]
                          (re)build the image from the manifest (here or as a Slurm job);
                          --incremental reuses the current image, installing only changes;
                          --backend apptainer|squashfuse picks the image type
  run CMD [ARGS...]       run a command (or pixi task) inside the env
  exec CMD [ARGS...]      like run, but never interprets CMD as a pixi task
  shell                   interactive shell inside the env
  list [PATTERN]          packages installed in the image (substring match)
  task [pixi task args]   manage pixi tasks in the manifest

Setup
  self-update [--check] [--version VER] [--force] [--verify-attestation]
                          update cvenv to the latest release (or VER); with
                          --verify-attestation also check its signed build provenance
                          (needs the GitHub CLI, logged in: `gh auth login`)
  shell-init              print shell code for ~/.bashrc:  eval \"$(cvenv shell-init)\"
  agent-guide             print the usage guide for AI agents (rules, recipes, troubleshooting)

Backends: apptainer (.sif image, commands run in a container) or squashfuse (SquashFS image
mounted without root; commands run on the host). `backend = auto` (default) uses Apptainer
when it is installed, squashfuse otherwise.

Environment variables: CVENV_GPU=auto|1|0|rocm, CVENV_BINDS=a,b:c, CVENV_APPTAINER_ARGS,
CVENV_BUILD_APPTAINER_ARGS (e.g. --fakeroot),
CVENV_NO_STALE_WARNING=1, CVENV_NO_PROMPT=1, CVENV_DEBUG=1, CVENV_STORE, CVENV_CONFIG_DIR.
";

fn parse_backend(s: &str) -> Result<Backend, String> {
    Backend::parse(s).ok_or_else(|| format!("unknown backend '{}' (apptainer or squashfuse)", s))
}

#[derive(Parser)]
#[command(name = "cvenv", version, disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create (or adopt) a pixi workspace and register it as an env
    Init {
        /// Env name, or a project directory (`.`, `~/proj`, `path/to/dir`): the manifest
        /// goes there, the images to <store>/NAME
        name: String,
        /// Env name for a project directory (default: the directory's name)
        #[arg(long = "name", value_name = "NAME")]
        env_name: Option<String>,
        /// Env directory holding the images (default: <store>/NAME)
        #[arg(long)]
        path: Option<String>,
        /// Create a git repository: default for new manifests outside the store
        #[arg(long, value_parser = ["git", "none"])]
        vcs: Option<String>,
        /// Register an existing pixi.toml/pyproject.toml (or its directory)
        #[arg(long)]
        manifest: Option<String>,
        /// pixi environment to build (default: "default")
        #[arg(long)]
        pixi_env: Option<String>,
        /// Channel for a new manifest (repeatable; default conda-forge)
        #[arg(short, long)]
        channel: Vec<String>,
        /// Platform for a new manifest (repeatable; default: this machine's, e.g. linux-64)
        #[arg(short, long)]
        platform: Vec<String>,
        /// Add `[system-requirements] cuda = VER` (needed to resolve GPU builds)
        #[arg(long)]
        cuda: Option<String>,
        /// Create the manifest from a conda environment.yml or a pip requirements.txt
        #[arg(long = "import", value_name = "FILE")]
        import: Option<String>,
        /// Python version for --import requirements.txt (default 3.12)
        #[arg(long)]
        python: Option<String>,
        /// Packages to add to a new manifest
        packages: Vec<String>,
    },
    /// Use an existing container image (local .sif, docker://, oras://, ...)
    Wrap {
        name: String,
        /// Image file or reference (docker://nvcr.io/nvidia/pytorch:24.10-py3, ./my.sif, ...)
        image: String,
        /// Env directory (default: <store>/NAME)
        #[arg(long)]
        path: Option<String>,
        /// Symlink a local .sif instead of copying it
        #[arg(long)]
        link: bool,
        /// Container directory whose executables are exposed (repeatable; default: the
        /// container's PATH, interpreters/launchers only from /usr/bin and /bin)
        #[arg(long = "bin-dir")]
        bin_dir: Vec<String>,
        /// Extra command to expose (repeatable)
        #[arg(long = "command")]
        command: Vec<String>,
    },
    /// Squash an existing installation into an image, mounted back at its original path
    WrapInstall {
        name: String,
        /// The installation directory (e.g. an existing conda env)
        dir: String,
        /// Env directory (default: <store>/NAME)
        #[arg(long)]
        path: Option<String>,
        /// Container providing the OS around the installation (default: the pixi image;
        /// use e.g. docker://rockylinux:8 for software built against the host OS)
        #[arg(long)]
        base_image: Option<String>,
        /// Directory inside DIR whose executables are exposed (repeatable; default: bin)
        #[arg(long = "bin-dir")]
        bin_dir: Vec<String>,
        /// Move the original tree aside and leave a stub at DIR, so you can delete the
        /// original files (old absolute paths keep working through cvenv)
        #[arg(long)]
        replace: bool,
        /// apptainer or squashfuse (default: the `backend` setting / auto-detection)
        #[arg(long, value_parser = parse_backend)]
        backend: Option<Backend>,
    },
    /// Register an existing env directory (e.g. one shared by a colleague)
    Register {
        path: String,
        /// Name to register it under (default: its own name)
        #[arg(long)]
        name: Option<String>,
    },
    /// Make an env usable by your group (or everyone)
    Share {
        env: String,
        /// Also make it readable by everyone (o+rX)
        #[arg(long)]
        world: bool,
        /// Change the group of the env's files first (chgrp -R)
        #[arg(long)]
        group: Option<String>,
        /// Undo sharing: make the env private again and stop re-applying it after rebuilds
        #[arg(long, conflicts_with_all = ["world", "group"])]
        private: bool,
    },
    /// List registered envs
    Envs,
    /// Show details about an env
    Info {
        #[arg(long, short = 'n')]
        env: Option<String>,
    },
    /// Build the env's image from its manifest
    #[command(alias = "build")]
    Rebuild {
        #[arg(long, short = 'n')]
        env: Option<String>,
        /// Re-solve dependencies (`pixi update`) before installing
        #[arg(long)]
        update: bool,
        /// Use a fresh, temporary package cache
        #[arg(long)]
        no_cache: bool,
        /// Build in a Slurm batch job (default when `rebuild-mode = slurm`)
        #[arg(long, conflicts_with = "local")]
        slurm: bool,
        /// Build right here, even if `rebuild-mode = slurm`
        #[arg(long)]
        local: bool,
        /// Extra sbatch arguments (added after the `slurm-args` config)
        #[arg(long, value_name = "ARGS", allow_hyphen_values = true)]
        slurm_args: Option<String>,
        /// With --slurm: wait for the job to finish (sbatch --wait)
        #[arg(long)]
        wait: bool,
        /// Start from the current image and only install what changed (falls back to a
        /// full build when that's not possible)
        #[arg(long)]
        incremental: bool,
        /// apptainer or squashfuse (default: the `backend` setting, else the env's current
        /// backend, else auto-detection)
        #[arg(long, value_parser = parse_backend)]
        backend: Option<Backend>,
        #[arg(long, hide = true)]
        keep_build_dir: bool,
    },
    /// Activate an env in the current shell (prints shell code)
    Activate { name: Option<String> },
    /// Deactivate the active env (prints shell code)
    Deactivate,
    /// Move an env directory
    #[command(alias = "mv")]
    Move { name: String, dest: String },
    /// Forget an env
    Unregister {
        name: String,
        /// Also delete the image (and the env directory if cvenv owns the manifest)
        #[arg(long)]
        delete: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Show or change settings
    Config {
        action: Option<String>,
        key: Option<String>,
        #[arg(allow_hyphen_values = true)]
        value: Option<String>,
    },
    /// Print shell integration code
    ShellInit { shell: Option<String> },
    /// Update cvenv to the latest release (also: `cvenv self update`)
    SelfUpdate {
        /// Only report whether an update is available
        #[arg(long)]
        check: bool,
        /// Install this release instead of the latest (e.g. v0.3.0; also downgrades)
        #[arg(long, value_name = "VER")]
        version: Option<String>,
        /// Reinstall the same version, or replace a binary built from a checkout
        #[arg(long)]
        force: bool,
        /// Also verify the release's signed build provenance with `gh attestation verify`
        /// (needs the GitHub CLI, logged in)
        #[arg(long)]
        verify_attestation: bool,
    },
}

fn main() {
    // behave like a normal CLI when piped into `head` etc.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().collect();
    let argv0 = args.first().cloned().unwrap_or_default();
    let result = if let Some((shim_dir, prog)) = runtime::shim_target(&argv0) {
        shim_main(&shim_dir, &prog, &args[1..])
    } else {
        dispatch(&args[1..])
    };
    if let Err(e) = result {
        util::error_line(&format!("{:#}", e));
        std::process::exit(1);
    }
}

fn dispatch(argv: &[String]) -> Result<()> {
    let first = argv.first().map(String::as_str);
    match first {
        None | Some("-h") | Some("--help") | Some("help") => {
            print!("{}", HELP);
            return Ok(());
        }
        Some("agent-guide") => {
            print!("{}", AGENT_GUIDE);
            return Ok(());
        }
        Some("-V") | Some("--version") | Some("version") => {
            println!("cvenv {}", VERSION);
            return Ok(());
        }
        // pass-through commands: hand-parsed so pixi's own flags flow through
        Some("add") => return cmd_add_remove("add", &argv[1..]),
        Some("remove") | Some("rm") => return cmd_add_remove("remove", &argv[1..]),
        Some("task") => return cmd_task(&argv[1..]),
        Some("list") => return cmd_list(&argv[1..]),
        Some("run") => return cmd_run(&argv[1..], false),
        Some("exec") => return cmd_run(&argv[1..], true),
        Some("shell") => return cmd_shell(&argv[1..]),
        Some("self") if argv.get(1).map(String::as_str) == Some("update") => {
            let rest: Vec<String> = std::iter::once("self-update".to_string())
                .chain(argv[2..].iter().cloned())
                .collect();
            return dispatch(&rest);
        }
        _ => {}
    }
    let cli = Cli::parse_from(std::iter::once("cvenv".to_string()).chain(argv.iter().cloned()));
    match cli.cmd {
        Cmd::Init {
            name,
            env_name,
            path,
            vcs,
            manifest,
            pixi_env,
            channel,
            platform,
            cuda,
            import,
            python,
            packages,
        } => cmd_init(
            &name, env_name, path, vcs, manifest, pixi_env, channel, platform, cuda, import,
            python, packages,
        ),
        Cmd::Wrap {
            name,
            image,
            path,
            link,
            bin_dir,
            command,
        } => wrap::cmd_wrap(
            &name,
            &image,
            path,
            wrap::WrapOpts {
                link,
                bin_dirs: bin_dir,
                commands: command,
            },
        ),
        Cmd::WrapInstall {
            name,
            dir,
            path,
            base_image,
            bin_dir,
            replace,
            backend,
        } => wrap::cmd_wrap_install(
            &name,
            &dir,
            path,
            wrap::InstallOpts {
                base_image,
                bin_dirs: bin_dir,
                replace,
                backend,
            },
        ),
        Cmd::Register { path, name } => cmd_register(&path, name.as_deref()),
        Cmd::Share {
            env,
            world,
            group,
            private,
        } => cmd_share(&env, world, group.as_deref(), private),
        Cmd::Envs => cmd_envs(),
        Cmd::Info { env } => cmd_info(env.as_deref()),
        Cmd::Rebuild {
            env,
            update,
            no_cache,
            slurm,
            local,
            slurm_args,
            wait,
            incremental,
            backend,
            keep_build_dir,
        } => {
            let e = resolve_env(env.as_deref(), true, true)?;
            let mode_slurm = config::value("rebuild-mode")
                .map(|m| m.trim().eq_ignore_ascii_case("slurm"))
                .unwrap_or(false);
            // inside a Slurm job (e.g. the submitted build itself) always build locally
            let in_job = std::env::var_os("SLURM_JOB_ID").is_some();
            if slurm || (mode_slurm && !local && !in_job) {
                build::submit_slurm(
                    &e,
                    update,
                    no_cache,
                    incremental,
                    backend,
                    slurm_args.as_deref(),
                    wait,
                )
            } else {
                if !in_job && !local && util::which("sbatch").is_some() {
                    info("building on this node; for heavy envs use `cvenv rebuild --slurm` (or `cvenv config set rebuild-mode slurm`)");
                }
                build::build_env(&e, update, no_cache, keep_build_dir, incremental, backend)
            }
        }
        Cmd::Activate { name } => cmd_activate(name.as_deref()),
        Cmd::Deactivate => cmd_deactivate(),
        Cmd::Move { name, dest } => cmd_move(&name, &dest),
        Cmd::Unregister { name, delete, yes } => cmd_unregister(&name, delete, yes),
        Cmd::Config { action, key, value } => {
            cmd_config(action.as_deref(), key.as_deref(), value.as_deref())
        }
        Cmd::SelfUpdate {
            check,
            version,
            force,
            verify_attestation,
        } => update::self_update(check, version, force, verify_attestation),
        Cmd::ShellInit { .. } => {
            print!("{}", runtime::shell_init());
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// shims
// ---------------------------------------------------------------------------

fn is_pip(prog: &str) -> bool {
    prog == "pip"
        || prog == "pip3"
        || prog
            .strip_prefix("pip3.")
            .map(|v| v.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
}

fn shim_main(shim_dir: &Path, prog: &str, args: &[String]) -> Result<()> {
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

// ---------------------------------------------------------------------------
// env management
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn cmd_init(
    name_arg: &str,
    env_name: Option<String>,
    path: Option<String>,
    vcs: Option<String>,
    manifest: Option<String>,
    pixi_env: Option<String>,
    channels: Vec<String>,
    platforms: Vec<String>,
    cuda: Option<String>,
    import: Option<String>,
    python: Option<String>,
    packages: Vec<String>,
) -> Result<()> {
    // `cvenv init .`: a project directory instead of a name (like `uv init .`)
    let project = looks_like_path(name_arg).then(|| expand(name_arg));
    let name = match (&project, env_name) {
        (Some(_), _) if manifest.is_some() => {
            bail!("--manifest can't be combined with a project directory (it is the manifest)")
        }
        (Some(_), Some(n)) => n,
        (Some(dir), None) => env::name_from_dir(dir).ok_or_else(|| {
            anyhow::anyhow!(
                "can't derive an env name from {}; pass --name",
                dir.display()
            )
        })?,
        (None, Some(_)) => {
            bail!("--name is only for `cvenv init DIR`; the env name is the first argument")
        }
        (None, None) => name_arg.to_string(),
    };
    let name = name.as_str();
    if vcs.as_deref() == Some("git") && util::which("git").is_none() {
        bail!("--vcs git: git not found on PATH");
    }
    if !valid_name(name) {
        bail!(
            "invalid env name '{}' (use letters, digits, '.', '_' and '-')",
            name
        );
    }
    let reg = load_registry();
    if let Some(r) = reg.envs.get(name) {
        bail!("env '{}' already exists at {}", name, r.path.display());
    }
    let path = path
        .map(|p| expand(&p))
        .unwrap_or_else(|| config::store_dir().join(name));
    for (n, r) in &reg.envs {
        if util::normalize(&r.path) == util::normalize(&path) {
            bail!("{} is already used by env '{}'", path.display(), n);
        }
    }

    // where the manifest is looked for / created: the project dir, else the env dir
    let ws = project.clone().unwrap_or_else(|| path.clone());

    let import = import.map(|f| expand(&f));
    if let Some(f) = &import {
        if !f.is_file() {
            bail!("--import: {} not found", f.display());
        }
        if manifest.is_some() {
            bail!("--import and --manifest can't be combined");
        }
        if ws.is_dir() && find_manifest(&ws).is_some() {
            bail!(
                "{} already has a manifest; --import needs a new directory",
                ws.display()
            );
        }
    }
    let import_kind = import.as_ref().map(|f| {
        let n = f
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if n.ends_with(".yml") || n.ends_with(".yaml") {
            "conda"
        } else {
            "pip"
        }
    });
    // created_ws: `init` created the workspace directory itself
    let (manifest, created, created_ws) = if let Some(m) = manifest {
        let mf = find_manifest(&expand(&m))
            .ok_or_else(|| anyhow::anyhow!("no pixi.toml/pyproject.toml found at {}", m))?;
        fs::create_dir_all(&path)?;
        (mf, false, false)
    } else if let Some(mf) = if ws.is_dir() {
        find_manifest(&ws)
    } else {
        None
    } {
        info(&format!("using existing manifest {}", mf.display()));
        (mf, false, false)
    } else {
        let pixi = find_pixi()?;
        let existed = ws.is_dir();
        fs::create_dir_all(&ws)?;
        let mut cmd = Command::new(&pixi);
        cmd.arg("init").arg(&ws);
        if import_kind == Some("conda") {
            // pixi converts environment.yml (channels, conda deps and the pip: section)
            cmd.arg("--import").arg(import.as_ref().unwrap());
        } else {
            cmd.args(["--format", "pixi"]);
        }
        let channels = if channels.is_empty() && import_kind != Some("conda") {
            vec!["conda-forge".to_string()]
        } else {
            channels
        };
        let platforms = if platforms.is_empty() {
            vec![host_platform().to_string()]
        } else {
            platforms
        };
        for c in &channels {
            cmd.args(["-c", c]);
        }
        for p in &platforms {
            cmd.args(["-p", p]);
        }
        if !cmd.status()?.success() {
            if !existed {
                let _ = fs::remove_dir(&ws); // only removes it if still empty
            }
            bail!("`pixi init` failed");
        }
        let mf = ws.join("pixi.toml");
        if let Some(c) = &cuda {
            let s = fs::read_to_string(&mf)?;
            match with_cuda_requirement(&s, c) {
                Some(new) => fs::write(&mf, new)?,
                None => warn(&format!(
                    "{} already sets [system-requirements] cuda; --cuda {} was not applied",
                    mf.display(),
                    c
                )),
            }
        }
        (mf, true, !existed)
    };
    if cuda.is_some() && !created {
        warn("--cuda only applies to newly created manifests; add [system-requirements] by hand");
    }

    // like `uv init`: a git repo for new projects, never nested in an existing one
    let want_git = match vcs.as_deref() {
        Some("git") => true,
        Some(_) => false,
        None => created && !is_under(&ws, &config::store_dir()) && util::which("git").is_some(),
    };
    let mut git_inited = false;
    if want_git && !inside_git_repo(&ws) {
        match Command::new("git").args(["init", "-q"]).arg(&ws).status() {
            Ok(st) if st.success() => {
                git_inited = true;
                info(&format!("initialized a git repository in {}", ws.display()))
            }
            _ => warn("`git init` failed; continuing without a repository"),
        }
    }
    // `.cvenv/` ignores itself in git (see ensure_art_dir)
    let art_existed = path.join(env::ART_DIR).exists();
    env::ensure_art_dir(&path)?;

    let rec = Record {
        path: path.clone(),
        manifest: manifest.clone(),
        kind: Kind::Pixi,
        pixi_env: pixi_env.clone().unwrap_or_else(|| "default".into()),
        created: Some(now_iso()),
    };
    let env = Env::new(name, &rec);
    if let Some(pe) = &pixi_env {
        if pe != "default"
            && env
                .pixi_table()
                .get("environments")
                .and_then(|e| e.get(pe))
                .is_none()
        {
            warn(&format!(
                "pixi environment '{}' is not defined in {} (yet)",
                pe,
                manifest.display()
            ));
        }
    }
    // before registering: a failed import leaves nothing registered (and no manifest that
    // would make a second `cvenv init` refuse)
    if import_kind == Some("pip") {
        if let Err(e) = import_requirements(
            &manifest,
            import.as_ref().unwrap(),
            python.as_deref().unwrap_or("3.12"),
        ) {
            // only what this `init` created: never files that were in the directory before
            if created {
                let _ = fs::remove_file(&manifest);
                let _ = fs::remove_file(manifest.with_file_name("pixi.lock"));
            }
            if git_inited {
                remove_tree(&ws.join(".git"));
            }
            if created_ws {
                // `pixi init` also wrote these into the new directory
                remove_tree(&ws.join(".pixi"));
                let _ = fs::remove_file(ws.join(".gitattributes"));
                let _ = fs::remove_file(ws.join(".gitignore"));
                remove_tree(&ws.join(".cvenv"));
                let _ = fs::remove_dir(&ws); // only if nothing else is left
            }
            if path != ws && !art_existed {
                remove_tree(&path.join(env::ART_DIR));
                let _ = fs::remove_dir(&path); // only if nothing else is left
            }
            return Err(e.context("importing the requirements failed; nothing was registered"));
        }
    } else if python.is_some() {
        warn("--python only applies to --import requirements.txt; use `cvenv add python=X.Y`");
    }
    update_registry(|r| {
        r.envs.insert(name.to_string(), rec.clone());
        Ok(())
    })?;
    runtime::write_shim_link(&env)?;
    runtime::write_activate_script(&env)?;
    env.write_env_file()?;
    if created && !packages.is_empty() {
        let ok = Command::new(find_pixi()?)
            .arg("add")
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--frozen")
            .args(&packages)
            .status()?
            .success();
        if !ok {
            warn(&format!(
                "adding packages failed; edit {} by hand",
                manifest.display()
            ));
        }
    } else if !packages.is_empty() {
        warn("packages are only added to newly created manifests; use `cvenv add`");
    }
    if let Some(f) = &import {
        info(&format!(
            "imported {} into {}",
            f.display(),
            manifest.display()
        ));
    }
    info(&format!("created env '{}' in {}", name, path.display()));
    println!(
        "Next steps:\n    cvenv activate {}\n    cvenv add python numpy      # edits {} only\n    cvenv rebuild               # builds the image",
        name,
        manifest.display()
    );
    Ok(())
}

fn cmd_envs() -> Result<()> {
    let reg = load_registry();
    if reg.envs.is_empty() {
        println!(
            "no envs registered (create one with `cvenv init NAME`). store: {}",
            config::store_dir().display()
        );
        return Ok(());
    }
    let active = std::env::var("CVENV_ACTIVE").unwrap_or_default();
    let mut rows = vec![];
    for (n, rec) in &reg.envs {
        let e = Env::new(n, rec);
        let status = if let Some((job, state)) = build::slurm_build_state(&e) {
            format!(
                "{} (job {})",
                if state == "PENDING" {
                    "queued"
                } else {
                    "building"
                },
                job
            )
        } else if build::is_building(&e) {
            "building".to_string()
        } else if e.is_pixi() && !e.manifest.is_file() {
            "manifest missing".to_string()
        } else if !e.built() {
            "not built".to_string()
        } else {
            let s = staleness(&e);
            if s.changed {
                "stale"
            } else if s.moved {
                "moved"
            } else {
                "ok"
            }
            .to_string()
        };
        // one vanished image must not abort the whole table
        let size = if !e.built() {
            "-".into()
        } else if e.kind == Kind::WrapInstall {
            // image.sif + install.sqfs on apptainer
            e.meta()
                .map(|m| human_size(m.image_size))
                .unwrap_or_else(|| "?".into())
        } else {
            fs::metadata(e.image())
                .map(|m| human_size(m.len()))
                .unwrap_or_else(|_| "?".into())
        };
        let backend = if e.built() { e.backend().label() } else { "-" };
        rows.push((
            if *n == active { "*" } else { " " },
            n.clone(),
            e.kind.label(),
            backend,
            status,
            size,
            e.path.display().to_string(),
        ));
    }
    let w1 = rows.iter().map(|r| r.1.len()).max().unwrap_or(4).max(4);
    let w4 = rows.iter().map(|r| r.4.len()).max().unwrap_or(6).max(6);
    println!(
        "  {:<w1$}  {:<12}  {:<10}  {:<w4$}  {:>7}  PATH",
        "NAME",
        "KIND",
        "BACKEND",
        "STATUS",
        "SIZE",
        w1 = w1,
        w4 = w4
    );
    for r in rows {
        println!(
            "{} {:<w1$}  {:<12}  {:<10}  {:<w4$}  {:>7}  {}",
            r.0,
            r.1,
            r.2,
            r.3,
            r.4,
            r.5,
            r.6,
            w1 = w1,
            w4 = w4
        );
    }
    Ok(())
}

fn cmd_info(name: Option<&str>) -> Result<()> {
    let e = resolve_env(name, true, true)?;
    wrap::note_replaced(&e);
    let meta = e.meta();
    println!(
        "env         : {}{}{}",
        e.name,
        if e.is_active() { "  (active)" } else { "" },
        if e.unregistered {
            "  (not in your registry)"
        } else {
            ""
        }
    );
    println!("kind        : {}", e.kind.label());
    println!("path        : {}", e.path.display());
    if e.is_pixi() {
        println!("manifest    : {}", e.manifest.display());
        println!("pixi env    : {}", e.pixi_env);
    } else {
        println!("settings    : {}", e.manifest.display());
        if let Some(m) = &meta {
            if let Some(src) = &m.source {
                println!(
                    "source      : {}{}",
                    src,
                    if m.link { "  (linked)" } else { "" }
                );
            }
            if let Some(ip) = &m.install_path {
                println!(
                    "mounted at  : {}{}",
                    ip.display(),
                    if m.conda { "  (conda env)" } else { "" }
                );
            }
        }
    }
    let squashfuse = e.built() && e.backend() == Backend::Squashfuse;
    if e.built() {
        println!("backend     : {}", e.backend().label());
    }
    println!(
        "image       : {}{}",
        e.image().display(),
        if e.built() { "" } else { "  (not built)" }
    );
    if e.built() {
        let size = match (&meta, e.kind) {
            (Some(m), Kind::WrapInstall) => Some(m.image_size), // image.sif + install.sqfs
            _ => fs::metadata(e.image()).ok().map(|m| m.len()),
        };
        println!(
            "image size  : {}",
            size.map(human_size).unwrap_or_else(|| "?".into())
        );
        if let Some(m) = &meta {
            println!("built at    : {} ({}s)", m.built_at, m.build_seconds);
            println!("base image  : {}", m.base_image);
            if squashfuse {
                match squash::mount_point(&e) {
                    Ok(Some(mp)) => println!(
                        "mount point : {}  ({} on this node)",
                        mp.display(),
                        squash::state(&mp).label()
                    ),
                    Ok(None) => {
                        println!("mount point : none (the original tree is still in place)")
                    }
                    Err(err) => println!("mount point : {:#}", err),
                }
                if let Some(problem) = squash::timeout_problem() {
                    println!("auto-unmount: no - {}", problem);
                }
                match squash::find_squashfuse() {
                    Ok(p) => println!("squashfuse  : {}", p.display()),
                    Err(_) => println!("squashfuse  : NOT FOUND - the env can't run here (`cvenv config set squashfuse PATH`)"),
                }
                println!("host paths  : real paths under the mount point (mounted on demand by cvenv and the shims)");
            } else {
                let hv = e.art().join(runtime::LAYER_DIR).is_dir() || e.kind == Kind::WrapInstall;
                println!(
                    "host paths  : {}",
                    if hv {
                        "valid (sys.executable etc. point to paths that exist on the host)"
                    } else {
                        "image-internal (rebuild to enable host-valid paths)"
                    }
                );
            }
        }
        let n = fs::read_dir(e.shim_dir())
            .map(|rd| {
                rd.filter_map(|x| x.ok())
                    .filter(|x| x.file_name() != SHIM_LINK)
                    .count()
            })
            .unwrap_or(0);
        println!("commands    : {} shimmed in {}", n, e.shim_dir().display());
    }
    if squashfuse {
        println!("gpu         : host GPUs and drivers are used directly");
    } else {
        let gf = gpu_flags(&e);
        println!(
            "gpu flags   : {}",
            if gf.is_empty() {
                "(none on this node)".to_string()
            } else {
                gf.join(" ")
            }
        );
    }
    let s = staleness(&e);
    println!(
        "status      : {}",
        if s.reasons.is_empty() {
            "up to date"
        } else {
            "needs attention"
        }
    );
    for r in s.reasons {
        println!("              - {}", r);
    }
    Ok(())
}

fn cmd_activate(name: Option<&str>) -> Result<()> {
    let e = resolve_env(name, false, true)?;
    if stdout_is_tty() {
        die(
            &format!(
                "`cvenv activate` must change your current shell. Either add\n    eval \"$(cvenv shell-init)\"\n\
                 to ~/.bashrc (then `cvenv activate {n}` just works), or run\n    eval \"$(cvenv activate {n})\"   or   source {a}/activate",
                n = e.selector(),
                a = e.art().display()
            ),
            2,
        );
    }
    if !e.unregistered {
        // keep the shim link pointing at this cvenv binary (best effort)
        let _ = runtime::write_shim_link(&e);
        let _ = runtime::write_activate_script(&e);
    }
    print!("{}", runtime::activation_code(&e));
    if e.built() {
        info(&format!("activated '{}'", e.name));
    }
    warn_if_stale(&e);
    Ok(())
}

fn cmd_deactivate() -> Result<()> {
    if stdout_is_tty() {
        die(
            "run `eval \"$(cvenv deactivate)\"` or install the shell hook (`cvenv shell-init`)",
            2,
        );
    }
    if std::env::var("CVENV_ACTIVE")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        info("no cvenv env is active");
    }
    print!("{}", runtime::deactivation_code());
    Ok(())
}

/// Refuse to touch the files of an env that isn't this user's, or that is being built.
fn require_own_idle(e: &Env, verb: &str) -> Result<()> {
    if e.unregistered {
        bail!(
            "{} is not an env in your registry (register it first, or ask its owner to {} it)",
            e.path.display(),
            verb
        );
    }
    if build::is_building(e) {
        bail!(
            "env '{}' is being built right now; {} it once the build has finished",
            e.name,
            verb
        );
    }
    Ok(())
}

fn cmd_move(name: &str, dest_arg: &str) -> Result<()> {
    let e = resolve_env(Some(name), false, false)?;
    require_own_idle(&e, "move")?;
    wrap::note_replaced(&e);
    // a wrap-install tree mounted here hides its stub: release the mount first, or the stub
    // could not be re-pointed and would break once the mount goes away
    if e.kind == Kind::WrapInstall && e.backend() == Backend::Squashfuse {
        if let Some(ip) = e.meta().and_then(|m| m.install_path) {
            match squash::state(&ip) {
                squash::MountState::NotMounted => {}
                squash::MountState::Foreign => bail!(
                    "{} is mounted by another user on this node; move the env once that mount is gone",
                    ip.display()
                ),
                _ => {
                    if !squash::unmount(&ip, false)
                        || squash::state(&ip) != squash::MountState::NotMounted
                    {
                        bail!(
                            "{} is mounted and in use (a running job?); move the env once it is idle \
                             (it unmounts by itself after `mount-timeout` seconds)",
                            ip.display()
                        );
                    }
                }
            }
        }
    }
    let mut dest = expand(dest_arg);
    if dest.is_dir() || dest_arg.ends_with('/') {
        dest = dest.join(e.path.file_name().unwrap_or_default());
    }
    if dest.exists() {
        bail!("destination {} already exists", dest.display());
    }
    if is_under(&dest, &e.path) {
        bail!("cannot move an env into itself");
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    {
        // fail early if a build is running
        let _l = util::lock_file(
            &e.art().join(".build.lock"),
            false,
            &format!("env '{}' (a build is running)", e.name),
        )?;
    }
    info(&format!(
        "moving '{}': {} -> {}",
        e.name,
        e.path.display(),
        dest.display()
    ));
    // squashfuse mount points live outside the env directory (`mount-root`), so moving it
    // never pulls a mounted directory away from a running job
    move_dir(&e.path, &dest)?;
    let old = e.path.clone();
    let mut new_rec = None;
    update_registry(|r| {
        let rec = r
            .envs
            .get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("env vanished from the registry"))?;
        rec.path = dest.clone();
        if is_under(&rec.manifest, &old) {
            rec.manifest = dest.join(
                rec.manifest
                    .strip_prefix(&old)
                    .unwrap_or(Path::new("pixi.toml")),
            );
        }
        new_rec = Some(rec.clone());
        Ok(())
    })?;
    let moved = Env::new(name, new_rec.as_ref().unwrap());
    runtime::write_shim_link(&moved)?;
    runtime::write_activate_script(&moved)?;
    moved.write_env_file()?;
    if moved.kind == Kind::WrapInstall {
        wrap::relink_stub(&moved);
    }
    info(&format!("moved '{}' to {}", name, dest.display()));
    if e.is_pixi() && e.manifest_inside() && moved.built() {
        info(&format!(
            "the image keeps working as-is; run `cvenv rebuild --env {}` if you use pixi tasks or editable/path dependencies",
            name
        ));
    }
    if moved.is_active() {
        info(&format!(
            "other shells where it is active need `cvenv activate {}` again",
            name
        ));
    }
    Ok(())
}

/// rename(2), falling back to copy + delete across filesystems.
fn move_dir(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let ok = Command::new("cp")
        .arg("-a")
        .arg(src)
        .arg(dst)
        .status()?
        .success();
    if !ok {
        remove_tree(dst);
        bail!("copying {} to {} failed", src.display(), dst.display());
    }
    remove_tree(src);
    Ok(())
}

fn cmd_unregister(name: &str, delete: bool, yes: bool) -> Result<()> {
    let e = resolve_env(Some(name), false, false)?;
    require_own_idle(&e, "unregister")?;
    let install_path = e.meta().and_then(|m| m.install_path);
    let backend = e.backend();
    if delete {
        let targets: Vec<PathBuf> = if e.manifest_inside() {
            vec![e.path.clone()]
        } else {
            vec![e.art()]
        };
        if !yes {
            if !stdin_is_tty() {
                bail!("refusing to delete without --yes");
            }
            eprint!(
                "delete {} ? [y/N] ",
                targets
                    .iter()
                    .map(|t| t.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let mut ans = String::new();
            std::io::stdin().read_line(&mut ans)?;
            if !matches!(ans.trim().to_lowercase().as_str(), "y" | "yes") {
                bail!("aborted");
            }
        }
        // squashfuse: the mount point stays (jobs may still use it) and is removed later
        squash::retire_image(e.meta().as_ref());
        for t in targets {
            if t.exists() {
                remove_tree(&t);
                info(&format!("deleted {}", t.display()));
            }
        }
        // external manifest: drop the (now empty) artifacts directory too
        if !e.manifest_inside() {
            let _ = fs::remove_dir(&e.path);
        }
    }
    update_registry(|r| {
        r.envs.remove(name);
        Ok(())
    })?;
    info(&format!("unregistered '{}'", name));
    if delete && e.kind == Kind::WrapInstall {
        if let Some(ip) = &install_path {
            wrap::after_delete(ip, backend);
        }
    }
    if e.is_active() {
        info("it is still active in this shell; run `cvenv deactivate`");
    }
    Ok(())
}

fn cmd_config(action: Option<&str>, key: Option<&str>, value: Option<&str>) -> Result<()> {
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

// ---------------------------------------------------------------------------
// pass-through commands
// ---------------------------------------------------------------------------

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

fn host_pixi(args: &[String]) -> Result<bool> {
    let mut cmd = Command::new(find_pixi()?);
    cmd.args(args);
    for k in runtime::HOST_ENV_DROP {
        cmd.env_remove(k);
    }
    Ok(cmd.status()?.success())
}

fn cmd_add_remove(verb: &str, argv: &[String]) -> Result<()> {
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

fn cmd_task(argv: &[String]) -> Result<()> {
    let (name, mut rest) = split_env_opt(argv, false)?;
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

fn cmd_list(argv: &[String]) -> Result<()> {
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

fn cmd_run(argv: &[String], exec_mode: bool) -> Result<()> {
    let (name, mut rest) = split_env_opt(argv, true)?;
    if rest.first().map(|a| a == "--").unwrap_or(false) {
        rest.remove(0);
    }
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
    if !exec_mode && e.is_pixi() && env::task_names(&e).contains(&rest[0]) {
        let mut argv = if e.backend() == Backend::Squashfuse {
            // host pixi, pointed at the mounted env; --as-is: never install into the read-only image
            std::env::set_var("PIXI_HOME", squash::task_pixi_home(&e)?);
            vec![
                find_pixi()?.display().to_string(),
                "run".into(),
                "--as-is".into(),
            ]
        } else {
            // --as-is (= --frozen --no-install): never sync into the read-only image
            vec![IMG_PIXI.to_string(), "run".into(), "--as-is".into()]
        };
        argv.extend([
            "--manifest-path".into(),
            e.manifest.display().to_string(),
            "-e".into(),
            e.pixi_env.clone(),
        ]);
        argv.extend(rest);
        rest = argv;
        // pixi re-checks [system-requirements] cuda; CPU-only nodes have no __cuda
        if std::env::var_os("CONDA_OVERRIDE_CUDA").is_none() {
            if let Some(c) = env::cuda_requirement(&e) {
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
    }
    exec_in_container(&e, &rest, "exec")
}

fn cmd_shell(argv: &[String]) -> Result<()> {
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

/// The conda platform of this machine (new manifests default to it; an aarch64 cluster
/// can't install a manifest that only lists linux-64).
fn host_platform() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "linux-aarch64",
        _ => "linux-64",
    }
}

/// `cvenv init` argument that is a directory rather than an env name.
fn looks_like_path(s: &str) -> bool {
    s == "." || s == ".." || s.starts_with('~') || s.contains('/')
}

fn inside_git_repo(dir: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn require_pixi(e: &Env, verb: &str) -> Result<()> {
    if !e.is_pixi() {
        bail!(
            "`cvenv {}` needs a pixi env, but '{}' is a {} env (it has no pixi manifest). \
             Settings for wrapped envs live in {}",
            verb,
            e.name,
            e.kind.label(),
            e.manifest.display()
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// sharing
// ---------------------------------------------------------------------------

fn cmd_register(path: &str, name: Option<&str>) -> Result<()> {
    let mut e = Env::from_dir(&expand(path))?;
    if let Some(n) = name {
        if !valid_name(n) {
            bail!("invalid env name '{}'", n);
        }
        e.name = n.to_string();
    }
    let reg = load_registry();
    if let Some(r) = reg.envs.get(&e.name) {
        bail!(
            "you already have an env named '{}' ({}); pick another with --name",
            e.name,
            r.path.display()
        );
    }
    let mut rec = e.record();
    rec.created = Some(now_iso());
    update_registry(|r| {
        r.envs.insert(e.name.clone(), rec);
        Ok(())
    })?;
    info(&format!("registered '{}' -> {}", e.name, e.path.display()));
    if !util::is_writable(&e.art()) {
        info("the env is read-only for you: you can use it, its owner rebuilds it");
    }
    Ok(())
}

fn cmd_share(sel: &str, world: bool, group: Option<&str>, private: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let e = resolve_env(Some(sel), false, false)?;
    if e.unregistered {
        bail!(
            "env '{}' belongs to another user (or isn't registered); only its owner can share it",
            e.name
        );
    }
    if private {
        return share::make_private(&e);
    }
    let who = if world { "everyone" } else { "your group" };
    let spec = env::ShareSpec {
        group: group.map(String::from),
        world,
    };
    share::apply(&e, &spec, true)?;
    // re-applied after every rebuild (new image, mount point, shims) until --private
    e.set_share(Some(spec))?;
    let (targets, mount_points) = share::targets(&e);
    if !mount_points.is_empty() {
        warn(
            "squashfuse mounts are private to the user who made them: two users can't use this env \
             on the same node at the same time (the second one gets an error until the first \
             one's mount is idle and unmounted)",
        );
    }
    // every parent directory needs the x bit for others to reach the env
    let bit = if world { 0o001 } else { 0o010 };
    let mut blocked = vec![];
    let mut check = |p: &Path| {
        let mut cur = p.parent();
        while let Some(d) = cur {
            if d == Path::new("/") {
                break;
            }
            if let Ok(m) = fs::metadata(d) {
                if m.permissions().mode() & bit == 0 && !blocked.contains(&d.to_path_buf()) {
                    blocked.push(d.to_path_buf());
                }
            }
            cur = d.parent();
        }
    };
    for t in targets.iter().chain(mount_points.iter()) {
        check(t);
    }
    // the shims run this cvenv binary, so it must be reachable too
    let exe = config::exe_path();
    check(&exe);
    let exe_ok = fs::metadata(&exe)
        .map(|m| m.permissions().mode() & (bit * 5) == bit * 5)
        .unwrap_or(false);
    if !blocked.is_empty() {
        warn(&format!(
            "{} cannot enter these parent directories (missing x permission):",
            who
        ));
        for b in &blocked {
            eprintln!("        {}", b.display());
        }
        eprintln!(
            "    fix (if appropriate): chmod {}+x {}",
            if world { "o" } else { "g" },
            blocked
                .iter()
                .map(|b| util::qp(b))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    if !exe_ok {
        warn(&format!(
            "{} cannot run the cvenv binary {} that the shims use",
            who,
            exe.display()
        ));
    }
    println!(
        "Others can now use it with:\n    cvenv register {p}              # once, then `cvenv activate {n}`\n    cvenv run --env {p} CMD\n    {p}/.cvenv/bin/python ...        # the shims work directly",
        p = e.path.display(),
        n = e.name
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// --import requirements.txt
// ---------------------------------------------------------------------------

/// `manifest` (pixi.toml text) with `cuda = "<ver>"` in `[system-requirements]`, added to an
/// existing table (e.g. from `pixi init --import`) or as a new one. None: cuda is already set.
/// Edits the text, so the file's layout and comments stay.
fn with_cuda_requirement(manifest: &str, ver: &str) -> Option<String> {
    let value = toml::Value::String(ver.to_string()).to_string();
    let lines: Vec<&str> = manifest.lines().collect();
    let header = |l: &str| l.trim().starts_with('[');
    let Some(start) = lines
        .iter()
        .position(|l| l.split('#').next().unwrap_or("").trim() == "[system-requirements]")
    else {
        let mut s = manifest.to_string();
        if !s.ends_with('\n') && !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&format!("\n[system-requirements]\ncuda = {}\n", value));
        return Some(s);
    };
    let end = lines[start + 1..]
        .iter()
        .position(|l| header(l))
        .map(|i| start + 1 + i)
        .unwrap_or(lines.len());
    let has_cuda = lines[start + 1..end].iter().any(|l| {
        let t = l.trim_start();
        t.strip_prefix("cuda")
            .is_some_and(|r| r.trim_start().starts_with('='))
    });
    if has_cuda {
        return None;
    }
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    out.insert(start + 1, format!("cuda = {}", value));
    let mut s = out.join("\n");
    s.push('\n');
    Some(s)
}

/// Requirement specs from a pip requirements file (follows -r includes).
fn parse_requirements(file: &Path, out: &mut Vec<String>, depth: usize) -> Result<()> {
    if depth > 10 {
        bail!(
            "requirements includes nested too deeply at {}",
            file.display()
        );
    }
    let text = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let base = file.parent().unwrap_or(Path::new("."));
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    for raw in joined.lines() {
        // strip comments (pip: '#' preceded by whitespace or at line start)
        let comment = raw
            .char_indices()
            .find(|&(i, c)| c == '#' && raw[..i].ends_with([' ', '\t']))
            .map(|(i, _)| i);
        let line = match comment {
            Some(i) => &raw[..i],
            None if raw.trim_start().starts_with('#') => "",
            None => raw,
        };
        // drop per-requirement options such as --hash=...
        let line: String = line
            .split_whitespace()
            .filter(|w| !w.starts_with("--hash"))
            .collect::<Vec<_>>()
            .join(" ");
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(inc) = line
            .strip_prefix("-r ")
            .or_else(|| line.strip_prefix("--requirement "))
            .or_else(|| line.strip_prefix("--requirement="))
        {
            parse_requirements(&base.join(inc.trim()), out, depth + 1)?;
        } else if line.starts_with('-') {
            warn(&format!(
                "skipping unsupported requirements option `{}` (index URLs go in [pypi-options], editable/local packages via `cvenv add --pypi NAME --path DIR --editable`)",
                line
            ));
        } else {
            out.push(line.to_string());
        }
    }
    Ok(())
}

fn import_requirements(manifest: &Path, file: &Path, python: &str) -> Result<()> {
    let mut specs = vec![];
    parse_requirements(file, &mut specs, 0)?;
    let pixi = find_pixi()?;
    let has_python = fs::read_to_string(manifest)
        .map(|s| {
            s.lines().any(|l| {
                l.trim_start().starts_with("python ") || l.trim_start().starts_with("python=")
            })
        })
        .unwrap_or(false);
    if !has_python {
        let spec = if python.contains(['=', '<', '>', '*']) {
            format!(
                "python{}",
                if python.starts_with(['=', '<', '>']) {
                    python.to_string()
                } else {
                    format!("={}", python)
                }
            )
        } else {
            format!("python={}", python)
        };
        let ok = Command::new(&pixi)
            .args(["add", "--frozen", "--manifest-path"])
            .arg(manifest)
            .arg(&spec)
            .status()?
            .success();
        if !ok {
            bail!("adding {} failed", spec);
        }
    }
    let add = |specs: &[String]| -> Result<std::process::Output> {
        Ok(Command::new(&pixi)
            .args(["add", "--frozen", "--pypi", "--manifest-path"])
            .arg(manifest)
            .args(specs)
            .stdin(std::process::Stdio::null())
            .output()?)
    };
    let mut failed: Vec<(String, String)> = vec![];
    // one `pixi add` for everything; one per requirement only to find the ones that fail
    if !specs.is_empty() && !add(&specs)?.status.success() {
        for spec in &specs {
            let out = add(std::slice::from_ref(spec))?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .map(str::trim)
                    .rfind(|l| !l.is_empty())
                    .unwrap_or("")
                    .to_string();
                failed.push((spec.clone(), why));
            }
        }
    }
    info(&format!(
        "imported {} of {} requirements as pypi-dependencies",
        specs.len() - failed.len(),
        specs.len()
    ));
    if !failed.is_empty() {
        warn(&format!(
            "could not add (edit [pypi-dependencies] in {} by hand):",
            manifest.display()
        ));
        for (f, why) in failed {
            if why.is_empty() {
                eprintln!("        {}", f);
            } else {
                eprintln!("        {}  ({})", f, why);
            }
        }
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
    }

    #[test]
    fn init_project_dir() {
        for p in [".", "..", "~", "~/proj", "./x", "a/b", "/abs"] {
            assert!(looks_like_path(p), "{p}");
        }
        for n in ["myenv", "my.env", "py3-12"] {
            assert!(!looks_like_path(n), "{n}");
        }
        let n = |p: &str| env::name_from_dir(Path::new(p));
        assert_eq!(n("/home/me/myproj").as_deref(), Some("myproj"));
        assert_eq!(n("/x/My Project").as_deref(), Some("My-Project"));
        assert_eq!(n("/x/.hidden").as_deref(), Some("hidden"));
        assert_eq!(n("/x/___"), None);
        assert_eq!(n("/"), None);
    }

    #[test]
    fn host_platform_matches_arch() {
        let want = match std::env::consts::ARCH {
            "aarch64" => "linux-aarch64",
            _ => "linux-64",
        };
        assert_eq!(host_platform(), want);
    }

    #[test]
    fn cuda_requirement_edit() {
        let base = "[workspace]\nname = \"x\"\n\n[dependencies]\npython = \"*\"\n";
        let s = with_cuda_requirement(base, "12.0").unwrap();
        assert!(s.starts_with(base));
        assert!(s.ends_with("\n[system-requirements]\ncuda = \"12.0\"\n"));
        // pixi init --import may already have the table: add to it, no second header
        let imported = "[workspace]\n[system-requirements]\nlibc = \"2.28\"\n\n[dependencies]\n";
        let s = with_cuda_requirement(imported, "12.4").unwrap();
        assert_eq!(s.matches("[system-requirements]").count(), 1);
        assert!(s.contains("[system-requirements]\ncuda = \"12.4\"\nlibc = \"2.28\""));
        assert!(toml::from_str::<toml::Table>(&s).is_ok());
        // already set: left alone
        let set = "[system-requirements]\ncuda = \"11.8\"\n";
        assert_eq!(with_cuda_requirement(set, "12.0"), None);
        // `cuda` in another table doesn't count
        let other = "[system-requirements]\n[feature.gpu.system-requirements]\ncuda = \"12\"\n";
        assert!(with_cuda_requirement(other, "12.0")
            .unwrap()
            .contains("[system-requirements]\ncuda = \"12.0\""));
    }

    #[test]
    fn requirements_parsing() {
        let d = std::env::temp_dir().join(format!("cvenv-test-req-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let f = d.join("requirements.txt");
        fs::write(
            &f,
            "# top\r\nnumpy>=1.0\t# tab comment\r\nrequests \\\r\n  --hash=sha256:abc\r\nurl#frag\n",
        )
        .unwrap();
        let mut out = vec![];
        parse_requirements(&f, &mut out, 0).unwrap();
        assert_eq!(out, s(&["numpy>=1.0", "requests", "url#frag"]));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn pip_detection() {
        assert!(is_pip("pip") && is_pip("pip3") && is_pip("pip3.12"));
        assert!(!is_pip("pipx") && !is_pip("pip3.x"));
    }
}
