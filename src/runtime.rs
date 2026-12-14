//! Running commands inside an env's image: tool discovery, binds, GPUs, shims, activation.

use crate::config::{self, exe_path};
use crate::diagnostics::warn;
use crate::env::{Backend, Env, Kind, SHIM_LINK};
use crate::util::{expand, is_executable, is_under, q, qp, realpath, which, write_atomic};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where things live inside every image.
pub(crate) const IMG_ROOT: &str = "/opt/cvenv";
pub(crate) const IMG_PIXI: &str = "/opt/cvenv/bin/pixi";
pub(crate) const IMG_ENVS: &str = "/opt/cvenv/envs";
/// pixi's home inside images (its config sets `detached-environments` to IMG_ENVS).
pub(crate) const IMG_PIXI_HOME: &str = "/opt/cvenv/pixi-home";
/// Host pixi settings that would make the image's pixi read the user's config (bound in with
/// $HOME) instead of the image's. Dropped when entering a pixi image; host pixi keeps them.
const PIXI_CONFIG_VARS: &[&str] = &["PIXI_HOME", "PIXI_CONFIG_FILE", "PIXI_NO_CONFIG"];
/// `<env>/.cvenv/inner-bin`: symlinks to the real executables inside the image. Bound over
/// the shim directory inside the container, so `<env>/.cvenv/bin/python` is the shim on the
/// host and the real interpreter in the container - `sys.executable` is valid on both sides.
pub(crate) const LAYER_DIR: &str = "inner-bin";
/// `<env>/.cvenv/install.sqfs`: the squashed tree of a wrap-install env.
pub(crate) const INSTALL_SQFS: &str = "install.sqfs";

/// Host variables removed before entering the container: they would point the
/// containerised interpreter at host installations.
pub(crate) const HOST_ENV_DROP: &[&str] = &[
    "PYTHONHOME",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "CONDA_DEFAULT_ENV",
    "CONDA_SHLVL",
    "CONDA_PROMPT_MODIFIER",
    "PIXI_PROJECT_ROOT",
    "PIXI_PROJECT_MANIFEST",
    "PIXI_ENVIRONMENT_NAME",
    "PIXI_IN_SHELL",
];

/// Remove from `penv` (the host environment a command will get) what must not leak into
/// `env`: `HOST_ENV_DROP` and the env's `unset-env` list (e.g. a host LD_LIBRARY_PATH that
/// breaks the env's libraries), with its APPTAINERENV_/SINGULARITYENV_ forms. `launcher`:
/// `penv` is apptainer's own environment, which keeps the `unset-env` variables (an apptainer
/// from a module may need LD_LIBRARY_PATH); `container_command` takes them out in the
/// container.
pub(crate) fn drop_host_vars(env: &Env, penv: &mut BTreeMap<String, String>, launcher: bool) {
    for k in HOST_ENV_DROP {
        penv.remove(*k);
    }
    for k in env.cfg_str_list("unset-env") {
        for prefix in ["APPTAINERENV_", "SINGULARITYENV_"] {
            penv.remove(&format!("{}{}", prefix, k));
        }
        if !launcher {
            penv.remove(&k);
        }
    }
}

/// The `unset-env` variables to take out of a container command, with the host values to
/// remove: those the host sets, except the ones the `env` table sets on purpose.
fn container_unsets(env: &Env, host: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let set = env.cfg();
    let set = set.get("env").and_then(|v| v.as_table());
    env.cfg_str_list("unset-env")
        .into_iter()
        .filter(|k| valid_env_name(k) && !set.is_some_and(|t| t.contains_key(k)))
        .filter_map(|k| host.get(&k).cloned().map(|v| (k, v)))
        .collect()
}

/// The internal command that takes the host's values out of variables inside a container:
/// `cvenv __unset-env NAME... -- CMD ARGS...` (added by `container_command`). The host's
/// values come in `UNSET_HOST_PREFIX<NAME>` variables, not as arguments: others on the node can
/// read a command line, but not the environment.
pub(crate) const UNSET_ENV_CMD: &str = "__unset-env";
const UNSET_HOST_PREFIX: &str = "CVENV_UNSET_HOST_";

/// `cvenv __unset-env`: runs inside the container (this static binary, bound in), so it works
/// in images without a shell, and apptainer itself keeps its environment. Not a plain unset:
/// Apptainer adds entries of its own, e.g. /.singularity.d/libs to LD_LIBRARY_PATH, where
/// `--nv`/`--rocm` put the host's GPU driver libraries; those and the image's stay. Replaces
/// the process with the command; exits with 255 if it can't be run, like apptainer.
pub(crate) fn unset_env_main(args: &[String]) -> Result<()> {
    let sep = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| anyhow::anyhow!("{}: missing `--` before the command", UNSET_ENV_CMD))?;
    let (names, cmd) = (&args[..sep], &args[sep + 1..]);
    if cmd.is_empty() {
        bail!("{}: no command given", UNSET_ENV_CMD);
    }
    for k in names {
        let carrier = format!("{}{}", UNSET_HOST_PREFIX, k);
        let host = std::env::var_os(&carrier);
        crate::util::remove_var(&carrier);
        // the host didn't hand it over (e.g. `--cleanenv`): nothing of the host's to take out
        let Some(host) = host else { continue };
        if let Some(cur) = std::env::var_os(k) {
            match without_host_entries(&cur, &host) {
                Some(v) => crate::util::set_var(k, v),
                None => crate::util::remove_var(k),
            }
        }
    }
    let err = Command::new(&cmd[0]).args(&cmd[1..]).exec();
    crate::diagnostics::report(&anyhow::anyhow!("failed to run {}: {}", cmd[0], err));
    std::process::exit(255)
}

/// `cur` without the entries of `host` (both `:`-separated lists, a plain value being a list
/// of one) and without empty entries (the working directory, in a search path). None if
/// nothing is left. Bytes, not text: a value that isn't UTF-8 is still filtered, not dropped.
fn without_host_entries(
    cur: &std::ffi::OsStr,
    host: &std::ffi::OsStr,
) -> Option<std::ffi::OsString> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let host: std::collections::HashSet<&[u8]> = host.as_bytes().split(|b| *b == b':').collect();
    let kept: Vec<&[u8]> = cur
        .as_bytes()
        .split(|b| *b == b':')
        .filter(|p| !p.is_empty() && !host.contains(p))
        .collect();
    (!kept.is_empty()).then(|| std::ffi::OsString::from_vec(kept.join(&b':')))
}

/// The interactive shell of `cvenv shell` run through `exec`: bash if the image has it.
const INTERACTIVE_SHELL: &str = "[ -x /bin/bash ] && exec /bin/bash --norc; exec /bin/sh";

