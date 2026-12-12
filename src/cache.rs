//! The package cache of builds: `pixi-cache` if set, else `<build-tmpdir>/cvenv-$USER/pixi-cache`
//! on node-local scratch. It holds pixi's conda packages (`pkgs/`, one directory and `.lock`
//! file per package), its repodata (`repodata/`, `<hash>.json` with `<hash>.info.json` and
//! friends) and PyPI downloads.
//!
//! Locking follows uv's cache: every build holds a shared lock on `<cache>/.lock` while it uses
//! the cache, and removing entries (`cvenv cache prune`, `cvenv cache clean`, the pruning after
//! a build) takes it exclusively, so nothing is removed from under a running build. Where the
//! filesystem has no `flock`, nobody can tell whether a build uses the cache: nothing is pruned
//! after builds, and `prune`/`clean` need `--force`.
//!
//! uv prunes only on request, and only entries nothing refers to; cvenv also prunes by age. A
//! build marks the packages its lock installs as used, before and after it runs (their mtime:
//! access times are unreliable on many cluster filesystems), and after `cvenv rebuild` the
//! default cache drops packages and repodata unused for `cache-retention` days (a `pixi-cache`
//! you set is yours to prune).

use crate::config;
use crate::diagnostics::{info, warn};
use crate::env::Env;
use crate::util::{
    human_size, lock_exclusive_within, lock_shared, remove_tree, tilde, try_lock_exclusive,
    FileLock, TryLock,
};
use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const LOCK: &str = ".lock";
/// How long `cvenv cache prune`/`clean` wait for running builds (as uv does).
const LOCK_TIMEOUT: Duration = Duration::from_secs(300);

/// The package cache builds use (`--no-cache` aside). Not created here.
pub(crate) fn dir() -> PathBuf {
    match config::value("pixi-cache") {
        Some(v) => crate::util::expand(&v),
        None => crate::build::build_tmp_path().join("pixi-cache"),
    }
}

/// The `cache-retention` setting.
#[derive(Debug, PartialEq)]
enum Retention {
    Days(u64),
    Never,
    /// a value that isn't a number of days (set by hand or in the environment)
    Invalid(String),
}

fn retention() -> Retention {
    retention_of(config::value("cache-retention").as_deref())
}

fn retention_of(v: Option<&str>) -> Retention {
    match v.map(|v| v.trim().parse::<u64>()) {
        None => Retention::Days(config::DEFAULT_CACHE_RETENTION_DAYS),
        Some(Ok(0)) => Retention::Never,
        Some(Ok(d)) => Retention::Days(d),
        Some(Err(_)) => Retention::Invalid(v.unwrap_or_default().to_string()),
    }
}

/// Keep the returned guard alive until the build stops using the shared cache.
pub(crate) fn prepare(work: &Path, fresh: bool) -> Result<(PathBuf, Option<FileLock>)> {
    let cache = if fresh {
        work.join("pixi-cache")
    } else {
        dir()
    };
    fs::create_dir_all(&cache)?;
    let guard = if fresh { None } else { Some(hold(&cache)?) };
    Ok((cache, guard))
}

/// Held by a build while it uses `cache`: entries are only removed when no build holds it.
fn hold(cache: &Path) -> Result<FileLock> {
    lock_shared(&cache.join(LOCK))
}

/// Mark the conda packages of `env`'s pixi environment as used now (before and after its
/// build: a build that fails keeps its packages from being pruned before it is retried).
pub(crate) fn mark_used(cache: &Path, env: &Env) {
    let platform = crate::env::host_platform();
    let pkgs = cache.join("pkgs");
    let now = fs::FileTimes::new().set_modified(SystemTime::now());
    for name in crate::env::lock_conda_packages(&env.lock_path(), &env.pixi_env, platform) {
        for p in [pkgs.join(&name), pkgs.join(format!("{name}.lock"))] {
            if let Ok(f) = fs::File::open(&p) {
                let _ = f.set_times(now);
            }
        }
    }
}

/// What a prune or clean removed: entries (a package, a repodata file group) and their size.
#[derive(Default, Debug, PartialEq)]
struct Removed {
    entries: usize,
    bytes: u64,
}

