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
mod cmd;
mod config;
mod env;
mod runtime;
mod share;
mod squash;
mod update;
mod util;
mod wrap;

use anyhow::Result;
use clap::{Parser, Subcommand};
use cmd::activate::{cmd_activate, cmd_deactivate};
use cmd::config::cmd_config;
use cmd::init::cmd_init;
use cmd::manage::{cmd_move, cmd_register, cmd_share, cmd_unregister};
use cmd::shim::shim_main;
use cmd::status::{cmd_envs, cmd_info};
use cmd::work::{cmd_add_remove, cmd_list, cmd_run, cmd_shell, cmd_task};
use env::{resolve_env, Backend};
use util::info;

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
  envs [--json]           list registered envs and their build status
  info [--env NAME] [--json]
                          details about an env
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
    Envs {
        /// Print JSON (sizes in bytes) instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show details about an env
    Info {
        #[arg(long, short = 'n')]
        env: Option<String>,
        /// Print JSON (sizes in bytes) instead of text
        #[arg(long)]
        json: bool,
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
        util::report(&e);
        std::process::exit(1);
    }
}

fn dispatch(argv: &[String]) -> Result<()> {
    let first = argv.first().map(String::as_str);
    match first {
        // `cvenv help COMMAND` is `cvenv COMMAND --help`
        Some("help")
            if argv
                .get(1)
                .is_some_and(|s| !matches!(s.as_str(), "help" | "-h" | "--help")) =>
        {
            // `self update` is an alias of `self-update`
            let sub = if argv[1] == "self" {
                "self-update"
            } else {
                &argv[1]
            };
            let rest = vec![sub.to_string(), "--help".to_string()];
            return dispatch(&rest);
        }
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
        Cmd::Envs { json } => cmd_envs(json),
        Cmd::Info { env, json } => cmd_info(env.as_deref(), json),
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
                // a tip until the user has chosen where builds run
                let mode_set = config::value("rebuild-mode").is_some();
                if !in_job && !local && !mode_set && util::which("sbatch").is_some() {
                    info("building on this node (`--slurm` builds in a job; set the default with `cvenv config set rebuild-mode`)");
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
