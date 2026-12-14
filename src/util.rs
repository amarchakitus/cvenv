//! Filesystem operations, locking, hashing and shell quoting.

use crate::diagnostics::warn;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// POSIX shell quoting.
pub(crate) fn q(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

pub(crate) fn qp(p: &Path) -> String {
    q(&p.to_string_lossy())
}

pub(crate) fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `p` for people: under the caller's home directory (as `$HOME` or resolved) it starts with
/// `~`; anyone else's home stays spelled out. Not for scripts or `--json`, which need the path.
pub(crate) fn tilde(p: &Path) -> String {
    let home = home();
    let resolved = canonicalize(&home).ok();
    tilde_with(p, std::iter::once(home).chain(resolved))
}

fn tilde_with(p: &Path, homes: impl IntoIterator<Item = PathBuf>) -> String {
    for h in homes {
        // an unset or `/` home would make every path `~/...`
        if !h.is_absolute() || h.parent().is_none() {
            continue;
        }
        if let Ok(rest) = p.strip_prefix(&h) {
            return if rest.as_os_str().is_empty() {
                "~".into()
            } else {
                format!("~/{}", rest.display())
            };
        }
    }
    p.display().to_string()
}

/// Lexically normalise a path (no symlink resolution).
pub(crate) fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => match out.components().next_back() {
                // `/..` is `/`
                Some(Component::RootDir) => {}
                // nothing left to go up from, or only `..`s: keep it
                None | Some(Component::ParentDir) => out.push(".."),
                _ => {
                    out.pop();
                }
            },
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn expand_vars_with(s: &str, lookup: &impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            let (name, next) = if chars[i + 1] == '{' {
                match chars[i + 2..].iter().position(|&c| c == '}') {
                    Some(end) => (
                        chars[i + 2..i + 2 + end].iter().collect::<String>(),
                        i + 3 + end,
                    ),
                    None => (String::new(), i),
                }
            } else {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                (chars[i + 1..j].iter().collect::<String>(), j)
            };
            if !name.is_empty()
                && let Some(v) = lookup(&name)
            {
                out.push_str(&v);
                i = next;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn expand_with(s: &str, home_dir: &Path, lookup: &impl Fn(&str) -> Option<String>) -> PathBuf {
    let s = expand_vars_with(s, lookup);
    let p = if s == "~" {
        home_dir.to_path_buf()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home_dir.join(rest)
    } else {
        PathBuf::from(&s)
    };
    absolute(&p)
}

/// Expand `~` and `$VARS`, make absolute and normalise.
pub(crate) fn expand(s: &str) -> PathBuf {
    expand_with(s, &home(), &|k| std::env::var(k).ok())
}

pub(crate) fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        normalize(p)
    } else {
        normalize(
            &std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("/"))
                .join(p),
        )
    }
}

pub(crate) fn is_under(path: &Path, parent: &Path) -> bool {
    normalize(path).starts_with(normalize(parent))
}

pub(crate) fn realpath(p: &Path) -> PathBuf {
    canonicalize(p).unwrap_or_else(|_| absolute(p))
}

/// `fs::canonicalize` with one lookup: the kernel resolves the path once, and /proc names the
/// result. glibc's realpath reads every prefix of the path, each resolved from `/` again: on
/// a network filesystem such as Lustre, a deep path costs a dozen lookups.
pub(crate) fn canonicalize(p: &Path) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(p)?;
    match fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())) {
        // (no /proc, or the file was just deleted: " (deleted)")
        Ok(r) if r.is_absolute() && !r.as_os_str().as_encoded_bytes().ends_with(b" (deleted)") => {
            Ok(r)
        }
        _ => fs::canonicalize(p),
    }
}

