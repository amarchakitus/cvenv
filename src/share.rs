//! `cvenv share`: open an env to your group (or everyone), keep it open across rebuilds
//! (the setting is recorded in env.json and re-applied after every build), and close it
//! again (`--private`).

use crate::diagnostics::{info, warn, warn_hint};
use crate::env::{Backend, Env, Kind, ShareSpec};
use crate::squash::{self, MountState};
use crate::util::{q, same_path, unique_tmp};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Marker in a directory replaced by `wrap-install --replace` (see wrap.rs).
pub(crate) const STUB_MARKER: &str = ".cvenv-wrapped";

/// `CMD ARGS -R`-like over a tree, without entering mounts (squashfuse images mounted
/// under `.cvenv/mnt/` or anywhere else are read-only and not part of the tree).
/// `select` narrows what CMD runs on (e.g. `["-type", "d"]`). Symlinks are skipped: chgrp and
/// chmod would act on their targets (`inner-bin/*` point into the image and don't resolve on
/// the host; the shims lead to the cvenv binary), and their own permissions don't matter.
fn tree_cmd(root: &Path, select: &[&str], cmd: &[&str]) -> Result<bool> {
    let mut c = Command::new("find");
    // the real directory: a root that is a link (an env registered through one) would be
    // skipped by `! -type l`, and its tree not entered
    c.arg(crate::util::canonical(root))
        .args(["-xdev", "(", "-path", "*/.cvenv/mnt/*", "-prune", ")", "-o"])
        .args(["!", "-type", "l"])
        .args(select)
        .arg("-exec")
        .args(cmd)
        .args(["{}", "+"]);
    Ok(c.status()?.success())
}

fn run(cmd: &str, args: &[&str], p: &Path) -> bool {
    Command::new(cmd)
        .args(args)
        .arg(p)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Whether the wrap-install tree at `ip` was replaced by a stub. While squashfuse has the
/// image mounted there the marker is hidden, so the recorded flag counts too.
pub(crate) fn is_stub(replaced: bool, ip: &Path) -> bool {
    replaced || ip.join(STUB_MARKER).exists()
}

/// What sharing touches: (trees made readable, squashfuse mount points made mountable).
pub(crate) fn targets(e: &Env) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let meta = e.meta();
    let mut targets = vec![e.path.clone()];
    // (a companion env's manifest is its env's, shared with that)
    if e.is_pixi() && !e.manifest_inside() && e.companion_of.is_none() {
        targets.push(e.manifest_dir()); // others read the manifest (settings, staleness)
    }
    if let Some(m) = &meta {
        if let Some(ip) = &m.install_path {
            if is_stub(m.replaced, ip) {
                targets.push(ip.clone()); // the stub of a replaced installation
            }
        }
    }
    // squashfuse: mounting needs write access to the (empty) mount point directory
    let mut mount_points = vec![];
    if e.built() && e.backend() == Backend::Squashfuse {
        if let Some(m) = meta {
            if e.kind == Kind::WrapInstall {
                mount_points.extend(m.install_path);
            } else {
                mount_points.extend(m.mount_dir);
            }
        }
    }
    (targets, mount_points)
}

/// Apply `spec` to the env's files and mount points. `verbose`: an explicit `cvenv share`
/// (report progress, fail on errors); otherwise a best-effort re-apply after a build.
pub(crate) fn apply(e: &Env, spec: &ShareSpec, verbose: bool) -> Result<()> {
    if !shareable_here() {
        if verbose {
            crate::bail_hint!(
                "run it from a new login shell, outside cvenv commands and containers",
                "can't share in this user namespace: it doesn't map all your groups"
            );
        }
        warn_not_reapplied(e);
        return Ok(());
    }
    let who = if spec.world { "everyone" } else { "your group" };
    let (targets, mount_points) = targets(e);
    // a project directory outside the env is the user's own tree: its write bits stay
    let project =
        (e.is_pixi() && !e.manifest_inside() && e.companion_of.is_none()).then(|| e.manifest_dir());
    let group = spec.group.as_deref();
    let fail = |msg: String| -> Result<()> {
        if verbose {
            bail!("{}", msg)
        } else {
            warn(&msg);
            Ok(())
        }
    };
    // `cvenv share` (not a reapply after builds): release idle shared mounts of the owner's
    // first, so their mount points (a wrap-install stub, too) can change. Only then: programs
    // outside cvenv may be reading a wrap-install mount.
    if verbose {
        for mp in &mount_points {
            if squash::state(mp) == MountState::Mounted {
                squash::unmount(mp, false);
            }
        }
    }
    for t in &targets {
        if squash::state(t) != MountState::NotMounted {
            warn_hint(
                &format!(
                    "{} is mounted on this node; its permissions were not changed",
                    t.display()
                ),
                "run `cvenv share` again once it is unmounted",
            );
            continue;
        }
        if let Some(g) = group {
            // only what isn't the group's yet: on Lustre even a chgrp that changes nothing
            // updates every storage server holding the file (slow for big images)
            if !tree_cmd(t, &["!", "-group", g], &["chgrp", g])? {
                fail(format!("chgrp -R {} {} failed", g, t.display()))?;
            }
            // new files (rebuilds, `cvenv add`, ...) inherit the group; directories only:
            // setgid on a regular file means something else
            if !tree_cmd(t, &["-type", "d", "!", "-perm", "-2000"], &["chmod", "g+s"])? {
                fail(format!(
                    "chmod g+s on the directories of {} failed",
                    t.display()
                ))?;
            }
        }
        let read_only = spec.read_only && project.as_ref() != Some(t);
        let mode = tree_mode(spec.world, read_only);
        if !tree_cmd(t, &[], &["chmod", mode])? {
            fail(format!("chmod -R {} {} failed", mode, t.display()))?;
        }
        if verbose {
            info(&format!(
                "{} can now read{} {}",
                who,
                if read_only { " (not change)" } else { "" },
                t.display()
            ));
        }
    }
    for mp in &mount_points {
        if open_mount_point(mp, spec, e.kind == Kind::WrapInstall) {
            if verbose {
                info(&format!(
                    "{} can now mount the image at {}",
                    who,
                    mp.display()
                ));
            }
        } else if squash::state(mp) == MountState::Foreign {
            warn(&format!(
                "the mount point {} is mounted by {} on this node: {} can't mount the image \
                 there until it is opened to them (run `cvenv share` again once it isn't)",
                mp.display(),
                squash::mounted_by(mp),
                who
            ));
        } else if squash::state(mp) != MountState::NotMounted {
            warn_hint(
                &format!(
                    "the mount point {} is in use on this node: {} can't mount the image there \
                     until it is opened to them",
                    mp.display(),
                    who
                ),
                &format!(
                    "`cvenv unmount --env {}` once nothing uses it, then `cvenv share` again",
                    e.selector()
                ),
            );
        } else {
            warn(&format!(
                "could not open the mount point {} to {}; others can't mount the image",
                mp.display(),
                who
            ));
        }
    }
    Ok(())
}

/// The `chmod -R` mode that shares a tree: readable (and directories enterable) for the group,
/// or everyone; `read_only` also takes their write permission away.
fn tree_mode(world: bool, read_only: bool) -> &'static str {
    match (world, read_only) {
        (false, false) => "g+rX",
        (false, true) => "g+rX,g-w",
        (true, false) => "g+rX,o+rX",
        (true, true) => "g+rX,o+rX,go-w",
    }
}

/// Let `spec`'s users mount the image at the (unmounted) mount point `mp`. Whether it worked.
pub(crate) fn open_mount_point(mp: &Path, spec: &ShareSpec, wrap_install: bool) -> bool {
    let group = spec.group.as_deref();
    if !wrap_install {
        // `<mount-root>/<env-id>` and `<mount-root>` must be enterable (best effort:
        // the mount root may belong to someone else)
        for (i, d) in mp.ancestors().skip(1).take(2).enumerate() {
            // group traversal only with the share's group (else it opens our primary group)
            let group_ok = group.is_none_or(|g| set_group(d, g));
            // new mount points (rebuilds) get the group without a chgrp, which fails inside a
            // private mount namespace (only the primary group is mapped there)
            if i == 0 && group.is_some() && group_ok {
                run("chmod", &["g+s"], d);
            }
            let bits = match (group_ok, spec.world) {
                (true, true) => Some("g+x,o+x"),
                (true, false) => Some("g+x"),
                // everyone may enter anyway: the group too (not 0701)
                (false, true) => Some("g+x,o+x"),
                (false, false) => None,
            };
            if let Some(bits) = bits {
                run("chmod", &[bits], d);
            }
            // read-only: nobody else may delete or replace this env's mount points (its builds
            // create them; only the mount point itself needs write, for shared mounts). Not the
            // mount root: others may make their own `<env-id>` there (a lab-wide mount-root).
            if i == 0 && spec.read_only && crate::util::owned_by_me(d) == Some(true) {
                run("chmod", &[if spec.world { "go-w" } else { "g-w" }], d);
            }
        }
        // the mount point is the user's own tree for wrap-install envs: leave its group.
        // Without the group, group bits would open it to our primary group instead.
        if group.is_some_and(|g| !set_group(mp, g)) {
            return false;
        }
    }
    // r: `read_dir` to check the mount; w: fusermount needs it; x: to enter it
    let w = if spec.world { "g+rwx,o+rwx" } else { "g+rwx" };
    squash::state(mp) == MountState::NotMounted && run("chmod", &[w], mp)
}

