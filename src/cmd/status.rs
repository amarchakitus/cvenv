//! `cvenv envs` and `cvenv info`: collected into serializable structs, printed as a table /
//! key-value text, or as JSON with `--json` (stable field names, sizes in bytes).

use crate::env::{load_registry, resolve_env_in, staleness, Backend, Env, Kind, SHIM_LINK};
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

fn env_row(name: &str, e: &Env, reg: &crate::env::Registry) -> Result<EnvRow> {
    let (status, job) = if let Some((job, state)) = build::slurm_build_state(e) {
        (
            if state == "PENDING" {
                "queued"
            } else {
                "building"
            },
            Some(job),
        )
    } else if build::build_lock_held(e) {
        // (squeue was asked above already)
        ("building", None)
    } else if e.is_pixi() && !e.manifest.is_file() {
        ("manifest-missing", None)
    } else if !e.built() {
        ("not-built", None)
    } else {
        let s = staleness(e, Some(reg))?;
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
    Ok(EnvRow {
        name: name.to_string(),
        active: e.is_active(),
        kind: e.kind.label(),
        backend: e.built().then(|| e.backend().label()),
        status,
        job,
        size: image_size(e),
        path: e.path.clone(),
        manifest: e.manifest.clone(),
    })
}

pub(crate) fn cmd_envs(json: bool) -> Result<()> {
    let reg = load_registry()?;
    let rows: Vec<EnvRow> = reg
        .envs
        .iter()
        .map(|(n, rec)| env_row(n, &Env::new(n, rec), &reg))
        .collect::<Result<_>>()?;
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
    /// text for `cvenv info` ("mounted", "stale mount", ...)
    #[serde(skip)]
    label: Option<&'static str>,
}

/// A companion env (see `companion.rs`).
#[derive(Serialize)]
struct CompanionInfo {
    pixi_env: String,
    /// the env serving it (its own name unless a separately registered env serves)
    env: String,
    path: PathBuf,
    built: bool,
    up_to_date: bool,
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
    /// the images of the other pixi environments its tasks run in
    companions: Vec<CompanionInfo>,
    /// a companion env: the env it belongs to
    companion_of: Option<String>,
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
    /// how the image was compressed (gzip, zstd, lz4); None: not recorded (gzip, before
    /// cvenv 0.9.5) or not cvenv's (a wrapped image)
    compression: Option<String>,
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
    /// a build is running (locally, or as a Slurm job)
    building: bool,
    /// the Slurm job building it, while queued or running
    job: Option<String>,
    /// text for `cvenv info`: Slurm state of `job`; why squashfuse auto-unmount doesn't work
    #[serde(skip)]
    job_state: Option<String>,
    #[serde(skip)]
    timeout_problem: Option<String>,
    #[serde(skip)]
    planned_squashfuse: bool,
}

/// The backend an unbuilt env's next build would most likely use, without the warnings
/// `select_backend` prints (only used to avoid showing Apptainer details for squashfuse).
fn planned_backend(e: &Env) -> Backend {
    if e.kind == Kind::Wrap {
        return Backend::Apptainer;
    }
    if let Some(b) = config::backend().ok().flatten() {
        return b;
    }
    if Backend::Apptainer.locate_tool().is_some() {
        Backend::Apptainer
    } else {
        Backend::Squashfuse
    }
}

fn mount_state_key(s: squash::MountState) -> &'static str {
    match s {
        squash::MountState::NotMounted => "not-mounted",
        squash::MountState::Mounted => "mounted",
        squash::MountState::Stale => "stale",
        squash::MountState::Foreign => "foreign",
    }
}