impl Removed {
    /// Remove the paths of one entry.
    fn add(&mut self, paths: &[PathBuf]) {
        self.entries += 1;
        for p in paths {
            self.bytes += size_of(p);
            if p.is_dir() && !p.is_symlink() {
                remove_tree(p);
            } else {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// The bytes under `p` (not following links).
pub(crate) fn size_of(p: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else {
        return 0;
    };
    if !m.is_dir() {
        return m.len();
    }
    fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| size_of(&e.path()))
        .sum()
}

fn modified(p: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(p).and_then(|m| m.modified()).ok()
}

/// The newest mtime of `p` and, for a directory, of everything in it.
fn newest_in(p: &Path) -> Option<SystemTime> {
    let own = modified(p);
    if !fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        return own;
    }
    fs::read_dir(p)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| newest_in(&e.path()))
        .fold(own, |a, b| a.max(Some(b)))
}

/// Remove the groups of `dir`'s entries whose newest member was last used before `cutoff`.
/// `key` names an entry's group; `newest` is the time that counts for one entry.
fn prune_groups(
    dir: &Path,
    cutoff: SystemTime,
    key: impl Fn(&str) -> String,
    newest: impl Fn(&Path) -> Option<SystemTime>,
    removed: &mut Removed,
) {
    let mut groups: BTreeMap<String, (Vec<PathBuf>, Option<SystemTime>)> = BTreeMap::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (paths, t) = groups
            .entry(key(&e.file_name().to_string_lossy()))
            .or_default();
        *t = (*t).max(newest(&e.path()));
        paths.push(e.path());
    }
    for (paths, t) in groups.into_values() {
        if t.is_some_and(|t| t < cutoff) {
            removed.add(&paths);
        }
    }
}

/// Remove the packages and repodata of `cache` last used before `cutoff`. A package is its
/// directory and `.lock` file, judged by the newer of the two (the directory's contents never
/// change); repodata files group by their name up to the first `.` (`<hash>.json` with
/// `<hash>.info.json`, which pixi refreshes alone when the channel hasn't changed). The caller
/// holds the lock.
fn prune_in(cache: &Path, cutoff: SystemTime) -> Removed {
    let mut removed = Removed::default();
    prune_groups(
        &cache.join("pkgs"),
        cutoff,
        |n| n.strip_suffix(".lock").unwrap_or(n).to_string(),
        modified,
        &mut removed,
    );
    prune_groups(
        &cache.join("repodata"),
        cutoff,
        |n| n.split('.').next().unwrap_or(n).to_string(),
        newest_in,
        &mut removed,
    );
    removed
}

/// Remove everything in `cache` but the directory and its lock (which waiting builds share).
fn clean_in(cache: &Path) -> Removed {
    let mut removed = Removed::default();
    for e in fs::read_dir(cache).into_iter().flatten().flatten() {
        if e.file_name() != LOCK {
            removed.add(&[e.path()]);
        }
    }
    removed
}

/// After `cvenv rebuild`: prune the default cache, if no other build is using it.
pub(crate) fn prune_after_build() {
    if config::value("pixi-cache").is_some() {
        return;
    }
    let days = match retention() {
        Retention::Days(d) => d,
        Retention::Never => return,
        Retention::Invalid(v) => {
            warn(&format!(
                "cache-retention '{}' is not a number of days: the package cache isn't pruned",
                v
            ));
            return;
        }
    };
    let cache = dir();
    if !cache.is_dir() {
        return;
    }
    // another build on this node uses it (or nobody can tell): next time
    let Ok(TryLock::Locked(_lock)) = try_lock_exclusive(&cache.join(LOCK)) else {
        return;
    };
    let r = prune_in(&cache, days_ago(days));
    if r.entries > 0 {
        info(&format!(
            "removed {} from the package cache, unused for {} days ({})",
            count(r.entries),
            days,
            human_size(r.bytes)
        ));
    }
}

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now()
        .checked_sub(Duration::from_secs(days.saturating_mul(86400)))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn count(n: usize) -> String {
    format!("{} {}", n, if n == 1 { "entry" } else { "entries" })
}

/// The exclusive lock for `cvenv cache prune`/`clean`: waits for running builds (up to
/// `LOCK_TIMEOUT`) unless `force`; refuses without `force` where no lock can be taken.
fn exclusive(cache: &Path, force: bool) -> Result<Option<FileLock>> {
    let lock = cache.join(LOCK);
    let unsupported = || {
        crate::diagnostics::hinted(
            format!(
                "can't tell whether a build is using {}: its filesystem doesn't support file locks",
                tilde(cache)
            ),
            "`--force` goes ahead (a build using the cache may then fail)",
        )
    };
    match try_lock_exclusive(&lock)? {
        TryLock::Locked(l) => return Ok(Some(l)),
        _ if force => return Ok(None),
        TryLock::Unsupported => return Err(unsupported()),
        TryLock::Busy => {}
    }
    info(
        "the package cache is in use by a build; waiting for it to finish (`--force` doesn't wait)",
    );
    match lock_exclusive_within(&lock, LOCK_TIMEOUT)? {
        TryLock::Locked(l) => Ok(Some(l)),
        TryLock::Unsupported => Err(unsupported()),
        TryLock::Busy => crate::bail_hint!(
            "`--force` removes entries anyway (a running build may then fail)",
            "the package cache is still in use after {} minutes",
            LOCK_TIMEOUT.as_secs() / 60
        ),
    }
}