fn s_vec(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn valid_env_name(k: &str) -> bool {
    !k.is_empty()
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Executables that are not shimmed by default: launching a container for these
/// would only slow down or confuse the host shell.
const DEFAULT_SHIM_EXCLUDE: &[&str] = &[
    "clear",
    "reset",
    "tput",
    "tabs",
    "tset",
    "tic",
    "toe",
    "infocmp",
    "captoinfo",
    "infotocap",
    "ncurses*-config",
    "ncursesw*-config",
    "xz*",
    "unxz",
    "lz*",
    "unlz*",
    "bz*",
    "bunzip2",
    "zstd*",
    "unzstd",
    "pzstd",
    "gzip",
    "gunzip",
    "zcat",
    "zcmp",
    "zdiff",
    "zgrep",
    "zless",
    "zmore",
    "znew",
    "c_rehash",
    "pixi",
    "cvenv",
    "activate",
    "deactivate",
    "conda",
    "mamba",
    "micromamba",
];

/// A cvenv shim: a file in a directory that holds the `.cvenv-shim` link.
pub(crate) fn is_shim(p: &Path) -> bool {
    p.parent()
        .map(|d| d.join(SHIM_LINK).exists())
        .unwrap_or(false)
}

impl Backend {
    fn search_tool(self, cfg: &config::Snapshot, invalid: impl FnOnce(&Path)) -> Option<PathBuf> {
        if let Some(v) = cfg.value(self.label()) {
            let path = expand(&v);
            if is_executable(&path) {
                return Some(path);
            }
            invalid(&path);
        }
        let names = match self {
            Self::Apptainer => ["apptainer", "singularity"],
            Self::Squashfuse => ["squashfuse_ll", "squashfuse"],
        };
        names.into_iter().find_map(which)
    }

    /// Probe without warnings for status and configuration reports.
    pub(crate) fn locate_tool(self) -> Option<PathBuf> {
        self.locate_tool_in(&config::load_config())
    }

    pub(crate) fn locate_tool_in(self, cfg: &config::Snapshot) -> Option<PathBuf> {
        self.search_tool(cfg, |_| {})
    }

    /// Resolve the executable for a command, warning about unusable configured paths.
    pub(crate) fn require_tool(self) -> Result<PathBuf> {
        let tool = self.search_tool(&config::load_config(), |p| {
            warn(&format!(
                "configured {} {} is not executable; searching PATH",
                self.label(),
                p.display()
            ));
        });
        tool.ok_or_else(|| {
            let fix = match self {
                Self::Apptainer => "load it (e.g. `module load apptainer`) or `cvenv config set apptainer PATH`",
                Self::Squashfuse => "install it (`pixi global install squashfuse`; installation.sh fetches it on Debian/Ubuntu), or `cvenv config set squashfuse PATH`",
            };
            crate::diagnostics::hinted(format!("{} not found", self.label()), fix)
        })
    }
}

/// The backend a build uses: `--backend` > `backend` setting > the env's current backend >
/// auto-detection (Apptainer if installed, otherwise squashfuse).
pub(crate) fn select_backend(
    env: Option<&Env>,
    requested: Option<Backend>,
    kind: Kind,
) -> Result<Backend> {
    if kind == Kind::Wrap {
        if requested == Some(Backend::Squashfuse) {
            bail!(
                "`cvenv wrap` needs Apptainer: the squashfuse backend can't run container images"
            );
        }
        return Ok(Backend::Apptainer);
    }
    if let Some(b) = preferred_backend(env, requested)? {
        return Ok(b);
    }
    if Backend::Apptainer.require_tool().is_ok() {
        return Ok(Backend::Apptainer);
    }
    if Backend::Squashfuse.require_tool().is_ok() {
        return Ok(Backend::Squashfuse);
    }
    crate::bail_hint!(
        "load or install Apptainer (e.g. `module load apptainer`), or squashfuse \
         (`pixi global install squashfuse`; installation.sh fetches it on Debian/Ubuntu); \
         if one is installed elsewhere: `cvenv config set apptainer PATH` (or `squashfuse PATH`)",
        "neither apptainer nor squashfuse found"
    )
}

/// The backend chosen before auto-detection: `requested`, else the `backend` setting, else a
/// built env's own.
fn preferred_backend(env: Option<&Env>, requested: Option<Backend>) -> Result<Option<Backend>> {
    if requested.is_some() {
        return Ok(requested);
    }
    if let Some(b) = config::backend()? {
        return Ok(Some(b));
    }
    Ok(env.filter(|e| e.built()).map(|e| e.backend()))
}

/// The backend the env's next build would most likely use: `select_backend` without its tool
/// checks and warnings.
pub(crate) fn planned_backend(env: &Env, requested: Option<Backend>) -> Backend {
    if env.kind == Kind::Wrap {
        return Backend::Apptainer;
    }
    preferred_backend(Some(env), requested)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            if Backend::Apptainer.locate_tool().is_some() {
                Backend::Apptainer
            } else {
                Backend::Squashfuse
            }
        })
}

pub(crate) fn find_pixi() -> Result<PathBuf> {
    find_pixi_in(&config::load_config())
}

pub(crate) fn find_pixi_in(cfg: &config::Snapshot) -> Result<PathBuf> {
    let mut cands = vec![];
    if let Some(v) = cfg.value("pixi") {
        cands.push(expand(&v));
    }
    if let Some(p) = which("pixi") {
        cands.push(p);
    }
    let pixi_home = std::env::var("PIXI_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| crate::util::home().join(".pixi"));
    cands.push(pixi_home.join("bin").join("pixi"));
    for c in cands {
        if is_executable(&c) && !is_shim(&c) {
            return Ok(realpath(&c));
        }
    }
    bail!(
        "pixi not found. Install it (installation.sh can) or `cvenv config set pixi /path/to/pixi`"
    )
}

pub(crate) fn pixi_version(pixi: &Path) -> Option<String> {
    let out = Command::new(pixi).arg("--version").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.split_whitespace()
        .find(|w| {
            w.chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false)
        })
        .map(|w| w.to_string())
}

pub(crate) fn apptainer_conf(app: &Path) -> Option<PathBuf> {
    apptainer_conf_in(app, &config::load_config())
}

pub(crate) fn apptainer_conf_in(app: &Path, cfg: &config::Snapshot) -> Option<PathBuf> {
    if let Some(v) = cfg.value("apptainer-conf") {
        let p = expand(&v);
        if p.is_file() {
            return Some(p);
        }
    }
    let real = realpath(app);
    let base = real.parent()?.parent()?.to_path_buf();
    let arch = std::env::consts::ARCH;
    [
        base.join("etc/apptainer/apptainer.conf"),
        base.join(arch).join("etc/apptainer/apptainer.conf"),
        PathBuf::from("/etc/apptainer/apptainer.conf"),
        PathBuf::from("/usr/local/etc/apptainer/apptainer.conf"),
        PathBuf::from("/etc/singularity/singularity.conf"),
        PathBuf::from("/usr/local/etc/singularity/singularity.conf"),
    ]
    .into_iter()
    .find(|c| c.is_file())
}

