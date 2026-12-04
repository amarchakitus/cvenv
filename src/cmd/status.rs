//! `cvenv envs` and `cvenv info`.

use crate::env::{load_registry, resolve_env, staleness, Backend, Env, Kind, SHIM_LINK};
use crate::runtime::gpu_flags;
use crate::util::human_size;
use crate::{build, config, runtime, squash, wrap};
use anyhow::Result;
use std::fs;

pub(crate) fn cmd_envs() -> Result<()> {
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

pub(crate) fn cmd_info(name: Option<&str>) -> Result<()> {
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
