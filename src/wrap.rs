//! Wrapping things cvenv did not build:
//! - `cvenv wrap NAME IMAGE`: an existing container (local .sif or docker://, oras://, ...)
//! - `cvenv wrap-install NAME DIR`: an existing on-disk installation (e.g. a conda env with
//!   100k files), squashed into one file and mounted back at its original path.

use crate::build::{build_tmp_root, parse_base_image};
use crate::compression::{self, Compression};
use crate::config;
use crate::env::{
    load_registry, update_registry, valid_name, Backend, Env, Kind, Meta, Record, WRAP_CFG,
};
use crate::runtime::{
    find_apptainer, select_backend, write_layer, write_shims, HOST_ENV_DROP, INSTALL_SQFS,
};
use crate::util::{
    expand, human_size, info, is_executable, is_under, lock_file, now_iso, q, realpath,
    remove_tree, warn, warn_hint, which, write_atomic, write_json,
};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// Container directories whose commands would shadow the host's basic tools; from these
/// only interpreter/launcher-like names are exposed unless asked for explicitly.
const SYSTEM_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
const SYSTEM_ALLOW: &[&str] = &[
    "python",
    "python3",
    "python3.*",
    "pip",
    "pip3",
    "pip3.*",
    "ipython*",
    "jupyter*",
    "torchrun",
    "accelerate",
    "deepspeed",
    "huggingface-cli",
    "nvidia-smi",
    "nvcc",
    "Rscript",
    "R",
    "julia",
];
use crate::share::{is_stub, STUB_MARKER};

const WRAP_CFG_TEMPLATE: &str = "\
# cvenv settings for this wrapped env (all optional; runtime only, no rebuild needed)
# gpu = \"auto\"                       # auto | true | false | rocm
# binds = [\"/data\", \"/in:/mnt:ro\"]   # extra bind mounts
# env = { OMP_NUM_THREADS = \"8\" }    # extra environment variables
# apptainer-args = []
# isolate-user-site = true            # PYTHONNOUSERSITE=1
# host-valid-paths = true             # sys.executable valid on the host too
# shim-exclude = []                   # glob patterns of commands not to expose
# shim-include = []
";

fn is_remote(r: &str) -> bool {
    [
        "docker://",
        "docker-daemon://",
        "oras://",
        "library://",
        "shub://",
        "http://",
        "https://",
    ]
    .iter()
    .any(|p| r.starts_with(p))
}

/// Run apptainer with all temporary/cache files on node-local scratch.
fn apptainer_cmd(app: &Path) -> Result<Command> {
    let tmp = build_tmp_root()?;
    let work = tmp.join(format!("pull-{}", std::process::id()));
    fs::create_dir_all(&work)?;
    let mut c = Command::new(app);
    crate::build::apply_apptainer_scratch_env(&mut c, app, &work, &tmp)?;
    for k in HOST_ENV_DROP {
        c.env_remove(k);
    }
    Ok(c)
}

fn cleanup_pull_dir() {
    if let Ok(tmp) = build_tmp_root() {
        remove_tree(&tmp.join(format!("pull-{}", std::process::id())));
    }
}

/// A local image reference as recorded: expanded and absolute (`localimage://` dropped), but
/// symlinks not resolved.
fn local_image_path(r: &str) -> String {
    crate::util::absolute(&expand(r.strip_prefix("localimage://").unwrap_or(r)))
        .display()
        .to_string()
}

/// A `--base-image` as recorded: a local image becomes `localimage://` and its absolute path
/// (the marker keeps it local even if the file is moved, or not named `*.sif`), anything else
/// (`docker://...`, `ubuntu:24.04`) stays as given.
fn stored_base_image(r: &str) -> String {
    if r.starts_with("localimage://") || parse_base_image(r).0 == "localimage" {
        format!("localimage://{}", local_image_path(r))
    } else {
        r.to_string()
    }
}

/// The directory a local `--base-image` names (with or without `localimage://`), if it is one.
fn local_base_dir(r: &str) -> Option<PathBuf> {
    if r.contains("://") && !r.starts_with("localimage://") {
        return None;
    }
    Some(PathBuf::from(local_image_path(r))).filter(|p| p.is_dir())
}

/// Whether two recorded base images (`stored_base_image`) are the same: a local one with or
/// without `localimage://`.
fn same_base_image(a: &str, b: &str) -> bool {
    a.strip_prefix("localimage://").unwrap_or(a) == b.strip_prefix("localimage://").unwrap_or(b)
}

/// Put `source` at `dest`: pull a remote image, copy a local one, or symlink it (`link`).
fn fetch_image(source: &str, dest: &Path, link: bool) -> Result<()> {
    let partial = PathBuf::from(format!("{}.partial", dest.display()));
    let _ = fs::remove_file(&partial);
    if is_remote(source) {
        if link {
            bail!("--link only works with local image files");
        }
        let app = find_apptainer()?;
        info(&format!("pulling {}", source));
        let r = apptainer_cmd(&app)?
            .arg("pull")
            .arg("--force")
            .arg(&partial)
            .arg(source)
            .status();
        cleanup_pull_dir();
        if !r?.success() {
            let _ = fs::remove_file(&partial);
            bail!("`apptainer pull {}` failed", source);
        }
    } else {
        let src = realpath(&expand(
            source.strip_prefix("localimage://").unwrap_or(source),
        ));
        if !src.is_file() {
            bail!("image not found: {}", src.display());
        }
        if link {
            std::os::unix::fs::symlink(&src, &partial)?;
        } else {
            info(&format!("copying {}", src.display()));
            fs::copy(&src, &partial).with_context(|| format!("copying {}", src.display()))?;
        }
    }
    fs::rename(&partial, dest)?;
    Ok(())
}

