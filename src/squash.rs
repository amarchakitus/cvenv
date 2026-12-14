//! The squashfuse backend: an env is one SquashFS image, mounted with squashfuse (no root,
//! no Apptainer); its commands run directly on the host from the mount point.
//!
//! Installed conda packages hard-code their prefix, so pixi installs into the mount point
//! itself: during a build `<mount-root>/<env-id>/<build-id>` is a symlink to node-local
//! scratch. pixi installs through it (every recorded path is the mount point, every file
//! lands in scratch), the tree is squashed, and the symlink is replaced by the empty mount
//! point. Each build gets a new id, so jobs still running from the previous image keep working.
//!
//! Mount points never move and are never removed while they may be in use: renaming or
//! deleting a directory that is mounted on another node would leave a dead mount entry
//! there that only root can clear. So they live outside the env directory (`cvenv move`
//! doesn't touch them), and a replaced build's mount point is only marked retired; it is
//! removed `mount-retention` days later, if it is empty and mounted neither on this node nor
//! in the user's private namespace here. A missing mount point is simply recreated (it is
//! just an empty directory).
//!
//! Where user namespaces work, images are mounted in a private namespace of the user's on
//! the node, which commands join (privns.rs): nobody else sees those mounts. Otherwise (and
//! for wrap-install envs) mounts are shared, and belong to one user on one node. Shims mount
//! on demand under a node-local lock; squashfuse unmounts by itself after `mount-timeout`
//! idle seconds (never while files are open), and stale mounts left by killed squashfuse
//! processes are cleaned up. Under Slurm or PBS a job's processes are killed when it ends, which
//! would break other jobs sharing the mount, so when the user's systemd instance runs,
//! squashfuse is started through `systemd-run --user` (`mount-mode`).

use crate::build::build_tmp_root;
use crate::config;
use crate::env::{Backend, Env, Kind, Meta};
use crate::runtime::LAYER_DIR;
use crate::util::{expand, home, now_iso, remove_tree, sha256_bytes};
use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod build;
mod command;
pub(crate) mod mount;

pub(crate) use build::build;
pub(crate) use command::command;
pub(crate) use mount::{
    canon, ensure_mounted, find_fusermount, fuse_mounts_here, make_enterable, mount_point,
    mounted_by, private_mounts_allowed, private_mounts_forced, state, timeout_problem, unmount,
    MountState, PRIVATE_MOUNT_MODE,
};

/// A dangling build symlink younger than this may belong to a build on another node.
const BUILD_LINK_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Suffix of the marker that retires a mount point: `<id-dir>/<build>.retired`.
const RETIRED_SUFFIX: &str = ".retired";
/// pixi leaves `<workspace>/.pixi/envs` as a symlink to the install location. While the
/// image is mounted, host pixi (`cvenv add`, ...) would follow it, find an env it thinks was
/// moved and refuse to work, so the link is removed after builds and before host pixi runs.
pub(crate) fn drop_pixi_envs_link(env: &Env) {
    if let Some(id_dir) = env
        .meta()
        .and_then(|m| m.mount_dir)
        .and_then(|m| m.parent().map(Path::to_path_buf))
    {
        drop_pixi_envs_link_under(env, &id_dir);
    }
}

/// `drop_pixi_envs_link` for the env's mount directory `id_dir` (`<mount-root>/<env-id>`): also
/// right for a failed first build, which has no metadata yet.
fn drop_pixi_envs_link_under(env: &Env, id_dir: &Path) {
    let link = env.manifest_dir().join(".pixi").join("envs");
    if let Ok(target) = fs::read_link(&link) {
        let target = if target.is_absolute() {
            target
        } else {
            link.parent().unwrap_or(Path::new("/")).join(target)
        };
        if crate::util::is_under(&target, id_dir) {
            let _ = fs::remove_file(&link);
        }
    }
}