/// Let `spec`'s users read the file `f` (a new image, before commands switch to it).
pub(crate) fn open_file(f: &Path, spec: &ShareSpec) -> bool {
    if spec.group.as_deref().is_some_and(|g| !set_group(f, g)) {
        return false;
    }
    run("chmod", &[if spec.world { "g+r,o+r" } else { "g+r" }], f)
}

/// Give `p` the group `g` (a chgrp only if it hasn't got it: files made in a setgid directory
/// inherit it, and on Lustre a chgrp that changes nothing is slow).
fn set_group(p: &Path, g: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let has = group_gid(g).is_some_and(|gid| fs::metadata(p).is_ok_and(|m| m.gid() == gid));
    has || run("chgrp", &[g], p)
}

/// Sharing can't be done right in a user namespace that doesn't map all of this user's groups
/// (a cvenv command's maps only the primary one; it is refused there whatever the groups): the
/// others show as the same overflow gid there (a file's group can't be told), and a chgrp to
/// one of them fails.
pub(crate) fn shareable_here() -> bool {
    !crate::privns::in_user_namespace()
        || (!crate::privns::in_holder_namespace() && all_groups_mapped())
}

fn all_groups_mapped() -> bool {
    let overflow: u32 = fs::read_to_string("/proc/sys/kernel/overflowgid")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(65534);
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if n < 0 {
        return false;
    }
    let mut groups = vec![0 as libc::gid_t; n as usize];
    let n = unsafe { libc::getgroups(n, groups.as_mut_ptr()) };
    if n < 0 {
        return false;
    }
    groups.truncate(n as usize);
    let egid = unsafe { libc::getegid() };
    egid != overflow && !groups.contains(&overflow)
}

/// The warning for a build or move inside a user namespace whose sharing wasn't re-applied.
fn warn_not_reapplied(e: &Env) {
    warn_hint(
        &format!(
            "the sharing of '{}' was not re-applied in this user namespace (a cvenv command's, \
             or a container's): its new files may not be open to those it is shared with",
            e.name
        ),
        &format!(
            "`cvenv share {}` from a new login shell, outside cvenv commands and containers",
            e.selector()
        ),
    );
}

/// The `shared-install` directory, for those you share envs with when they can't reach your
/// own cvenv (e.g. in a private home): a copy of cvenv that shared envs' shims run, a copy of
/// the squashfuse installation.sh unpacked, and an install.conf pointing at it.
#[derive(Clone)]
pub(crate) struct SharedInstall {
    pub exe: PathBuf,
    /// The squashfuse others get (None: they find their own)
    pub squashfuse: Option<PathBuf>,
    /// Whether this update changed anything
    pub changed: bool,
}

/// `<shared-install>/<user>`: every owner gets their own copy, so several can point
/// `shared-install` at the same lab directory.
fn shared_install_dir() -> Option<PathBuf> {
    let base = crate::util::expand(&crate::config::value("shared-install")?);
    Some(base.join(crate::util::username()))
}

/// The `shared-install` copy, brought up to date with the running cvenv (once per process).
/// None if the setting is unset, or the update failed and there is no copy yet.
pub(crate) fn shared_install() -> Option<SharedInstall> {
    static DONE: std::sync::OnceLock<Option<SharedInstall>> = std::sync::OnceLock::new();
    DONE.get_or_init(|| {
        let squashfuse = crate::config::value("squashfuse").map(|v| crate::util::expand(&v));
        update_shared_install(
            &crate::config::exe_path(),
            crate::config::repo_dir().as_deref(),
            squashfuse,
        )
    })
    .clone()
}

/// Bring the `shared-install` copy up to date with the cvenv binary `exe` (of the installation
/// `repo`, whose squashfuse setting is `squashfuse`). `self-update` passes them in: once the
/// running binary is replaced it can't be resolved. On failure an existing copy is kept (the
/// shims keep pointing at it: falling back to a private cvenv would lock others out).
pub(crate) fn update_shared_install(
    exe: &Path,
    repo: Option<&Path>,
    squashfuse: Option<PathBuf>,
) -> Option<SharedInstall> {
    let dir = shared_install_dir()?;
    match sync_shared_install(&dir, exe, repo, squashfuse) {
        Ok(s) => Some(s),
        Err(err) => {
            let bin = dir.join("bin").join("cvenv");
            let keep = crate::util::is_executable(&bin);
            warn_hint(
                &format!(
                    "could not update the shared install {}: {:#}",
                    dir.display(),
                    err
                ),
                &format!(
                    "check that you can write to {} (permissions, quota), or use another \
                     directory: `cvenv config set shared-install DIR`",
                    crate::util::qp(&dir)
                ),
            );
            keep.then_some(SharedInstall {
                exe: bin,
                squashfuse: None,
                changed: false,
            })
        }
    }
}

/// Whether `a` and `b` look like the same file (size and mtime: `cvenv activate` checks
/// this every time).
fn same_stamp(a: &fs::Metadata, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(b).is_ok_and(|m| m.len() == a.len() && m.mtime() == a.mtime())
}

/// Create `d` (and its parents), a directory of the shared copy: everyone may enter and read
/// it, no one else may write to it (they could replace the binary the shims run), whatever the
/// umask. Parents this creates (e.g. a new `shared-install` directory) are opened for reading
/// only: their write bits are the umask's (a lab directory other owners add their copy to).
/// Parents that exist keep their mode.
fn open_dir(d: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let created: Vec<PathBuf> = d
        .ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .map(Path::to_path_buf)
        .collect();
    fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    let set = |p: &Path, f: &dyn Fn(u32) -> u32| -> Result<()> {
        let mode = fs::metadata(p)?.permissions().mode() & 0o7777;
        if f(mode) != mode {
            fs::set_permissions(p, fs::Permissions::from_mode(f(mode)))?;
        }
        Ok(())
    };
    for p in &created {
        set(p, &|m| m | 0o555)?;
    }
    if crate::util::owned_by_me(d) == Some(true) {
        set(d, &|m| (m | 0o555) & !0o022)?;
    }
    Ok(())
}

