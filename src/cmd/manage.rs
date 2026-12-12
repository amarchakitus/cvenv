//! Managing env directories: `move`, `unregister`, `register`, `share`.

use crate::diagnostics::{info, warn};
use crate::env::{resolve_env, update_registry, valid_name, Backend, Env, Kind};
use crate::util::{expand, is_under, now_iso, remove_tree};
use crate::{build, config, env, runtime, share, squash, util, wrap};
use anyhow::{bail, Result};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

/// Refuse to touch the files of an env that isn't this user's, or that is being built.
fn require_own_idle(e: &Env, verb: &str) -> Result<()> {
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
    let e = env::resolve_explicit(name)?;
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
    Env::read_descriptor(&e.path)?;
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
        let _l = e.lock_build_with_hint(" (a build is running)")?;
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
        let has_tasks = !env::tasks_for(&moved, &moved.pixi_env, env::host_platform()).is_empty();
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
fn move_dir(src: &Path, dst: &Path) -> Result<()> {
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

/// `cvenv unmount`: release the env's images (and its companions') on this node, private or
/// shared, if nothing uses them (`lazy`: detach them anyway).
pub(crate) fn cmd_unmount(sel: Option<&str>, lazy: bool) -> Result<()> {
    use squash::MountState;
    let e = resolve_env(sel, crate::env::Fallback::DirectoryOrActive)?;
    if crate::privns::in_holder_namespace() {
        crate::bail_hint!(
            "run it outside cvenv commands (e.g. from a new login shell)",
            "can't unmount from inside a cvenv command"
        );
    }
    // the hint names the env given: unmounting it covers its companions (whose own names
    // can't be selected)
    let lazy_hint = format!(
        "`cvenv unmount --env {} --lazy` detaches it anyway: programs using it keep the files \
         they have open, but can't open others there",
        e.selector()
    );
    let mut envs = crate::companion::existing(&e);
    envs.insert(0, e);
    // every mount of these envs here: their current builds', and replaced builds' still in use
    // (`<mount-root>/<env-id>/<build>` with a retire marker, under any mount root), private (in
    // any of the user's holders) or shared
    let private = crate::privns::holder_mounts();
    let mut mounts: Vec<PathBuf> = vec![];
    for env in &envs {
        if !env.built() || env.backend() != Backend::Squashfuse {
            continue;
        }
        let Some(mnt) = squash::mount_point(env)? else {
            continue;
        };
        // (a wrap-install env has one mount point: its original tree)
        let wrap_install = env.kind == Kind::WrapInstall;
        // the env's id, as its `<mount-root>/<id>` directories are named (not the name a link
        // there leads to)
        let id: Option<std::ffi::OsString> = env
            .env_id()
            .map(Into::into)
            .or_else(|| mnt.parent().and_then(Path::file_name).map(Into::into))
            .filter(|_| !wrap_install);
        let mnt = squash::canon(&mnt);
        let builds_dir = mnt.parent().filter(|_| !wrap_install);
        // its builds under the current mount root (a retire marker may be gone: deleted after
        // the retention period, or never written), and retired ones under older mount roots
        let others = private
            .iter()
            .cloned()
            .chain(squash::fuse_mounts_here())
            .filter(|m| {
                (builds_dir.is_some() && m.parent() == builds_dir)
                    || id
                        .as_deref()
                        .is_some_and(|id| squash::retired_build_of(m, id))
            });
        for m in std::iter::once(mnt.clone()).chain(others) {
            if !mounts.contains(&m) {
                mounts.push(m);
            }
        }
    }
    let mut any = false;
    for mnt in &mounts {
        match crate::privns::unmount_private(mnt, lazy)? {
            crate::privns::Unmounted::Done => {
                any = true;
                info(&format!("unmounted {} (private)", mnt.display()));
            }
            crate::privns::Unmounted::Busy => {
                any = true;
                crate::diagnostics::warn_hint(
                    &format!("{} is in use in your private namespace", mnt.display()),
                    &lazy_hint,
                );
            }
            crate::privns::Unmounted::NotMounted => {}
        }
        match squash::state(mnt) {
            MountState::NotMounted => {}
            MountState::Mounted => {
                any = true;
                if squash::unmount(mnt, lazy) {
                    info(&format!("unmounted {}", mnt.display()));
                } else {
                    crate::diagnostics::warn_hint(
                        &format!("{} is in use", mnt.display()),
                        &lazy_hint,
                    );
                }
            }
            MountState::Stale => {
                any = true;
                if squash::unmount(mnt, true) {
                    info(&format!("removed the stale mount {}", mnt.display()));
                } else {
                    warn(&format!(
                        "could not remove the stale mount {}",
                        mnt.display()
                    ));
                }
            }
            MountState::Foreign => {
                any = true;
                warn(&format!(
                    "{} is mounted by {}: only they (or root) can unmount it",
                    mnt.display(),
                    squash::mounted_by(mnt)
                ));
            }
        }
    }
    if !any {
        info("nothing of it is mounted on this node");
    }
    Ok(())
}

pub(crate) fn cmd_unregister(name: &str, delete: bool, yes: bool) -> Result<()> {
    let e = env::resolve_explicit(name)?;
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
            if !std::io::stdin().is_terminal() {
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
    let mut rec = e.record();
    rec.created = Some(now_iso());
    env::register(&e.name, rec, env::Registration::Existing)?;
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

#[derive(clap::Args)]
pub(crate) struct ShareOpts {
    env: String,
    /// Also make it readable by everyone (o+rX)
    #[arg(long)]
    world: bool,
    /// Change the group of the env's files first (chgrp -R)
    #[arg(long)]
    group: Option<String>,
    /// Leave write permissions as they are (by default the group, and with --world
    /// everyone else, can read and run the env but not change it)
    #[arg(long)]
    writable: bool,
    /// Undo sharing: make the env private again and stop re-applying it after rebuilds
    #[arg(long, conflicts_with_all = ["world", "group", "writable", "check", "rebuild", "force"])]
    private: bool,
    /// Only check whether they could use the env (changes nothing)
    #[arg(long)]
    check: bool,
    /// Rebuild the env first if they can't reach its mount point (it moves under the
    /// current mount-root)
    #[arg(long, conflicts_with = "check")]
    rebuild: bool,
    /// Share even if the checks say they couldn't use the env (they only know the group,
    /// not the other groups its members are in)
    #[arg(long, conflicts_with = "check")]
    force: bool,
}

pub(crate) fn cmd_share(o: ShareOpts) -> Result<()> {
    let e = env::resolve_explicit(&o.env)?;
    if e.unregistered || !e.is_owner() {
        bail!(
            "env '{}' belongs to another user (or isn't registered); only its owner can share it",
            e.name
        );
    }
    if !share::shareable_here() {
        crate::bail_hint!(
            "run it from a new login shell, outside cvenv commands and containers",
            "can't share in this user namespace (a cvenv command's, or a container's): it \
             doesn't map all your groups"
        );
    }
    let mut companions = share::validated_companions(&e)?;
    if o.private {
        for env in std::iter::once(&e).chain(&companions) {
            share::make_private(env)?;
        }
        return Ok(());
    }
    let spec = env::ShareSpec {
        group: o.group,
        world: o.world,
        read_only: !o.writable,
    };
    let aud = share::audience(&e, &spec)?;
    // Everything is checked before anything changes (config, the `shared-install` copy, a
    // rebuild, permissions): a share that stops has changed nothing.
    // The shims run this cvenv: where others can't, keep a copy for them next to the store.
    let mut planned = None;
    if config::value("shared-install").is_none() && !share::can_run(&config::exe_path(), &aud) {
        let dir = config::store_dir().join(".cvenv-install");
        if share::can_reach_dir(dir.parent().unwrap_or(&dir), &aud) {
            planned = Some(dir);
        }
    }
    let mut checks = share::check(&e, &companions, &aud, false, planned.as_deref());
    let blocking = |c: &[share::Check]| {
        c.iter()
            .filter(|c| c.problem.is_some() && !c.minor)
            .map(|c| c.what)
            .collect::<Vec<_>>()
    };
    // a rebuild moves the mount points (the env's, its companions') under the current mount
    // root: only if they are all that blocks
    let only_mounts = |c: &[share::Check]| {
        let b = blocking(c);
        !b.is_empty()
            && b.iter()
                .all(|w| [share::MOUNT_POINT, share::COMPANION_MOUNT_POINT].contains(w))
    };
    let rebuild_now = o.rebuild && !o.check && e.kind != Kind::WrapInstall && only_mounts(&checks);
    if o.rebuild && e.kind == Kind::WrapInstall {
        warn("--rebuild can't move a wrap-install env's mount point (its original tree)");
    }
    if rebuild_now {
        let root = squash::mount_root();
        if !share::mount_root_reachable(&root, &aud) {
            crate::bail_hint!(
                "`cvenv config set mount-root DIR` with a directory they can enter, then \
                 `cvenv share` again",
                "{} can't reach the mount root {} either",
                aud.label,
                root.display()
            );
        }
    }
    let report = |checks: &[share::Check]| {
        if o.check {
            for c in checks {
                println!(
                    "{:<8} {}: {}",
                    if c.problem.is_none() {
                        "ok"
                    } else if c.minor {
                        "limited"
                    } else {
                        "blocked"
                    },
                    c.what,
                    c.path.display()
                );
            }
        }
        for c in checks.iter().filter(|c| c.problem.is_some()) {
            // blocking problems first: the order of `checks` puts the minor one last
            let (msg, fix) = c.problem.as_ref().unwrap();
            crate::diagnostics::warn_hint(&format!("{}: {}", c.what, msg), fix);
        }
    };
    if !rebuild_now {
        report(&checks);
        let problems = blocking(&checks).len();
        if problems > 0 && !o.force {
            let what = if o.check {
                "they couldn't use it"
            } else {
                "nothing was changed"
            };
            crate::bail_hint!(
                format!(
                    "fix what is listed above, then `cvenv share {}` again (`--force` shares \
                     anyway, e.g. if they are in groups that let them in)",
                    e.selector()
                ),
                "{} couldn't use env '{}' ({} problem{}): {}",
                aud.label,
                e.name,
                problems,
                if problems == 1 { "" } else { "s" },
                what
            );
        }
        if o.check {
            if let Some(dir) = &planned {
                info(&format!(
                    "{} can't run this cvenv: `cvenv share` would keep a copy for them in {} \
                     (`shared-install`)",
                    aud.label,
                    dir.display()
                ));
            }
            info(&format!("{} can use env '{}'", aud.label, e.name));
            return Ok(());
        }
    }
    if let Some(dir) = &planned {
        config::set_value("shared-install", Some(&dir.display().to_string()))?;
        info(&format!(
            "{} can't run this cvenv: keeping a copy for them in {} (`shared-install`)",
            aud.label,
            dir.display()
        ));
    }
    if rebuild_now {
        info(&format!(
            "rebuilding '{}' so that its image is mounted under {}",
            e.name,
            squash::mount_root().display()
        ));
        build::rebuild(
            &e,
            &build::RebuildOpts {
                companions: true,
                local: true,
                ..Default::default()
            },
        )?;
        // Rebuilding may create or retire companions.
        companions = share::validated_companions(&e)?;
        checks = share::check(&e, &companions, &aud, true, None);
        report(&checks);
        if !blocking(&checks).is_empty() && !o.force {
            bail!(
                "{} still couldn't use env '{}' after the rebuild; it was not shared",
                aud.label,
                e.name
            );
        }
    }
    for env in std::iter::once(&e).chain(&companions) {
        share::apply(env, &spec, true)?;
        env.set_share(Some(spec.clone()))?;
        // Once recorded as shared, point the shims at the shared installation.
        runtime::write_shim_link(env)?;
        runtime::write_activate_script(env)?;
    }
    if e.backend() == Backend::Squashfuse && crate::privns::known_unsupported() {
        warn("private mounts don't work on this node: two users can't use this env on it at once");
    }
    println!(
        "Others can use it with:\n  cvenv register {p}   # once; then `cvenv activate {n}`\n  cvenv run --env {p} CMD\n  {p}/.cvenv/bin/python ...",
        p = e.path.display(),
        n = e.name
    );
    Ok(())
}