/// Whether `p` is a regular file (following symlinks), asking only for its type.
/// `Path::is_file` asks for every attribute, and on Lustre a file's size comes from its
/// storage servers (`AT_STATX_DONT_SYNC` also takes cached attributes as they are).
pub(crate) fn is_file(p: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut st = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: a NUL-terminated path, and a buffer of the type statx fills
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            c.as_ptr(),
            libc::AT_STATX_DONT_SYNC,
            libc::STATX_TYPE,
            st.as_mut_ptr(),
        )
    };
    if rc != 0 {
        // anything but "not there" (e.g. a sandbox's seccomp profile refusing statx): the usual way
        let missing = matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOENT | libc::ENOTDIR)
        );
        return !missing && p.is_file();
    }
    // SAFETY: statx succeeded, so it filled the buffer
    let st = unsafe { st.assume_init() };
    // (the type is only there if the filesystem returned it, which DONT_SYNC lets it skip)
    if st.stx_mask & libc::STATX_TYPE == 0 {
        return p.is_file();
    }
    u32::from(st.stx_mode) & libc::S_IFMT == libc::S_IFREG
}

/// `p` with symlinks resolved; for a path that doesn't exist (yet), its nearest existing
/// ancestor is resolved and the rest appended (a missing manifest under a symlinked $HOME
/// still compares equal to its canonical form).
pub(crate) fn canonical(p: &Path) -> PathBuf {
    let p = absolute(p);
    if let Ok(r) = canonicalize(&p) {
        return r;
    }
    match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        _ => p,
    }
}

/// The same location once symlinks are resolved (`/home/u/x` and `/gpfs/home/u/x`).
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    a == b || canonical(a) == canonical(b)
}

/// uid NFSv4 shows when it can't map a file's owner ("nobody"; 4294967294 = -2 unmapped).
const NOBODY_UIDS: [u32; 2] = [65534, 4294967294];

/// Whether `p` belongs to the current user: None if it doesn't exist. Root owns everything;
/// a file shown as owned by `nobody` (NFSv4 ID mapping failed) counts as ours if we can
/// write to it, so owners aren't locked out of their own envs.
pub(crate) fn owned_by_me(p: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p).ok()?;
    Some(owner_matches(m.uid(), unsafe { libc::geteuid() }, || {
        is_writable(p)
    }))
}

fn owner_matches(owner: u32, me: u32, writable: impl FnOnce() -> bool) -> bool {
    if me == 0 || owner == me {
        true
    } else if NOBODY_UIDS.contains(&owner) {
        writable()
    } else {
        false
    }
}

pub(crate) fn sha256_bytes(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    hex(&h.finalize())
}

pub(crate) fn sha256_file(p: &Path) -> Result<String> {
    let mut f = File::open(p).with_context(|| format!("reading {}", p.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Bytes free for unprivileged users on the filesystem holding `p`.
pub(crate) fn free_space(p: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

pub(crate) fn human_size(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if v < 1024.0 || unit == "T" {
            return if unit == "B" {
                format!("{}B", n)
            } else {
                format!("{:.1}{}", v, unit)
            };
        }
        v /= 1024.0;
    }
    unreachable!()
}

/// A temporary name in `dir` for replacing `name`, unique per call: PIDs repeat across the
/// nodes sharing a directory. `remove_stale_temps` cleans up what a killed process left.
pub(crate) fn unique_tmp(dir: &Path, name: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        "{}{}-{}-{}-{}",
        TMP_PREFIX,
        std::process::id(),
        nanos,
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        name
    ))
}

/// Write a file atomically (temp file in the same directory + rename).
pub(crate) fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = unique_tmp(
        dir,
        &path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let res = (|| -> Result<()> {
        {
            let mut f = File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
            f.write_all(data)?;
            f.flush()?;
        }
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // replacing a file: keep its group, and (without an explicit mode) its mode, so a
        // shared env stays readable for others even under umask 0077
        let old = fs::metadata(path).ok();
        // the old group first, then the mode: else its group bits would apply (briefly, or
        // for good if the group can't be set) to our primary group
        let group_ok = old.as_ref().is_none_or(|o| keep_group(&tmp, o.gid()));
        if let Some(m) = mode.or_else(|| old.as_ref().map(|o| o.mode() & 0o7777)) {
            let m = if group_ok { m } else { group_as_other(m) };
            fs::set_permissions(&tmp, fs::Permissions::from_mode(m))?;
        }
        fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Prefix of `write_atomic`'s temp files.
const TMP_PREFIX: &str = ".tmp-";

/// Remove `unique_tmp` files and links in `dir` older than a day (left by crashes; with
/// unique names they are never overwritten).
pub(crate) fn remove_stale_temps(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.filter_map(|e| e.ok()) {
        // by name first: no stat of every entry (shims) on a parallel filesystem
        if !e.file_name().to_string_lossy().starts_with(TMP_PREFIX) {
            continue;
        }
        let old = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_secs(86400));
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// `mode` for a file in the wrong group: the group gets what everyone else gets (0770 -> 0700,
/// 0775 -> 0755), not its intended access, nor less than others (0707).
pub(crate) fn group_as_other(mode: u32) -> u32 {
    (mode & !0o070) | ((mode & 0o007) << 3)
}

/// Whether `p` now has group `gid`.
pub(crate) fn keep_group(p: &Path, gid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    if fs::metadata(p).is_ok_and(|m| m.gid() == gid) {
        return true;
    }
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes())
        .is_ok_and(|c| unsafe { libc::chown(c.as_ptr(), u32::MAX, gid) } == 0)
}

/// Split a string into words like a POSIX shell: whitespace separates words, single quotes
/// are literal, double quotes allow `\"`, `\\`, `\$` and `` \` `` escapes, and a backslash
/// outside quotes escapes the next character. No expansions.
pub(crate) fn split_shell_words(s: &str) -> Vec<String> {
    let mut words = vec![];
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.peek() {
                            Some(&n) if "\"\\$`".contains(n) => {
                                cur.push(n);
                                chars.next();
                            }
                            Some('\n') => {
                                chars.next();
                            }
                            _ => cur.push('\\'),
                        },
                        _ => cur.push(c),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some('\n') | None => {}
                    Some(n) => cur.push(n),
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    words
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    read_optional_json(path).ok().flatten()
}

/// Only an absent file may be initialized as new state.
pub(crate) fn read_optional_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    // Serde also accepts positional arrays for structs, including [] for a registry.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        crate::bail_hint!(
            "repair or restore the file",
            "expected a JSON object in {}",
            path.display()
        );
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|err| {
        crate::diagnostics::hinted(
            format!("invalid JSON in {}: {}", path.display(), err),
            "repair or restore the file",
        )
    })
}

pub(crate) fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
    let mut s = serde_json::to_string_pretty(v)?;
    s.push('\n');
    write_atomic(path, s.as_bytes(), None)
}