/// `cvenv cache prune [--days N]`.
pub(crate) fn cmd_prune(days: Option<u64>, force: bool) -> Result<()> {
    let days = match (days, retention()) {
        (Some(d), _) => d,
        (None, Retention::Days(d)) => d,
        (None, Retention::Never) => crate::bail_hint!(
            "`cvenv cache prune --days N` prunes anyway",
            "cache-retention is 0 (never prune)"
        ),
        (None, Retention::Invalid(v)) => crate::bail_hint!(
            "`cvenv config set cache-retention DAYS`, or `cvenv cache prune --days N`",
            "cache-retention '{}' is not a number of days",
            v
        ),
    };
    let cache = dir();
    if !cache.is_dir() {
        info(&format!("no package cache at {}", tilde(&cache)));
        return Ok(());
    }
    let _lock = exclusive(&cache, force)?;
    let r = prune_in(&cache, days_ago(days));
    info(&format!(
        "removed {} unused for {} days from {} ({})",
        count(r.entries),
        days,
        tilde(&cache),
        human_size(r.bytes)
    ));
    Ok(())
}

/// `cvenv cache clean`.
pub(crate) fn cmd_clean(force: bool) -> Result<()> {
    let cache = dir();
    if !cache.is_dir() {
        info(&format!("no package cache at {}", tilde(&cache)));
        return Ok(());
    }
    let _lock = exclusive(&cache, force)?;
    let r = clean_in(&cache);
    info(&format!(
        "cleared {} ({} freed)",
        tilde(&cache),
        human_size(r.bytes)
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn age(p: &Path, days: u64) {
        let t = days_ago(days);
        fs::File::open(p)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(t))
            .unwrap();
    }

    #[test]
    fn prune_removes_packages_and_repodata_unused_since_the_cutoff() {
        let c = TempDir::new("cache-prune");
        let pkgs = c.join("pkgs");
        for name in ["old-1.0-h0", "new-1.0-h0", "touched-1.0-h0"] {
            fs::create_dir_all(pkgs.join(name).join("info")).unwrap();
            fs::write(pkgs.join(name).join("info/index.json"), "{}").unwrap();
            fs::write(pkgs.join(format!("{name}.lock")), "").unwrap();
        }
        for p in [pkgs.join("old-1.0-h0"), pkgs.join("old-1.0-h0.lock")] {
            age(&p, 40);
        }
        // the directory is old, but its lock file was used recently
        age(&pkgs.join("touched-1.0-h0"), 40);
        let repo = c.join("repodata");
        fs::create_dir_all(repo.join("shards/sub")).unwrap();
        for f in ["a.json", "a.info.json", "b.json", "b.info.json", "c.json"] {
            fs::write(repo.join(f), "x").unwrap();
        }
        fs::write(repo.join("shards/sub/s.msgpack"), "x").unwrap();
        // `a` unused; `b` refreshed (only its .info.json, as on a 304); `c` recent
        for f in ["a.json", "a.info.json", "b.json"] {
            age(&repo.join(f), 40);
        }
        // a directory counts by its newest file: recent, though the directory itself is old
        age(&repo.join("shards"), 40);
        age(&repo.join("shards/sub"), 40);

        let r = prune_in(c.path(), days_ago(30));
        assert_eq!(r.entries, 2, "{r:?}"); // the package (directory and lock) and a.*
        assert!(r.bytes > 0);
        assert!(!pkgs.join("old-1.0-h0").exists() && !pkgs.join("old-1.0-h0.lock").exists());
        assert!(pkgs.join("new-1.0-h0").is_dir() && pkgs.join("touched-1.0-h0").is_dir());
        assert!(!repo.join("a.json").exists() && !repo.join("a.info.json").exists());
        assert!(repo.join("b.json").exists() && repo.join("c.json").exists());
        assert!(repo.join("shards/sub/s.msgpack").exists());
        assert_eq!(prune_in(c.path(), days_ago(30)), Removed::default());

        age(&repo.join("shards/sub/s.msgpack"), 40);
        assert_eq!(prune_in(c.path(), days_ago(30)).entries, 1);
        assert!(!repo.join("shards").exists());
    }

    #[test]
    fn clean_keeps_the_directory_and_its_lock() {
        let c = TempDir::new("cache-clean");
        fs::create_dir_all(c.join("pkgs/x-1.0-h0")).unwrap();
        fs::write(c.join("pkgs/x-1.0-h0/f"), "data").unwrap();
        fs::create_dir_all(c.join("uv")).unwrap();
        drop(hold(c.path()).unwrap()); // creates the lock file
        let r = clean_in(c.path());
        assert_eq!(r.entries, 2);
        assert_eq!(r.bytes, 4);
        let left: Vec<_> = fs::read_dir(c.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, [LOCK]);
    }

    #[test]
    fn fresh_cache_is_private_to_the_build() {
        let work = TempDir::new("fresh");
        let (cache, guard) = prepare(&work, true).unwrap();
        assert_eq!(cache, work.join("pixi-cache"));
        assert!(cache.is_dir());
        assert!(guard.is_none());
        assert!(!cache.join(LOCK).exists());
    }

    #[test]
    fn builds_share_the_lock_and_exclude_cleaning() {
        let c = TempDir::new("cache-lock");
        let lock = c.join(LOCK);
        let a = hold(c.path()).unwrap();
        let b = hold(c.path()).unwrap();
        assert!(matches!(try_lock_exclusive(&lock).unwrap(), TryLock::Busy));
        drop(a);
        assert!(matches!(try_lock_exclusive(&lock).unwrap(), TryLock::Busy));
        drop(b);
        let ex = try_lock_exclusive(&lock).unwrap();
        assert!(matches!(ex, TryLock::Locked(_)));
        assert!(matches!(
            lock_exclusive_within(&lock, Duration::from_millis(300)).unwrap(),
            TryLock::Busy
        ));
    }

    #[test]
    fn the_lock_is_shared_with_the_group_and_works_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let c = TempDir::new("cache-lockperm");
        drop(hold(c.path()).unwrap());
        let mode = fs::metadata(c.join(LOCK)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o664);
        // someone else's lock file, which we may only read: still lockable
        fs::set_permissions(c.join(LOCK), fs::Permissions::from_mode(0o444)).unwrap();
        let held = hold(c.path()).unwrap();
        assert!(matches!(
            try_lock_exclusive(&c.join(LOCK)).unwrap(),
            TryLock::Busy
        ));
        drop(held);
        assert!(matches!(
            try_lock_exclusive(&c.join(LOCK)).unwrap(),
            TryLock::Locked(_)
        ));
    }

    #[test]
    fn retention_setting() {
        assert_eq!(
            retention_of(None),
            Retention::Days(config::DEFAULT_CACHE_RETENTION_DAYS)
        );
        assert_eq!(retention_of(Some(" 7 ")), Retention::Days(7));
        assert_eq!(retention_of(Some("0")), Retention::Never);
        assert_eq!(
            retention_of(Some("a month")),
            Retention::Invalid("a month".into())
        );
    }

    #[test]
    fn marks_the_packages_an_env_installs() {
        let d = TempDir::new("cache-mark");
        let plat = crate::env::host_platform();
        fs::write(d.join("pixi.toml"), "[workspace]\nname = \"t\"\n").unwrap();
        fs::write(
            d.join("pixi.lock"),
            format!(
                "version: 6\nenvironments:\n  default:\n    packages:\n      {plat}:\n      \
                 - conda: https://x/{plat}/used-1.0-h0.conda\n      \
                 - pypi: https://x/wheel-1.0-py3-none-any.whl\n  other:\n    packages:\n      \
                 {plat}:\n      - conda: https://x/{plat}/theirs-1.0-h0.tar.bz2\n"
            ),
        )
        .unwrap();
        let cache = d.join("cache");
        for name in ["used-1.0-h0", "theirs-1.0-h0"] {
            fs::create_dir_all(cache.join("pkgs").join(name)).unwrap();
            fs::write(cache.join("pkgs").join(format!("{name}.lock")), "").unwrap();
            age(&cache.join("pkgs").join(name), 40);
            age(&cache.join("pkgs").join(format!("{name}.lock")), 40);
        }
        let env = Env::new(
            "t",
            &crate::env::Record {
                path: d.to_path_buf(),
                manifest: d.join("pixi.toml"),
                kind: crate::env::Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        mark_used(&cache, &env);
        let r = prune_in(&cache, days_ago(30));
        assert_eq!(r.entries, 1); // `theirs`, with its lock
        assert!(cache.join("pkgs/used-1.0-h0").is_dir());
        assert!(!cache.join("pkgs/theirs-1.0-h0").exists());
    }
}