/// A PIXI_HOME whose config.toml (the user's global pixi config plus
/// `detached-environments`) makes pixi install into / find envs under `detached`.
fn pixi_home_for(dir: &Path, detached: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let user_home = std::env::var("PIXI_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".pixi"));
    let mut cfg: toml::Table = if user_home != dir {
        fs::read_to_string(user_home.join("config.toml"))
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        toml::Table::new()
    };
    cfg.insert(
        "detached-environments".into(),
        toml::Value::String(detached.display().to_string()),
    );
    crate::util::write_atomic(
        &dir.join("config.toml"),
        toml::to_string(&cfg)?.as_bytes(),
        Some(0o644),
    )?;
    Ok(dir.to_path_buf())
}

/// PIXI_HOME for running pixi tasks of a squashfuse env on the host.
pub(crate) fn task_pixi_home(env: &Env) -> Result<PathBuf> {
    let meta = env
        .meta()
        .ok_or_else(|| anyhow!("env '{}' has no build metadata", env.name))?;
    let mnt = meta.mount_dir.ok_or_else(|| {
        anyhow!(
            "env '{}' has no mount point recorded - run `{}`",
            env.name,
            env.rebuild_hint()
        )
    })?;
    let key = &sha256_bytes(mnt.as_os_str().as_encoded_bytes())[..16];
    pixi_home_for(&build_tmp_root()?.join("pixi-home").join(key), &mnt)
}

/// Where squashfuse images are mounted: `<mount-root>/<env-id>/<build-id>`.
pub(crate) fn mount_root() -> PathBuf {
    mount_root_in(&config::load_config())
}

pub(crate) fn mount_root_in(cfg: &config::Snapshot) -> PathBuf {
    cfg.value("mount-root")
        .map(|v| expand(&v))
        .unwrap_or_else(|| cfg.store_dir().join(".cvenv-mnt"))
}

/// Whether the mount point `m` is a replaced build of the env whose builds are in
/// `<mount-root>/<id>`, under any mount root (an env moved by `share --rebuild` leaves its
/// older builds under the old one): its parent is named `id`, and a retire marker is next to it.
pub(crate) fn retired_build_of(m: &Path, id: &std::ffi::OsStr) -> bool {
    m.parent().and_then(Path::file_name) == Some(id)
        && retired_marker(m).is_some_and(|r| r.exists())
}

fn retired_marker(mnt: &Path) -> Option<PathBuf> {
    let name = mnt.file_name()?.to_string_lossy().to_string();
    Some(mnt.with_file_name(format!("{}{}", name, RETIRED_SUFFIX)))
}

/// Mark a mount point as no longer current; `gc_mount_root` removes it after the retention
/// period. Never removes anything itself.
pub(crate) fn retire_mount(mnt: &Path) {
    if let Some(m) = retired_marker(mnt) {
        if !m.exists() && mnt.parent().map(Path::is_dir).unwrap_or(false) {
            let _ = fs::write(&m, format!("retired {}\n", now_iso()));
        }
    }
}

/// Remove retired mount points older than the retention period. Only ever removes empty
/// directories (rmdir) that are not mounted on this node, plus leftover build symlinks whose
/// scratch directory is gone. Safe to run at any time.
pub(crate) fn gc_mount_root(root: &Path) {
    gc_mount_root_with(root, config::mount_retention());
}

fn gc_mount_root_with(root: &Path, keep: Duration) {
    let Ok(ids) = fs::read_dir(root) else { return };
    // invisible from here, but in use all the same (asked for once, and only if needed)
    let private = std::cell::OnceCell::new();
    let privately_mounted = |d: &Path| {
        private
            .get_or_init(crate::privns::holder_mounts)
            .contains(&canon(d))
    };
    for id in ids.filter_map(|e| e.ok()) {
        if !id.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let id_dir = id.path();
        let Ok(entries) = fs::read_dir(&id_dir) else {
            continue;
        };
        for e in entries.filter_map(|e| e.ok()) {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            let ft = match e.file_type() {
                Ok(t) => t,
                Err(_) => continue,
            };
            if ft.is_symlink() {
                // a build symlink whose scratch is gone: a crashed build - or a build running
                // on another node, whose /tmp isn't visible here. Only old ones are crashed.
                let old = fs::symlink_metadata(&p)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > BUILD_LINK_MAX_AGE);
                if !p.exists() && old {
                    let _ = fs::remove_file(&p);
                }
            } else if let Some(build) = name.strip_suffix(RETIRED_SUFFIX) {
                let age = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or_default();
                if age < keep {
                    continue;
                }
                let d = id_dir.join(build);
                let gone = fs::symlink_metadata(&d).is_err();
                if gone
                    || (state(&d) == MountState::NotMounted
                        && !privately_mounted(&d)
                        && fs::remove_dir(&d).is_ok())
                {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        let _ = fs::remove_dir(&id_dir); // only if nothing is left
    }
}

/// An env stops using the squashfuse image described by `meta` (deleted, or switched to
/// Apptainer): retire its mount point; `gc_mount_root` removes it later.
pub(crate) fn retire_image(meta: Option<&Meta>) {
    if let Some(m) = meta {
        if m.backend == Backend::Squashfuse && m.kind == Kind::Pixi {
            if let Some(mnt) = &m.mount_dir {
                retire_mount(mnt);
            }
        }
    }
    gc_mount_root(&mount_root());
}

/// Remove squashfuse images of `env` other than `current`'s (None: the env switched to
/// Apptainer). That is safe at any time: running mounts keep their image open. With
/// `current`, Apptainer leftovers (image.sif, host-path layer) are removed too.
pub(crate) fn remove_artifacts(env: &Env, current: Option<&Meta>) {
    let art = env.art();
    let keep_image = current.and_then(|m| m.squash_image.clone());
    if let Ok(rd) = fs::read_dir(&art) {
        for e in rd.filter_map(|e| e.ok()) {
            let n = e.file_name().to_string_lossy().to_string();
            if n.starts_with("image-")
                && (n.ends_with(".sqfs") || n.ends_with(".sqfs.partial"))
                && Some(&n) != keep_image.as_ref()
            {
                let _ = fs::remove_file(e.path());
            }
        }
    }
    if current.is_some() && env.kind == Kind::Pixi {
        let _ = fs::remove_file(art.join(crate::env::IMAGE_NAME));
        let _ = fs::remove_file(art.join("activate.sh"));
        remove_tree(&art.join(LAYER_DIR));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn retired_builds_are_known_under_any_mount_root() {
        let t = TempDir::new("cvenv-retired");
        let id = std::ffi::OsStr::new("0123abcd");
        for root in ["old-root", "new-root"] {
            fs::create_dir_all(t.join(root).join("0123abcd/b1")).unwrap();
            fs::create_dir_all(t.join(root).join("0123abcd/b2")).unwrap();
            fs::write(t.join(root).join("0123abcd/b1.retired"), "").unwrap();
        }
        fs::create_dir_all(t.join("other/b1")).unwrap();
        fs::write(t.join("other/b1.retired"), "").unwrap();
        assert!(retired_build_of(&t.join("old-root/0123abcd/b1"), id));
        assert!(retired_build_of(&t.join("new-root/0123abcd/b1"), id));
        // the current build (no marker), another env's
        assert!(!retired_build_of(&t.join("new-root/0123abcd/b2"), id));
        assert!(!retired_build_of(&t.join("other/b1"), id));
    }

    #[test]
    fn mount_root_gc() {
        let root = TempDir::new("gc");
        let id = root.join("0123456789abcdef");
        let old = std::time::SystemTime::now() - Duration::from_secs(30 * 86400);
        let mk = |build: &str, retired_at: Option<std::time::SystemTime>| {
            fs::create_dir_all(id.join(build)).unwrap();
            if let Some(t) = retired_at {
                let m = id.join(format!("{}{}", build, RETIRED_SUFFIX));
                fs::write(&m, "retired\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&m)
                    .unwrap()
                    .set_modified(t)
                    .unwrap();
            }
        };
        mk("old-retired", Some(old)); // removed
        mk("new-retired", Some(std::time::SystemTime::now())); // too recent: kept
        mk("old-busy", Some(old)); // not empty: kept
        fs::write(id.join("old-busy").join("f"), "x").unwrap();
        mk("current", None); // never retired: kept
        fs::write(id.join("gone").with_extension("retired"), "").unwrap(); // marker without dir
        fs::File::options()
            .write(true)
            .open(id.join("gone.retired"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        std::os::unix::fs::symlink(root.join("no-such-scratch"), id.join("crashed-build")).unwrap();
        set_link_mtime(&id.join("crashed-build"), old);
        // dangling but recent: may be a build running on another node
        std::os::unix::fs::symlink(root.join("other-node-scratch"), id.join("remote-build"))
            .unwrap();
        std::os::unix::fs::symlink(root.path(), id.join("running-build")).unwrap(); // target exists: kept

        let keep = Duration::from_secs(config::DEFAULT_MOUNT_RETENTION_DAYS * 86400);
        gc_mount_root_with(&root, keep);
        assert!(!id.join("old-retired").exists() && !id.join("old-retired.retired").exists());
        assert!(id.join("new-retired").is_dir() && id.join("new-retired.retired").exists());
        assert!(id.join("old-busy").is_dir() && id.join("old-busy.retired").exists());
        assert!(id.join("current").is_dir());
        assert!(!id.join("gone.retired").exists());
        assert!(fs::symlink_metadata(id.join("crashed-build")).is_err());
        assert!(fs::symlink_metadata(id.join("remote-build")).is_ok());
        assert!(fs::symlink_metadata(id.join("running-build")).is_ok());

        // once everything is gone, the env's directory goes too
        let empty = root.join("fedcba9876543210");
        fs::create_dir_all(&empty).unwrap();
        gc_mount_root_with(&root, keep);
        assert!(!empty.exists() && id.exists());
    }

    /// lutimes(2): the mtime of the symlink itself
    fn set_link_mtime(p: &Path, t: std::time::SystemTime) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as libc::time_t;
        let tv = [
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
            libc::timeval {
                tv_sec: secs,
                tv_usec: 0,
            },
        ];
        let c = CString::new(p.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::lutimes(c.as_ptr(), tv.as_ptr()) }, 0);
    }

    #[test]
    fn drop_pixi_envs_link_only_removes_links_into_mount_id_dir() {
        let d = TempDir::new("droplink");
        let id_dir = d.join("mnt/id123");
        let other = d.join("somewhere-else");
        fs::create_dir_all(id_dir.join("build1")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::create_dir_all(d.join("ws/.pixi")).unwrap();
        let env = Env::new(
            "t",
            &crate::env::Record {
                path: d.join("env"),
                manifest: d.join("ws/pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let link = d.join("ws/.pixi/envs");
        // link into id_dir: removed
        std::os::unix::fs::symlink(id_dir.join("build1"), &link).unwrap();
        drop_pixi_envs_link_under(&env, &id_dir);
        assert!(fs::symlink_metadata(&link).is_err());
        // link elsewhere: preserved
        std::os::unix::fs::symlink(&other, &link).unwrap();
        drop_pixi_envs_link_under(&env, &id_dir);
        assert!(fs::symlink_metadata(&link).is_ok());
        fs::remove_file(&link).unwrap();
        // real directory: preserved
        fs::create_dir_all(&link).unwrap();
        drop_pixi_envs_link_under(&env, &id_dir);
        assert!(link.is_dir());
    }

    #[test]
    fn remove_artifacts_keeps_current_and_preserves_apptainer_on_switch() {
        let d = TempDir::new("rmart");
        let art = d.join(crate::env::ART_DIR);
        fs::create_dir_all(art.join("inner-bin")).unwrap();
        fs::write(art.join("image-old.sqfs"), "").unwrap();
        fs::write(art.join("image-cur.sqfs"), "").unwrap();
        fs::write(art.join("image-tmp.sqfs.partial"), "").unwrap();
        fs::write(art.join("image.sif"), "").unwrap();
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
        // switching TO Apptainer (current = None): removes all sqfs, keeps image.sif!
        remove_artifacts(&env, None);
        assert!(!art.join("image-old.sqfs").exists());
        assert!(!art.join("image-cur.sqfs").exists());
        assert!(!art.join("image-tmp.sqfs.partial").exists());
        assert!(art.join("image.sif").exists());

        // keeping a squashfuse build (current = Some): keeps image-cur.sqfs, removes image.sif
        fs::write(art.join("image-old.sqfs"), "").unwrap();
        fs::write(art.join("image-cur.sqfs"), "").unwrap();
        let cur = Meta {
            squash_image: Some("image-cur.sqfs".into()),
            ..Default::default()
        };
        remove_artifacts(&env, Some(&cur));
        assert!(!art.join("image-old.sqfs").exists());
        assert!(art.join("image-cur.sqfs").exists());
        assert!(!art.join("image.sif").exists());
        assert!(!art.join("inner-bin").exists());
    }
}