/// Executables visible in the container: name -> absolute path inside the container.
fn scan_container(
    image: &Path,
    bin_dirs: &[String],
    commands: &[String],
) -> Result<BTreeMap<String, String>> {
    let app = find_apptainer()?;
    // $PATH is split at ':' (IFS splitting only applies to expansions); explicit dirs are
    // separate quoted words, so several --bin-dir flags and spaces in them work
    let dirs_loop = if bin_dirs.is_empty() {
        "IFS=:; for d in $PATH".to_string()
    } else {
        format!(
            "for d in {}",
            bin_dirs
                .iter()
                .map(|d| crate::util::q(d))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let script = format!(
        "{dirs_loop}; do [ -d \"$d\" ] || continue; for f in \"$d\"/*; do \
         [ -f \"$f\" ] && [ -x \"$f\" ] && printf '%s\\t%s\\n' \"$d\" \"${{f##*/}}\"; done; done; \
         unset IFS; for c in {cmds}; do p=$(command -v \"$c\" 2>/dev/null) && printf '@\\t%s\\t%s\\n' \"$c\" \"$p\"; done; true",
        dirs_loop = dirs_loop,
        cmds = commands.iter().map(|c| crate::util::q(c)).collect::<Vec<_>>().join(" ")
    );
    let out = apptainer_cmd(&app)?
        .arg("exec")
        .arg(image)
        .arg("/bin/sh")
        .arg("-c")
        .arg(&script)
        .stderr(Stdio::inherit())
        .output()
        .context("listing executables in the container")?;
    cleanup_pull_dir();
    if !out.status.success() {
        bail!("could not run the container to list its executables");
    }
    Ok(parse_container_scan(
        &String::from_utf8_lossy(&out.stdout),
        bin_dirs.is_empty(),
    ))
}

fn parse_container_scan(stdout: &str, default_dirs: bool) -> BTreeMap<String, String> {
    let allow = |n: &str| {
        SYSTEM_ALLOW
            .iter()
            .any(|p| glob::Pattern::new(p).map(|g| g.matches(n)).unwrap_or(false))
    };
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        match parts.as_slice() {
            ["@", name, path] => {
                map.insert(name.to_string(), path.to_string());
            }
            [dir, name] => {
                let system = default_dirs && SYSTEM_DIRS.contains(dir);
                if (!system || allow(name)) && !map.contains_key(*name) {
                    map.insert(
                        name.to_string(),
                        format!("{}/{}", dir.trim_end_matches('/'), name),
                    );
                }
            }
            _ => {}
        }
    }
    map
}

fn new_env_dir(name: &str, path: Option<String>) -> Result<PathBuf> {
    if !valid_name(name) {
        bail!(
            "invalid env name '{}' (use letters, digits, '.', '_' and '-')",
            name
        );
    }
    let reg = load_registry()?;
    if let Some(r) = reg.envs.get(name) {
        bail!("env '{}' already exists at {}", name, r.path.display());
    }
    let dir = path
        .map(|p| expand(&p))
        .unwrap_or_else(|| config::store_dir().join(name));
    if let Some(n) = crate::env::env_using_dir(&reg, &dir) {
        bail!("{} is already used by env '{}'", dir.display(), n);
    }
    crate::env::ensure_art_dir(&dir)?;
    Ok(dir)
}

fn register(env: &Env) -> Result<()> {
    let mut rec = env.record();
    rec.created = Some(now_iso());
    update_registry(|r| {
        r.envs.insert(env.name.clone(), rec);
        Ok(())
    })?;
    env.write_env_file()
}

// ---------------------------------------------------------------------------
// cvenv wrap
// ---------------------------------------------------------------------------

pub struct WrapOpts {
    pub link: bool,
    pub bin_dirs: Vec<String>,
    pub commands: Vec<String>,
}

pub fn cmd_wrap(name: &str, source: &str, path: Option<String>, opts: WrapOpts) -> Result<()> {
    let dir = new_env_dir(name, path)?;
    let cfg_file = dir.join(WRAP_CFG);
    if !cfg_file.exists() {
        fs::write(&cfg_file, WRAP_CFG_TEMPLATE)?;
    }
    let env = Env::new(
        name,
        &Record {
            path: dir.clone(),
            manifest: cfg_file,
            kind: Kind::Wrap,
            pixi_env: "default".into(),
            created: None,
        },
    );
    // keep the registry clean if pulling/scanning fails
    if let Err(e) = wrap_image(&env, source, &opts) {
        warn(&format!(
            "wrapping failed; nothing was registered ({} can be removed)",
            dir.display()
        ));
        return Err(e);
    }
    register(&env)?;
    // status, so stderr
    eprintln!(
        "Next steps:\n  {act}    # or: cvenv run --env {n} CMD\n  settings: {cfg}",
        act = crate::cmd::init::activate_cmd(name, std::env::var_os("CVENV_SHELL_HOOK").is_some()),
        n = name,
        cfg = env.manifest.display()
    );
    Ok(())
}

fn wrap_image(env: &Env, source: &str, opts: &WrapOpts) -> Result<()> {
    let _lock = lock_file(
        &env.art().join(".build.lock"),
        false,
        &format!("env '{}'", env.name),
    )?;
    let t0 = Instant::now();
    fetch_image(source, &env.image(), opts.link)?;
    // a local image is recorded as an absolute path, so `cvenv rebuild` works from any
    // directory (not resolved: a `latest.sif` link is followed again on each rebuild)
    let source = &if is_remote(source) {
        source.to_string()
    } else {
        local_image_path(source)
    };
    let exec_paths = scan_container(&env.image(), &opts.bin_dirs, &opts.commands)?;
    if exec_paths.is_empty() {
        warn_hint(
            "found no executables to expose",
            "use --bin-dir DIR or --command NAME",
        );
    }
    let bins: Vec<String> = exec_paths.keys().cloned().collect();
    let meta = Meta {
        kind: Kind::Wrap,
        name: env.name.clone(),
        manifest: env.manifest.clone(),
        pixi_env: env.pixi_env.clone(),
        built_at: now_iso(),
        build_seconds: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        base_image: source.to_string(),
        source: Some(source.to_string()),
        apptainer: find_apptainer()?.display().to_string(),
        cvenv_version: env!("CARGO_PKG_VERSION").into(),
        image_size: fs::metadata(env.image())?.len(),
        bins: bins.clone(),
        exec_paths: exec_paths.clone(),
        bin_dirs: opts.bin_dirs.clone(),
        commands: opts.commands.clone(),
        link: opts.link,
        ..Default::default()
    };
    env.save_meta(&meta)?;
    write_layer(env, &exec_paths)?;
    let n = write_shims(env, &bins)?;
    crate::share::reapply(env);
    info(&format!(
        "wrapped {} as '{}' ({}{}, {} commands exposed: {})",
        source,
        env.name,
        human_size(meta.image_size),
        if opts.link { ", linked" } else { "" },
        n,
        preview(&exposed(env, &bins))
    ));
    Ok(())
}

/// The commands that actually got a shim (some names are excluded by default).
fn exposed(env: &Env, bins: &[String]) -> Vec<String> {
    bins.iter()
        .filter(|b| env.shim_dir().join(b.as_str()).exists())
        .cloned()
        .collect()
}

fn preview(bins: &[String]) -> String {
    let mut v: Vec<&str> = bins.iter().map(String::as_str).take(12).collect();
    if bins.len() > 12 {
        v.push("...");
    }
    v.join(" ")
}

/// `cvenv rebuild` for a wrapped container: re-pull/re-copy the source and rescan.
pub fn refresh_wrap(env: &Env) -> Result<()> {
    let meta = env
        .meta()
        .ok_or_else(|| anyhow::anyhow!("no metadata for wrapped env '{}'", env.name))?;
    let source = meta
        .source
        .clone()
        .ok_or_else(|| anyhow::anyhow!("wrapped env '{}' has no recorded source", env.name))?;
    info(&format!(
        "refreshing wrapped env '{}' from {}",
        env.name, source
    ));
    wrap_image(
        env,
        &source,
        &WrapOpts {
            link: meta.link,
            bin_dirs: meta.bin_dirs.clone(),
            commands: meta.commands.clone(),
        },
    )?;
    env.write_env_file()
}

// ---------------------------------------------------------------------------
// cvenv wrap-install
// ---------------------------------------------------------------------------

pub fn find_mksquashfs() -> Result<PathBuf> {
    if let Some(p) = which("mksquashfs") {
        return Ok(p);
    }
    for c in [
        "/usr/sbin/mksquashfs",
        "/sbin/mksquashfs",
        "/usr/local/sbin/mksquashfs",
    ] {
        if is_executable(Path::new(c)) {
            return Ok(PathBuf::from(c));
        }
    }
    // apptainer installations usually ship one
    if let Ok(app) = find_apptainer() {
        let base = realpath(&app);
        if let Some(root) = base.parent().and_then(Path::parent) {
            for c in [
                root.join("utils/bin/mksquashfs"),
                root.join(std::env::consts::ARCH)
                    .join("utils/bin/mksquashfs"),
                root.join("libexec/apptainer/bin/mksquashfs"),
            ] {
                if is_executable(&c) {
                    return Ok(c);
                }
            }
        }
    }
    bail!("mksquashfs not found (install squashfs-tools or put it on PATH)")
}

/// Squash `dir` into `out` for an env of `backend` (which decides who reads it, and so the
/// compression). Returns the compression.
fn squash(dir: &Path, out: &Path, backend: Backend) -> Result<Compression> {
    let mk = find_mksquashfs()?;
    let compression = match backend {
        Backend::Apptainer => compression::for_apptainer_mount(&find_apptainer()?, &mk),
        Backend::Squashfuse => compression::for_squashfuse(&mk),
    };
    let partial = PathBuf::from(format!("{}.partial", out.display()));
    let _ = fs::remove_file(&partial);
    info(&format!(
        "squashing {} (this reads every file once; big trees take a while)",
        dir.display()
    ));
    let ok = Command::new(&mk)
        .arg(dir)
        .arg(&partial)
        .args(["-noappend", "-no-progress", "-no-xattrs"])
        .args(compression.mksquashfs_args())
        .stdout(Stdio::null())
        .status()
        .with_context(|| format!("running {}", mk.display()))?
        .success();
    if !ok {
        let _ = fs::remove_file(&partial);
        bail!("mksquashfs failed for {}", dir.display());
    }
    fs::rename(&partial, out)?;
    Ok(compression)
}

fn list_host_bins(root: &Path, bin_dirs: &[String]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for d in bin_dirs {
        let dir = root.join(d);
        if let Ok(rd) = fs::read_dir(&dir) {
            let mut names: Vec<String> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            for n in names {
                let p = dir.join(&n);
                // symlinks inside the tree may point to targets only valid when mounted; keep them
                let exe = is_executable(&p)
                    || fs::symlink_metadata(&p)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false);
                if exe && !map.contains_key(&n) {
                    map.insert(n.clone(), p.display().to_string());
                }
            }
        }
    }
    map
}