/// A `flock` (exclusive unless taken with `lock_shared`), released on drop.
pub(crate) struct FileLock {
    f: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Explicit LOCK_UN releases the lock immediately even if a concurrent thread's
        // forked child briefly holds a duplicate fd before execve closes O_CLOEXEC fds.
        unsafe {
            libc::flock(self.f.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn open_lock(path: &Path) -> Result<File> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))
}

/// A lock file others may share (the package cache's, maybe in a group's directory): created
/// group-writable, and opened read-only where it can't be opened for writing (`flock` works
/// on either).
fn open_shared_lock(path: &Path) -> Result<File> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let existed = path.exists();
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(f) => {
            if !existed {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o664));
            }
            Ok(f)
        }
        Err(e) if path.exists() => File::open(path)
            .map_err(|_| e)
            .with_context(|| format!("opening lock {}", path.display())),
        Err(e) => Err(e).with_context(|| format!("opening lock {}", path.display())),
    }
}

/// The outcome of a lock attempt that didn't block (or gave up waiting).
pub(crate) enum TryLock {
    Locked(FileLock),
    /// someone else holds it
    Busy,
    /// the filesystem doesn't support `flock`: nobody can tell who uses the file
    Unsupported,
}

fn try_flock(f: File, op: libc::c_int) -> TryLock {
    if unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
        return TryLock::Locked(FileLock { f });
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::EWOULDBLOCK) | Some(libc::EACCES) | Some(libc::EINTR) => TryLock::Busy,
        _ => TryLock::Unsupported,
    }
}

/// A shared lock on `path`, waiting for an exclusive holder to release it: many holders at
/// once, none while someone holds it exclusively (e.g. builds using the package cache, which
/// `cvenv cache clean` clears). On a filesystem without `flock` it holds nothing (and
/// `try_lock_exclusive` says so).
pub(crate) fn lock_shared(path: &Path) -> Result<FileLock> {
    let f = open_shared_lock(path)?;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH) } == 0 {
            return Ok(FileLock { f });
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ENOLCK) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL) => {
                return Ok(FileLock { f });
            }
            _ => return Err(err).with_context(|| format!("locking {}", path.display())),
        }
    }
}

