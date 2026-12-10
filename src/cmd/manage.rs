//! Managing env directories: `move`, `unregister`, `register`, `share`.

use crate::env::{load_registry, resolve_env, update_registry, valid_name, Backend, Env, Kind};
use crate::util::{expand, info, is_under, now_iso, remove_tree, stdin_is_tty, warn};
use crate::{build, config, env, runtime, share, squash, util, wrap};
use anyhow::{bail, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// Refuse to touch the files of an env that isn't this user's, or that is being built.
pub(crate) fn require_own_idle(e: &Env, verb: &str) -> Result<()> {
    if e.unregistered {
        crate::bail_hint!(
            format!("register it first, or ask its owner to {} it", verb),
            "{} is not in your registry",
            e.path.display()
        );
    }
    if !e.is_owner() {
        crate::bail_hint!(
            format!("only its owner can {} it", verb),
            "env '{}' belongs to another user",
            e.name
        );
    }
    if build::is_building(e) {
        bail!(
            "env '{}' is being built; {} it once the build has finished",
            e.name,
            verb
        );
    }
    Ok(())
}

pub(crate) fn cmd_move(name: &str, dest_arg: &str) -> Result<()> {
    let e = resolve_env(Some(name), false, false)?;
    // NAME may be a path: the registry knows the env by its name
    let name = e.name.clone();
    let name = name.as_str();
    require_own_idle(&e, "move")?;
    wrap::note_replaced(&e);
    // a wrap-install tree mounted here hides its stub: release the mount first, or the stub
    // could not be re-pointed and would break once the mount goes away
    if e.kind == Kind::WrapInstall && e.backend() == Backend::Squashfuse {
        if let Some(ip) = e.meta().and_then(|m| m.install_path) {
            match squash::state(&ip) {
                squash::MountState::NotMounted => {}
                squash::MountState::Foreign => crate::bail_hint!(
                    "move the env once that mount is gone",
                    "{} is mounted by another user on this node",
                    ip.display()
                ),
                _ => {
                    if !squash::unmount(&ip, false)
                        || squash::state(&ip) != squash::MountState::NotMounted
                    {
                        crate::bail_hint!(
                            "move the env once it is idle; it unmounts itself after `mount-timeout` seconds",
                            "{} is mounted and in use",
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
    if is_under(&util::canonical(&dest), &util::canonical(&e.path)) {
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
    // never pulls a mounted directory away from a running job. The real directory: the
    // registered path may be a link to it.
    let old_real = util::canonical(&e.path);
    // where the manifest lands, from real paths: the registered path and manifest may reach
    // the env through different links
    let manifest_rel = e
        .real_manifest()
        .strip_prefix(&old_real)
        .ok()
        .map(Path::to_path_buf);
    // before the move: CVENV_ACTIVE_DIR names the old place
    let was_active = e.is_active();
    move_dir(&old_real, &dest)?;
    drop_link(&e.path);
    let mut new_rec = None;
    update_registry(|r| {
        let rec = r
            .envs
            .get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("env vanished from the registry"))?;
        rec.path = dest.clone();
        if let Some(rel) = &manifest_rel {
            rec.manifest = dest.join(rel);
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
    // a copy to another filesystem may not keep the group of a shared env
    share::reapply(&moved);
    info(&format!("moved '{}' to {}", name, dest.display()));
    if e.is_pixi() && e.manifest_inside() && moved.built() {
        let has_tasks =
            !env::tasks_for(&moved, &moved.pixi_env, super::init::host_platform()).is_empty();
        if has_tasks {
            // pixi finds the installed env by the manifest's path: no task runs until then
            info("rebuilding: pixi tasks find the env by its manifest's path");
            if let Err(err) = build::rebuild(&moved, &build::RebuildOpts::default()) {
                warn(&format!(
                    "the rebuild failed ({:#}); pixi tasks need `cvenv rebuild --env {}`",
                    err, name
                ));
            }
        } else {
            match moved.meta() {
                Some(m) => {
                    // (a harmless move is recorded: commands don't check it again)
                    let what =
                        env::moved_from(&moved, &m).and_then(|_| env::move_breaks(&moved, &m));
                    if let Some(what) = what {
                        info(&format!(
                            "{} need `cvenv rebuild --env {}`",
                            what.what(),
                            name
                        ));
                    }
                }
                None => info(&format!(
                    "its build metadata is missing: `cvenv rebuild --env {}`",
                    name
                )),
            }
        }
    }
    if was_active {
        info(&format!(
            "other shells where it is active need `cvenv activate {}` again",
            name
        ));
    }
    Ok(())
}

/// `p` was registered as a link to an env that has been moved or deleted: remove the link,
/// which would dangle.
fn drop_link(p: &Path) {
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
        && !p.exists()
        && fs::remove_file(p).is_ok()
    {
        info(&format!("removed the link {} to it", p.display()));
    }
}

/// rename(2), falling back to copy + delete across filesystems. The copy keeps no ACLs:
/// `cp -a` fails on filesystems without them.
pub(crate) fn move_dir(src: &Path, dst: &Path) -> Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => return Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
        Err(e) => bail!(
            "moving {} to {} failed: {}",
            src.display(),
            dst.display(),
            e
        ),
    }
    info(&format!(
        "{} is on another filesystem: copying it, then deleting the original",
        dst.display()
    ));
    if let Err(err) = util::copy_tree(src, dst) {
        remove_tree(dst);
        // (context, not a new error: a hint in `err` stays)
        return Err(err.context(format!(
            "copying {} to {} failed",
            src.display(),
            dst.display()
        )));
    }
    remove_tree(src);
    Ok(())
}

pub(crate) fn cmd_unregister(name: &str, delete: bool, yes: bool) -> Result<()> {
    let e = resolve_env(Some(name), false, false)?;
    // NAME may be a path: the registry knows the env by its name
    let name = e.name.as_str();
    if delete {
        if e.unregistered {
            crate::bail_hint!(
                "select it by its registered name, or `cvenv register PATH` it first",
                "{} is not in your registry",
                e.path.display()
            );
        }
        if !e.is_owner() {
            crate::bail_hint!(
                format!(
                    "`cvenv unregister {}` (without --delete) forgets it and deletes nothing",
                    e.selector()
                ),
                "only the owner of env '{}' can delete its files",
                name
            );
        }
        require_own_idle(&e, "delete")?;
    } else if e.unregistered {
        bail!("{} is not in your registry", e.path.display());
    } else if e.is_owner() && build::is_building(&e) {
        // the build (or a queued Slurm job) looks the env up in this registry
        bail!(
            "env '{}' is being built; unregister it once the build has finished",
            name
        );
    }
    let install_path = e.meta().and_then(|m| m.install_path);
    let backend = e.backend();
    if delete {
        // the real directories: the registered path (and the manifest, maybe through
        // another link) may lead to the env through links
        let real_path = util::canonical(&e.path);
        let manifest_inside = is_under(&e.real_manifest(), &real_path);
        let targets: Vec<PathBuf> = if manifest_inside {
            vec![real_path.clone()]
        } else {
            vec![util::canonical(&e.art())]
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
        crate::companion::retire(&e);
        squash::retire_image(e.meta().as_ref());
        for t in targets {
            if t.exists() {
                remove_tree(&t);
                if t.exists() {
                    bail!(
                        "could not delete all of {} (permissions?); the env stays registered",
                        t.display()
                    );
                }
                info(&format!("deleted {}", t.display()));
            }
        }
        // external manifest: drop the (now empty) artifacts directory too
        if !manifest_inside {
            let _ = fs::remove_dir(&real_path);
        }
        drop_link(&e.path);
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

pub(crate) fn cmd_register(path: &str, name: Option<&str>) -> Result<()> {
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
    // a copied env: check its move now, once, rather than on its first commands
    if let Some(m) = e.meta().filter(|m| env::moved_from(&e, m).is_some()) {
        let _ = env::move_breaks(&e, &m);
    }
    if !util::is_writable(&e.art()) {
        info("the env is read-only for you: you can use it, its owner rebuilds it");
    }
    Ok(())
}

pub(crate) fn cmd_share(
    sel: &str,
    world: bool,
    group: Option<&str>,
    writable: bool,
    private: bool,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let e = resolve_env(Some(sel), false, false)?;
    if e.unregistered || !e.is_owner() {
        bail!(
            "env '{}' belongs to another user (or isn't registered); only its owner can share it",
            e.name
        );
    }
    if private {
        share::make_private(&e)?;
        return crate::companion::share(&e, None);
    }
    let who = if world { "everyone" } else { "your group" };
    let spec = env::ShareSpec {
        group: group.map(String::from),
        world,
        read_only: !writable,
    };
    share::apply(&e, &spec, true)?;
    // re-applied after every rebuild (new image, mount point, shims) until --private
    e.set_share(Some(spec.clone()))?;
    // once recorded as shared: to the `shared-install` copy, if there is one
    runtime::write_shim_link(&e)?;
    runtime::write_activate_script(&e)?;
    crate::companion::share(&e, Some(&spec))?;
    let (targets, mount_points) = share::targets(&e);
    if !mount_points.is_empty() {
        warn("squashfuse mounts belong to one user: two users can't use this env on the same node at once");
    }
    // every parent directory needs the x bit for others to reach the env
    let bit = if world { 0o001 } else { 0o010 };
    let mut blocked: Vec<PathBuf> = vec![];
    let check = |p: &Path, blocked: &mut Vec<PathBuf>| {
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
        check(t, &mut blocked);
        // and along its real path (an env registered through a link)
        let real = util::canonical(t);
        if real != *t {
            check(&real, &mut blocked);
        }
    }
    // a squashfuse mount point under a blocked directory can't move: its path is in the image
    let mount_blocked = blocked
        .iter()
        .any(|b| mount_points.iter().any(|m| m.starts_with(b)));
    // the shims run this cvenv (or the `shared-install` copy), and mount with squashfuse
    let runnable = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.permissions().mode() & (bit * 5) == bit * 5)
            .unwrap_or(false)
    };
    let exe = runtime::shim_exe(&e);
    check(&exe, &mut blocked);
    let exe_ok = runnable(&exe);
    let squashfuse = if mount_points.is_empty() {
        None
    } else {
        share::shared_install()
            .and_then(|s| s.squashfuse)
            .or_else(|| squash::find_squashfuse().ok())
    };
    if let Some(sq) = &squashfuse {
        check(sq, &mut blocked);
    }
    let sq_ok = squashfuse.as_deref().is_none_or(runnable);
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
    if mount_blocked {
        util::hint(&format!(
            "or mount it elsewhere: `cvenv config set mount-root DIR` (a directory they can \
             enter), then `cvenv rebuild --env {}`",
            e.selector()
        ));
    }
    let copy_hint = format!(
        "`cvenv config set shared-install DIR` (a directory they can read) keeps a copy there \
         for them; then `cvenv share {}` again",
        e.selector()
    );
    let has_copy = config::value("shared-install").is_some();
    if !exe_ok {
        let msg = format!(
            "{} cannot run the cvenv binary {} that the shims use",
            who,
            exe.display()
        );
        if has_copy {
            warn(&msg);
        } else {
            util::warn_hint(&msg, &copy_hint);
        }
    }
    if let Some(sq) = squashfuse.as_ref().filter(|_| !sq_ok) {
        let msg = format!("{} cannot run squashfuse {}", who, sq.display());
        if has_copy {
            util::warn_hint(
                &msg,
                "they need their own squashfuse on PATH, or `cvenv config set squashfuse PATH` \
                 to one they can run",
            );
        } else {
            util::warn_hint(&msg, &copy_hint);
        }
    }
    println!(
        "Others can use it with:\n  cvenv register {p}   # once; then `cvenv activate {n}`\n  cvenv run --env {p} CMD\n  {p}/.cvenv/bin/python ...",
        p = e.path.display(),
        n = e.name
    );
    Ok(())
}