pub struct InstallOpts {
    pub base_image: Option<String>,
    pub bin_dirs: Vec<String>,
    pub replace: bool,
    pub backend: Option<Backend>,
}

pub fn cmd_wrap_install(
    name: &str,
    tree: &str,
    path: Option<String>,
    opts: InstallOpts,
) -> Result<()> {
    let tree = realpath(&expand(tree));
    if !tree.is_dir() {
        bail!("{} is not a directory", tree.display());
    }
    // `wrap-install NAME DIR --replace` after a first run without --replace: just replace
    if opts.replace {
        if let Some(rec) = load_registry()?.envs.get(name) {
            let existing = Env::new(name, rec);
            if let (Kind::WrapInstall, Some(meta)) = (existing.kind, existing.meta()) {
                if meta.install_path.as_deref() == Some(tree.as_path()) {
                    if !existing.is_owner() {
                        crate::bail_hint!(
                            "only its owner can replace it",
                            "env '{}' belongs to another user",
                            existing.name
                        );
                    }
                    check_replace_flags(&existing, &meta, &opts, path.as_deref())?;
                    return replace_existing(&existing, &meta, &tree);
                }
            }
        }
    }
    if tree.join(STUB_MARKER).exists()
        || crate::squash::state(&tree) != crate::squash::MountState::NotMounted
    {
        bail!(
            "{} is already a cvenv wrap-install stub (or an image is mounted there)",
            tree.display()
        );
    }
    if tree == Path::new("/") || tree == crate::util::home() {
        bail!("refusing to wrap {}", tree.display());
    }
    let env_dir_planned = path
        .clone()
        .map(|p| expand(&p))
        .unwrap_or_else(|| config::store_dir().join(name));
    if is_under(&env_dir_planned, &tree) || is_under(&tree, &env_dir_planned) {
        bail!(
            "the env directory ({}) and the wrapped tree must not contain each other",
            env_dir_planned.display()
        );
    }
    let bin_dirs = if opts.bin_dirs.is_empty() {
        if tree.join("bin").is_dir() {
            vec!["bin".to_string()]
        } else {
            vec![]
        }
    } else {
        clean_bin_dirs(&opts.bin_dirs)?
    };
    let backend = select_backend(None, opts.backend, Kind::WrapInstall)?;
    if backend == Backend::Squashfuse && opts.base_image.is_some() {
        warn("--base-image is ignored by the squashfuse backend (the tree runs on the host OS)");
    } else if let Some(p) = opts.base_image.as_deref().and_then(local_base_dir) {
        // copied as the env's image file: a sandbox directory can't be (refused before
        // anything is created)
        crate::bail_hint!(
            format!(
                "build an image from it first: `apptainer build base.sif {}`",
                q(&p.display().to_string())
            ),
            "--base-image {} is a directory; a base image must be an image file",
            opts.base_image.as_deref().unwrap_or_default()
        );
    }
    let dir = new_env_dir(name, path)?;
    let cfg_file = dir.join(WRAP_CFG);
    if !cfg_file.exists() {
        fs::write(&cfg_file, WRAP_CFG_TEMPLATE)?;
    }
    let env = Env::new(
        name,
        &Record {
            path: dir.clone(),
            manifest: cfg_file,
            kind: Kind::WrapInstall,
            pixi_env: "default".into(),
            created: None,
        },
    );
    let base = opts
        .base_image
        .as_deref()
        .map(stored_base_image)
        .unwrap_or_else(crate::build::default_base_image);
    if let Err(e) = install_image(&env, &tree, &base, &bin_dirs, backend) {
        warn(&format!(
            "wrap-install failed; nothing was registered ({} can be removed)",
            dir.display()
        ));
        return Err(e);
    }
    register(&env)?;

    if opts.replace {
        replace_with_stub(&env, &tree, &bin_dirs)?;
    } else if backend == Backend::Squashfuse {
        // squashfuse runs the commands from the original tree until it is replaced
        println!(
            "{t} is unchanged and still in use. To free its quota:\n  cvenv wrap-install {n} {qt} --replace",
            t = tree.display(),
            n = name,
            qt = q(&tree.display().to_string())
        );
    } else {
        println!(
            "{t} is unchanged. Check the env works, then free its quota:\n  cvenv wrap-install {n} {qt} --replace",
            t = tree.display(),
            n = name,
            qt = q(&tree.display().to_string())
        );
    }
    Ok(())
}