/// Where the host path `p` is inside the container. A symlink is visible there only below a
/// bound directory (`binds`, each bound at its own path; a bound directory that is itself a
/// link, like `$HOME` -> `/gpfs/home/u`, is mounted as a directory), and SingularityCE
/// refuses a bind destination that leads through one. So `p` stays as is unless it leads
/// through such a link: then its resolved path, as is if that is bound, else below the bound
/// directory holding it (or as is: the runtime creates it).
fn path_in_binds(p: &Path, binds: &[PathBuf]) -> PathBuf {
    let p = crate::util::absolute(p);
    // host `/` is never bound over the container's `/`
    let binds: Vec<PathBuf> = binds
        .iter()
        .map(|b| crate::util::absolute(b))
        .filter(|b| b != Path::new("/"))
        .collect();
    // the outermost bound directory holding `p` (the shortest: they are all prefixes of it)
    let Some(outer) = binds
        .iter()
        .filter(|b| is_under(&p, b))
        .min_by_key(|b| b.components().count())
    else {
        return p;
    };
    // a link strictly below it?
    let mut cur = outer.clone();
    let linked = p.strip_prefix(outer).is_ok_and(|rel| {
        rel.components().any(|c| {
            cur.push(c);
            fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink())
        })
    });
    if !linked {
        return p;
    }
    let real = crate::util::canonical(&p);
    if binds.iter().any(|b| is_under(&real, b)) {
        return real;
    }
    binds
        .iter()
        .find_map(|b| {
            let rel = real.strip_prefix(crate::util::canonical(b)).ok()?;
            Some(b.join(rel))
        })
        .unwrap_or(real)
}