/// An exclusive lock on `path`, if it is free right now.
pub(crate) fn try_lock_exclusive(path: &Path) -> Result<TryLock> {
    Ok(try_flock(open_shared_lock(path)?, libc::LOCK_EX))
}

/// An exclusive lock on `path`, waiting up to `timeout` for others to release it.
pub(crate) fn lock_exclusive_within(path: &Path, timeout: std::time::Duration) -> Result<TryLock> {
    let t0 = std::time::Instant::now();
    loop {
        match try_lock_exclusive(path)? {
            TryLock::Busy if t0.elapsed() < timeout => {
                std::thread::sleep(std::time::Duration::from_millis(200))
            }
            other => return Ok(other),
        }
    }
}

pub(crate) fn lock_file(path: &Path, blocking: bool, what: &str) -> Result<FileLock> {
    let f = open_lock(path)?;
    let flags = libc::LOCK_EX | if blocking { 0 } else { libc::LOCK_NB };
    let mut rc = unsafe { libc::flock(f.as_raw_fd(), flags) };
    // non-blocking: retry for ~100 ms, so a moment's hold (`cvenv info` probing whether a
    // build runs, a note in image.json) isn't taken for a running build
    for _ in 0..10 {
        if blocking
            || rc == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        rc = unsafe { libc::flock(f.as_raw_fd(), flags) };
    }
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EWOULDBLOCK) | Some(libc::EACCES) => {
                bail!(
                    "{} is locked by another cvenv process ({})",
                    what,
                    path.display()
                )
            }
            // filesystems without flock support: carry on unlocked
            _ => {}
        }
    }
    Ok(FileLock { f })
}

/// Remove a directory tree, fixing permissions on the way (fakeroot builds can
/// leave read-only directories behind).
pub(crate) fn remove_tree(p: &Path) {
    if fs::remove_dir_all(p).is_ok() || !p.exists() {
        return;
    }
    let _ = std::process::Command::new("chmod")
        .arg("-R")
        .arg("u+rwX")
        .arg(p)
        .status();
    let _ = fs::remove_dir_all(p);
}

/// Copy the tree `src` to the new path `dst` like `cp -a`, but without ACLs or extended
/// attributes: filesystems without ACL support (some Lustre mounts) make `cp -a` fail.
/// Keeps mode bits, mtimes, symlinks, hard links within the tree and (best effort) the group.
/// Fails on a directory of another filesystem (a mount): a caller deleting `src` afterwards
/// would delete that filesystem's files, and copying them is rarely what was meant. Skips
/// sockets, fifos and devices.
pub(crate) fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let root_dev = fs::symlink_metadata(src)
        .with_context(|| format!("reading {}", src.display()))?
        .dev();
    let mut links = std::collections::HashMap::new();
    copy_entry(src, dst, root_dev, &mut links)
}

fn copy_entry(
    src: &Path,
    dst: &Path,
    root_dev: u64,
    links: &mut std::collections::HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let m = fs::symlink_metadata(src).with_context(|| format!("reading {}", src.display()))?;
    let ft = m.file_type();
    let ctx = || format!("copying {}", src.display());
    if ft.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src).with_context(ctx)?, dst).with_context(ctx)?;
    } else if ft.is_dir() {
        if m.dev() != root_dev {
            crate::bail_hint!(
                "unmount it, or move it out of the directory first",
                "{} is a mount point (another filesystem)",
                src.display()
            );
        }
        // writable for us while it is filled; its own mode comes last
        fs::create_dir(dst).with_context(ctx)?;
        fs::set_permissions(dst, fs::Permissions::from_mode(0o700)).with_context(ctx)?;
        for e in fs::read_dir(src).with_context(ctx)? {
            let e = e.with_context(ctx)?;
            copy_entry(&e.path(), &dst.join(e.file_name()), root_dev, links)?;
        }
    } else if ft.is_file() {
        let key = (m.dev(), m.ino());
        if m.nlink() > 1
            && let Some(first) = links.get(&key)
        {
            fs::hard_link(first, dst).with_context(ctx)?;
            return Ok(());
        }
        fs::copy(src, dst).with_context(ctx)?;
        if m.nlink() > 1 {
            links.insert(key, dst.to_path_buf());
        }
    } else {
        warn(&format!(
            "skipped {} (not a file, directory or link)",
            src.display()
        ));
        return Ok(());
    }
    // the group first: chown clears the setgid bit of a file
    let _ = std::os::unix::fs::lchown(dst, None, Some(m.gid()));
    if !ft.is_symlink() {
        fs::set_permissions(dst, fs::Permissions::from_mode(m.mode() & 0o7777))
            .with_context(ctx)?;
    }
    set_mtime(dst, &m);
    Ok(())
}