/// `wrap-install NAME DIR --replace` on an existing env reuses its squashed image: build
/// flags with values other than the recorded ones would be silently ignored, so refuse them
/// (equal ones are fine: re-running the original command with --replace added works).
fn check_replace_flags(
    env: &Env,
    meta: &Meta,
    opts: &InstallOpts,
    path: Option<&str>,
) -> Result<()> {
    let mut differ = vec![];
    if opts.backend.is_some_and(|b| b != meta.backend) {
        differ.push("--backend");
    }
    // (squashfuse ignores --base-image, so it never differs there)
    if meta.backend == Backend::Apptainer
        && opts
            .base_image
            .as_deref()
            // as typed too: cvenv <= 0.6.1 recorded relative paths as given
            .is_some_and(|b| {
                b != meta.base_image && !same_base_image(&stored_base_image(b), &meta.base_image)
            })
    {
        differ.push("--base-image");
    }
    if !opts.bin_dirs.is_empty() && clean_bin_dirs(&opts.bin_dirs)? != meta.bin_dirs {
        differ.push("--bin-dir");
    }
    if path.is_some_and(|p| !crate::util::same_path(&expand(p), &env.path)) {
        differ.push("--path");
    }
    if !differ.is_empty() {
        crate::bail_hint!(
            format!(
                "drop them: --replace reuses the squashed image; change it first with \
                 `cvenv rebuild --env {}` (--backend), or wrap the tree as a new env",
                env.name
            ),
            "env '{}' already exists with other {} values",
            env.name,
            differ.join(", ")
        );
    }
    Ok(())
}

