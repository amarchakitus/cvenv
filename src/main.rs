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
mod cache;
mod cmd;
mod companion;
mod compression;
mod config;
mod diagnostics;
mod env;
mod privns;
mod runtime;
mod share;
mod squash;
mod style;
#[cfg(test)]
mod test_support;
mod update;
mod util;
mod wrap;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use cmd::activate::{cmd_activate, cmd_deactivate};
use cmd::cache::cmd_cache;
use cmd::config::cmd_config;
use cmd::init::cmd_init;
use cmd::manage::{cmd_move, cmd_register, cmd_share, cmd_unmount, cmd_unregister};
use cmd::shim::shim_main;
use cmd::status::{cmd_envs, cmd_info};
use cmd::work::{cmd_add_remove, cmd_list, cmd_run, cmd_shell, cmd_task};
use env::{resolve_env, Backend};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Usage guide for AI agents, compiled into the binary (`cvenv agent-guide`).
const AGENT_GUIDE: &str = include_str!("../docs/AGENTS.md");

fn top_help() -> String {
    let cli = Cli::command();
    let rows = |names: &[&str]| {
        names
            .iter()
            .map(|name| {
                let about = cli
                    .find_subcommand(name)
                    .and_then(|c| c.get_about())
                    .expect("listed command has a Clap summary");
                format!("  {name:<14}{about}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "\
pixi environments in single-file images (Apptainer or squashfuse)

Usage: cvenv <COMMAND> [OPTIONS] [ARGS]...

Getting started:
{}
  run           Run a command, pixi task or quoted command line in the env
{}

Working with an env:
  add           Add dependencies to the manifest (applied by `cvenv rebuild`)
  remove        Remove dependencies from the manifest (alias: rm)
  task          Manage pixi tasks
  exec          Run a command in the env, never as a pixi task
  shell         Start an interactive shell in the env
  list          List the packages in the image
{}

Managing envs:
{}

Setup:
{}
  agent-guide   Print the usage guide for AI coding agents
  help          Show the help of a command

Options:
  -n, --env NAME|PATH  The env to act on (default: the env of the current directory, else
                       the active env)
  -h, --help           Show help
  -V, --version        Show the version

Backends:
  apptainer     A .sif image; commands run in a container
  squashfuse    A SquashFS image mounted without root; commands run on the host
  The default, `backend = auto`, uses Apptainer if it is installed, else squashfuse.

Environment variables:
  CVENV_GPU                   GPU support: auto (default), 1, 0 or rocm
  CVENV_BINDS                 Extra bind mounts (apptainer), e.g. /data,/other:/mnt
  CVENV_APPTAINER_ARGS        Extra arguments for apptainer
  CVENV_BUILD_APPTAINER_ARGS  Extra arguments for `apptainer build` (e.g. --fakeroot)
  CVENV_NO_STALE_WARNING=1    Don't warn about envs whose manifest changed
  CVENV_NO_PROMPT=1           Don't prefix the shell prompt on activate
  CVENV_DEBUG=1               Print the commands cvenv runs
  CVENV_STORE                 Where new envs are created
  CVENV_CONFIG_DIR            The configuration directory
  Settings and more variables: `cvenv config`, docs/configuration.md

Use `cvenv help <command>` for more information on a command.
",
        rows(&["init", "rebuild"]),
        rows(&["activate"]),
        rows(&["deactivate"]),
        rows(&[
            "envs",
            "info",
            "wrap",
            "wrap-install",
            "move",
            "share",
            "register",
            "unregister",
            "unmount"
        ]),
        rows(&["config", "cache", "self-update", "shell-init"])
    )
}

fn parse_backend(s: &str) -> Result<Backend, String> {
    Backend::parse(s).ok_or_else(|| format!("unknown backend '{}' (apptainer or squashfuse)", s))
}

#[derive(Parser)]
#[command(name = "cvenv", version, disable_help_subcommand = true, styles = style::CLAP)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create an env (`cvenv init NAME PKG...`), or adopt a project (`cvenv init .`)
    Init(cmd::init::InitOpts),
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
    /// Pack an existing installation (e.g. a conda env) into one file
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
    Share(cmd::manage::ShareOpts),
    /// List your envs and their status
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
    /// Build the env's image from its manifest (here, or as a Slurm job)
    #[command(alias = "build")]
    Rebuild {
        #[arg(long, short = 'n')]
        env: Option<String>,
        #[command(flatten)]
        opts: build::RebuildOpts,
    },
    /// Put the env's commands on PATH in this shell
    Activate { name: Option<String> },
    /// Undo `cvenv activate`
    Deactivate,
    /// Move an env to another directory
    #[command(alias = "mv")]
    Move { name: String, dest: String },
    /// Unmount an env's image and its companions on this node (alias: umount)
    #[command(alias = "umount")]
    Unmount {
        #[arg(long, short = 'n')]
        env: Option<String>,
        /// Unmount even if in use: programs using it keep the files they have open but can't
        /// open others there (e.g. import a module); new commands mount it again
        #[arg(long)]
        lazy: bool,
    },
    /// Forget an env, optionally deleting its files
    Unregister {
        name: String,
        /// Also delete the image (and the env directory if cvenv owns the manifest)
        #[arg(long)]
        delete: bool,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Show, prune or clean the package cache of builds
    #[command(disable_help_subcommand = true)]
    Cache {
        #[command(subcommand)]
        action: cmd::cache::CacheAction,
    },
    /// Show or change settings
    #[command(after_help = config::keys_help(), disable_help_subcommand = true)]
    Config {
        #[command(subcommand)]
        action: Option<cmd::config::ConfigAction>,
    },
    /// Print the shell integration for ~/.bashrc (bash, zsh)
    ShellInit { shell: Option<String> },
    /// Update cvenv to the latest release (also: `cvenv self update`)
    SelfUpdate(update::UpdateOpts),
}

fn main() {
    // behave like a normal CLI when piped into `head` etc.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().collect();
    let argv0 = args.first().cloned().unwrap_or_default();
    let result = if let Some((shim_dir, prog)) = runtime::shim_target(&argv0) {
        // (first: a shim's own arguments are never cvenv's)
        shim_main(&shim_dir, &prog, &args[1..])
    } else if args.get(1).map(String::as_str) == Some(privns::HOLDER_CMD) {
        // the process holding this user's private mount namespace on this node
        privns::holder_main(&args[2..])
    } else if args.get(1).map(String::as_str) == Some(runtime::UNSET_ENV_CMD) {
        // inside a container (`unset-env`)
        runtime::unset_env_main(&args[2..])
    } else {
        dispatch(&args[1..])
    };
    if let Err(e) = result {
        diagnostics::report(&e);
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
            print!(
                "{}",
                style::help(style::enabled(std::io::stdout()), &top_help())
            );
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
        Some(verb @ ("run" | "exec")) => return cmd_run(verb, &argv[1..]),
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
        Cmd::Init(opts) => cmd_init(opts),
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
        Cmd::Share(opts) => cmd_share(opts),
        Cmd::Envs { json } => cmd_envs(json),
        Cmd::Info { env, json } => cmd_info(env.as_deref(), json),
        Cmd::Rebuild { env, opts } => {
            let e = resolve_env(env.as_deref(), crate::env::Fallback::DirectoryOrActive)?;
            build::rebuild(&e, &opts)
        }
        Cmd::Activate { name } => cmd_activate(name.as_deref()),
        Cmd::Deactivate => cmd_deactivate(),
        Cmd::Move { name, dest } => cmd_move(&name, &dest),
        Cmd::Unmount { env, lazy } => cmd_unmount(env.as_deref(), lazy),
        Cmd::Unregister { name, delete, yes } => cmd_unregister(&name, delete, yes),
        Cmd::Cache { action } => cmd_cache(action),
        Cmd::Config { action } => cmd_config(action),
        Cmd::SelfUpdate(opts) => update::self_update(opts),
        Cmd::ShellInit { shell } => {
            // bash/zsh code: `cvenv shell-init fish | source` would fail on every line
            if let Some(sh) = shell.as_deref() {
                let name = sh.rsplit('/').next().unwrap_or(sh);
                if !matches!(name, "bash" | "zsh") {
                    crate::bail_hint!(
                        "`cvenv run` and the shims (<env>/.cvenv/bin) work from any shell; \
                         start bash for `cvenv activate`",
                        "the shell integration supports bash and zsh, not {}",
                        name
                    );
                }
            }
            print!("{}", runtime::shell_init());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_lists_every_clap_command_once() {
        let help = top_help();
        for cmd in Cli::command().get_subcommands() {
            let prefix = format!("  {:<14}", cmd.get_name());
            let row = help.lines().find(|l| l.starts_with(&prefix)).unwrap();
            assert!(row.chars().count() <= 93, "{row}");
            assert_eq!(
                help.lines().filter(|l| l.starts_with(&prefix)).count(),
                1,
                "{prefix}"
            );
        }
    }
}