/// Best effort: give `p` (not following a link) the access and modification times in `m`.
fn set_mtime(p: &Path, m: &fs::Metadata) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let ts = [
        libc::timespec {
            tv_sec: m.atime() as libc::time_t,
            tv_nsec: m.atime_nsec() as _,
        },
        libc::timespec {
            tv_sec: m.mtime() as libc::time_t,
            tv_nsec: m.mtime_nsec() as _,
        },
    ];
    if let Ok(c) = CString::new(p.as_os_str().as_bytes()) {
        unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                c.as_ptr(),
                ts.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
    }
}

pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for d in std::env::split_paths(&path) {
        let c = d.join(name);
        if is_executable(&c) {
            return Some(c);
        }
    }
    None
}

/// Run `cmd` (stdin closed) and collect its output, killing it after `timeout`: None if it
/// didn't finish in time or couldn't start. The output counts towards the timeout too: a
/// process the command left behind may keep its pipes open.
pub(crate) fn output_within(
    cmd: &mut Command,
    timeout: std::time::Duration,
) -> Option<std::process::Output> {
    fn read_to_end_on_thread(
        r: Option<impl Read + Send + 'static>,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        if let Some(mut r) = r {
            std::thread::spawn(move || {
                let mut buf = vec![];
                let _ = r.read_to_end(&mut buf);
                let _ = tx.send(buf);
            });
        }
        rx
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = read_to_end_on_thread(child.stdout.take());
    let stderr = read_to_end_on_thread(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let left = || deadline.saturating_duration_since(std::time::Instant::now());
    Some(std::process::Output {
        status,
        stdout: stdout.recv_timeout(left()).ok()?,
        stderr: stderr.recv_timeout(left()).ok()?,
    })
}

pub(crate) fn is_writable(p: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes())
        .map(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 })
        .unwrap_or(false)
}

/// `std::env::set_var`, for the commands cvenv starts next.
pub(crate) fn set_var(key: impl AsRef<std::ffi::OsStr>, value: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: no other thread reads or writes the environment meanwhile. cvenv's other threads
    // only wait on reads (a child's pipes in `output_within`, a mount probe), and the mount
    // holder's live in a process of its own.
    unsafe { std::env::set_var(key, value) }
}

/// `std::env::remove_var`, for the commands cvenv starts next.
pub(crate) fn remove_var(key: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: as for `set_var`
    unsafe { std::env::remove_var(key) }
}

/// A regular file this user may execute (not just one with some x bit set).
pub(crate) fn is_executable(p: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
        && CString::new(p.as_os_str().as_bytes())
            .map(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 })
            .unwrap_or(false)
}

pub(crate) fn now_iso() -> String {
    chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%z")
        .to_string()
}

