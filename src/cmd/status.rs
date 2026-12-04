//! `cvenv envs` and `cvenv info`: collected into serializable structs, printed as a table /
//! key-value text, or as JSON with `--json` (stable field names, sizes in bytes).

use crate::env::{load_registry, resolve_env, staleness, Backend, Env, Kind, SHIM_LINK};
use crate::runtime::gpu_flags;
use crate::util::human_size;
use crate::{build, config, runtime, squash, wrap};
use anyhow::Result;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;

/// One line of `cvenv envs`.
#[derive(Serialize)]
struct EnvRow {
    name: String,
    active: bool,
    kind: &'static str,
    /// None until built
    backend: Option<&'static str>,
    /// ok | stale | moved | not-built | manifest-missing | building | queued
    status: &'static str,
    /// Slurm job id while `status` is building / queued by Slurm
    job: Option<String>,
    /// bytes (image.sif + install.sqfs for Apptainer wrap-install envs)
    size: Option<u64>,
    path: PathBuf,
    manifest: PathBuf,
}

/// The size of a built env's image file(s); None if not built or unreadable.
fn image_size(e: &Env) -> Option<u64> {
    if !e.built() {
        return None;
    }
    match (e.kind, e.meta()) {
        (Kind::WrapInstall, Some(m)) => Some(m.image_size),
        _ => fs::metadata(e.image()).ok().map(|m| m.len()),
    }
}

fn env_row(name: &str, e: &Env) -> EnvRow {
    let (status, job) = if let Some((job, state)) = build::slurm_build_state(e) {
        (
            if state == "PENDING" {
                "queued"
            } else {
                "building"
            },
            Some(job),
        )
    } else if build::is_building(e) {
        ("building", None)
    } else if e.is_pixi() && !e.manifest.is_file() {
        ("manifest-missing", None)
    } else if !e.built() {
        ("not-built", None)
    } else {
        let s = staleness(e);
        (
            if s.changed {
                "stale"
            } else if s.moved {
                "moved"
            } else {
                "ok"
            },
            None,
        )
    };
    EnvRow {
        name: name.to_string(),
        active: e.is_active(),
        kind: e.kind.label(),
        backend: e.built().then(|| e.backend().label()),
        status,
        job,
        size: image_size(e),
        path: e.path.clone(),
        manifest: e.manifest.clone(),
    }
}

pub(crate) fn cmd_envs(json: bool) -> Result<()> {
    let reg = load_registry();
    let rows: Vec<EnvRow> = reg
        .envs
        .iter()
        .map(|(n, rec)| env_row(n, &Env::new(n, rec)))
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!(
            "no envs registered (create one with `cvenv init NAME`). store: {}",
            config::store_dir().display()
        );
        return Ok(());
    }
    let status = |r: &EnvRow| {
        let s = r.status.replace('-', " ");
        match &r.job {
            Some(j) => format!("{} (job {})", s, j),
            None => s,
        }
    };
    let w1 = rows.iter().map(|r| r.name.len()).max().unwrap_or(4).max(4);
    let w4 = rows
        .iter()
        .map(|r| status(r).len())
        .max()
        .unwrap_or(6)
        .max(6);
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
    for r in &rows {
        let size = match (r.backend, r.size) {
            (None, _) => "-".to_string(),
            (Some(_), Some(n)) => human_size(n),
            (Some(_), None) => "?".to_string(),
        };
        println!(
            "{} {:<w1$}  {:<12}  {:<10}  {:<w4$}  {:>7}  {}",
            if r.active { "*" } else { " " },
            r.name,
            r.kind,
            r.backend.unwrap_or("-"),
            status(r),
            size,
            r.path.display(),
            w1 = w1,
            w4 = w4
        );
    }
    Ok(())
}

/// Where a squashfuse env is mounted, and its state on this node.
#[derive(Serialize)]
struct MountInfo {
    /// None: a wrap-install env whose original tree is still in place (no mount needed)
    path: Option<PathBuf>,
    /// not-mounted | mounted | stale | foreign; None if `path` is None or unknown
    state: Option<&'static str>,
    /// why the mount point is unknown
    error: Option<String>,
}