/// Bring `dir` up to date with the cvenv binary `exe` (from the installation `repo`, whose
/// squashfuse setting is `squashfuse`). Only what it writes is made readable (0755/0644).
fn sync_shared_install(
    dir: &Path,
    exe: &Path,
    repo: Option<&Path>,
    squashfuse: Option<PathBuf>,
) -> Result<SharedInstall> {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin").join("cvenv");
    if same_path(exe, &bin) {
        // the copy itself runs (a shared env's shim): it is current, its install.conf too
        return Ok(SharedInstall {
            exe: bin,
            squashfuse,
            changed: false,
        });
    }
    let mut changed = false;
    let src = fs::metadata(exe).with_context(|| format!("reading {}", exe.display()))?;
    if !same_stamp(&src, &bin) {
        open_dir(dir)?;
        open_dir(&dir.join("bin"))?;
        let tmp = unique_tmp(&dir.join("bin"), "cvenv");
        let res = (|| -> Result<()> {
            fs::copy(exe, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
            fs::File::options()
                .write(true)
                .open(&tmp)?
                .set_modified(src.modified()?)?;
            fs::rename(&tmp, &bin)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e.context(format!("copying cvenv to {}", bin.display())));
        }
        changed = true;
    }
    // a squashfuse unpacked by installation.sh (<repo>/opt/<top>/...): copied, and replaced
    // when installation.sh fetched another one
    let mut shared_sq = None;
    if let (Some(repo), Some(sq)) = (repo, &squashfuse) {
        let opt = repo.join("opt");
        if let Some(top) = sq
            .strip_prefix(&opt)
            .ok()
            .and_then(|rel| rel.components().next())
        {
            let copy = dir.join(sq.strip_prefix(repo).unwrap_or(sq));
            let sq_meta = fs::metadata(sq).with_context(|| format!("reading {}", sq.display()))?;
            if !same_stamp(&sq_meta, &copy) {
                let d = dir.join("opt");
                open_dir(dir)?;
                open_dir(&d)?;
                let name = top.as_os_str().to_string_lossy().to_string();
                let tmp = unique_tmp(&d, &name);
                let res = crate::util::copy_tree(&opt.join(top), &tmp).and_then(|_| {
                    // readable for all, writable for no one else (its group-writable source
                    // under a umask of 0002 included)
                    if tree_cmd(&tmp, &[], &["chmod", "a+rX,go-w"])? {
                        Ok(())
                    } else {
                        bail!("chmod -R a+rX,go-w {} failed", tmp.display())
                    }
                });
                if let Err(e) = res {
                    crate::util::remove_tree(&tmp);
                    return Err(e);
                }
                // swap in the new tree. A running squashfuse keeps the old files open, but this
                // isn't atomic: between the two renames there is no tree, and a mount that
                // starts then (or is still loading its libraries when the old tree is removed)
                // fails; the next try works. It only happens when installation.sh fetched a new
                // squashfuse. To close it: versioned directories (opt/<top>-<stamp>) with
                // install.conf renamed to point at the new one, old ones removed after a grace
                // period (a lock wouldn't do: flock isn't shared across nodes on every Lustre).
                let dst = d.join(top);
                let old = unique_tmp(&d, &format!("{}.old", name));
                let had_old = fs::rename(&dst, &old).is_ok();
                if fs::rename(&tmp, &dst).is_err() {
                    crate::util::remove_tree(&tmp); // another process was first
                }
                if had_old {
                    crate::util::remove_tree(&old);
                }
                changed = true;
            }
            shared_sq = Some(copy);
        }
    }
    // install.conf: the owner's (pixi and the rest), squashfuse pointing at the copy
    let mut conf = String::from(
        "# Written by cvenv for `shared-install`: the owner's install.conf, with squashfuse\n\
         # pointing at the copy here. Rewritten when cvenv updates the copy.\n",
    );
    let own = repo.and_then(|r| fs::read_to_string(r.join("etc").join("install.conf")).ok());
    for line in own.unwrap_or_default().lines() {
        let t = line.trim_start();
        if t.starts_with('#') || (shared_sq.is_some() && t.contains("CVENV_INSTALL_SQUASHFUSE=")) {
            continue;
        }
        conf.push_str(line);
        conf.push('\n');
    }
    if let Some(sq) = &shared_sq {
        conf.push_str(&format!(
            "export CVENV_INSTALL_SQUASHFUSE={}\n",
            q(&sq.display().to_string())
        ));
    }
    let conf_path = dir.join("etc").join("install.conf");
    if fs::read_to_string(&conf_path).ok().as_deref() != Some(conf.as_str()) {
        open_dir(dir)?;
        open_dir(&dir.join("etc"))?;
        crate::util::write_atomic(&conf_path, conf.as_bytes(), Some(0o644))?;
        changed = true;
    }
    Ok(SharedInstall {
        exe: bin,
        squashfuse: shared_sq.or(squashfuse),
        changed,
    })
}

/// After a build: re-apply the recorded sharing (new image, mount point, shims, ...).
pub(crate) fn reapply(e: &Env) {
    if e.share().is_some() && !shareable_here() {
        warn_not_reapplied(e);
        return;
    }
    if let Some(spec) = e.share() {
        if let Err(err) = apply(e, &spec, false) {
            warn(&format!(
                "could not re-apply the sharing of '{}': {:#}",
                e.name, err
            ));
        }
    }
}

/// Validate every descriptor before opening or closing permissions on any directory.
pub(crate) fn validated_companions(primary: &Env) -> Result<Vec<Env>> {
    Env::read_descriptor(&primary.path)?;
    let companions = crate::companion::existing(primary);
    for companion in &companions {
        Env::read_descriptor(&companion.path)?;
    }
    Ok(companions)
}

/// `cvenv share --private`: close the env to others again and forget the setting. Only the
/// top directories change (enough to keep others out; deeper permissions set on purpose stay).
pub(crate) fn make_private(e: &Env) -> Result<()> {
    let meta = e.meta();
    // (directory, whether it is a squashfuse mount point: those keep the search bits
    // fusermount3 needs on NFS, see `squash::PRIVATE_MOUNT_MODE`; an Apptainer env's stub is
    // never mounted on)
    let mut dirs = vec![(e.path.clone(), false)];
    if let Some(m) = &meta {
        if let Some(ip) = &m.install_path {
            // only a stub: the original tree of an unreplaced wrap-install is the user's own
            if is_stub(m.replaced, ip) {
                dirs.push((ip.clone(), m.backend == Backend::Squashfuse));
            }
        }
        if e.kind != Kind::WrapInstall {
            dirs.extend(m.mount_dir.clone().map(|d| (d, true)));
        }
    }
    let mut failed = vec![];
    for (d, mount_point) in &dirs {
        // a mount point in use can't be changed: release it if nothing uses it
        if squash::state(d) != MountState::NotMounted {
            squash::unmount(d, false);
        }
        if squash::state(d) != MountState::NotMounted {
            warn_hint(
                &format!(
                    "{} is mounted on this node; its permissions were not changed",
                    d.display()
                ),
                &format!(
                    "run `cvenv share {} --private` again once it is unmounted",
                    e.selector()
                ),
            );
            continue;
        }
        if !d.exists() {
            continue;
        }
        let bits = if *mount_point { "go-rw,go+x" } else { "go-rwx" };
        if run("chmod", &[bits], d) {
            info(&format!("{} is private now", d.display()));
        } else {
            failed.push(d.display().to_string());
        }
    }
    e.set_share(None)?;
    // the shims and activate script: back to this cvenv (from a `shared-install` copy)
    crate::runtime::write_shim_link(e)?;
    crate::runtime::write_activate_script(e)?;
    if e.is_pixi() && !e.manifest_inside() && e.companion_of.is_none() {
        let md = e.manifest_dir();
        warn_hint(
            &format!(
                "the project directory {} stays readable for others",
                md.display()
            ),
            &format!("chmod -R go-rwx {}", crate::util::qp(&md)),
        );
    }
    if !failed.is_empty() {
        bail!("making private failed for: {}", failed.join(", "));
    }
    Ok(())
}

/// Who an env is shared with: the members of a group (by gid), or everyone.
#[derive(Clone, Debug)]
pub(crate) struct Audience {
    pub gid: u32,
    pub world: bool,
    /// sharing gives the directories it opens this group (`--group`)
    pub regroups: bool,
    /// "your group" / "group lab" / "everyone"
    pub label: String,
}

/// The audience of `spec` for `e`: the group of `--group` (looked up with `getent`), else the
/// env directory's own group (the one its files are opened to).
pub(crate) fn audience(e: &Env, spec: &ShareSpec) -> Result<Audience> {
    use std::os::unix::fs::MetadataExt;
    let gid = match &spec.group {
        Some(g) => group_gid(g).ok_or_else(|| {
            crate::diagnostics::hinted(
                format!("group '{}' not found", g),
                "`id -Gn` lists your groups",
            )
        })?,
        None => fs::metadata(&e.path)
            .with_context(|| format!("reading {}", e.path.display()))?
            .gid(),
    };
    let label = if spec.world {
        "everyone".to_string()
    } else {
        match &spec.group {
            Some(g) => format!("group {}", g),
            None => "your group".to_string(),
        }
    };
    Ok(Audience {
        gid,
        world: spec.world,
        regroups: spec.group.is_some(),
        label,
    })
}

/// The gid of group `name` (a number is taken as is). `getent`: the static binary can't use
/// the system's NSS modules (LDAP groups) itself.
fn group_gid(name: &str) -> Option<u32> {
    if let Ok(n) = name.parse() {
        return Some(n);
    }
    let out = Command::new("getent")
        .args(["group", name])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    parse_getent_gid(&String::from_utf8_lossy(&out.stdout))
}

/// The name of group `gid` (`getent`, as for `group_gid`).
fn group_name(gid: u32) -> Option<String> {
    let out = Command::new("getent")
        .args(["group", &gid.to_string()])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .split(':')
        .next()
        .map(String::from)
        .filter(|n| !n.is_empty())
}

/// `name:x:gid:members` -> gid
fn parse_getent_gid(line: &str) -> Option<u32> {
    line.lines().next()?.split(':').nth(2)?.trim().parse().ok()
}

/// Whether `aud` may do `need` (r 4, w 2, x 1) to a file whose mode and group are `mode` and
/// `gid`, as one of them who isn't its owner: everyone, by both the "other" bits and the group
/// bits (the file's group are among them, and go by those); a group, by the group bits only
/// where the file is that group's (members may be in no other group).
fn allows(mode: u32, gid: u32, aud: &Audience, need: u32) -> bool {
    let bits = if aud.world {
        ((mode >> 3) & 0o7) & (mode & 0o7)
    } else if gid == aud.gid {
        (mode >> 3) & 0o7
    } else {
        mode & 0o7
    };
    bits & need == need
}

/// Whether `aud` may do `need` to `p`: by its POSIX ACL where it has one (evaluated as the
/// kernel does), else by its mode (`allows`).
fn path_allows(p: &Path, m: &fs::Metadata, aud: &Audience, need: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    match effective_acl(p, m) {
        Some(acl) => acl_lets_in(&acl, m.gid(), m, aud, need),
        None => {
            allows(m.mode(), m.gid(), aud, need)
                || (private_group(m, aud) && m.mode() & need == need)
        }
    }
}

/// Whether `acl` lets `aud` do `need` to a file of group `gid` (metadata `m`).
fn acl_lets_in(acl: &Acl, gid: u32, m: &fs::Metadata, aud: &Audience, need: u32) -> bool {
    acl.allows(gid, aud, need) || (private_group(m, aud) && acl.allows_others(need))
}

/// For everyone: whether the file's group is its owner's alone (a user-private group), which
/// keeps nobody out by its group bits.
fn private_group(m: &fs::Metadata, aud: &Audience) -> bool {
    use std::os::unix::fs::MetadataExt;
    aud.world && user_private_group(m.gid(), m.uid())
}

/// The POSIX ACL of `p` (metadata `m`), without the named-user entries the kernel never
/// consults (the owner goes by the owner's entry, root by none).
fn effective_acl(p: &Path, m: &fs::Metadata) -> Option<Acl> {
    use std::os::unix::fs::MetadataExt;
    let mut acl = read_acl(p).ok().flatten().and_then(|b| parse_acl(&b))?;
    acl.users.retain(|&(uid, _)| uid != m.uid() && uid != 0);
    Some(acl)
}

/// The named users of `acl` that are members of `aud`'s group and that their own entry keeps
/// from doing `need` to a file of group `file_gid`, where the group may: (uid, permissions).
/// Not those only the mask limits (sharing's chmod sets it), nor where the whole group is kept
/// out (reported for the group). None for everyone (`allows` counts them).
fn denied_members(acl: &Acl, file_gid: u32, aud: &Audience, need: u32) -> Vec<(u32, u32)> {
    if aud.world || !acl.allows(file_gid, aud, need) {
        return vec![];
    }
    acl.users
        .iter()
        .filter(|&&(_, perm)| perm & need != need)
        .filter(|&&(uid, _)| in_group(uid, aud.gid))
        .copied()
        .collect()
}

/// Whether user `uid` is in group `gid`: their primary group (getent passwd), or one of the
/// others (`id -G`, which asks the system's group sources, unlike a group's member list).
/// Unknown users: no.
fn in_group(uid: u32, gid: u32) -> bool {
    // (two lookups per named user: once per check run)
    static SEEN: std::sync::Mutex<std::collections::BTreeMap<(u32, u32), bool>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    if let Some(&known) = SEEN.lock().unwrap().get(&(uid, gid)) {
        return known;
    }
    let found = look_up_in_group(uid, gid);
    SEEN.lock().unwrap().insert((uid, gid), found);
    found
}

fn look_up_in_group(uid: u32, gid: u32) -> bool {
    let quiet = |c: &mut Command| {
        c.stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
    };
    let Some(pw) = quiet(Command::new("getent").args(["passwd", &uid.to_string()])) else {
        return false;
    };
    let f: Vec<&str> = pw.lines().next().unwrap_or("").split(':').collect();
    let Some(primary) = f.get(3) else {
        return false;
    };
    if primary.trim().parse() == Ok(gid) {
        return true;
    }
    // (by uid: a name may stand for another account in another source)
    quiet(Command::new("id").args(["-G", &uid.to_string()]))
        .is_some_and(|ids| ids.split_whitespace().any(|g| g.parse::<u32>() == Ok(gid)))
}

/// Whether `gid` is this user's own private group (a user private group: named like the
/// user, the primary group, no listed members). Group write there shares with nobody.
pub(crate) fn is_private_primary_group(gid: u32) -> bool {
    if gid != unsafe { libc::getegid() } {
        return false;
    }
    let g = unsafe { libc::getgrgid(gid) };
    if g.is_null() {
        return false;
    }
    let (name, members) = unsafe { (std::ffi::CStr::from_ptr((*g).gr_name), (*g).gr_mem) };
    let no_members = members.is_null() || unsafe { (*members).is_null() };
    no_members && name.to_string_lossy() == crate::util::username()
}

/// Whether group `gid` is a user-private group of `uid`: named after them, with no members
/// listed (getent).
fn user_private_group(gid: u32, uid: u32) -> bool {
    let Ok(out) = Command::new("getent")
        .args(["group", &gid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let line = String::from_utf8_lossy(&out.stdout);
    let f: Vec<&str> = line.lines().next().unwrap_or("").split(':').collect();
    matches!(f.as_slice(), [name, _, _, members]
        if members.trim().is_empty() && *name == crate::util::user_label(uid))
}

/// The parts of a POSIX ACL that decide what someone who isn't the owner may do.
#[derive(Debug, PartialEq, Eq)]
struct Acl {
    /// named users: (uid, permissions); they go by their own entry first
    users: Vec<(u32, u32)>,
    /// the owning group's entry
    group_obj: u32,
    /// named groups: (gid, permissions)
    groups: Vec<(u32, u32)>,
    /// limits every group entry (absent in a minimal ACL)
    mask: Option<u32>,
    other: u32,
}

impl Acl {
    /// Whether everyone but the owning group's members may do `need`: the "other" entry, and
    /// the named users' and groups' (limited by the mask).
    fn allows_others(&self, need: u32) -> bool {
        let mask = self.mask.unwrap_or(0o7);
        let grants = |perm: u32| perm & need == need;
        grants(self.other)
            && self
                .users
                .iter()
                .chain(&self.groups)
                .all(|&(_, perm)| grants(perm & mask))
    }

    /// As the kernel decides for one of `aud` (in no group but theirs): the group entries that
    /// match (the owning group's, if the file is theirs; a named entry for their group) grant
    /// it if one does (limited by the mask); if one matched but none grants, it is denied
    /// (the "other" entry is not consulted); if none matched, the "other" entry decides.
    /// Everyone: all of those, and the named users' entries.
    fn allows(&self, file_gid: u32, aud: &Audience, need: u32) -> bool {
        let mask = self.mask.unwrap_or(0o7);
        if aud.world {
            return self.allows_others(need) && self.group_obj & mask & need == need;
        }
        let mut matched = false;
        let mut granted = false;
        let mut consider = |perm: u32| {
            matched = true;
            granted |= perm & mask & need == need;
        };
        if file_gid == aud.gid {
            consider(self.group_obj);
        }
        for &(gid, perm) in &self.groups {
            if gid == aud.gid {
                consider(perm);
            }
        }
        if matched {
            granted
        } else {
            self.other & need == need
        }
    }
}

/// The kernel's ACL format: a version (2), then entries of tag (u16), permissions (u16) and
/// id (u32), little-endian.
fn parse_acl(b: &[u8]) -> Option<Acl> {
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const GROUP: u16 = 0x08;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    if b.len() < 4 || u32::from_le_bytes(b[..4].try_into().ok()?) != 2 {
        return None;
    }
    let mut acl = Acl {
        users: vec![],
        group_obj: 0,
        groups: vec![],
        mask: None,
        other: 0,
    };
    for e in b[4..].as_chunks::<8>().0 {
        let tag = u16::from_le_bytes([e[0], e[1]]);
        let perm = u16::from_le_bytes([e[2], e[3]]) as u32;
        let id = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
        match tag {
            USER => acl.users.push((id, perm)),
            GROUP_OBJ => acl.group_obj = perm,
            GROUP => acl.groups.push((id, perm)),
            MASK => acl.mask = Some(perm),
            OTHER => acl.other = perm,
            _ => {}
        }
    }
    Some(acl)
}

/// The POSIX ACL of `p`: Ok(None) if it has none, Err if its filesystem has no POSIX ACLs (NFSv4,
/// Lustre without `acl`).
fn read_acl(p: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let name = c"system.posix_acl_access";
    let path = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let get = |buf: &mut [u8]| unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    // its size first (an ACL can have many entries); again if it grew in between
    for _ in 0..3 {
        let size = get(&mut []);
        if size < 0 {
            break;
        }
        let mut buf = vec![0u8; size as usize];
        let n = get(&mut buf);
        if n >= 0 {
            buf.truncate(n as usize);
            return Ok(Some(buf));
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ERANGE) {
            break;
        }
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENODATA) => Ok(None),
        _ => Err(e),
    }
}

/// Whether `setfacl` could give a group access to `d`: its filesystem has POSIX ACLs, and the
/// tool is installed.
fn setfacl_works(d: &Path) -> bool {
    read_acl(d).is_ok() && crate::util::which("setfacl").is_some()
}

/// The directories on the way to `p` (and to its resolved path, for a path through a link)
/// that `aud` can't enter, except those in `fixed` (which sharing opens itself).
fn blocked_on_the_way(p: &Path, aud: &Audience, fixed: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    let real = crate::util::canonical(p);
    // (their resolved paths too: the walk below goes along both)
    let fixed: Vec<PathBuf> = fixed
        .iter()
        .flat_map(|f| [f.clone(), crate::util::canonical(f)])
        .collect();
    for path in [p.to_path_buf(), real] {
        for d in path.ancestors().skip(1) {
            if d == Path::new("/") || fixed.iter().any(|f| f == d) || out.iter().any(|o| o == d) {
                continue;
            }
            if let Ok(m) = fs::metadata(d) {
                if !path_allows(d, &m, aud, 0o1) {
                    out.push(d.to_path_buf());
                }
            }
        }
    }
    out
}

/// One thing those an env is shared with need, as checked.
#[derive(Debug)]
pub(crate) struct Check {
    /// what it is ("the env", "the cvenv binary the shims run", ...)
    pub what: &'static str,
    pub path: PathBuf,
    /// None: fine; else what is wrong and how to fix it
    pub problem: Option<(String, String)>,
    /// a problem that only limits them (they can use the env, not everything of it)
    pub minor: bool,
}

/// The fix for directories `dirs` that `aud` can't enter: chmod them (group bits help only
/// where a directory is the group's; elsewhere an ACL entry for the group does, where the
/// filesystem has ACLs, else letting everyone enter), or ask their owner.
fn enter_fix(dirs: &[PathBuf], aud: &Audience) -> String {
    use std::os::unix::fs::MetadataExt;
    let list = |ds: &[&PathBuf]| {
        ds.iter()
            .map(|d| crate::util::qp(d))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let cmd = if aud.world {
        // everyone: the "other" and group bits; where an ACL decides, its entries
        let mut cmds = vec![];
        let mut plain = vec![];
        for d in dirs {
            match world_acl_fix(d) {
                Some(fix) => cmds.push(format!("setfacl -m {} {}", fix, crate::util::qp(d))),
                None => plain.push(d),
            }
        }
        if !plain.is_empty() {
            cmds.insert(0, format!("chmod go+x {}", list(&plain)));
        }
        cmds.join(" && ")
    } else {
        let (theirs, other): (Vec<&PathBuf>, Vec<&PathBuf>) = dirs
            .iter()
            .partition(|d| fs::metadata(d).is_ok_and(|m| m.gid() == aud.gid));
        let mut cmds = vec![];
        if !theirs.is_empty() {
            cmds.push(format!("chmod g+x {}", list(&theirs)));
        }
        let (acl, plain): (Vec<&PathBuf>, Vec<&PathBuf>) =
            other.into_iter().partition(|d| setfacl_works(d));
        if !acl.is_empty() {
            let name = group_name(aud.gid).unwrap_or_else(|| aud.gid.to_string());
            cmds.push(format!("setfacl -m g:{}:x {}", name, list(&acl)));
        }
        if !plain.is_empty() {
            // (not the group's, no ACLs: entering, not listing, for everyone)
            cmds.push(format!("chmod o+x {}", list(&plain)));
        }
        cmds.join(" && ")
    };
    if dirs
        .iter()
        .any(|d| crate::util::owned_by_me(d) == Some(false))
    {
        format!("`{}` (by their owner: not all of them are yours)", cmd)
    } else {
        format!("`{}`", cmd)
    }
}

/// The `setfacl -m` entries that let everyone enter the directory `d`, if it has an ACL: x for
/// every entry (named users but its owner and root, the groups, the mask, "other") that lacks
/// it, keeping what they grant.
fn world_acl_fix(d: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let acl = read_acl(d).ok().flatten().and_then(|b| parse_acl(&b))?;
    let owner = fs::metadata(d).ok()?.uid();
    let entries = world_acl_entries(&acl, owner);
    (!entries.is_empty()).then(|| entries.join(","))
}

/// ACL permissions `p` as `setfacl` writes them (`r-x`).
fn perm_str(p: u32) -> String {
    format!(
        "{}{}{}",
        if p & 4 != 0 { "r" } else { "-" },
        if p & 2 != 0 { "w" } else { "-" },
        if p & 1 != 0 { "x" } else { "-" }
    )
}

/// ACL permissions `p` with x added (`r-x`).
fn with_x(p: u32) -> String {
    perm_str(p | 1)
}

fn world_acl_entries(acl: &Acl, owner: u32) -> Vec<String> {
    let rwx = with_x;
    let mut entries = vec![];
    for &(uid, p) in &acl.users {
        if uid != owner && uid != 0 && p & 1 == 0 {
            entries.push(format!("u:{}:{}", uid, rwx(p)));
        }
    }
    if acl.group_obj & 1 == 0 {
        entries.push(format!("g::{}", rwx(acl.group_obj)));
    }
    for &(gid, p) in &acl.groups {
        if p & 1 == 0 {
            entries.push(format!("g:{}:{}", gid, rwx(p)));
        }
    }
    if let Some(m) = acl.mask.filter(|m| m & 1 == 0) {
        entries.push(format!("m::{}", rwx(m)));
    }
    if acl.other & 1 == 0 {
        entries.push(format!("o::{}", rwx(acl.other)));
    }
    entries
}

fn blocked_problem(dirs: &[PathBuf], aud: &Audience) -> Option<(String, String)> {
    (!dirs.is_empty()).then(|| {
        (
            format!(
                "{} can't enter {}",
                aud.label,
                dirs.iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            enter_fix(dirs, aud),
        )
    })
}

/// What the shims of a shared env will run: the cvenv binary and squashfuse (None: theirs).
/// `update`: bring the `shared-install` copy up to date first (`cvenv share`); else look at it
/// as it is (`--check` changes nothing; a copy that doesn't exist yet would be made readable).
fn shared_tools(update: bool, planned: Option<&Path>) -> (PathBuf, Option<PathBuf>) {
    let own_sq = || Backend::Squashfuse.require_tool().ok();
    // the copy `sync_shared_install` makes in the copy dir `d` of a squashfuse installation.sh
    // unpacked
    let copied_sq = |d: &Path| {
        let sq = crate::config::value("squashfuse").map(|v| crate::util::expand(&v))?;
        let repo = crate::config::repo_dir()?;
        sq.starts_with(repo.join("opt"))
            .then(|| sq.strip_prefix(&repo).ok().map(|rel| d.join(rel)))
            .flatten()
    };
    // `--check` where `cvenv share` would set `shared-install` itself: the copies it would
    // make
    if let Some(dir) = planned.filter(|_| !update) {
        let d = dir.join(crate::util::username());
        return (d.join("bin/cvenv"), copied_sq(&d).or_else(own_sq));
    }
    if update {
        return match shared_install() {
            Some(s) => (s.exe, s.squashfuse.or_else(own_sq)),
            None => (crate::config::exe_path(), own_sq()),
        };
    }
    match shared_install_dir() {
        Some(d) => {
            let conf = fs::read_to_string(d.join("etc/install.conf")).unwrap_or_default();
            let sq = conf
                .lines()
                .find_map(|l| l.trim().strip_prefix("export CVENV_INSTALL_SQUASHFUSE="))
                .map(|v| PathBuf::from(crate::config::unquote_shell(v.trim())))
                .filter(|p| !p.as_os_str().is_empty());
            // (no copy yet: the one sharing will make)
            (
                d.join("bin/cvenv"),
                sq.or_else(|| copied_sq(&d)).or_else(own_sq),
            )
        }
        None => (crate::config::exe_path(), own_sq()),
    }
}

/// Whether `aud` could run `f`, or (a `shared-install` copy not made yet) reach the directory
/// it would be made in.
fn can_run_or_make(f: &Path, aud: &Audience) -> bool {
    if f.exists() {
        return can_run(f, aud);
    }
    let base = f.ancestors().find(|a| a.exists()).unwrap_or(Path::new("/"));
    can_reach_dir(base, aud)
}

/// Whether `aud` can run the file `f` (read and execute it, and reach it).
pub(crate) fn can_run(f: &Path, aud: &Audience) -> bool {
    fs::metadata(f).is_ok_and(|m| path_allows(f, &m, aud, 0o5))
        && blocked_on_the_way(f, aud, &[]).is_empty()
}

/// Everything `aud` needs to use `e` once it is shared: the directories on the way to the env
/// (the env itself is opened by sharing), the cvenv binary its shims run, squashfuse, the
/// directories on the way to the image's mount point (the mount point and its two parents
/// are opened by sharing, where they are yours) and to the manifest.
/// `planned`: the `shared-install` directory `cvenv share` would set (for `--check`).
pub(crate) fn check(
    e: &Env,
    companions: &[Env],
    aud: &Audience,
    update: bool,
    planned: Option<&Path>,
) -> Vec<Check> {
    let (exe, shared_sq) = shared_tools(update, planned);
    let mut out = vec![];
    out.push(Check {
        what: "the env",
        path: e.path.clone(),
        problem: blocked_problem(&blocked_on_the_way(&e.path, aud, &[]), aud),
        minor: false,
    });
    out.push(Check {
        what: "the cvenv binary its commands run",
        problem: (!can_run_or_make(&exe, aud)).then(|| {
            (
                format!("{} can't run {}", aud.label, exe.display()),
                "`cvenv config set shared-install DIR` (a directory they can read): `cvenv \
                 share` keeps a copy of cvenv there for them"
                    .into(),
            )
        }),
        path: exe,
        minor: false,
    });
    let squashfuse = e.backend() == Backend::Squashfuse && e.built();
    if squashfuse {
        if let Some(sq) = shared_sq {
            out.push(Check {
                what: "squashfuse",
                problem: (!can_run_or_make(&sq, aud)).then(|| {
                    (
                        format!("{} can't run {}", aud.label, sq.display()),
                        "`cvenv config set shared-install DIR` (it copies squashfuse too), or \
                         `cvenv config set squashfuse PATH` to one they can run"
                            .into(),
                    )
                }),
                path: sq,
                minor: false,
            });
        }
    }
    out.extend(mount_point_check(e, e, aud, MOUNT_POINT));
    // a companion's image may still be mounted where they can't reach (built under an older
    // mount root); `--rebuild` moves those too
    for c in companions {
        out.extend(mount_point_check(c, e, aud, COMPANION_MOUNT_POINT));
    }
    if e.is_pixi() && !e.manifest_inside() && e.companion_of.is_none() {
        let md = e.manifest_dir();
        let blocked = blocked_on_the_way(&md, aud, &[]);
        let tasks = !crate::env::tasks_for(e, &e.pixi_env, crate::env::host_platform()).is_empty();
        out.push(Check {
            what: "the manifest",
            problem: blocked_problem(&blocked, aud).map(|(msg, fix)| {
                (
                    format!(
                        "{}: they can run the env's commands (its settings are kept in the env), \
                         but {}not rebuild it",
                        msg,
                        if tasks {
                            "not its pixi tasks, and "
                        } else {
                            ""
                        }
                    ),
                    fix,
                )
            }),
            path: md,
            minor: true,
        });
    }
    out.extend(members_kept_out(&out, aud));
    out
}

/// Members of `aud`'s group that a named-user ACL entry of their own keeps out of a path of
/// `checks` (or a directory on the way: also those sharing opens, which its chmod can't open
/// to them): a minor problem, as such an entry may be deliberate. None for everyone (their
/// entries are among everyone's), or if there are none.
fn members_kept_out(checks: &[Check], aud: &Audience) -> Option<Check> {
    use std::os::unix::fs::MetadataExt;
    if aud.world {
        return None;
    }
    // path, what they need there, and the members its entries keep from it (uid, perms)
    type KeptOut = (PathBuf, u32, Vec<(u32, u32)>);
    let mut found: Vec<KeptOut> = vec![];
    let mut seen: Vec<PathBuf> = vec![];
    for c in checks {
        for path in [c.path.clone(), crate::util::canonical(&c.path)] {
            for (i, d) in path.ancestors().enumerate() {
                if seen.iter().any(|s| s == d) {
                    continue;
                }
                seen.push(d.to_path_buf());
                let Ok(m) = fs::metadata(d) else {
                    continue;
                };
                // the path itself: read (and run a program); on the way: enter
                let need = if i == 0 && m.is_file() { 0o5 } else { 0o1 };
                if let Some(acl) = effective_acl(d, &m) {
                    let denied = denied_members(&acl, m.gid(), aud, need);
                    if !denied.is_empty() {
                        found.push((d.to_path_buf(), need, denied));
                    }
                }
            }
        }
    }
    let first = found.first()?.0.clone();
    let names = |ds: &[(u32, u32)]| {
        ds.iter()
            .map(|&(uid, _)| crate::util::user_label(uid))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let msg = found
        .iter()
        .map(|(d, _, ds)| format!("{} can't reach {}", names(ds), d.display()))
        .collect::<Vec<_>>()
        .join("; ");
    let fix = if crate::util::which("setfacl").is_some() {
        let cmds = found
            .iter()
            .map(|(d, need, ds)| {
                let entries: Vec<String> = ds
                    .iter()
                    .map(|&(uid, p)| format!("u:{}:{}", uid, perm_str(p | need)))
                    .collect();
                format!("setfacl -m {} {}", entries.join(","), crate::util::qp(d))
            })
            .collect::<Vec<_>>()
            .join(" && ");
        let others = found
            .iter()
            .any(|(d, _, _)| crate::util::owned_by_me(d) == Some(false));
        format!(
            "if that isn't deliberate, `{}`{}",
            cmds,
            if others {
                " (by their owner: not all of them are yours)"
            } else {
                ""
            }
        )
    } else {
        "if that isn't deliberate, their owner can change those entries (setfacl)".into()
    };
    Some(Check {
        what: "members kept out by an ACL entry of their own",
        problem: Some((
            format!("{}: an ACL entry of their own keeps them out", msg),
            fix,
        )),
        path: first,
        minor: true,
    })
}

/// `what` of the check of the env's own mount point, and of a companion's (`--rebuild` fixes
/// both).
pub(crate) const MOUNT_POINT: &str = "the image's mount point";
pub(crate) const COMPANION_MOUNT_POINT: &str = "a companion image's mount point";

/// Whether `aud` can reach the mount point of `env`'s image (`env` itself, or a companion of
/// `primary`'s). None: it has none (not a built squashfuse env).
fn mount_point_check(
    env: &Env,
    primary: &Env,
    aud: &Audience,
    what: &'static str,
) -> Option<Check> {
    if env.backend() != Backend::Squashfuse || !env.built() {
        return None;
    }
    let mp = env.meta().and_then(|m| {
        if env.kind == Kind::WrapInstall {
            m.install_path
        } else {
            m.mount_dir
        }
    })?;
    // sharing opens `<mount-root>/<id>` and the mount root where they are yours
    let fixed: Vec<PathBuf> = if env.kind == Kind::WrapInstall {
        vec![]
    } else {
        mp.ancestors()
            .skip(1)
            .take(2)
            .filter(|d| opened_by_sharing(d, aud))
            .map(Path::to_path_buf)
            .collect()
    };
    let blocked = blocked_on_the_way(&mp, aud, &fixed);
    // (a wrap-install env is mounted at its original tree: a rebuild doesn't move it)
    let movable = env.kind != Kind::WrapInstall;
    Some(Check {
        what,
        problem: blocked_problem(&blocked, aud).map(|(msg, fix)| {
            if !movable {
                return (msg, fix);
            }
            (
                msg,
                format!(
                    "{}; or mount it where they can: `cvenv share {} --rebuild` (after \
                     `cvenv config set mount-root DIR` if they can't reach {} either)",
                    fix,
                    primary.selector(),
                    squash::mount_root().display()
                ),
            )
        }),
        path: mp,
        minor: false,
    })
}

/// Whether `aud` could reach a mount root `root` once shared: the directories on the way, and
/// it, unless sharing opens it to them.
pub(crate) fn mount_root_reachable(root: &Path, aud: &Audience) -> bool {
    blocked_on_the_way(root, aud, &[]).is_empty()
        && (opened_by_sharing(root, aud) || can_reach_dir(root, aud))
}

/// Whether sharing lets `aud` enter the directory `d` (as `open_mount_point` does): it is
/// yours, and everyone may enter it then, or it gets their group, or already has it (else
/// `g+x` only opens it to its own group).
fn opened_by_sharing(d: &Path, aud: &Audience) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = fs::metadata(d) else {
        return false;
    };
    if crate::util::owned_by_me(d) != Some(true)
        || !(aud.world || aud.regroups || m.gid() == aud.gid)
    {
        return false;
    }
    // with an ACL, its chmod only sets the mask (and "other"): entries that keep them out
    // stay (an owning group's without x, ...)
    match effective_acl(d, &m) {
        Some(acl) => acl_lets_in(
            &acl_after_sharing(acl, aud),
            if aud.regroups { aud.gid } else { m.gid() },
            &m,
            aud,
            0o1,
        ),
        None => true,
    }
}

/// `acl` as sharing's `chmod g+x` (and, for everyone, `o+x`) leaves it.
fn acl_after_sharing(mut acl: Acl, aud: &Audience) -> Acl {
    acl.mask = acl.mask.map(|m| m | 0o1);
    if aud.world {
        acl.other |= 0o1;
    }
    acl
}

/// Whether `aud` can reach the directory `d` (enter every directory on the way, and it).
pub(crate) fn can_reach_dir(d: &Path, aud: &Audience) -> bool {
    blocked_on_the_way(d, aud, &[]).is_empty()
        && fs::metadata(d).map_or(true, |m| path_allows(d, &m, aud, 0o1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn sharing_opens_your_directories_only_to_their_group_or_with_one() {
        use std::os::unix::fs::MetadataExt;
        let t = TempDir::new("cvenv-share-open");
        let own = fs::metadata(t.path()).unwrap().gid();
        let aud = |gid, world, regroups| Audience {
            gid,
            world,
            regroups,
            label: "g".into(),
        };
        let other = own.wrapping_add(1);
        // `g+x` opens it to its own group, not to another one
        assert!(opened_by_sharing(t.path(), &aud(own, false, false)));
        assert!(!opened_by_sharing(t.path(), &aud(other, false, false)));
        // `--group` gives it theirs; `--world` lets everyone in
        assert!(opened_by_sharing(t.path(), &aud(other, false, true)));
        assert!(opened_by_sharing(t.path(), &aud(other, true, false)));
        // with an ACL, `chmod g+x` only sets the mask: the owning group's entry without x
        // keeps them out still
        let acl = Acl {
            users: vec![],
            group_obj: 4,
            groups: vec![],
            mask: Some(4),
            other: 0,
        };
        let after = acl_after_sharing(acl, &aud(own, false, false));
        assert_eq!(after.mask, Some(5));
        assert!(!after.allows(own, &aud(own, false, false), 0o1));
        let fine = Acl {
            group_obj: 5,
            ..after
        };
        assert!(fine.allows(own, &aud(own, false, false), 0o1));
        // not yours: sharing can't change it (as root, `/` is yours)
        if unsafe { libc::geteuid() } != 0 {
            assert!(!opened_by_sharing(Path::new("/"), &aud(0, true, true)));
        }
    }

    #[test]
    fn group_members_with_an_entry_of_their_own_go_by_it() {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let g = |gid| Audience {
            gid,
            world: false,
            regroups: false,
            label: "g".into(),
        };
        // (no passwd entry, e.g. a sandbox: membership can't be told)
        if !in_group(uid, gid) {
            return;
        }
        assert!(!in_group(uid, u32::MAX - 7));
        // the group may enter (g::r-x), but this member's own entry (---) keeps them out
        let acl = Acl {
            users: vec![(uid, 0), (u32::MAX - 9, 0)],
            group_obj: 5,
            groups: vec![],
            mask: Some(5),
            other: 0,
        };
        assert!(acl.allows(gid, &g(gid), 0o1));
        assert_eq!(denied_members(&acl, gid, &g(gid), 0o1), [(uid, 0)]);
        // not one of theirs, or an entry that lets them in: not denied
        assert!(denied_members(&acl, gid, &g(u32::MAX - 7), 0o1).is_empty());
        let open = Acl {
            users: vec![(uid, 1)],
            ..acl
        };
        assert!(denied_members(&open, gid, &g(gid), 0o1).is_empty());
        assert_eq!(with_x(4), "r-x");
        assert_eq!(perm_str(0o1 | 0o5), "r-x");
        // only the mask keeps them out (sharing's chmod sets it): not reported
        let masked = Acl {
            users: vec![(uid, 7)],
            mask: Some(4),
            ..open
        };
        assert!(denied_members(&masked, gid, &g(gid), 0o4).is_empty());
        // the whole group is kept out: reported for the group, not for them
        let shut = Acl {
            users: vec![(uid, 0)],
            group_obj: 0,
            groups: vec![],
            mask: None,
            other: 0,
        };
        assert!(denied_members(&shut, gid, &g(gid), 0o1).is_empty());
    }

    #[test]
    fn access_goes_by_the_files_group_and_acl() {
        let g = |gid| Audience {
            gid,
            world: false,
            regroups: false,
            label: "g".into(),
        };
        // a member of group 100, on a file of group 100 (group bits) or of another (other bits)
        assert!(allows(0o750, 100, &g(100), 0o5));
        assert!(!allows(0o750, 200, &g(100), 0o1));
        assert!(allows(0o751, 200, &g(100), 0o1));
        let world = Audience {
            gid: 100,
            world: true,
            regroups: false,
            label: "everyone".into(),
        };
        assert!(!allows(0o750, 100, &world, 0o1));
        assert!(allows(0o755, 100, &world, 0o5));
        // the file's group go by the group bits: 0701 keeps them out
        assert!(!allows(0o701, 100, &world, 0o1));
        assert_eq!(parse_getent_gid("lab:x:4242:alice,bob\n"), Some(4242));
        assert_eq!(parse_getent_gid(""), None);
        // version 2; user_obj rwx, group 4242 r-x, mask --x, other ---
        let acl: Vec<u8> = [2u32.to_le_bytes().to_vec()]
            .into_iter()
            .chain(
                [
                    (0x01u16, 7u16, 0u32),
                    (0x08, 5, 4242),
                    (0x10, 1, 0),
                    (0x20, 0, 0),
                ]
                .map(|(t, p, id)| {
                    [
                        t.to_le_bytes().to_vec(),
                        p.to_le_bytes().to_vec(),
                        id.to_le_bytes().to_vec(),
                    ]
                    .concat()
                }),
            )
            .flatten()
            .collect();
        let acl = parse_acl(&acl).unwrap();
        // the named entry for 4242 grants r-x, limited by the mask to --x
        assert!(acl.allows(100, &g(4242), 0o1));
        assert!(!acl.allows(100, &g(4242), 0o4));
        // the owning group's entry (---) matches group 100: no fallback to "other"
        assert!(!acl.allows(100, &g(100), 0o1));
        // no entry matches group 7: "other" (---) decides
        assert!(!acl.allows(100, &g(7), 0o1));
        assert_eq!(parse_acl(&[1, 0, 0, 0]), None);
        // mode 0700 + `setfacl -m g:4242:rx` shows as 0750 (the mask), but the owning group
        // 100 has nothing
        let acl = Acl {
            users: vec![],
            group_obj: 0,
            groups: vec![(4242, 5)],
            mask: Some(5),
            other: 1,
        };
        assert!(!acl.allows(100, &g(100), 0o1));
        assert!(acl.allows(100, &g(4242), 0o5));
        // everyone: "other" lets them in, but not the owning group's entry
        let world = Audience {
            gid: 100,
            world: true,
            regroups: false,
            label: "everyone".into(),
        };
        assert!(!acl.allows(100, &world, 0o1));
        let open = Acl {
            users: vec![],
            group_obj: 1,
            groups: vec![(4242, 5)],
            mask: Some(5),
            other: 1,
        };
        assert!(open.allows(100, &world, 0o1));
        // a named user denied (`setfacl -m u:4321:-`) is among everyone
        let user_denied = Acl {
            users: vec![(4321, 0)],
            ..open
        };
        assert!(!user_denied.allows(100, &world, 0o1));
        assert!(!user_denied.allows_others(0o1));
        // the fix for everyone: x for the named user (not the owner 1000, not root), the
        // owning group and the mask, keeping their r and w
        let fix = Acl {
            users: vec![(4321, 4), (1000, 0), (0, 0)],
            group_obj: 4,
            groups: vec![(4242, 5)],
            mask: Some(4),
            other: 1,
        };
        assert_eq!(
            world_acl_entries(&fix, 1000),
            ["u:4321:r-x", "g::r-x", "m::r-x"]
        );
        // an entry that denies a group doesn't fall back to "other" (--x)
        let deny = Acl {
            users: vec![],
            group_obj: 5,
            groups: vec![(4242, 0)],
            mask: Some(5),
            other: 1,
        };
        assert!(!deny.allows(100, &g(4242), 0o1));
        assert!(deny.allows(100, &g(7), 0o1));
    }

    #[test]
    fn tree_commands_skip_symlinks() {
        let d = TempDir::new("share");
        fs::create_dir_all(d.join("inner-bin")).unwrap();
        fs::write(d.join("file"), "x").unwrap();
        fs::set_permissions(d.join("file"), fs::Permissions::from_mode(0o600)).unwrap();
        // like inner-bin: a link to a path that only exists inside the image
        std::os::unix::fs::symlink("/opt/cvenv/no/such/python", d.join("inner-bin/python"))
            .unwrap();
        // like a shim: a link to a file whose mode must not change
        let target = d.join("target");
        fs::write(&target, "y").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let outside = d.join("outside");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&target, outside.join("shim")).unwrap();
        assert!(tree_cmd(&d.join("inner-bin"), &[], &["chmod", "g+rX"]).unwrap());
        assert!(tree_cmd(&outside, &[], &["chmod", "g+rX"]).unwrap());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&target), 0o700, "the link's target was changed");
        assert!(tree_cmd(&d, &[], &["chmod", "g+rX"]).unwrap());
        assert_eq!(mode(&d.join("file")), 0o640);
        // a root that is a link (an env registered through one): its tree is changed
        let real = d.join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("f"), "z").unwrap();
        fs::set_permissions(real.join("f"), fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, d.join("env-link")).unwrap();
        assert!(tree_cmd(&d.join("env-link"), &[], &["chmod", "g+rX"]).unwrap());
        assert_eq!(mode(&real.join("f")), 0o640, "a linked root was skipped");
    }

    fn setup_shared_install_fixture(d: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let repo = d.join("home/.cvenv");
        let sq = repo.join("opt/squashfuse/usr/bin/squashfuse_ll");
        fs::create_dir_all(sq.parent().unwrap()).unwrap();
        fs::create_dir_all(repo.join("bin")).unwrap();
        fs::create_dir_all(repo.join("etc")).unwrap();
        fs::write(&sq, "sq").unwrap();
        fs::set_permissions(&sq, fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(sq.parent().unwrap(), fs::Permissions::from_mode(0o775)).unwrap();
        let exe = repo.join("bin/cvenv");
        fs::write(&exe, "v1").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            repo.join("etc/install.conf"),
            format!(
                "# Written by installation.sh\nexport CVENV_INSTALL_PIXI=/home/me/.pixi/bin/pixi\n\
                 export CVENV_INSTALL_SQUASHFUSE={}\n",
                sq.display()
            ),
        )
        .unwrap();
        let lab = d.join("lab");
        fs::create_dir_all(&lab).unwrap();
        fs::write(lab.join("notes"), "private").unwrap();
        fs::set_permissions(lab.join("notes"), fs::Permissions::from_mode(0o600)).unwrap();
        (repo, exe, sq, lab)
    }

    #[test]
    fn shared_install_copies_cvenv_and_squashfuse() {
        let d = TempDir::new("sharedinst");
        let (repo, exe, sq, lab) = setup_shared_install_fixture(&d);
        let shared = lab.join("new/me");
        let s = sync_shared_install(&shared, &exe, Some(&repo), Some(sq.clone())).unwrap();
        assert!(s.changed);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&lab.join("new")) & 0o555, 0o555, "others can enter it");
        assert_eq!(mode(&shared), 0o755);
        assert_eq!(mode(&shared.join("bin")), 0o755);
        assert_eq!(mode(&shared.join("opt/squashfuse/usr/bin")), 0o755);
        assert_eq!(s.exe, shared.join("bin/cvenv"));
        assert_eq!(fs::read_to_string(&s.exe).unwrap(), "v1");
        let shared_sq = shared.join("opt/squashfuse/usr/bin/squashfuse_ll");
        assert_eq!(s.squashfuse.as_deref(), Some(shared_sq.as_path()));
        assert_eq!(mode(&s.exe), 0o755, "others can run the copy");
        assert_eq!(mode(&shared_sq), 0o755);
        assert_eq!(mode(&shared.join("etc/install.conf")), 0o644);
        assert_eq!(
            mode(&lab.join("notes")),
            0o600,
            "only what cvenv writes is opened"
        );
        let conf = fs::read_to_string(shared.join("etc/install.conf")).unwrap();
        assert!(conf.contains("CVENV_INSTALL_PIXI=/home/me/.pixi/bin/pixi"));
        assert!(conf.contains(&format!("CVENV_INSTALL_SQUASHFUSE={}", shared_sq.display())));
        assert!(!conf.contains(&sq.display().to_string()));
    }

    #[test]
    fn shared_install_updates_when_inputs_change_and_is_idempotent() {
        let d = TempDir::new("sharedinst-upd");
        let (repo, exe, sq, lab) = setup_shared_install_fixture(&d);
        let shared = lab.join("me");
        let sync = |e: &Path| sync_shared_install(&shared, e, Some(&repo), Some(sq.clone()));
        let s = sync(&exe).unwrap();
        assert!(s.changed);
        let shared_sq = shared.join("opt/squashfuse/usr/bin/squashfuse_ll");
        // up to date: nothing is rewritten
        assert!(!sync(&exe).unwrap().changed);
        // a new version (self-update) replaces the copy
        fs::write(&exe, "v2!").unwrap();
        assert!(sync(&exe).unwrap().changed);
        assert_eq!(fs::read_to_string(&s.exe).unwrap(), "v2!");
        // so does a new squashfuse (installation.sh run again)
        fs::write(&sq, "sq v2").unwrap();
        assert!(sync(&exe).unwrap().changed);
        assert_eq!(fs::read_to_string(&shared_sq).unwrap(), "sq v2");
        let opt: Vec<_> = fs::read_dir(shared.join("opt")).unwrap().collect();
        assert_eq!(opt.len(), 1, "no old or temporary trees left behind");
        // the copy itself running: left alone
        let again =
            sync_shared_install(&shared, &s.exe, Some(&shared), Some(shared_sq.clone())).unwrap();
        assert!(!again.changed);
        assert_eq!(again.squashfuse.as_deref(), Some(shared_sq.as_path()));
    }

    #[test]
    fn read_only_shares_drop_write_bits() {
        let d = TempDir::new("share-ro");
        fs::create_dir_all(d.join("sub")).unwrap();
        let f = d.join("sub/f");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        // (world, read_only, file before, file after, dir after); the dir starts as 2770,
        // as left by a umask of 0002 and `share --group`
        let cases = [
            (false, false, 0o660, 0o660, 0o2770),
            (false, true, 0o660, 0o640, 0o2750),
            (true, false, 0o666, 0o666, 0o2775),
            (true, true, 0o666, 0o644, 0o2755),
        ];
        for (world, ro, before, want_file, want_dir) in cases {
            fs::write(&f, "x").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(before)).unwrap();
            fs::set_permissions(d.join("sub"), fs::Permissions::from_mode(0o2770)).unwrap();
            assert!(tree_cmd(&d, &[], &["chmod", tree_mode(world, ro)]).unwrap());
            assert_eq!(mode(&f), want_file, "world={world} ro={ro}");
            let dir = fs::metadata(d.join("sub")).unwrap().permissions().mode() & 0o7777;
            assert_eq!(dir, want_dir, "world={world} ro={ro}");
        }
    }

    #[test]
    fn targets_and_make_private_handle_pixi_companion_and_wrap_install() {
        let d = TempDir::new("share-targets");
        let proj = d.join("proj");
        let env_dir = d.join("store/app");
        let mnt = d.join("mnt/id/b1");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(env_dir.join(crate::env::ART_DIR)).unwrap();
        fs::create_dir_all(&mnt).unwrap();
        fs::write(env_dir.join(crate::env::ART_DIR).join("image-b1.sqfs"), "").unwrap();

        let env = Env::new(
            "app",
            &crate::env::Record {
                path: env_dir.clone(),
                manifest: proj.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let meta = crate::env::Meta {
            backend: Backend::Squashfuse,
            kind: Kind::Pixi,
            squash_image: Some("image-b1.sqfs".into()),
            mount_dir: Some(mnt.clone()),
            ..Default::default()
        };
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        let (tgts, mnts) = targets(&env);
        // external project dir included for primary env, plus squashfuse mount_dir
        assert_eq!(tgts, vec![env_dir.clone(), proj.clone()]);
        assert_eq!(mnts, vec![mnt.clone()]);

        // companion env excludes the project dir (shared with primary)
        let mut comp = Env::new(
            "app.ci",
            &crate::env::Record {
                path: env_dir.clone(),
                manifest: proj.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "ci".into(),
                created: None,
            },
        );
        comp.companion_of = Some(crate::env::CompanionOf {
            name: "app".into(),
            rebuild_hint: "cvenv rebuild".into(),
        });
        let (ct, _) = targets(&comp);
        assert_eq!(ct, vec![env_dir.clone()]);

        // make_private closes env dir (go-rwx) while leaving squashfuse mount point 0711
        fs::set_permissions(&env_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&mnt, fs::Permissions::from_mode(0o775)).unwrap();
        make_private(&env).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&env_dir) & 0o077, 0);
        assert_eq!(mode(&mnt), crate::squash::PRIVATE_MOUNT_MODE);
        assert_eq!(env.share_record(), Some(None));
    }
}
