//! `cvenv share`: open an env to your group (or everyone), keep it open across rebuilds
//! (the setting is recorded in env.json and re-applied after every build), and close it
//! again (`--private`).

use crate::env::{Backend, Env, Kind, ShareSpec};
use crate::squash::{self, MountState};
use crate::util::{info, q, same_path, unique_tmp, warn, warn_hint};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Marker in a directory replaced by `wrap-install --replace` (see wrap.rs).
pub const STUB_MARKER: &str = ".cvenv-wrapped";

/// `CMD ARGS -R`-like over a tree, without entering mounts (squashfuse images mounted
/// under `.cvenv/mnt/` or anywhere else are read-only and not part of the tree).
/// `select` narrows what CMD runs on (e.g. `["-type", "d"]`). Symlinks are skipped: chgrp and
/// chmod would act on their targets (`inner-bin/*` point into the image and don't resolve on
/// the host; the shims lead to the cvenv binary), and their own permissions don't matter.
pub fn tree_cmd(root: &Path, select: &[&str], cmd: &[&str]) -> Result<bool> {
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
pub fn is_stub(replaced: bool, ip: &Path) -> bool {
    replaced || ip.join(STUB_MARKER).exists()
}

/// What sharing touches: (trees made readable, squashfuse mount points made mountable).
pub fn targets(e: &Env) -> (Vec<PathBuf>, Vec<PathBuf>) {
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
pub fn apply(e: &Env, spec: &ShareSpec, verbose: bool) -> Result<()> {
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
            if !tree_cmd(t, &[], &["chgrp", g])? {
                fail(format!("chgrp -R {} {} failed", g, t.display()))?;
            }
            // new files (rebuilds, `cvenv add`, ...) inherit the group; directories only:
            // setgid on a regular file means something else
            if !tree_cmd(t, &["-type", "d"], &["chmod", "g+s"])? {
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
        } else {
            warn(&format!(
                "could not open the mount point {} to {} (mounted on this node?); others can't \
                 mount the image until it is",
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
pub fn open_mount_point(mp: &Path, spec: &ShareSpec, wrap_install: bool) -> bool {
    let group = spec.group.as_deref();
    if !wrap_install {
        // `<mount-root>/<env-id>` and `<mount-root>` must be enterable (best effort:
        // the mount root may belong to someone else)
        for d in mp.ancestors().skip(1).take(2) {
            // group traversal only with the share's group (else it opens our primary group)
            let group_ok = group.is_none_or(|g| run("chgrp", &[g], d));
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
        }
        // the mount point is the user's own tree for wrap-install envs: leave its group.
        // Without the group, group bits would open it to our primary group instead.
        if group.is_some_and(|g| !run("chgrp", &[g], mp)) {
            return false;
        }
    }
    // r: `read_dir` to check the mount; w: fusermount needs it; x: to enter it
    let w = if spec.world { "g+rwx,o+rwx" } else { "g+rwx" };
    squash::state(mp) == MountState::NotMounted && run("chmod", &[w], mp)
}

/// Let `spec`'s users read the file `f` (a new image, before commands switch to it).
pub fn open_file(f: &Path, spec: &ShareSpec) -> bool {
    if spec
        .group
        .as_deref()
        .is_some_and(|g| !run("chgrp", &[g], f))
    {
        return false;
    }
    run("chmod", &[if spec.world { "g+r,o+r" } else { "g+r" }], f)
}

/// The `shared-install` directory, for those you share envs with when they can't reach your
/// own cvenv (e.g. in a private home): a copy of cvenv that shared envs' shims run, a copy of
/// the squashfuse installation.sh unpacked, and an install.conf pointing at it.
#[derive(Clone)]
pub struct SharedInstall {
    pub exe: PathBuf,
    /// The squashfuse others get (None: they find their own)
    pub squashfuse: Option<PathBuf>,
    /// Whether this update changed anything
    pub changed: bool,
}

/// `<shared-install>/<user>`: every owner gets their own copy, so several can point
/// `shared-install` at the same lab directory.
pub fn shared_install_dir() -> Option<PathBuf> {
    let base = crate::util::expand(&crate::config::value("shared-install")?);
    Some(base.join(crate::util::username()))
}

/// The `shared-install` copy, brought up to date with the running cvenv (once per process).
/// None if the setting is unset, or the update failed and there is no copy yet.
pub fn shared_install() -> Option<SharedInstall> {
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
pub fn update_shared_install(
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
pub fn reapply(e: &Env) {
    if let Some(spec) = e.share() {
        if let Err(err) = apply(e, &spec, false) {
            warn(&format!(
                "could not re-apply the sharing of '{}': {:#}",
                e.name, err
            ));
        }
    }
}

/// `cvenv share --private`: close the env to others again and forget the setting. Only the
/// top directories change (enough to keep others out; deeper permissions set on purpose stay).
pub fn make_private(e: &Env) -> Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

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