/// `--bin-dir` values: relative paths inside the tree (normalized, no trailing '/').
fn clean_bin_dirs(dirs: &[String]) -> Result<Vec<String>> {
    let mut out = vec![];
    for d in dirs {
        let p = Path::new(d.trim());
        let n = crate::util::normalize(p);
        let escapes = n
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if d.trim().is_empty() || p.is_absolute() || escapes || n == Path::new(".") {
            bail!(
                "--bin-dir {}: must be a directory inside the tree, relative to it (e.g. bin)",
                q(d)
            );
        }
        let s = n.display().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    // `bin` and `bin/sub`: the stub's `bin` link points into .cvenv/bin, so `bin/sub` would
    // become a link inside the shim directory
    for a in &out {
        if let Some(b) = out
            .iter()
            .find(|b| *b != a && is_under(Path::new(b), Path::new(a)))
        {
            bail!(
                "--bin-dir {} is inside --bin-dir {}: give only one of them",
                q(b),
                q(a)
            );
        }
    }
    Ok(out)
}

/// Newest change in `tree` that a package install leaves (None: nothing to compare).
/// Directory mtimes of site-packages are not used: running Python writes __pycache__ there.
fn newest_change(tree: &Path, bin_dirs: &[String]) -> Option<std::time::SystemTime> {
    let mut paths: Vec<PathBuf> = vec![tree.to_path_buf(), tree.join("conda-meta").join("history")];
    paths.extend(bin_dirs.iter().map(|d| tree.join(d)));
    let pat = glob::Pattern::escape(&tree.display().to_string());
    for g in [
        "lib/python*/site-packages/*.dist-info",
        "lib/python*/site-packages/*.egg-info",
    ] {
        if let Ok(it) = glob::glob(&format!("{}/{}", pat, g)) {
            paths.extend(it.filter_map(|p| p.ok()));
        }
    }
    paths
        .iter()
        .filter_map(|p| fs::symlink_metadata(p).ok()?.modified().ok())
        .max()
}

/// `cvenv wrap-install NAME DIR --replace` for an env already wrapped from DIR.
fn replace_existing(env: &Env, meta: &Meta, tree: &Path) -> Result<()> {
    if is_stub(meta.replaced, tree)
        || crate::squash::state(tree) != crate::squash::MountState::NotMounted
    {
        bail!(
            "{} was already replaced by a stub of env '{}'",
            tree.display(),
            env.name
        );
    }
    let sqfs = env.art().join(INSTALL_SQFS);
    let squashed = fs::metadata(&sqfs)
        .and_then(|m| m.modified())
        .map_err(|_| {
            crate::util::hinted(
                format!(
                    "env '{}' has no squashed tree ({})",
                    env.name,
                    sqfs.display()
                ),
                format!("cvenv rebuild --env {}", env.name),
            )
        })?;
    if fs::read_dir(tree)
        .map(|mut d| d.next().is_none())
        .unwrap_or(true)
    {
        bail!("{} is empty: nothing left to replace", tree.display());
    }
    // the image must hold what is there now. (Not detected: changes made while it was being
    // squashed - the image's mtime is when mksquashfs finished.)
    if newest_change(tree, &meta.bin_dirs).is_some_and(|t| t > squashed) {
        crate::bail_hint!(
            format!(
                "update the image with `cvenv rebuild --env {}`, then use --replace again",
                env.name
            ),
            "{} changed after it was squashed",
            tree.display()
        );
    }
    let _lock = lock_file(
        &env.art().join(".build.lock"),
        false,
        &format!("env '{}'", env.name),
    )?;
    replace_with_stub(env, tree, &meta.bin_dirs)
}

/// `unsquashfs` from the same squashfs-tools as `mksquashfs`.
fn find_unsquashfs() -> Option<PathBuf> {
    if let Ok(mk) = find_mksquashfs() {
        if let Some(p) = mk.parent().map(|d| d.join("unsquashfs")) {
            if is_executable(&p) {
                return Some(p);
            }
        }
    }
    which("unsquashfs")
}

/// Check that `image` is a readable SquashFS image (its superblock), without FUSE.
fn verify_sqfs(image: &Path) -> Result<()> {
    let Some(un) = find_unsquashfs() else {
        info("unsquashfs not found; the squashed tree was not checked");
        return Ok(());
    };
    let out = Command::new(&un)
        .arg("-s")
        .arg(image)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", un.display()))?;
    if !out.status.success() {
        bail!(
            "the squashed tree {} is not readable: {}",
            image.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn install_image(
    env: &Env,
    tree: &Path,
    base: &str,
    bin_dirs: &[String],
    backend: Backend,
) -> Result<()> {
    let _lock = lock_file(
        &env.art().join(".build.lock"),
        false,
        &format!("env '{}'", env.name),
    )?;
    let t0 = Instant::now();
    let sif = env.art().join(crate::env::IMAGE_NAME);
    if backend == Backend::Apptainer {
        let (kind, _) = parse_base_image(base);
        let base_ref = if kind == "localimage" || base.contains("://") {
            base.to_string()
        } else {
            format!("docker://{}", base)
        };
        fetch_image(&base_ref, &sif, false)?;
    }
    let compression = squash(tree, &env.art().join(INSTALL_SQFS), backend)?;
    verify_sqfs(&env.art().join(INSTALL_SQFS))?;
    let exec_paths = list_host_bins(tree, bin_dirs);
    if exec_paths.is_empty() {
        warn_hint(
            "found no executables to expose",
            "use --bin-dir DIR (relative to the tree)",
        );
    }
    let bins: Vec<String> = exec_paths.keys().cloned().collect();
    let sqfs_size = fs::metadata(env.art().join(INSTALL_SQFS))?.len();
    let (size, files, apptainer, base) = if backend == Backend::Apptainer {
        (
            fs::metadata(&sif)?.len() + sqfs_size,
            2,
            find_apptainer()?.display().to_string(),
            base.to_string(),
        )
    } else {
        // switched from apptainer: the base image is not needed any more
        let _ = fs::remove_file(&sif);
        (
            sqfs_size,
            1,
            String::new(),
            "none (runs on the host OS)".to_string(),
        )
    };
    let meta = Meta {
        kind: Kind::WrapInstall,
        backend,
        name: env.name.clone(),
        manifest: env.manifest.clone(),
        pixi_env: env.pixi_env.clone(),
        built_at: now_iso(),
        build_seconds: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        base_image: base,
        source: Some(tree.display().to_string()),
        install_path: Some(tree.to_path_buf()),
        bin_dirs: bin_dirs.to_vec(),
        conda: tree.join("conda-meta").is_dir(),
        apptainer,
        cvenv_version: env!("CARGO_PKG_VERSION").into(),
        image_size: size,
        bins: bins.clone(),
        exec_paths,
        compression: Some(compression.name().into()),
        ..Default::default()
    };
    env.save_meta(&meta)?;
    let n = write_shims(env, &bins)?;
    crate::share::reapply(env);
    info(&format!(
        "wrapped {} as '{}' ({} in {} file{}, {} backend, {} commands exposed: {})",
        tree.display(),
        env.name,
        human_size(size),
        files,
        if files == 1 { "" } else { "s" },
        backend.label(),
        n,
        preview(&exposed(env, &bins))
    ));
    Ok(())
}

/// Move the original tree aside and leave a stub at its path whose bin dirs point to the
/// shims: old absolute paths (scripts, kernels, shebangs) keep working through cvenv.
fn replace_with_stub(env: &Env, tree: &Path, bin_dirs: &[String]) -> Result<()> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let backup = PathBuf::from(format!("{}.cvenv-orig-{}", tree.display(), stamp));
    fs::rename(tree, &backup).with_context(|| format!("moving {} aside", tree.display()))?;
    let res = (|| -> Result<()> {
        fs::create_dir_all(tree)?;
        if env.backend() == Backend::Squashfuse {
            // the stub is the mount point: enterable also under a strict umask
            crate::squash::make_enterable(tree, false);
        }
        write_atomic(
            &tree.join(STUB_MARKER),
            format!(
                "This directory is a stub: its content lives in {} (cvenv env '{}').\n",
                env.art().join(INSTALL_SQFS).display(),
                env.name
            )
            .as_bytes(),
            Some(0o644),
        )?;
        for d in bin_dirs {
            let link = tree.join(d);
            if let Some(parent) = link.parent() {
                fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(env.shim_dir(), &link)?;
        }
        Ok(())
    })();
    let restore = |what: &str, e: anyhow::Error| -> anyhow::Error {
        remove_tree(tree);
        let _ = fs::rename(&backup, tree);
        e.context(format!("{}; the original tree was restored", what))
    };
    if let Err(e) = res {
        return Err(restore("creating the stub failed", e));
    }
    // squashfuse: check the image really mounts at the tree before relying on it
    if env.backend() == Backend::Squashfuse {
        let fuse_here = Path::new("/dev/fuse").exists()
            && crate::squash::find_fusermount().is_some()
            && crate::squash::find_squashfuse().is_ok();
        if fuse_here {
            let check = (|| -> Result<()> {
                crate::squash::ensure_mounted(&env.image(), tree, false)?;
                for d in bin_dirs {
                    fs::read_dir(tree.join(d)).with_context(|| {
                        format!("{} is not readable from the image", tree.join(d).display())
                    })?;
                }
                Ok(())
            })();
            if let Err(e) = check {
                if !crate::squash::unmount(tree, false) {
                    crate::squash::unmount(tree, true);
                }
                if crate::squash::state(tree) != crate::squash::MountState::NotMounted {
                    // can't remove the stub under a mount: leave everything as it is
                    return Err(e.context(crate::util::Hinted {
                        msg: format!(
                            "the image did not work at {}, which could not be unmounted; the \
                             original tree is at {}",
                            tree.display(),
                            backup.display()
                        ),
                        hint: format!(
                            "restore it: fusermount3 -uz {t} && rm -rf {t} && mv {b} {t}",
                            t = q(&tree.display().to_string()),
                            b = q(&backup.display().to_string())
                        ),
                    }));
                }
                return Err(restore("the image did not work at the original path", e));
            }
            // leave the bare stub (the next command mounts again); if something already uses
            // the mount, it simply stays until it is idle
            crate::squash::unmount(tree, false);
        } else {
            warn_hint(
                "FUSE is not available here: the image was not tried at the original path",
                "run one of the env's commands on a node with FUSE before deleting the original",
            );
        }
    }
    if let Some(mut m) = env.meta() {
        m.replaced = true;
        write_json(&env.meta_path(), &m)?;
    }
    // a shared env's new stub directory gets the env's sharing too
    crate::share::reapply(env);
    info(&format!(
        "replaced {} with a stub; the original is at {}",
        tree.display(),
        backup.display()
    ));
    println!(
        "Check it works:  cvenv run --env {n} {cmd}\nThen free the quota:  rm -rf {b}",
        n = env.name,
        cmd = if env
            .meta()
            .map(|m| m.bins.iter().any(|b| b == "python"))
            .unwrap_or(false)
        {
            "python -c 'import sys; print(sys.prefix)'"
        } else {
            "<command>"
        },
        b = crate::util::q(&backup.display().to_string())
    );
    Ok(())
}

/// After `unregister --delete` of a wrap-install env: release its mount on the original
/// path (unless something still uses it) and say what is left there.
pub fn after_delete(install_path: &Path, backend: Backend) {
    if backend == Backend::Squashfuse
        && matches!(
            crate::squash::state(install_path),
            crate::squash::MountState::Mounted | crate::squash::MountState::Stale
        )
        // not lazy: a mount still in use (e.g. by a running job) stays until it is idle
        && !crate::squash::unmount(install_path, false)
    {
        info(&format!(
            "{} stays mounted while it is in use; it unmounts by itself when idle",
            install_path.display()
        ));
        return;
    }
    if !install_path.join(STUB_MARKER).exists() {
        return; // not replaced (or already gone): nothing left behind
    }
    let mut backups: Vec<PathBuf> = glob::glob(&format!(
        "{}.cvenv-orig-*",
        glob::Pattern::escape(&install_path.display().to_string())
    ))
    .map(|g| g.filter_map(|p| p.ok()).filter(|p| p.is_dir()).collect())
    .unwrap_or_default();
    backups.sort();
    let ip = q(&install_path.display().to_string());
    match backups.last() {
        Some(b) => warn_hint(
            &format!(
                "{} is a stub of the deleted env and no longer works",
                install_path.display()
            ),
            &format!(
                "restore the original: rm -rf {} && mv {} {}",
                ip,
                q(&b.display().to_string()),
                ip
            ),
        ),
        None => warn_hint(
            &format!(
                "{} is a stub of the deleted env; its original files were already deleted",
                install_path.display()
            ),
            &format!("remove it: rm -rf {}", ip),
        ),
    }
}

/// Envs replaced before `replaced` was recorded (cvenv <= 0.5.1): record it once the stub
/// is visible (not mounted over), so later checks don't depend on the mount state.
pub fn note_replaced(env: &Env) {
    if env.unregistered || env.kind != Kind::WrapInstall || !env.is_owner() {
        return;
    }
    let needs = |m: &crate::env::Meta| {
        !m.replaced
            && m.install_path
                .as_deref()
                .is_some_and(|ip| ip.join(STUB_MARKER).exists())
    };
    if !env.meta().is_some_and(|m| needs(&m)) {
        return;
    }
    // under the build lock, re-read: a build may be writing image.json right now
    let Ok(_lock) = crate::util::lock_file(&env.art().join(".build.lock"), false, &env.name) else {
        return;
    };
    if let Some(mut m) = env.meta().filter(|m| needs(m)) {
        m.replaced = true;
        let _ = write_json(&env.meta_path(), &m);
    }
}

/// Re-point a stub's bin dirs after the env directory moved.
pub fn relink_stub(env: &Env) {
    if let Some(meta) = env.meta() {
        if let Some(tree) = &meta.install_path {
            if is_stub(meta.replaced, tree) {
                for d in &meta.bin_dirs {
                    let link = tree.join(d);
                    if fs::symlink_metadata(&link)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
                    {
                        let _ = fs::remove_file(&link);
                        let _ = std::os::unix::fs::symlink(env.shim_dir(), &link);
                    }
                }
            }
        }
    }
}

/// `cvenv rebuild` for a wrap-install env: re-squash the tree (if it still exists).
pub fn refresh_install(env: &Env, backend: Option<Backend>) -> Result<()> {
    let meta = env
        .meta()
        .ok_or_else(|| anyhow::anyhow!("no metadata for env '{}'", env.name))?;
    let tree = meta
        .install_path
        .clone()
        .ok_or_else(|| anyhow::anyhow!("env '{}' has no recorded tree", env.name))?;
    // an empty directory is the mount point of a tree that was moved away: squashing it
    // would overwrite the image (the only copy) with an empty one
    let empty = fs::read_dir(&tree)
        .map(|mut d| d.next().is_none())
        .unwrap_or(false);
    let mounted = crate::squash::state(&tree) != crate::squash::MountState::NotMounted;
    if is_stub(meta.replaced, &tree) || mounted || empty || !tree.is_dir() {
        crate::bail_hint!(
            "the env keeps working; to change it, wrap a new tree with `cvenv wrap-install`",
            "nothing to re-squash: the tree of '{}' was replaced or moved away (its content is only in {} now)",
            env.name,
            env.art().join(INSTALL_SQFS).display()
        );
    }
    let backend = select_backend(Some(env), backend, Kind::WrapInstall)?;
    let base = if meta.backend == Backend::Apptainer {
        meta.base_image.clone()
    } else {
        crate::build::default_base_image()
    };
    info(&format!(
        "re-squashing {} for '{}'",
        tree.display(),
        env.name
    ));
    install_image(env, &tree, &base, &meta.bin_dirs, backend)?;
    env.write_env_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn bin_dir_validation() {
        assert_eq!(
            clean_bin_dirs(&s(&["bin/", "./bin", "lib/x/bin"])).unwrap(),
            s(&["bin", "lib/x/bin"])
        );
        for bad in [
            &["bin", "bin/sub"][..],
            &["../bin"],
            &["."],
            &["/abs/bin"],
            &[""],
        ] {
            assert!(clean_bin_dirs(&s(bad)).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn local_images_are_recorded_absolute() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            local_image_path("./x.sif"),
            cwd.join("x.sif").display().to_string()
        );
        assert_eq!(local_image_path("localimage:///img/x.sif"), "/img/x.sif");
        assert_eq!(
            stored_base_image("docker://ubuntu:24.04"),
            "docker://ubuntu:24.04"
        );
        assert_eq!(stored_base_image("ubuntu:24.04"), "ubuntu:24.04");
        // an explicit prefix stays too (a file not named *.sif is local only with it)
        assert_eq!(
            stored_base_image("localimage://./base.img"),
            format!("localimage://{}", cwd.join("base.img").display())
        );
        assert_eq!(
            parse_base_image(&stored_base_image("localimage://./base.img")).0,
            "localimage"
        );
        // the same base, with or without the prefix
        assert!(same_base_image(
            &stored_base_image("localimage://./base.sif"),
            &stored_base_image("./base.sif")
        ));
        assert!(!same_base_image("docker://ubuntu:24.04", "ubuntu:24.04"));
        // a directory, with or without the prefix (or a .sif name)
        let d = crate::test_support::TempDir::new("sandbox");
        let sif_dir = d.join("img.sif");
        fs::create_dir_all(&sif_dir).unwrap();
        assert_eq!(
            local_base_dir(&sif_dir.display().to_string()),
            Some(sif_dir.clone())
        );
        assert_eq!(
            local_base_dir(&format!("localimage://{}", sif_dir.display())),
            Some(sif_dir)
        );
        assert_eq!(local_base_dir("docker://ubuntu:24.04"), None);
        assert_eq!(
            stored_base_image("base.sif"),
            format!("localimage://{}", cwd.join("base.sif").display())
        );
    }

    #[test]
    fn check_replace_flags_allows_equivalent_and_refuses_mismatches() {
        let d = crate::test_support::TempDir::new("repflags");
        let real_env = d.join("real-env");
        fs::create_dir_all(&real_env).unwrap();
        std::os::unix::fs::symlink(&real_env, d.join("env-link")).unwrap();
        let env = Env::new(
            "old",
            &Record {
                path: real_env.clone(),
                manifest: real_env.join("cvenv.toml"),
                kind: Kind::WrapInstall,
                pixi_env: String::new(),
                created: None,
            },
        );
        let meta = Meta {
            backend: Backend::Apptainer,
            base_image: "localimage:///opt/base.sif".into(),
            bin_dirs: s(&["bin"]),
            ..Default::default()
        };
        // equivalent flags (including symlinked --path, unprefixed .sif, trailing slash on bin-dir)
        let ok_opts = InstallOpts {
            backend: Some(Backend::Apptainer),
            base_image: Some("/opt/base.sif".into()),
            bin_dirs: s(&["./bin/"]),
            replace: true,
        };
        check_replace_flags(
            &env,
            &meta,
            &ok_opts,
            Some(d.join("env-link").to_str().unwrap()),
        )
        .unwrap();

        // mismatched flags are all reported together with a hint
        let bad_opts = InstallOpts {
            backend: Some(Backend::Squashfuse),
            base_image: Some("docker://ubuntu:24.04".into()),
            bin_dirs: s(&["sbin"]),
            replace: true,
        };
        let err = check_replace_flags(&env, &meta, &bad_opts, Some("/other/env")).unwrap_err();
        let msg = format!("{:#}", err);
        assert!(err.downcast_ref::<crate::util::Hinted>().is_some());
        for flag in ["--backend", "--base-image", "--bin-dir", "--path"] {
            assert!(msg.contains(flag), "missing {flag} in: {msg}");
        }

        // squashfuse ignores --base-image
        let sq_meta = Meta {
            backend: Backend::Squashfuse,
            ..meta
        };
        let sq_opts = InstallOpts {
            backend: None,
            base_image: Some("docker://anything".into()),
            bin_dirs: vec![],
            replace: true,
        };
        check_replace_flags(&env, &sq_meta, &sq_opts, None).unwrap();
    }

    #[test]
    fn parse_container_scan_filters_system_dirs_and_honors_overrides() {
        let out = "/opt/conda/bin\tpython\n\
                   /usr/bin\tpython\n\
                   /usr/bin\tls\n\
                   /usr/bin\tpython3.12\n\
                   @\tcustom\t/usr/bin/custom\n";
        let def = parse_container_scan(out, true);
        // first dir wins for python; ls in /usr/bin is excluded; python3.12 matches SYSTEM_ALLOW;
        // explicit @ override is included
        assert_eq!(
            def.get("python").map(String::as_str),
            Some("/opt/conda/bin/python")
        );
        assert!(!def.contains_key("ls"));
        assert_eq!(
            def.get("python3.12").map(String::as_str),
            Some("/usr/bin/python3.12")
        );
        assert_eq!(
            def.get("custom").map(String::as_str),
            Some("/usr/bin/custom")
        );

        // explicit --bin-dir exposes everything in /usr/bin too
        let explicit = parse_container_scan("/usr/bin\tls\n", false);
        assert_eq!(explicit.get("ls").map(String::as_str), Some("/usr/bin/ls"));
    }

    #[test]
    fn newest_change_handles_glob_metacharacters_and_list_host_bins_precedence() {
        use std::os::unix::fs::PermissionsExt;
        let d = crate::test_support::TempDir::new("wrap-tree");
        let tree = d.join("env [1]");
        fs::create_dir_all(tree.join("bin")).unwrap();
        fs::create_dir_all(tree.join("alt")).unwrap();
        fs::create_dir_all(tree.join("lib/python3.12/site-packages/pkg-1.0.dist-info")).unwrap();
        fs::write(tree.join("bin/tool"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(tree.join("bin/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tree.join("bin/readme"), "not exec").unwrap();
        fs::write(tree.join("alt/tool"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(tree.join("alt/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/no/such", tree.join("alt/dangling")).unwrap();

        assert!(newest_change(&tree, &s(&["bin"])).is_some());
        let bins = list_host_bins(&tree, &s(&["bin", "alt"]));
        // first bin_dir wins for `tool`, non-exec skipped, dangling symlink included
        assert_eq!(
            bins.get("tool").map(String::as_str),
            Some(tree.join("bin/tool").to_str().unwrap())
        );
        assert!(!bins.contains_key("readme"));
        assert!(bins.contains_key("dangling"));
    }
}