/// Everything `cvenv info` shows.
#[derive(Serialize)]
struct Info {
    name: String,
    kind: &'static str,
    path: PathBuf,
    active: bool,
    registered: bool,
    /// pixi.toml / pyproject.toml, or cvenv.toml for wrapped envs
    manifest: PathBuf,
    pixi_env: Option<String>,
    /// wrap: the image it came from; wrap-install: the wrapped directory
    source: Option<String>,
    linked: bool,
    /// wrap-install: where the squashed tree is mounted (its original path)
    install_path: Option<PathBuf>,
    conda: bool,
    built: bool,
    backend: Option<&'static str>,
    image: PathBuf,
    /// bytes
    image_size: Option<u64>,
    built_at: Option<String>,
    build_seconds: Option<f64>,
    /// apptainer only
    base_image: Option<String>,
    /// squashfuse only
    mount: Option<MountInfo>,
    /// squashfuse only: the squashfuse executable (None: not found)
    squashfuse: Option<PathBuf>,
    /// squashfuse only: idle mounts unmount by themselves (None: squashfuse not found)
    auto_unmount: Option<bool>,
    /// apptainer only: sys.executable etc. are valid on the host too
    host_valid_paths: Option<bool>,
    /// shimmed commands
    commands: Option<usize>,
    shim_dir: PathBuf,
    /// apptainer only: GPU flags on this node
    gpu_flags: Option<Vec<String>>,
    up_to_date: bool,
    issues: Vec<String>,
}

fn mount_state_key(s: squash::MountState) -> &'static str {
    match s {
        squash::MountState::NotMounted => "not-mounted",
        squash::MountState::Mounted => "mounted",
        squash::MountState::Stale => "stale",
        squash::MountState::Foreign => "foreign",
    }
}

fn collect_info(e: &Env) -> Info {
    let meta = e.meta();
    let built = e.built();
    let squashfuse = built && e.backend() == Backend::Squashfuse;
    let mount = squashfuse.then(|| match squash::mount_point(e) {
        Ok(Some(mp)) => MountInfo {
            state: Some(mount_state_key(squash::state(&mp))),
            path: Some(mp),
            error: None,
        },
        Ok(None) => MountInfo {
            path: None,
            state: None,
            error: None,
        },
        Err(err) => MountInfo {
            path: None,
            state: None,
            error: Some(format!("{:#}", err)),
        },
    });
    let commands = built.then(|| {
        fs::read_dir(e.shim_dir())
            .map(|rd| {
                rd.filter_map(|x| x.ok())
                    .filter(|x| x.file_name() != SHIM_LINK)
                    .count()
            })
            .unwrap_or(0)
    });
    let s = staleness(e);
    Info {
        name: e.name.clone(),
        kind: e.kind.label(),
        path: e.path.clone(),
        active: e.is_active(),
        registered: !e.unregistered,
        manifest: e.manifest.clone(),
        pixi_env: e.is_pixi().then(|| e.pixi_env.clone()),
        source: meta.as_ref().and_then(|m| m.source.clone()),
        linked: meta.as_ref().is_some_and(|m| m.link),
        install_path: meta.as_ref().and_then(|m| m.install_path.clone()),
        conda: meta.as_ref().is_some_and(|m| m.conda),
        built,
        backend: built.then(|| e.backend().label()),
        image: e.image(),
        image_size: image_size(e),
        built_at: built
            .then(|| meta.as_ref().map(|m| m.built_at.clone()))
            .flatten(),
        build_seconds: built
            .then(|| meta.as_ref().map(|m| m.build_seconds))
            .flatten(),
        // squashfuse images have none (they run on the host OS)
        base_image: (built && !squashfuse)
            .then(|| meta.as_ref().map(|m| m.base_image.clone()))
            .flatten(),
        mount,
        squashfuse: squashfuse.then(|| squash::find_squashfuse().ok()).flatten(),
        // unknown (None) without a squashfuse
        auto_unmount: squashfuse
            .then(|| {
                squash::find_squashfuse()
                    .ok()
                    .map(|_| squash::timeout_problem().is_none())
            })
            .flatten(),
        host_valid_paths: (built && !squashfuse)
            .then(|| e.art().join(runtime::LAYER_DIR).is_dir() || e.kind == Kind::WrapInstall),
        commands,
        shim_dir: e.shim_dir(),
        gpu_flags: (!squashfuse).then(|| gpu_flags(e)),
        up_to_date: s.reasons.is_empty(),
        issues: s.reasons,
    }
}