/// Directories apptainer already binds on this machine.
fn site_bind_paths(app: &Path) -> Vec<PathBuf> {
    let mut v = vec![
        crate::util::home(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ];
    // the working directory, unless `/` (never bound over the container's `/`)
    if let Some(cwd) = std::env::current_dir().ok().filter(|d| d != Path::new("/")) {
        v.push(cwd);
    }
    if let Some(conf) = apptainer_conf(app) {
        if let Ok(s) = fs::read_to_string(conf) {
            for line in s.lines() {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("bind path") {
                    if let Some(val) = rest.trim().strip_prefix('=') {
                        let src = val.trim().split(':').next().unwrap_or("").to_string();
                        if !src.is_empty() {
                            v.push(PathBuf::from(src));
                        }
                    }
                }
            }
        }
    }
    v
}

/// Whether apptainer can bind a path the image doesn't have: it creates the mount point with
/// an underlay or overlay, unless `apptainer.conf` (its text: `conf`) disables both.
fn new_mount_points_allowed(conf: Option<&str>) -> bool {
    let setting = |key: &str| {
        conf.unwrap_or("")
            .lines()
            .filter_map(|l| l.trim().strip_prefix(key))
            .filter_map(|rest| rest.trim().strip_prefix('='))
            .map(|v| v.trim().to_lowercase())
            .next_back()
    };
    !(setting("enable underlay").as_deref() == Some("no")
        && setting("enable overlay").as_deref() == Some("no"))
}

/// Whether `p` is visible in the container already, under one of the directories `bound` at
/// their own path (`$HOME`, `/tmp`, site bind paths, the env's binds).
fn visible_in(p: &Path, bound: &[PathBuf]) -> bool {
    bound
        .iter()
        .filter(|b| *b != Path::new("/"))
        .any(|b| is_under(p, b) || is_under(p, &crate::util::canonical(b)))
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn falsy(v: &str) -> bool {
    matches!(
        v.trim().to_lowercase().as_str(),
        "0" | "false" | "no" | "off" | "none" | ""
    )
}

pub(crate) fn gpu_flags(env: &Env) -> Vec<String> {
    gpu_flags_with(
        env,
        std::env::var("CVENV_GPU").ok().as_deref(),
        || {
            fs::read_dir("/dev")
                .map(|rd| {
                    rd.filter_map(|e| e.ok()).any(|e| {
                        let n = e.file_name().to_string_lossy().to_string();
                        n.strip_prefix("nvidia")
                            .map(|r| {
                                r.chars()
                                    .next()
                                    .map(|c| c.is_ascii_digit())
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        },
        || Path::new("/dev/kfd").exists(),
    )
}

fn gpu_flags_with(
    env: &Env,
    env_override: Option<&str>,
    has_nvidia: impl FnOnce() -> bool,
    has_rocm: impl FnOnce() -> bool,
) -> Vec<String> {
    let v = env_override.map(String::from).unwrap_or_else(|| {
        env.cfg()
            .get("gpu")
            .map(crate::env::toml_to_string)
            .unwrap_or_else(|| "auto".into())
    });
    let v = v.trim().to_lowercase();
    if ["nv", "nvidia", "cuda"].contains(&v.as_str()) || truthy(&v) {
        return vec!["--nv".into()];
    }
    if v == "rocm" || v == "amd" {
        return vec!["--rocm".into()];
    }
    if falsy(&v) {
        return vec![];
    }
    let mut flags = vec![];
    if has_nvidia() {
        flags.push("--nv".into());
    }
    if has_rocm() {
        flags.push("--rocm".into());
    }
    flags
}

struct ContainerCmd {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
}

fn container_command(env: &Env, args: &[String], mode: &str) -> Result<ContainerCmd> {
    let app = Backend::Apptainer.require_tool()?;
    let cfg = env.cfg();
    let meta = env.meta().unwrap_or_default();
    // `apptainer shell` takes no arguments and skips conda's activate.d scripts: run bash
    // through `exec` for `cvenv shell ARGS...` and for conda trees of wrap-install envs
    // (and to unset `unset-env` variables in the container, which needs a command)
    let host: BTreeMap<String, String> = std::env::vars().collect();
    let unsets = container_unsets(env, &host);
    let conda_tree = env.kind == Kind::WrapInstall && meta.conda;
    let shell_exec = mode == "shell" && (!args.is_empty() || conda_tree || !unsets.is_empty());
    let args: Vec<String> = if shell_exec && args.is_empty() && !conda_tree {
        // only for `unset-env`: any shell the image has, like `apptainer shell` (e.g. alpine
        // has no bash)
        s_vec(&["/bin/sh", "-c", INTERACTIVE_SHELL])
    } else if shell_exec {
        let mut v = vec!["/bin/bash".to_string(), "--norc".into()];
        v.extend(args.iter().cloned());
        v
    } else {
        args.to_vec()
    };
    let mut argv = vec![
        app.to_string_lossy().to_string(),
        if shell_exec { "exec" } else { mode }.to_string(),
    ];
    argv.extend(gpu_flags(env));

    let covered = site_bind_paths(&app);
    let mut binds = vec![];
    let mdir = env
        .container_manifest()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    if !covered.iter().any(|p| is_under(&mdir, p)) {
        binds.push(mdir.to_string_lossy().to_string());
    }
    let mut extra = env.cfg_str_list("binds");
    if let Ok(b) = std::env::var("CVENV_BINDS") {
        extra.extend(
            b.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }
    for b in extra {
        let (src, rest) = match b.split_once(':') {
            Some((s, r)) => (s.to_string(), Some(r.to_string())),
            None => (b.clone(), None),
        };
        let src = expand(&src);
        if !src.exists() {
            warn(&format!(
                "bind source {} does not exist; skipping",
                src.display()
            ));
            continue;
        }
        binds.push(match rest {
            Some(r) => format!("{}:{}", src.display(), r),
            None => src.to_string_lossy().to_string(),
        });
    }
    // directories bound at their own path, for path_in_binds
    let mut bound = covered.clone();
    for b in &binds {
        let mut it = b.splitn(3, ':');
        let (src, dst) = (it.next().unwrap_or_default(), it.next());
        if dst.is_none_or(|d| d == src) {
            bound.push(PathBuf::from(src));
        }
    }
    // host-valid paths / wrapped installation mounts
    let mut prepend: Vec<String> = vec![];
    let mut cmd_path: Option<String> = None;
    // wrap-install: the tree's path in the container (for the bind, PATH, CONDA_PREFIX,
    // commands and activate.d scripts alike)
    let tree = meta
        .install_path
        .as_ref()
        .map(|ip| path_in_binds(ip, &bound));
    let first = args.first().filter(|a| !a.contains('/')).cloned();
    if env.kind == Kind::WrapInstall {
        if let (Some(orig), Some(ip)) = (&meta.install_path, &tree) {
            binds.push(format!(
                // `ro`: the image is read-only anyway; without it Apptainer tries to open
                // it writable and warns on every command
                "{}:{}:ro,image-src=/",
                env.art().join(INSTALL_SQFS).display(),
                ip.display()
            ));
            prepend.extend(
                meta.bin_dirs
                    .iter()
                    .map(|d| ip.join(d).display().to_string()),
            );
            if meta.conda {
                argv.push("--env".into());
                argv.push(format!("CONDA_PREFIX={}", ip.display()));
            }
            cmd_path = first.as_ref().and_then(|f| {
                let p = meta.exec_paths.get(f)?;
                Some(match Path::new(p).strip_prefix(orig) {
                    Ok(rel) => ip.join(rel).display().to_string(),
                    Err(_) => p.clone(),
                })
            });
        }
    } else {
        let layer = env.art().join(LAYER_DIR);
        let enabled = cfg
            .get("host-valid-paths")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if enabled && layer.is_dir() && !meta.exec_paths.is_empty() {
            let shims = path_in_binds(&env.shim_dir(), &bound);
            binds.push(format!("{}:{}", layer.display(), shims.display()));
            // the shims' real path, if visible in the container too (e.g. /gpfs/home/u/...
            // under a bound /gpfs, for $HOME -> /gpfs/home/u): never the host shims there
            let real = crate::util::canonical(&env.shim_dir());
            if real != shims
                && bound
                    .iter()
                    .any(|b| b != Path::new("/") && is_under(&real, b))
            {
                binds.push(format!("{}:{}", layer.display(), real.display()));
            }
            prepend.push(shims.display().to_string());
            cmd_path = first
                .as_ref()
                .filter(|f| meta.exec_paths.contains_key(*f))
                .map(|f| shims.join(f).display().to_string());
        }
    }
    // `unset-env`: this binary (static: it runs in any image) takes the host's values out
    // in the container
    let unset_exe = (!unsets.is_empty() && !args.is_empty()).then(exe_path);
    if let Some(exe) = &unset_exe {
        if !exe.is_absolute() {
            // (`exe_path` couldn't resolve the running binary, e.g. without /proc)
            crate::bail_hint!(
                "remove `unset-env` from the env's settings, or run cvenv where /proc is readable",
                "unset-env needs cvenv bound into the container, but its path can't be found"
            );
        }
        if exe.to_string_lossy().contains([',', ':']) {
            crate::bail_hint!(
                "install cvenv under a path without them, or remove `unset-env`",
                "unset-env needs cvenv bound into the container, but its path {} contains ',' or ':'",
                exe.display()
            );
        }
        // visible already: nothing to bind (and nothing a site without underlay or overlay
        // would refuse)
        if !visible_in(exe, &bound) {
            let conf = apptainer_conf(&app).and_then(|c| fs::read_to_string(c).ok());
            if !new_mount_points_allowed(conf.as_deref()) {
                crate::bail_hint!(
                    "install cvenv under $HOME or another directory apptainer binds (a `bind \
                     path` in apptainer.conf), or remove `unset-env`",
                    "unset-env needs cvenv ({}) in the container, and apptainer here can't bind it \
                     there (underlay and overlay are disabled)",
                    exe.display()
                );
            }
            binds.push(format!("{}:{}:ro", exe.display(), exe.display()));
        }
    }
    for b in binds {
        argv.push("--bind".into());
        argv.push(b);
    }
    // pixi inside the image reads the image's config, not the user's (before the
    // [tool.cvenv] env entries, so a deliberate override there still wins). Only pixi images
    // have /etc/pixi/config.toml.
    if env.is_pixi() {
        for (k, v) in [
            ("PIXI_HOME", IMG_PIXI_HOME),
            ("PIXI_CONFIG_FILE", "/etc/pixi/config.toml"),
        ] {
            argv.push("--env".into());
            argv.push(format!("{}={}", k, v));
        }
    }
    if let Some(t) = cfg.get("env").and_then(|v| v.as_table()) {
        for (k, v) in t {
            argv.push("--env".into());
            argv.push(format!("{}={}", k, crate::env::toml_to_string(v)));
        }
    }
    argv.extend(env.cfg_str_list("apptainer-args"));
    if let Ok(a) = std::env::var("CVENV_APPTAINER_ARGS") {
        argv.extend(crate::util::split_shell_words(&a));
    }
    if mode == "shell" {
        argv.push("--env".into());
        argv.push(format!("PS1=({}) [container] \\w \\$ ", env.name));
    }
    argv.push(env.image().to_string_lossy().to_string());
    let mut args = args;
    if let (Some(p), false) = (&cmd_path, args.is_empty()) {
        args[0] = p.clone(); // run via the host-valid path so sys.executable etc. are valid on the host
    }
    if env.kind == Kind::WrapInstall && meta.conda && !args.is_empty() {
        if let Some(ip) = &tree {
            // conda envs: run the packages' activate.d scripts like `conda activate` would
            let mut wrapped = vec![
                "/bin/bash".to_string(),
                "-c".into(),
                format!(
                    "for f in {}/etc/conda/activate.d/*.sh; do [ -f \"$f\" ] && . \"$f\"; done; exec \"$@\"",
                    q(&ip.display().to_string())
                ),
                "cvenv-activate".into(),
            ];
            wrapped.extend(args);
            args = wrapped;
        }
    }
    if let Some(exe) = &unset_exe {
        let mut wrapped = vec![exe.display().to_string(), UNSET_ENV_CMD.to_string()];
        wrapped.extend(unsets.iter().map(|(k, _)| k.clone()));
        wrapped.push("--".into());
        wrapped.extend(args);
        args = wrapped;
    }
    argv.extend(args);

    let mut penv = host;
    drop_host_vars(env, &mut penv, true);
    if unset_exe.is_some() {
        // the host's values for `__unset-env` (apptainer passes the environment on)
        for (k, v) in &unsets {
            penv.insert(format!("{}{}", UNSET_HOST_PREFIX, k), v.clone());
        }
    }
    if env.is_pixi() {
        for k in PIXI_CONFIG_VARS {
            penv.remove(*k);
        }
    }
    penv.insert("CVENV_ENV".into(), env.name.clone());
    penv.insert(
        "CVENV_IMAGE".into(),
        env.image().to_string_lossy().to_string(),
    );
    let isolate = cfg
        .get("isolate-user-site")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if isolate {
        // don't let ~/.local/lib/pythonX.Y/site-packages leak into the env
        penv.insert("PYTHONNOUSERSITE".into(), "1".into());
    }
    // pip can't write to the read-only image; never let it fall back to ~/.local
    if std::env::var_os("CVENV_ALLOW_PIP").is_none() {
        penv.insert("PIP_USER".into(), "0".into());
    }
    // another env's shims (active in this shell) must not stand in for this env's commands
    if let Some(other) = std::env::var_os("CVENV_SHIM_DIR").filter(|d| !d.is_empty()) {
        let other = PathBuf::from(other);
        if crate::util::normalize(&other) != crate::util::normalize(&env.shim_dir()) {
            if let Some(p) = penv.get("PATH").cloned() {
                penv.insert("PATH".into(), path_without(&p, &[other]));
            }
        }
    }
    if !prepend.is_empty() {
        // SingularityCE only reads SINGULARITYENV_*
        let var = if crate::build::is_singularity(&app) {
            "SINGULARITYENV_PREPEND_PATH"
        } else {
            "APPTAINERENV_PREPEND_PATH"
        };
        if let Some(user) = penv.get(var).filter(|v| !v.is_empty()) {
            prepend.push(user.clone());
        }
        penv.insert(var.into(), prepend.join(":"));
    }
    Ok(ContainerCmd { argv, env: penv })
}

/// Replace the current process with the command running in the env: `apptainer <mode>
/// ... image args`, or (squashfuse backend) the command itself from the mounted image.
/// pixi's task cache directory (`<detached-environments>/<workspace>/task-cache-v0`).
pub(crate) const TASK_CACHE_DIR: &str = "task-cache-v0";
/// squashfuse images link `TASK_CACHE_DIR` to `/proc/self/fd/TASK_CACHE_FD`: the writable
/// directory `cvenv run` opens there for pixi.
pub(crate) const TASK_CACHE_FD: i32 = 87;

/// Replace this process with `args` (mode "exec") or an interactive bash ("shell") in `env`.
pub(crate) fn exec_in_container(env: &Env, args: &[String], mode: &str) -> Result<()> {
    let mut c = command_in_container(env, args, mode)?;
    let err = c.exec();
    Err(err).with_context(|| format!("failed to run {}", c.get_program().to_string_lossy()))
}

/// Run `args` in `env` and wait for it.
pub(crate) fn run_in_container(env: &Env, args: &[String]) -> Result<std::process::ExitStatus> {
    let mut c = command_in_container(env, args, "exec")?;
    c.status()
        .with_context(|| format!("failed to run {}", c.get_program().to_string_lossy()))
}

fn command_in_container(env: &Env, args: &[String], mode: &str) -> Result<Command> {
    if !env.built() {
        crate::bail_hint!(
            format!("build it with `{}`", env.rebuild_hint()),
            "env '{}' has not been built yet",
            env.name
        );
    }
    // those it is shared with may not be able to read the manifest: keep its settings current
    env.refresh_saved_settings();
    if env.backend() == Backend::Squashfuse {
        return crate::squash::command(env, args, mode);
    }
    let cc = container_command(env, args, mode)?;
    if std::env::var_os("CVENV_DEBUG").is_some() {
        crate::diagnostics::info(&format!(
            "exec: {}",
            cc.argv.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ")
        ));
    }
    let mut c = Command::new(&cc.argv[0]);
    c.args(&cc.argv[1..]).env_clear().envs(&cc.env);
    Ok(c)
}

fn shim_excluded(name: &str, env: &Env) -> bool {
    let matches = |pats: &[String]| {
        pats.iter().any(|p| {
            glob::Pattern::new(p)
                .map(|g| g.matches(name))
                .unwrap_or(false)
        })
    };
    if matches(&env.cfg_str_list("shim-include")) {
        return false;
    }
    let mut ex: Vec<String> = DEFAULT_SHIM_EXCLUDE.iter().map(|s| s.to_string()).collect();
    ex.extend(env.cfg_str_list("shim-exclude"));
    matches(&ex)
}

/// The cvenv binary the env's shims and activate script run: the `shared-install` copy for a
/// shared env (others may not reach this one), else this one.
fn shim_exe(env: &Env) -> PathBuf {
    env.share()
        .and_then(|_| crate::share::shared_install())
        .map(|s| s.exe)
        .unwrap_or_else(exe_path)
}

/// `<shim_dir>/.cvenv-shim` -> the cvenv binary (`shim_exe`). Every shim is a relative symlink
/// to it, so re-pointing this one link updates them all.
pub(crate) fn write_shim_link(env: &Env) -> Result<()> {
    let d = env.shim_dir();
    fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
    let link = d.join(SHIM_LINK);
    let exe = shim_exe(env);
    if fs::read_link(&link).map(|t| t == exe).unwrap_or(false) {
        return Ok(());
    }
    let tmp = crate::util::unique_tmp(&d, SHIM_LINK);
    std::os::unix::fs::symlink(&exe, &tmp)?;
    fs::rename(&tmp, &link).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

pub(crate) fn write_activate_script(env: &Env) -> Result<()> {
    let p = env.art().join("activate");
    let body = format!(
        "# Source this file to activate cvenv env '{name}' (like a venv):\n\
         #     source {path}\n\
         eval \"$({exe} activate {qname})\"\n",
        name = env.name,
        path = p.display(),
        exe = qp(&shim_exe(env)),
        qname = qp(&env.path)
    );
    // keep the mode (a private env's script stays private, a shared one readable), but never
    // writable by others: it runs in the owner's shell
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(&p)
        .map(|m| m.permissions().mode() & 0o755)
        .unwrap_or(0o644);
    write_atomic(&p, body.as_bytes(), Some(mode))
}

/// Point `dir/name` at `target`, atomically (temp link + rename) and only if it differs: a
/// command started meanwhile always finds a valid link.
fn ensure_symlink(dir: &Path, name: &str, target: &Path) -> Result<()> {
    let p = dir.join(name);
    if fs::read_link(&p).is_ok_and(|t| t == target) {
        return Ok(());
    }
    let tmp = crate::util::unique_tmp(dir, name);
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(&tmp, &p).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// A command name usable as a file name in a shim/layer directory.
fn valid_command(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('.') && !name.contains('/')
}

/// (Re)create the host-valid path layer: `<art>/inner-bin/NAME -> <path inside the image>`.
/// Updated in place (unchanged links stay, changed ones are replaced atomically, obsolete ones
/// removed last), so running containers that bind it never see it missing.
pub(crate) fn write_layer(env: &Env, exec_paths: &BTreeMap<String, String>) -> Result<()> {
    let d = env.art().join(LAYER_DIR);
    // left by older versions, which rebuilt the layer next to it and renamed it over
    crate::util::remove_tree(&env.art().join(format!(".{}.tmp", LAYER_DIR)));
    fs::create_dir_all(&d)?;
    for (name, target) in exec_paths {
        if valid_command(name) {
            ensure_symlink(&d, name, Path::new(target))?;
        }
    }
    for e in fs::read_dir(&d)?.filter_map(|e| e.ok()) {
        let n = e.file_name().to_string_lossy().to_string();
        // dotfiles: other processes' temporary links
        if !n.starts_with('.') && !(valid_command(&n) && exec_paths.contains_key(&n)) {
            let _ = fs::remove_file(e.path());
        }
    }
    crate::util::remove_stale_temps(&d);
    Ok(())
}

/// Recreate the shim symlinks for `bins`; returns how many were created.
pub(crate) fn write_shims(env: &Env, bins: &[String]) -> Result<usize> {
    write_shim_link(env)?;
    let d = env.shim_dir();
    // pip guards: while an env is active `pip` must never fall through to a host
    // pip (which would install into ~/.local - the file explosion cvenv avoids).
    let want: std::collections::BTreeSet<String> = bins
        .iter()
        .chain(["pip".to_string(), "pip3".to_string()].iter())
        .filter(|b| valid_command(b) && !shim_excluded(b, env))
        .cloned()
        .collect();
    // in place: shims of running jobs never disappear, even briefly
    for b in &want {
        ensure_symlink(&d, b, Path::new(SHIM_LINK))?;
    }
    for e in fs::read_dir(&d)?.filter_map(|e| e.ok()) {
        let n = e.file_name().to_string_lossy().to_string();
        let is_link = e.file_type().map(|t| t.is_symlink()).unwrap_or(false);
        // dotfiles: the shim link and other processes' temporary links
        if !n.starts_with('.') && is_link && !want.contains(&n) {
            let _ = fs::remove_file(e.path());
        }
    }
    crate::util::remove_stale_temps(&d);
    write_activate_script(env)?;
    Ok(want.len())
}

/// If `argv0` is a shim (a symlink in a shim directory), return (env, command name).
pub(crate) fn shim_target(argv0: &str) -> Option<(PathBuf, String)> {
    let name = Path::new(argv0).file_name()?.to_string_lossy().to_string();
    if name == "cvenv" || name == SHIM_LINK {
        return None;
    }
    let path = if argv0.contains('/') {
        crate::util::absolute(Path::new(argv0))
    } else {
        // invoked by bare name (e.g. `exec -a python`): look it up on PATH
        let p = std::env::var_os("PATH")?;
        std::env::split_paths(&p)
            .map(|d| d.join(&name))
            .find(|c| is_shim(c))?
    };
    let dir = path.parent()?.to_path_buf();
    if dir.join(SHIM_LINK).exists() {
        Some((dir, name))
    } else {
        None
    }
}

/// How to activate env `name` in this shell: `cvenv activate` needs the shell hook.
pub(crate) fn activate_cmd(name: &str, hooked: bool) -> String {
    if hooked {
        format!("cvenv activate {}", name)
    } else {
        format!("eval \"$(cvenv activate {})\"", name)
    }
}

/// `path` (a PATH value) without the directories in `remove`.
pub(crate) fn path_without(path: &str, remove: &[PathBuf]) -> String {
    path.split(':')
        .filter(|p| !p.is_empty())
        .filter(|p| {
            !remove
                .iter()
                .any(|r| crate::util::normalize(Path::new(p)) == crate::util::normalize(r))
        })
        .collect::<Vec<_>>()
        .join(":")
}

const RESTORE_PS1: &str =
    "if [ -n \"${_CVENV_OLD_PS1+x}\" ]; then PS1=\"$_CVENV_OLD_PS1\"; unset _CVENV_OLD_PS1; fi";

pub(crate) fn activation_code(env: &Env) -> String {
    let mut remove = vec![env.shim_dir()];
    if let Ok(old) = std::env::var("CVENV_SHIM_DIR") {
        remove.push(PathBuf::from(old));
    }
    let path = path_without(&std::env::var("PATH").unwrap_or_default(), &remove);
    let new_path = if path.is_empty() {
        env.shim_dir().to_string_lossy().to_string()
    } else {
        format!("{}:{}", env.shim_dir().display(), path)
    };
    let mut lines = vec![
        RESTORE_PS1.to_string(),
        format!("export PATH={}", q(&new_path)),
        format!("export CVENV_ACTIVE={}", q(&env.name)),
        format!("export CVENV_ACTIVE_DIR={}", qp(&env.path)),
        format!("export CVENV_SHIM_DIR={}", qp(&env.shim_dir())),
        format!("export CVENV_MANIFEST={}", qp(&env.manifest)),
    ];
    if std::env::var_os("CVENV_NO_PROMPT").is_none() {
        lines.push(format!(
            "_CVENV_OLD_PS1=\"${{PS1-}}\"; PS1={}\"${{PS1-}}\"",
            q(&format!("({}) ", env.name))
        ));
    }
    lines.push("hash -r 2>/dev/null || true".into());
    lines.join("\n") + "\n"
}

pub(crate) fn deactivation_code() -> String {
    let mut remove = vec![];
    if let Ok(old) = std::env::var("CVENV_SHIM_DIR") {
        remove.push(PathBuf::from(old));
    }
    let path = path_without(&std::env::var("PATH").unwrap_or_default(), &remove);
    [
        RESTORE_PS1.to_string(),
        format!("export PATH={}", q(&path)),
        "unset CVENV_ACTIVE CVENV_ACTIVE_DIR CVENV_SHIM_DIR CVENV_MANIFEST".into(),
        "hash -r 2>/dev/null || true".into(),
    ]
    .join("\n")
        + "\n"
}

pub(crate) fn shell_init() -> String {
    let exe = qp(&exe_path());
    format!(
        r#"# cvenv shell integration (generated by `cvenv shell-init`)
# tells cvenv that `cvenv activate` works in this shell (e.g. for the hints it prints)
export CVENV_SHELL_HOOK=1
cvenv() {{
    local __cvenv_code __cvenv_rc
    case "${{1-}}" in
        activate|deactivate)
            # help output is text, not shell code
            for __cvenv_code in "$@"; do
                case "$__cvenv_code" in
                    -h|--help) command {exe} "$@"; return $? ;;
                esac
            done
            __cvenv_code="$(command {exe} "$@")" || return $?
            eval "$__cvenv_code"
            ;;
        move|mv)
            command {exe} "$@" || return $?
            # re-activate only if the active env was the one moved (its directory is gone):
            # by name, that could switch an active shared env to an own env of that name
            if [ -n "${{CVENV_ACTIVE-}}" ] && [ -n "${{CVENV_ACTIVE_DIR-}}" ] && [ ! -d "$CVENV_ACTIVE_DIR" ]; then
                __cvenv_code="$(command {exe} activate "$CVENV_ACTIVE" 2>/dev/null)" && eval "$__cvenv_code"
            fi
            ;;
        *)
            command {exe} "$@"
            __cvenv_rc=$?
            hash -r 2>/dev/null
            return $__cvenv_rc
            ;;
    esac
}}
"#,
        exe = exe
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, write_executable};

    fn test_env(tag: &str) -> (TempDir, Env) {
        let d = TempDir::new(tag);
        fs::create_dir_all(d.join(".cvenv")).unwrap();
        let env = Env::new(
            "t",
            &crate::env::Record {
                path: d.path().to_path_buf(),
                manifest: d.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        (d, env)
    }

    #[test]
    fn unset_env_drops_host_variables() {
        let (d, env) = test_env("unsetenv");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\n\
             unset-env = [\"LD_LIBRARY_PATH\", \"CUDA_HOME\", \"bad name\"]\n\
             env = { CUDA_HOME = \"/opt/cuda\" }\n",
        )
        .unwrap();
        let host = || -> BTreeMap<String, String> {
            [
                ("LD_LIBRARY_PATH", "/sw/cuda/lib64"),
                ("APPTAINERENV_LD_LIBRARY_PATH", "/sw/lib"),
                ("PYTHONHOME", "/sw/python"),
                ("CUDA_HOME", "/sw/cuda"),
                ("OMP_NUM_THREADS", "4"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
        };
        // squashfuse: the command gets this environment
        let mut penv = host();
        drop_host_vars(&env, &mut penv, false);
        assert_eq!(penv.keys().collect::<Vec<_>>(), ["OMP_NUM_THREADS"]);
        // apptainer: its own environment keeps them; they are unset in the container
        let mut penv = host();
        drop_host_vars(&env, &mut penv, true);
        assert_eq!(
            penv.keys().collect::<Vec<_>>(),
            ["CUDA_HOME", "LD_LIBRARY_PATH", "OMP_NUM_THREADS"]
        );
        // in the container: not the one `env` sets, nor an invalid name, nor one the host
        // doesn't set
        assert_eq!(
            container_unsets(&env, &host()),
            [("LD_LIBRARY_PATH".to_string(), "/sw/cuda/lib64".to_string())]
        );
        let mut no_ld = host();
        no_ld.remove("LD_LIBRARY_PATH");
        assert!(container_unsets(&env, &no_ld).is_empty());
    }

    #[test]
    fn interactive_shell_falls_back_to_sh() {
        // stubs for both shells: /bin/sh may itself be bash (RHEL), so the real ones can't
        // tell which was started
        let d = TempDir::new("ishell");
        for name in ["bash", "sh"] {
            write_executable(&d.join(name), &format!("#!/bin/sh\necho {}\n", name));
        }
        let run = |bash: &Path| {
            let script = INTERACTIVE_SHELL
                .replace("/bin/bash", &bash.display().to_string())
                .replace("/bin/sh", &d.join("sh").display().to_string());
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(run(&d.join("bash")), "bash");
        assert_eq!(run(&d.join("no-such-bash")), "sh");
    }

    #[test]
    fn binds_for_unset_env() {
        let allowed = |c: &str| new_mount_points_allowed(Some(c));
        assert!(new_mount_points_allowed(None)); // no config found: Apptainer's defaults
        assert!(allowed("enable overlay = yes\nenable underlay = yes\n"));
        assert!(allowed("enable underlay = no\n")); // overlay still on (the default)
        assert!(allowed("enable underlay = no\nenable overlay = try\n"));
        assert!(!allowed(
            "enable underlay = no\n# enable overlay = yes\nenable overlay = NO\n"
        ));
        assert!(!allowed("enable overlay = no\n  enable underlay=no\n"));
        let bound = [
            PathBuf::from("/"),
            PathBuf::from("/home/me"),
            PathBuf::from("/sw/tools"),
        ];
        assert!(visible_in(Path::new("/home/me/.cvenv/bin/cvenv"), &bound));
        assert!(visible_in(Path::new("/sw/tools/cvenv"), &bound));
        // `/` (a working directory of `/`) binds nothing
        assert!(!visible_in(Path::new("/opt/cvenv/bin/cvenv"), &bound));
    }

    #[test]
    fn host_entries_are_taken_out() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let w = |cur: &str, host: &str| {
            without_host_entries(OsStr::new(cur), OsStr::new(host))
                .map(|v| v.to_string_lossy().to_string())
        };
        // the host's entries go; Apptainer's and the image's stay
        assert_eq!(
            w(
                "/sw/a::/opt/img/lib:/sw/b*:/.singularity.d/libs",
                "/sw/a:/sw/b*"
            )
            .as_deref(),
            Some("/opt/img/lib:/.singularity.d/libs")
        );
        // only host entries (or the host's plain value): unset
        assert_eq!(w("/sw/a", "/sw/a:/sw/b"), None);
        assert_eq!(w("host", "host"), None);
        // the image's own value of a plain variable stays
        assert_eq!(w("image", "host").as_deref(), Some("image"));
        // not UTF-8: filtered all the same, not dropped
        let latin1 = OsStr::from_bytes(b"/opt/caf\xe9/lib:/sw/a:/.singularity.d/libs");
        assert_eq!(
            without_host_entries(latin1, OsStr::new("/sw/a"))
                .unwrap()
                .as_bytes(),
            b"/opt/caf\xe9/lib:/.singularity.d/libs"
        );
    }

    fn inode(p: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(p).unwrap().ino()
    }

    #[test]
    fn shims_and_layer_update_in_place() {
        let (_d, env) = test_env("inplace");
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(write_shims(&env, &s(&["python", "ipython"])).unwrap(), 4); // + pip, pip3
        let py = env.shim_dir().join("python");
        let before = inode(&py);
        assert_eq!(write_shims(&env, &s(&["python", "jupyter"])).unwrap(), 4);
        assert_eq!(inode(&py), before, "an unchanged shim was recreated");
        assert!(env.shim_dir().join("jupyter").is_symlink());
        assert!(!env.shim_dir().join("ipython").exists());
        assert!(env.shim_dir().join(SHIM_LINK).is_symlink());

        let m = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<BTreeMap<_, _>>()
        };
        write_layer(
            &env,
            &m(&[("python", "/img/bin/python"), ("old", "/img/bin/old")]),
        )
        .unwrap();
        let layer = env.art().join(LAYER_DIR);
        let before = inode(&layer.join("python"));
        write_layer(
            &env,
            &m(&[("python", "/img/bin/python"), ("new", "/img/bin/new2")]),
        )
        .unwrap();
        assert_eq!(inode(&layer.join("python")), before);
        assert_eq!(
            fs::read_link(layer.join("new")).unwrap(),
            Path::new("/img/bin/new2")
        );
        assert!(fs::symlink_metadata(layer.join("old")).is_err());
        // a changed target is replaced
        write_layer(&env, &m(&[("python", "/img/bin/python3")])).unwrap();
        assert_eq!(
            fs::read_link(layer.join("python")).unwrap(),
            Path::new("/img/bin/python3")
        );
        assert_eq!(fs::read_dir(&layer).unwrap().count(), 1);
    }

    #[test]
    fn shell_init_move_reactivates_only_the_moved_env() {
        let dir = TempDir::new("mv");
        fs::create_dir_all(dir.join("active-env")).unwrap();
        let fake = dir.join("cvenv");
        write_executable(
            &fake,
            "#!/bin/sh\n[ \"$1\" = activate ] && echo 'export REACTIVATED=1'\nexit 0\n",
        );
        let code = shell_init().replace(&qp(&exe_path()), &qp(&fake));
        let run = |active_dir: &Path| {
            let script = format!(
                "{}\nexport CVENV_ACTIVE=ml CVENV_ACTIVE_DIR={}\ncvenv move other /x\necho \"r=${{REACTIVATED-}}\"\n",
                code,
                qp(active_dir)
            );
            let out = Command::new("bash")
                .args(["--noprofile", "--norc", "-c", &script])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        // another env moved: the active one is untouched
        assert!(!run(&dir.join("active-env")).contains("r=1"));
        // the active env itself moved (its old directory is gone): re-activated
        assert!(run(&dir.join("gone")).contains("r=1"));
    }

    #[test]
    fn path_filtering() {
        let p = path_without(
            "/a/.cvenv/bin:/usr/bin::/b/./bin:/usr/local/bin",
            &[PathBuf::from("/a/.cvenv/bin"), PathBuf::from("/b/bin")],
        );
        assert_eq!(p, "/usr/bin:/usr/local/bin");
    }

    #[test]
    fn shell_init_skips_eval_for_help() {
        let code = shell_init();
        let dir = TempDir::new("init");
        // a fake cvenv whose `activate --help` prints help text that would fail if eval'ed
        let fake = dir.join("cvenv");
        write_executable(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = --help ] && { echo 'Usage: cvenv activate [NAME]'; exit 0; }; done\necho 'export CVENV_TEST_OK=1'\n",
        );
        let code = code.replace(&qp(&exe_path()), &qp(&fake));
        let script = format!(
            "{}\ncvenv activate --help || exit 7\ncvenv deactivate -h || exit 8\ncvenv activate x; echo \"ok=$CVENV_TEST_OK\"\n",
            code
        );
        let out = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{:?}", out);
        assert!(stdout.contains("Usage: cvenv activate"), "{}", stdout);
        assert!(stdout.contains("ok=1"), "{}", stdout);
    }

    #[test]
    fn bind_destinations_resolve_links_below_bound_dirs() {
        let t = TempDir::new("binds");
        let real = t.join("store/env/.cvenv/bin");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(t.join("store"), t.join("link")).unwrap();
        let via_link = t.join("link/env/.cvenv/bin");
        // the link is inside a bound directory: its target, below that directory
        assert_eq!(path_in_binds(&via_link, &[t.path().to_path_buf()]), real);
        // a bound directory reached through the link itself stays as given
        assert_eq!(
            path_in_binds(&via_link, &[t.join("link")]),
            t.join("link/env/.cvenv/bin")
        );
        // not in a bound directory: unchanged
        assert_eq!(
            path_in_binds(&via_link, &[PathBuf::from("/nonexistent")]),
            via_link
        );
        // leads into a bound directory only through a link outside it: unchanged (the link
        // isn't in the container)
        assert_eq!(path_in_binds(&via_link, &[t.join("store")]), via_link);
        // a link in a bound directory to a target outside it: the target, below another
        // bound directory holding it, else as is
        fs::create_dir_all(t.join("a")).unwrap();
        std::os::unix::fs::symlink(t.join("store"), t.join("a/l")).unwrap();
        let out = t.join("a/l/env/.cvenv/bin");
        assert_eq!(path_in_binds(&out, &[t.join("a"), t.join("store")]), real);
        assert_eq!(path_in_binds(&out, &[t.join("a")]), real);
        // a bound directory inside another one: resolved below the outer one
        assert_eq!(
            path_in_binds(&via_link, &[t.join("link"), t.path().to_path_buf()]),
            real
        );
        // a path without links stays as is, also when a linked bind maps onto it
        assert_eq!(
            path_in_binds(&real, &[t.join("link"), t.join("store")]),
            real
        );
        assert_eq!(path_in_binds(&real, &[t.join("link")]), real);
        // a bound directory that is itself a link ($HOME -> /gpfs/home/u), its target bound
        // too: the path as given (the user's), not the target
        assert_eq!(
            path_in_binds(&via_link, &[t.join("link"), t.join("store")]),
            via_link
        );
        // `/` (a working directory of `/`) binds nothing
        assert_eq!(path_in_binds(&via_link, &[PathBuf::from("/")]), via_link);
        assert_eq!(
            path_in_binds(&via_link, &[PathBuf::from("/"), t.path().to_path_buf()]),
            real
        );
    }

    #[test]
    fn gpu_flags_respect_override_manifest_and_auto() {
        let (d, env) = test_env("gpu");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\ngpu = \"rocm\"\n",
        )
        .unwrap();
        // manifest setting used when CVENV_GPU not set
        assert_eq!(
            gpu_flags_with(&env, None, || false, || false),
            vec!["--rocm"]
        );
        // CVENV_GPU overrides manifest
        assert_eq!(
            gpu_flags_with(&env, Some("1"), || false, || false),
            vec!["--nv"]
        );
        assert!(gpu_flags_with(&env, Some("0"), || true, || true).is_empty());
        // auto detects devices
        assert_eq!(
            gpu_flags_with(&env, Some("auto"), || true, || true),
            vec!["--nv", "--rocm"]
        );
    }

    #[test]
    fn shim_filters_and_command_validation() {
        let (d, env) = test_env("shim-filt");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\n\
             shim-exclude = [\"custom-*\"]\nshim-include = [\"clear\"]\n",
        )
        .unwrap();
        assert!(shim_excluded("tput", &env)); // default exclude
        assert!(!shim_excluded("clear", &env)); // shim-include overrides default exclude
        assert!(shim_excluded("custom-tool", &env)); // user exclude
        assert!(!shim_excluded("python", &env));

        assert!(valid_command("python3.12"));
        assert!(!valid_command(""));
        assert!(!valid_command(".hidden"));
        assert!(!valid_command(".."));
        assert!(!valid_command("bin/python"));
    }

    #[test]
    fn wrap_rejects_squashfuse_and_activate_script_strips_group_write() {
        use std::os::unix::fs::PermissionsExt;
        assert!(select_backend(None, Some(Backend::Squashfuse), Kind::Wrap).is_err());
        assert_eq!(
            select_backend(None, None, Kind::Wrap).unwrap(),
            Backend::Apptainer
        );

        let (_d, env) = test_env("act-mode");
        let act = env.art().join("activate");
        fs::write(&act, "old").unwrap();
        fs::set_permissions(&act, fs::Permissions::from_mode(0o664)).unwrap();
        write_activate_script(&env).unwrap();
        let mode = fs::metadata(&act).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn drop_host_vars_handles_singularityenv_prefix() {
        let (d, env) = test_env("sing-drop");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\nunset-env = [\"LD_LIBRARY_PATH\"]\n",
        )
        .unwrap();
        let mut penv: BTreeMap<String, String> = [
            ("SINGULARITYENV_LD_LIBRARY_PATH", "/sw/lib"),
            ("APPTAINERENV_LD_LIBRARY_PATH", "/sw/lib2"),
            ("PYTHONHOME", "/sw/py"),
            ("KEEP_ME", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        drop_host_vars(&env, &mut penv, false);
        assert_eq!(penv.keys().collect::<Vec<_>>(), ["KEEP_ME"]);
    }
}