fn collect_info(e: &Env, reg: &crate::env::Registry) -> Result<Info> {
    let meta = e.meta();
    let built = e.built();
    let squashfuse = built && e.backend() == Backend::Squashfuse;
    let planned_squashfuse = !built && planned_backend(e) == Backend::Squashfuse;
    // each of these runs a command or touches the mount: once
    let (job, job_state) = match build::slurm_build_state(e) {
        Some((j, s)) => (Some(j), Some(s)),
        None => (None, None),
    };
    let building = job.is_some() || build::build_lock_held(e);
    let sq = squashfuse
        .then(|| Backend::Squashfuse.require_tool().ok())
        .flatten();
    let timeout_problem = sq.as_deref().and_then(squash::timeout_problem);
    let mount = squashfuse.then(|| match squash::mount_point(e) {
        Ok(Some(mp)) => {
            let st = squash::state(&mp);
            // mounted in this user's private namespace (invisible from here, or over another
            // user's or a stale shared mount, which is what's seen from here)
            let private = st != squash::MountState::Mounted
                && crate::privns::holder_mounts().contains(&squash::canon(&mp));
            MountInfo {
                state: Some(if private {
                    "private"
                } else {
                    mount_state_key(st)
                }),
                label: Some(if private {
                    "mounted in your private namespace"
                } else {
                    st.label()
                }),
                path: Some(mp),
                error: None,
            }
        }
        Ok(None) => MountInfo {
            path: None,
            state: None,
            error: None,
            label: None,
        },
        Err(err) => MountInfo {
            path: None,
            state: None,
            error: Some(format!("{:#}", err)),
            label: None,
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
    let s = staleness(e, Some(reg))?;
    Ok(Info {
        name: e.name.clone(),
        kind: e.kind.label(),
        path: e.path.clone(),
        active: e.is_active(),
        registered: !e.unregistered,
        manifest: e.manifest.clone(),
        pixi_env: e.is_pixi().then(|| e.pixi_env.clone()),
        companions: companions(e, reg),
        companion_of: e.companion_of.as_ref().map(|c| c.name.clone()),
        source: meta.as_ref().and_then(|m| m.source.clone()),
        linked: meta.as_ref().is_some_and(|m| m.link),
        install_path: meta.as_ref().and_then(|m| m.install_path.clone()),
        conda: meta.as_ref().is_some_and(|m| m.conda),
        built,
        backend: built.then(|| e.backend().label()),
        image: e.image(),
        image_size: image_size(e),
        compression: built
            .then(|| meta.as_ref().and_then(|m| m.compression.clone()))
            .flatten(),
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
        // unknown (None) without a squashfuse
        auto_unmount: sq.as_ref().map(|_| timeout_problem.is_none()),
        squashfuse: sq,
        host_valid_paths: (built && !squashfuse)
            .then(|| e.art().join(runtime::LAYER_DIR).is_dir() || e.kind == Kind::WrapInstall),
        commands,
        shim_dir: e.shim_dir(),
        gpu_flags: (!squashfuse).then(|| gpu_flags(e)),
        up_to_date: s.reasons.is_empty(),
        issues: s.reasons,
        building,
        job,
        job_state,
        timeout_problem,
        planned_squashfuse,
    })
}

fn companions(e: &Env, reg: &crate::env::Registry) -> Vec<CompanionInfo> {
    if !e.is_pixi() || e.companion_of.is_some() {
        return vec![];
    }
    let mut envs = crate::companion::required_envs(e);
    envs.extend(
        crate::companion::existing(e)
            .into_iter()
            .map(|c| c.pixi_env),
    );
    envs.iter()
        .map(|pe| {
            let c = crate::companion::companion_in(e, pe, reg);
            let s = crate::env::image_staleness(&c);
            CompanionInfo {
                pixi_env: pe.clone(),
                env: c.name.clone(),
                path: c.path.clone(),
                built: !s.not_built,
                up_to_date: s.reasons.is_empty(),
            }
        })
        .collect()
}

pub(crate) fn cmd_info(name: Option<&str>, json: bool) -> Result<()> {
    let reg = load_registry()?;
    let e = resolve_env_in(name, crate::env::Fallback::DirectoryOrActive, &reg)?;
    wrap::note_replaced(&e);
    let i = collect_info(&e, &reg)?;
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
        if let Some(p) = &i.companion_of {
            println!("companion of: {}  (rebuilt with it)", p);
        }
        for c in &i.companions {
            println!(
                "tasks also run in: pixi env {} ({}): {}",
                c.pixi_env,
                if !c.built {
                    "not built"
                } else if c.up_to_date {
                    "up to date"
                } else {
                    "out of date"
                },
                c.path.display()
            );
        }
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
    if i.built || !i.planned_squashfuse {
        println!(
            "image       : {}{}",
            i.image.display(),
            if i.built { "" } else { "  (not built)" }
        );
    } else {
        println!("image       : (not built)");
    }
    if i.built {
        println!(
            "image size  : {}{}",
            i.image_size.map(human_size).unwrap_or_else(|| "?".into()),
            i.compression
                .as_deref()
                .map(|c| format!(" ({})", c))
                .unwrap_or_default()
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
                    m.label.unwrap_or("?")
                ),
                (None, Some(err)) => println!("mount point : {}", err),
                (None, None) => {
                    println!("mount point : none (the original tree is still in place)")
                }
            }
            if let Some(problem) = &i.timeout_problem {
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
        // (`--json` keeps the Apptainer flags, as before)
        _ if !i.built && i.planned_squashfuse => {}
        None if !i.built => {}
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
    let status = match (&i.job, i.job_state.as_deref()) {
        (Some(j), Some("PENDING")) => format!("queued (job {})", j),
        (Some(j), _) => format!("building (job {})", j),
        (None, _) if i.building => "building".to_string(),
        _ if i.up_to_date => "up to date".to_string(),
        _ => "needs attention".to_string(),
    };
    println!("status      : {}", status);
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

    #[test]
    fn info_json_fields_are_stable() {
        // v0.6.1's fields, plus `building`, `job` and the companions; the text-only fields
        // never appear
        let i = Info {
            name: "a".into(),
            kind: "pixi",
            path: "/e/a".into(),
            active: false,
            registered: true,
            manifest: "/e/a/pixi.toml".into(),
            pixi_env: Some("default".into()),
            companions: vec![CompanionInfo {
                pixi_env: "ci".into(),
                env: "a.ci".into(),
                path: "/e/a/.cvenv/companions/ci".into(),
                built: true,
                up_to_date: true,
            }],
            companion_of: None,
            source: None,
            linked: false,
            install_path: None,
            conda: false,
            built: false,
            backend: None,
            image: "/e/a/.cvenv/image.sif".into(),
            image_size: None,
            compression: None,
            built_at: None,
            build_seconds: None,
            base_image: None,
            mount: Some(MountInfo {
                path: Some("/mnt/a".into()),
                state: Some("mounted"),
                error: None,
                label: Some("mounted"),
            }),
            squashfuse: None,
            auto_unmount: None,
            host_valid_paths: None,
            commands: None,
            shim_dir: "/e/a/.cvenv/bin".into(),
            gpu_flags: None,
            up_to_date: false,
            issues: vec![],
            building: false,
            job: None,
            job_state: Some("RUNNING".into()),
            timeout_problem: Some("x".into()),
            planned_squashfuse: true,
        };
        let v: serde_json::Value = serde_json::to_value(&i).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "active",
                "auto_unmount",
                "backend",
                "base_image",
                "build_seconds",
                "building",
                "built",
                "built_at",
                "commands",
                "companion_of",
                "companions",
                "compression",
                "conda",
                "gpu_flags",
                "host_valid_paths",
                "image",
                "image_size",
                "install_path",
                "issues",
                "job",
                "kind",
                "linked",
                "manifest",
                "mount",
                "name",
                "path",
                "pixi_env",
                "registered",
                "shim_dir",
                "source",
                "squashfuse",
                "up_to_date"
            ]
        );
        // nested object keys are stable too (and MountInfo.label is skipped)
        let mut mount_keys: Vec<&str> = v["mount"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        mount_keys.sort();
        assert_eq!(mount_keys, ["error", "path", "state"]);
        let mut comp_keys: Vec<&str> = v["companions"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        comp_keys.sort();
        assert_eq!(
            comp_keys,
            ["built", "env", "path", "pixi_env", "up_to_date"]
        );
    }
}