/// A user's name for messages (`getent`: the static binary can't use NSS modules itself),
/// else `uid N`.
pub(crate) fn user_label(uid: u32) -> String {
    Command::new("getent")
        .args(["passwd", &uid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split(':')
                .next()
                .map(|n| n.trim().to_string())
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("uid {}", uid))
}

pub(crate) fn username() -> String {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| unsafe { libc::getuid() }.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn canonicalize_and_is_file_agree_with_std() {
        let d = TempDir::new("lookups");
        let real = d.join("real");
        fs::create_dir_all(real.join("sub")).unwrap();
        fs::write(real.join("sub/f"), "x").unwrap();
        std::os::unix::fs::symlink(&real, d.join("link")).unwrap();
        std::os::unix::fs::symlink(real.join("sub/f"), d.join("flink")).unwrap();
        for p in [
            d.join("link/sub"),
            d.join("link/sub/f"),
            d.join("flink"),
            d.join("link/../real"),
        ] {
            assert_eq!(
                canonicalize(&p).unwrap(),
                fs::canonicalize(&p).unwrap(),
                "{p:?}"
            );
        }
        assert!(canonicalize(&d.join("missing")).is_err());
        for p in [
            d.join("flink"),
            d.join("link/sub/f"),
            d.join("link/sub"),
            d.join("missing"),
        ] {
            assert_eq!(is_file(&p), p.is_file(), "{p:?}");
        }
    }

    #[test]
    fn group_bits_fall_back_to_others() {
        assert_eq!(group_as_other(0o770), 0o700);
        assert_eq!(group_as_other(0o777), 0o777);
        assert_eq!(group_as_other(0o775), 0o755);
        assert_eq!(group_as_other(0o640), 0o600);
        assert_eq!(group_as_other(0o644), 0o644);
    }

    #[test]
    fn quoting() {
        assert_eq!(q("plain/path-1.2"), "plain/path-1.2");
        assert_eq!(q(""), "''");
        assert_eq!(q("a b"), "'a b'");
        assert_eq!(q("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn paths() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("../..")), PathBuf::from("../.."));
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("/a/../..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("a/..")), PathBuf::from("."));
        assert!(is_under(Path::new("/a/b/c"), Path::new("/a/b")));
        assert!(is_under(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_under(Path::new("/a/bc"), Path::new("/a/b")));
        let lookup = |k: &str| (k == "CVENV_TEST_VAR").then(|| "/x/y".to_string());
        let h = Path::new("/home/tester");
        assert_eq!(
            expand_with("$CVENV_TEST_VAR/z", h, &lookup),
            PathBuf::from("/x/y/z")
        );
        assert_eq!(
            expand_with("${CVENV_TEST_VAR}/../w", h, &lookup),
            PathBuf::from("/x/w")
        );
    }

    #[test]
    fn ownership_rules() {
        assert!(owner_matches(1000, 1000, || false));
        assert!(!owner_matches(1001, 1000, || true));
        assert!(owner_matches(1001, 0, || false)); // root
        assert!(owner_matches(65534, 1000, || true)); // nobody: by write access
        assert!(!owner_matches(4294967294, 1000, || false));
        assert_eq!(owned_by_me(Path::new("/no/such/path")), None);
    }

    #[test]
    fn canonical_paths() {
        let d = TempDir::new("canon");
        fs::create_dir_all(d.join("real/proj")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let real = d.join("real/proj/pixi.toml");
        let via_link = d.join("link/proj/pixi.toml");
        // the manifest doesn't exist: its existing ancestors are resolved
        assert!(same_path(&real, &via_link));
        fs::write(&real, "").unwrap();
        assert!(same_path(&via_link, &real));
        assert!(!same_path(&real, &d.join("real/other/pixi.toml")));
    }

    #[test]
    fn output_within_keeps_to_its_timeout() {
        let run = |script: &str| {
            let t0 = std::time::Instant::now();
            let out = output_within(
                Command::new("sh").args(["-c", script]),
                std::time::Duration::from_millis(500),
            );
            assert!(t0.elapsed() < std::time::Duration::from_secs(3), "{script}");
            out
        };
        let out = run("echo out; echo err >&2; exit 3").unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
        assert!(run("sleep 5").is_none());
        // exits at once, but what it left behind holds the pipes
        assert!(run("sleep 5 & echo started").is_none());
    }

    #[test]
    fn installer_splits_words_like_cvenv() {
        // installation.sh checks slurm-args with the words cvenv will submit
        let sh = include_str!("../installation.sh");
        let start = sh
            .find("split_words() {")
            .expect("split_words in installation.sh");
        let end = start + sh[start..].find("\n}\n").unwrap() + 3;
        let script = format!(
            "{}split_words \"$1\"; for w in ${{WORDS[@]+\"${{WORDS[@]}}\"}}; do printf '%s\\0' \"$w\"; done",
            &sh[start..end]
        );
        for s in [
            "",
            "  -A acct   -p gpu ",
            "--comment='my build' -J \"a \\\"b\\\" \\$c \\\\ \\x\"",
            "a\\ b c\\\nd \"e\\\nf\"",
            "-p 'unterminated",
            "-p \"unterminated \\",
            "trailing\\",
            "'' \"\" x''y",
        ] {
            let out = Command::new("bash")
                .args(["-c", &script, "bash", s])
                .output()
                .unwrap();
            assert!(out.status.success(), "{s:?}");
            let got: Vec<String> = String::from_utf8(out.stdout)
                .unwrap()
                .split_terminator('\0')
                .map(String::from)
                .collect();
            assert_eq!(got, split_shell_words(s), "{s:?}");
        }
    }

    #[test]
    fn shell_words() {
        let w = |s: &str| split_shell_words(s);
        assert_eq!(w("  -p gpu  --mem=8G "), vec!["-p", "gpu", "--mem=8G"]);
        assert_eq!(w("--comment=\"my build\""), vec!["--comment=my build"]);
        assert_eq!(w("--comment='a \"b\"' x"), vec!["--comment=a \"b\"", "x"]);
        assert_eq!(w(r#"a\ b "c\"d" 'e\f'"#), vec!["a b", "c\"d", "e\\f"]);
        assert_eq!(w("'' x"), vec!["", "x"]);
        assert!(w("   ").is_empty());
    }

    #[test]
    fn atomic_write_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("atomic");
        let f = d.join("x.json");
        write_atomic(&f, b"1", Some(0o640)).unwrap();
        write_atomic(&f, b"2", None).unwrap();
        let mode = fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        assert_eq!(fs::read_to_string(&f).unwrap(), "2");
        // no temp files left behind
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1);
    }

    #[test]
    fn stale_temps_are_removed_while_fresh_stay() {
        let d = TempDir::new("stale-tmp");
        let f = d.join("x.json");
        fs::write(&f, "2").unwrap();
        let old_tmp = d.join(format!("{}1-2-3-x.json", TMP_PREFIX));
        let new_tmp = d.join(format!("{}4-5-6-x.json", TMP_PREFIX));
        fs::write(&old_tmp, "").unwrap();
        fs::write(&new_tmp, "").unwrap();
        fs::File::options()
            .write(true)
            .open(&old_tmp)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400))
            .unwrap();
        remove_stale_temps(&d);
        assert!(!old_tmp.exists() && new_tmp.exists() && f.exists());
    }

    #[test]
    fn copy_tree_keeps_modes_links_and_times() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = TempDir::new("copytree");
        let src = d.join("src");
        fs::create_dir_all(src.join("shared/ro")).unwrap();
        fs::write(src.join("shared/ro/data"), "x").unwrap();
        fs::write(src.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::hard_link(src.join("run.sh"), src.join("run2.sh")).unwrap();
        std::os::unix::fs::symlink("run.sh", src.join("link")).unwrap();
        std::os::unix::fs::symlink("/no/such/target", src.join("dangling")).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        File::options()
            .write(true)
            .open(src.join("shared/ro/data"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::set_permissions(src.join("shared/ro"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(src.join("shared"), fs::Permissions::from_mode(0o2770)).unwrap();

        let dst = d.join("dst");
        copy_tree(&src, &dst).unwrap();
        let mode = |p: &str| fs::symlink_metadata(dst.join(p)).unwrap().mode() & 0o7777;
        assert_eq!(mode("shared"), 0o2770);
        assert_eq!(mode("shared/ro"), 0o555);
        assert_eq!(mode("run.sh"), 0o750);
        assert_eq!(fs::read_to_string(dst.join("shared/ro/data")).unwrap(), "x");
        assert_eq!(
            fs::metadata(dst.join("shared/ro/data"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        assert_eq!(
            fs::metadata(dst.join("run.sh")).unwrap().ino(),
            fs::metadata(dst.join("run2.sh")).unwrap().ino()
        );
        assert_eq!(
            fs::read_link(dst.join("link")).unwrap(),
            Path::new("run.sh")
        );
        assert_eq!(
            fs::read_link(dst.join("dangling")).unwrap(),
            Path::new("/no/such/target")
        );
        // an existing destination is refused, not merged into
        assert!(copy_tree(&src, &dst).is_err());
        // a directory of another filesystem (here: any device but the tree's) is refused
        let m = fs::metadata(&src).unwrap();
        let e = copy_entry(
            &src.join("shared"),
            &d.join("dst2"),
            m.dev() + 1,
            &mut Default::default(),
        )
        .unwrap_err();
        assert!(format!("{:#}", e).contains("is a mount point"));
        assert!(!d.join("dst2").exists());
        remove_tree(&dst);
        assert!(!dst.exists());
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(1023), "1023B");
        assert_eq!(human_size(1024), "1.0K");
        assert_eq!(human_size(1536), "1.5K");
        assert_eq!(human_size(1024 * 1024), "1.0M");
        assert_eq!(human_size(2 * 1024 * 1024 * 1024), "2.0G");
        assert_eq!(human_size(3 * 1024u64.pow(4)), "3.0T");
    }

    #[test]
    fn free_space_of_existing_and_missing_paths() {
        assert!(free_space(Path::new("/")).is_some());
        assert!(free_space(Path::new("/no/such/dir")).is_none());
    }

    #[test]
    fn tilde_shortens_only_the_callers_home() {
        let t = |p: &str, homes: &[&str]| tilde_with(Path::new(p), homes.iter().map(PathBuf::from));
        assert_eq!(t("/home/me/.config/x", &["/home/me"]), "~/.config/x");
        assert_eq!(t("/home/me", &["/home/me/"]), "~");
        // another user's home, or a name that only starts the same
        assert_eq!(t("/home/other/x", &["/home/me"]), "/home/other/x");
        assert_eq!(t("/home/me2/x", &["/home/me"]), "/home/me2/x");
        // the resolved home (`$HOME` a symlink)
        assert_eq!(t("/gpfs/me/x", &["/home/me", "/gpfs/me"]), "~/x");
        // no usable home
        assert_eq!(t("/x/y", &["/"]), "/x/y");
        assert_eq!(t("/x/y", &[""]), "/x/y");
        assert_eq!(t("(none)", &["/home/me"]), "(none)");
    }

    #[test]
    fn expand_tilde_and_var_edge_cases() {
        let h = Path::new("/home/tester");
        let lookup = |k: &str| (k == "FOO").then(|| "/opt/foo".to_string());
        assert_eq!(expand_with("~", h, &lookup), PathBuf::from("/home/tester"));
        assert_eq!(
            expand_with("~/sub/../env", h, &lookup),
            PathBuf::from("/home/tester/env")
        );
        // ~other is not expanded to our home
        assert_ne!(
            expand_with("~other/x", h, &lookup),
            PathBuf::from("/home/tester/x")
        );
        // unset and unclosed variables stay literal
        assert_eq!(
            expand_with("/a/$UNSET/${FOO/b", h, &lookup),
            PathBuf::from("/a/$UNSET/${FOO/b")
        );
    }

    #[test]
    fn quoting_round_trips_through_sh() {
        for s in ["", "a b", "it's", "$HOME`id`;|&*\\\n\"x\""] {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("printf '%s' {}", q(s))])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
    }

    #[test]
    fn lock_file_blocks_concurrent_nonblocking_caller() {
        let d = TempDir::new("lock");
        let lock = d.join("test.lock");
        let guard = lock_file(&lock, false, "unit test").unwrap();
        let err = match lock_file(&lock, false, "unit test") {
            Err(e) => e,
            Ok(_) => panic!("expected lock contention"),
        };
        assert!(format!("{:#}", err).contains("unit test"), "{:#}", err);
        drop(guard);
        assert!(lock_file(&lock, false, "unit test").is_ok());
    }

    #[test]
    fn sha256_and_malformed_json() {
        let d = TempDir::new("sha");
        assert_eq!(
            sha256_bytes(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let f = d.join("f.bin");
        fs::write(&f, b"hello").unwrap();
        assert_eq!(sha256_file(&f).unwrap(), sha256_bytes(b"hello"));
        assert!(sha256_file(&d.join("missing")).is_err());

        let bad = d.join("bad.json");
        fs::write(&bad, "{not json").unwrap();
        assert_eq!(read_json::<serde_json::Value>(&bad), None);
    }

    #[test]
    fn is_executable_skips_directories() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("exec");
        let sub = d.join("dir_with_x");
        fs::create_dir_all(&sub).unwrap();
        assert!(!is_executable(&sub));
        let plain = d.join("plain");
        fs::write(&plain, "").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable(&plain));
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&plain));
    }
}