pub(crate) fn cmd_info(name: Option<&str>, json: bool) -> Result<()> {
    let e = resolve_env(name, true, true)?;
    wrap::note_replaced(&e);
    let i = collect_info(&e);
    if json {
        println!("{}", serde_json::to_string_pretty(&i)?);
        return Ok(());
    }
    println!(
        "env         : {}{}{}",
        i.name,
        if i.active { "  (active)" } else { "" },
        if i.registered {
            ""
        } else {
            "  (not in your registry)"
        }
    );
    println!("kind        : {}", i.kind);
    println!("path        : {}", i.path.display());
    if let Some(pe) = &i.pixi_env {
        println!("manifest    : {}", i.manifest.display());
        println!("pixi env    : {}", pe);
    } else {
        println!("settings    : {}", i.manifest.display());
        if let Some(src) = &i.source {
            println!(
                "source      : {}{}",
                src,
                if i.linked { "  (linked)" } else { "" }
            );
        }
        if let Some(ip) = &i.install_path {
            println!(
                "mounted at  : {}{}",
                ip.display(),
                if i.conda { "  (conda env)" } else { "" }
            );
        }
    }
    if let Some(b) = i.backend {
        println!("backend     : {}", b);
    }
    println!(
        "image       : {}{}",
        i.image.display(),
        if i.built { "" } else { "  (not built)" }
    );
    if i.built {
        println!(
            "image size  : {}",
            i.image_size.map(human_size).unwrap_or_else(|| "?".into())
        );
        if let (Some(at), Some(secs)) = (&i.built_at, i.build_seconds) {
            println!("built at    : {} ({}s)", at, secs);
        }
        match (&i.base_image, &i.mount) {
            (Some(b), _) => println!("base image  : {}", b),
            (None, Some(_)) => println!("base image  : none (runs on the host OS)"),
            (None, None) => {}
        }
        if let Some(m) = &i.mount {
            match (&m.path, &m.error) {
                (Some(p), _) => println!(
                    "mount point : {}  ({} on this node)",
                    p.display(),
                    squash::state(p).label()
                ),
                (None, Some(err)) => println!("mount point : {}", err),
                (None, None) => {
                    println!("mount point : none (the original tree is still in place)")
                }
            }
            if let Some(problem) = squash::timeout_problem() {
                println!("auto-unmount: no - {}", problem);
            }
            match &i.squashfuse {
                Some(p) => println!("squashfuse  : {}", p.display()),
                None => println!(
                    "squashfuse  : not found; the env can't run here (`cvenv config set squashfuse PATH`)"
                ),
            }
            println!("host paths  : real paths under the mount point");
        }
        if let Some(hv) = i.host_valid_paths {
            println!(
                "host paths  : {}",
                if hv {
                    "valid (sys.executable etc. exist on the host)"
                } else {
                    "image-internal (rebuild to enable host-valid paths)"
                }
            );
        }
        if let Some(n) = i.commands {
            println!("commands    : {} shimmed in {}", n, i.shim_dir.display());
        }
    }
    match &i.gpu_flags {
        None => println!("gpu         : host GPUs and drivers are used directly"),
        Some(gf) => println!(
            "gpu flags   : {}",
            if gf.is_empty() {
                "(none on this node)".to_string()
            } else {
                gf.join(" ")
            }
        ),
    }
    println!(
        "status      : {}",
        if i.up_to_date {
            "up to date"
        } else {
            "needs attention"
        }
    );
    for r in &i.issues {
        println!("              - {}", r);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_field_names_are_stable() {
        let row = EnvRow {
            name: "a".into(),
            active: false,
            kind: "pixi",
            backend: None,
            status: "not-built",
            job: None,
            size: None,
            path: "/e/a".into(),
            manifest: "/e/a/pixi.toml".into(),
        };
        let v: serde_json::Value = serde_json::to_value(&row).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            ["active", "backend", "job", "kind", "manifest", "name", "path", "size", "status"]
        );
        assert!(v["backend"].is_null() && v["size"].is_null());
    }
}
