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
//! processes are cleaned up. Under Slurm a job's processes are killed when it ends, which
//! would break other jobs sharing the mount, so when the user's systemd instance runs,
//! squashfuse is started through `systemd-run --user` (`mount-mode`).

use crate::build::{build_tmp_root, run_logged};
use crate::config;
use crate::env::{
    compute_fingerprint, cuda_requirement, stat_sig, toml_to_string, Backend, Env, Kind, Meta,
};
use crate::runtime::{find_pixi, pixi_version, write_shims, HOST_ENV_DROP, LAYER_DIR};
use crate::util::{
    expand, home, human_size, info, is_executable, lock_file, now_iso, q, realpath, remove_tree,
    sha256_bytes, warn, warn_hint, which,
};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt; // exec, pre_exec
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_MOUNT_TIMEOUT: u64 = 600;
/// Days a replaced build's mount point is kept (jobs on other nodes may still use it).
pub const DEFAULT_MOUNT_RETENTION_DAYS: u64 = 14;
/// A dangling build symlink younger than this may belong to a build on another node.
const BUILD_LINK_MAX_AGE: Duration = Duration::from_secs(24 * 3600);
/// Suffix of the marker that retires a mount point: `<id-dir>/<build>.retired`.
const RETIRED_SUFFIX: &str = ".retired";
/// PATH while capturing the pixi activation; stripped from the captured PATH.
const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Activation variables that describe the capturing process, not the env.
const ACTIVATION_SKIP: &[&str] = &[
    "PATH",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "HOME",
    "USER",
    "PS1",
    "PIXI_IN_SHELL",
    "CONDA_OVERRIDE_CUDA",
    "PIXI_HOME",
    "PIXI_CACHE_DIR",
    "RATTLER_CACHE_DIR",
    "UV_CACHE_DIR",
    "PIXI_NO_PROGRESS",
    "TMPDIR",
];
/// Backstop against a command resolving back to a shim over and over (the direct case, e.g.
/// a stub's bin/ when the image is not mounted, is caught in `exec`); legitimate nesting
/// (`cvenv shell` -> script -> shim -> subprocess -> shim ...) stays well below the limit.
const DEPTH_VAR: &str = "_CVENV_SQUASH_DEPTH";
const MAX_DEPTH: u32 = 16;

// ---------------------------------------------------------------------------
// tools
// ---------------------------------------------------------------------------

/// The squashfuse cvenv runs: the configured one if it is executable, else the first of
/// `squashfuse_ll` and `squashfuse` on PATH. Quiet; `find_squashfuse` warns and fails.
pub(crate) fn locate_squashfuse() -> Option<PathBuf> {
    config::value("squashfuse")
        .map(|v| expand(&v))
        .filter(|p| is_executable(p))
        .or_else(|| ["squashfuse_ll", "squashfuse"].into_iter().find_map(which))
}

pub fn find_squashfuse() -> Result<PathBuf> {
    if let Some(v) = config::value("squashfuse") {
        let p = expand(&v);
        if !is_executable(&p) {
            warn(&format!(
                "configured squashfuse {} is not executable; searching PATH",
                p.display()
            ));
        }
    }
    if let Some(p) = locate_squashfuse() {
        return Ok(p);
    }
    crate::bail_hint!(
        "install it (`pixi global install squashfuse`; installation.sh fetches it on \
         Debian/Ubuntu), or `cvenv config set squashfuse PATH`",
        "squashfuse not found"
    )
}

pub fn find_fusermount() -> Option<PathBuf> {
    for n in ["fusermount3", "fusermount"] {
        if let Some(p) = which(n) {
            return Some(p);
        }
    }
    [
        "/usr/bin/fusermount3",
        "/bin/fusermount3",
        "/usr/bin/fusermount",
        "/bin/fusermount",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| is_executable(p))
}

/// Library directories of a squashfuse unpacked from distro packages into a prefix
/// (`<root>/usr/bin/squashfuse_ll`, libraries in `<root>/usr/lib/<triple>`, `<root>/lib/<triple>`).
fn squashfuse_lib_dirs(bin: &Path) -> Vec<PathBuf> {
    let real = realpath(bin);
    // a system squashfuse uses the system libraries (but /usr/local/... may be an unpacked one)
    if matches!(
        real.parent().and_then(Path::to_str),
        Some("/usr/bin" | "/bin" | "/sbin" | "/usr/sbin")
    ) {
        return vec![];
    }
    let Some(bindir) = real.parent() else {
        return vec![];
    };
    let triple = format!("{}-linux-gnu", std::env::consts::ARCH);
    let mut c = vec![
        bindir.join("../lib"),
        bindir.join("../lib64"),
        bindir.join("../lib").join(&triple),
    ];
    if let Some(root) = bindir.parent().and_then(Path::parent) {
        c.push(root.join("lib").join(&triple));
    }
    let mut out: Vec<PathBuf> = vec![];
    for p in c.into_iter().map(|p| crate::util::normalize(&p)) {
        if p.is_dir() && !out.contains(&p) && has_fuse_libs(&p) {
            out.push(p);
        }
    }
    out
}

/// Whether `dir` holds the libraries an unpacked squashfuse needs (so a squashfuse in e.g.
/// /usr/local/bin doesn't put the system's /usr/lib/<triple> on LD_LIBRARY_PATH).
fn has_fuse_libs(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()).any(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with("libsquashfuse") || n.starts_with("libfuse3")
            })
        })
        .unwrap_or(false)
}

/// LD_LIBRARY_PATH squashfuse needs (None: the default is fine).
fn squashfuse_ld_path(bin: &Path) -> Option<String> {
    let libs = squashfuse_lib_dirs(bin);
    if libs.is_empty() {
        return None;
    }
    let mut v: Vec<String> = libs.iter().map(|p| p.display().to_string()).collect();
    if let Ok(old) = std::env::var("LD_LIBRARY_PATH") {
        if !old.is_empty() {
            v.push(old);
        }
    }
    Some(v.join(":"))
}

pub(crate) fn squashfuse_env(c: &mut Command, bin: &Path) {
    if let Some(ld) = squashfuse_ld_path(bin) {
        c.env("LD_LIBRARY_PATH", ld);
    }
}

/// `squashfuse --help` (stdout and stderr): which options this build knows.
fn squashfuse_help(bin: &Path) -> String {
    let mut c = Command::new(bin);
    c.arg("--help").stdin(Stdio::null());
    squashfuse_env(&mut c, bin);
    c.output()
        .map(|o| {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            s
        })
        .unwrap_or_default()
}

/// Whether this squashfuse build knows `-o timeout=N` (idle auto-unmount).
fn supports_timeout(bin: &Path) -> bool {
    squashfuse_help(bin).contains("timeout=")
}

pub(crate) fn mount_timeout() -> u64 {
    config::value("mount-timeout")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_MOUNT_TIMEOUT)
}

// ---------------------------------------------------------------------------
// mount state
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum MountState {
    NotMounted,
    Mounted,
    /// listed, but the squashfuse process is gone ("Transport endpoint is not connected")
    Stale,
    /// mounted by another user (FUSE mounts are private to their owner)
    Foreign,
}

impl MountState {
    pub fn label(self) -> &'static str {
        match self {
            MountState::NotMounted => "not mounted",
            MountState::Mounted => "mounted",
            MountState::Stale => "stale mount",
            MountState::Foreign => "mounted by another user",
        }
    }
}

/// /proc/mounts escapes space, tab, newline and backslash as \ooo.
pub(crate) fn unescape_mount_field(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A mount point as the kernel lists it: parents resolved, the last component kept (a
/// stale FUSE mount can't be stat'ed).
pub(crate) fn canon(mnt: &Path) -> PathBuf {
    match (mnt.parent(), mnt.file_name()) {
        (Some(p), Some(n)) => realpath(p).join(n),
        _ => crate::util::absolute(mnt),
    }
}

fn mount_count_in(table: &str, mnt: &Path) -> usize {
    table
        .lines()
        .filter(|l| {
            l.split(' ')
                .nth(1)
                .map(|f| Path::new(&unescape_mount_field(f)) == mnt)
                .unwrap_or(false)
        })
        .count()
}

/// The uid that made the FUSE mount at `mnt` (`user_id=` in the mount table; the top one if
/// several are stacked).
pub fn mount_owner(mnt: &Path) -> Option<u32> {
    let table = fs::read_to_string("/proc/self/mounts").ok()?;
    owner_in(&table, &canon(mnt))
}

fn owner_in(table: &str, mnt: &Path) -> Option<u32> {
    table
        .lines()
        .filter(|l| {
            l.split(' ')
                .nth(1)
                .is_some_and(|f| Path::new(&unescape_mount_field(f)) == mnt)
        })
        .filter_map(|l| {
            l.split(' ')
                .nth(3)?
                .split(',')
                .find_map(|o| o.strip_prefix("user_id="))?
                .parse()
                .ok()
        })
        .next_back()
}

/// The squashfuse mount points in this process's mount table (as the kernel lists them):
/// of type `fuse.squashfuse*`, or named after the squashfuse cvenv uses (a `squashfuse`
/// setting may point at one of another name).
pub fn fuse_mounts_here() -> Vec<PathBuf> {
    let ours = locate_squashfuse().and_then(|p| {
        p.file_name()
            .map(|n| format!("fuse.{}", n.to_string_lossy()))
    });
    fs::read_to_string("/proc/self/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            (f.len() > 2 && (f[2].starts_with("fuse.squashfuse") || ours.as_deref() == Some(f[2])))
                .then(|| PathBuf::from(unescape_mount_field(f[1])))
        })
        .collect()
}

/// "another user", or who that is: their name (or uid) for messages.
pub fn mounted_by(mnt: &Path) -> String {
    match mount_owner(mnt) {
        Some(uid) => crate::util::user_label(uid),
        None => "another user".into(),
    }
}

pub fn state(mnt: &Path) -> MountState {
    let table = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    if mount_count_in(&table, &canon(mnt)) == 0 {
        return MountState::NotMounted;
    }
    // opendir always reaches squashfuse; stat may be answered from the kernel's attribute
    // cache even when the squashfuse process is gone
    match fs::read_dir(mnt) {
        Ok(_) => MountState::Mounted,
        Err(e) => match e.raw_os_error() {
            Some(libc::EACCES) | Some(libc::EPERM) => MountState::Foreign,
            _ => MountState::Stale,
        },
    }
}

pub fn unmount(mnt: &Path, lazy: bool) -> bool {
    let Some(fm) = find_fusermount() else {
        return false;
    };
    let mut c = Command::new(fm);
    c.arg("-u");
    if lazy {
        c.arg("-z");
    }
    c.arg(mnt)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// mounting
// ---------------------------------------------------------------------------

/// `mount-mode`. Auto: a private namespace (privns.rs) where that works, else a shared
/// mount through systemd if the user's instance runs, else directly. Private: only private
/// namespaces. Systemd, Direct: only shared mounts, started that way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MountMode {
    Auto,
    Private,
    Systemd,
    Direct,
}

/// Whether `mount-mode` is `private` (private mounts only, no fallback).
pub(crate) fn private_mounts_forced() -> bool {
    matches!(mount_mode(), Ok(MountMode::Private))
}

/// Whether `mount-mode` lets commands mount privately (`auto` or `private`).
pub(crate) fn private_mounts_allowed() -> bool {
    matches!(mount_mode(), Ok(MountMode::Auto | MountMode::Private))
}

fn mount_mode() -> Result<MountMode> {
    match config::value("mount-mode")
        .map(|v| v.trim().to_lowercase())
        .as_deref()
    {
        None | Some("") | Some("auto") => Ok(MountMode::Auto),
        Some("systemd") => Ok(MountMode::Systemd),
        Some("direct") => Ok(MountMode::Direct),
        Some("private") => Ok(MountMode::Private),
        Some(o) => bail!(
            "invalid `mount-mode` setting '{}' (auto, private, systemd or direct)",
            o
        ),
    }
}

/// The runtime directory of this user's systemd instance, if one is running here.
pub(crate) fn systemd_user_runtime() -> Option<PathBuf> {
    which("systemd-run")?;
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })));
    if dir.join("systemd/private").exists() || dir.join("bus").exists() {
        Some(dir)
    } else {
        None
    }
}

fn wait_mounted(mnt: &Path, timeout: Duration) -> bool {
    let t0 = Instant::now();
    loop {
        if state(mnt) == MountState::Mounted {
            return true;
        }
        if t0.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `force_nonempty`: retrying after FUSE refused a non-empty mount point (see `mount_options`).
fn squashfuse_args(sq: &Path, mnt: &Path, force_nonempty: bool) -> Vec<String> {
    squashfuse_args_with(
        sq,
        mnt,
        force_nonempty,
        &squashfuse_help(sq),
        mount_timeout(),
    )
}

fn squashfuse_args_with(
    sq: &Path,
    mnt: &Path,
    force_nonempty: bool,
    help: &str,
    timeout: u64,
) -> Vec<String> {
    let nonempty = dir_has_entries(mnt) && (force_nonempty || fuse_major(sq) == Some(2));
    mount_options(help, timeout, nonempty, sq)
}

fn dir_has_entries(d: &Path) -> bool {
    fs::read_dir(d)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false)
}

/// The FUSE major version a squashfuse is built for, from the library it links (its --help
/// doesn't say). None: not recognizable, e.g. linked statically.
pub(crate) fn fuse_major(sq: &Path) -> Option<u8> {
    let bytes = fs::read(realpath(sq)).ok()?;
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    if has(b"libfuse3.so") {
        Some(3)
    } else if has(b"libfuse.so.2") {
        Some(2)
    } else {
        None
    }
}

/// squashfuse options:
/// - `-o timeout=N`: unmount when idle (if this build knows it).
/// - `-o nonempty` (`nonempty`) to mount over a non-empty directory (a wrap-install stub):
///   FUSE 3 always allows that and rejects the option; FUSE 2 (e.g. EPEL's squashfuse on EL8,
///   with FUSE 2's fusermount) refuses without it.
fn mount_options(help: &str, timeout: u64, nonempty: bool, sq: &Path) -> Vec<String> {
    let mut opts: Vec<String> = vec![];
    if timeout > 0 {
        if help.contains("timeout=") {
            opts.push(format!("timeout={}", timeout));
        } else {
            warn_hint(
                &format!(
                    "{} has no `-o timeout=`: idle mounts are never unmounted",
                    sq.display()
                ),
                "use a newer squashfuse, or unmount with `fusermount3 -u DIR`",
            );
        }
    }
    if nonempty {
        opts.push("nonempty".into());
    }
    if opts.is_empty() {
        vec![]
    } else {
        vec!["-o".into(), opts.join(",")]
    }
}

/// FUSE refused to mount over a non-empty directory.
fn is_nonempty_refusal(e: &anyhow::Error) -> bool {
    let text = format!("{:#}", e);
    text.contains("not empty") || text.contains("'nonempty'")
}

/// A clearer error when FUSE refused to mount over a non-empty directory.
fn explain_mount_error(e: anyhow::Error, sq: &Path, mnt: &Path) -> anyhow::Error {
    // squashfuse: "Squashfs image uses zstd compression, this version supports only zlib, ..."
    if format!("{:#}", e).contains("compression, this version supports only") {
        return e.context(crate::util::Hinted {
            msg: format!(
                "{} can't read this image's compression (it was built on a node that can)",
                sq.display()
            ),
            hint: "`cvenv config set compression gzip`, then rebuild the env".into(),
        });
    }
    if !is_nonempty_refusal(&e) {
        return e;
    }
    let fm = find_fusermount()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "fusermount".into());
    e.context(crate::util::Hinted {
        msg: format!(
            "FUSE on this node can't mount over {} (a wrap-install stub): {} is built for FUSE 3, \
             {} is FUSE 2's",
            mnt.display(),
            sq.display(),
            fm
        ),
        hint: "install FUSE 3 (fusermount3) on the nodes, or `cvenv config set squashfuse` to a \
               squashfuse built for FUSE 2"
            .into(),
    })
}

/// None, or why mounts from this squashfuse never go away by themselves (for `cvenv info`).
pub fn timeout_problem(sq: &Path) -> Option<String> {
    (mount_timeout() > 0 && !supports_timeout(sq)).then(|| {
        format!(
            "{} has no `-o timeout=`: mounts stay until unmounted",
            sq.display()
        )
    })
}

/// The user bus of *this* node: a DBUS_SESSION_BUS_ADDRESS inherited from the login node
/// (Slurm exports the submitting shell's environment) can point at a bus that doesn't exist
/// here, which makes `systemd-run --user` fail.
pub(crate) fn user_bus_env(c: &mut Command, runtime: &Path) {
    let bus = runtime.join("bus");
    if bus.exists() {
        c.env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", bus.display()),
        );
    } else {
        c.env_remove("DBUS_SESSION_BUS_ADDRESS"); // systemd then uses its private socket
    }
}

/// Mount through `systemd-run --user`: the squashfuse process then belongs to the user's
/// systemd instance instead of the current Slurm job, so it outlives the job.
fn mount_systemd(
    sq: &Path,
    runtime: &Path,
    image: &Path,
    mnt: &Path,
    errf: &Path,
    force_nonempty: bool,
) -> Result<()> {
    let unit = format!(
        "cvenv-mount-{}-{}",
        &sha256_bytes(canon(mnt).as_os_str().as_encoded_bytes())[..12],
        std::process::id()
    );
    let mut c = Command::new(which("systemd-run").unwrap_or_else(|| PathBuf::from("systemd-run")));
    c.args(["--user", "--collect", "--quiet", "--unit", &unit])
        .arg("--property=StandardOutput=null")
        .arg(format!("--property=StandardError=file:{}", errf.display()));
    if let Some(ld) = squashfuse_ld_path(sq) {
        c.arg(format!("--setenv=LD_LIBRARY_PATH={}", ld));
    }
    c.arg(sq)
        .arg("-f")
        .args(squashfuse_args(sq, mnt, force_nonempty))
        .arg(image)
        .arg(mnt);
    c.env("XDG_RUNTIME_DIR", runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    user_bus_env(&mut c, runtime);
    let out = c.output().context("running systemd-run")?;
    if !out.status.success() {
        bail!(
            "systemd-run failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if wait_mounted(mnt, Duration::from_secs(10)) {
        return Ok(());
    }
    let mut stop = Command::new("systemctl");
    stop.args(["--user", "stop", &unit])
        .env("XDG_RUNTIME_DIR", runtime)
        .stderr(Stdio::null());
    user_bus_env(&mut stop, runtime);
    let _ = stop.status();
    bail!(
        "the systemd unit {} did not mount the image: {}",
        unit,
        fs::read_to_string(errf).unwrap_or_default().trim()
    );
}

/// Descriptors above stderr that this process inherited without close-on-exec (e.g. bash's
/// `2> >(tee ...)` leaves the pipe at fd 63, or a script's `exec 3>file`).
pub(crate) fn inherited_fds() -> Vec<libc::c_int> {
    let Ok(rd) = fs::read_dir("/proc/self/fd") else {
        return vec![];
    };
    rd.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<libc::c_int>().ok())
        .filter(|&fd| fd > 2)
        .filter(|&fd| {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            flags >= 0 && flags & libc::FD_CLOEXEC == 0
        })
        .collect()
}

/// Mount from this process: squashfuse daemonizes, but stays in the current Slurm job and
/// is killed when the job ends.
fn mount_direct(
    sq: &Path,
    image: &Path,
    mnt: &Path,
    errf: &Path,
    force_nonempty: bool,
) -> Result<()> {
    let mut c = Command::new(sq);
    // the daemon lives on after we exit: it must not keep our caller's pipes open (a
    // `$(cvenv run ...)` would wait until the mount times out)
    let fds = inherited_fds();
    unsafe {
        c.pre_exec(move || {
            for &fd in &fds {
                libc::close(fd);
            }
            Ok(())
        });
    }
    c.args(squashfuse_args(sq, mnt, force_nonempty))
        .arg(image)
        .arg(mnt)
        .current_dir("/");
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(errf)?);
    squashfuse_env(&mut c, sq);
    let st = c
        .status()
        .with_context(|| format!("running {}", sq.display()))?;
    // squashfuse returns once the mount is in place
    if st.success() && wait_mounted(mnt, Duration::from_secs(5)) {
        return Ok(());
    }
    bail!("{}", fs::read_to_string(errf).unwrap_or_default().trim());
}

/// `flock` on the mount point directory (opened before mounting, so the lock is on the
/// underlying directory). Best effort: unsupported locks, a mount of another user (EACCES)
/// or a stale mount (ENOTCONN) just skip it; the state checks that follow handle those.
fn lock_mount_point(mnt: &Path) -> Result<Option<fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    // std opens with O_CLOEXEC: a squashfuse started by mount_direct must not inherit the
    // fd, or it would hold the lock for as long as the mount lives
    let f = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(mnt)
    {
        Ok(f) => f,
        Err(_) => return Ok(None),
    };
    let t0 = Instant::now();
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(f));
        }
        let err = std::io::Error::last_os_error().raw_os_error();
        if err != Some(libc::EWOULDBLOCK) && err != Some(libc::EINTR) {
            // ENOSYS / ENOLCK / EOPNOTSUPP (no lock support, e.g. NFS without lockd), ...
            return Ok(None);
        }
        if t0.elapsed() > Duration::from_secs(30) {
            bail!(
                "{} is being mounted by another user (waited 30s); try again",
                mnt.display()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The mode of an unshared mount point: others may only enter it. fusermount3 is setuid root
/// and mounts as root, which NFS with root squashing treats as someone else (with the
/// caller's groups), so a 0700 mount point refuses the mount with EACCES (0701 does too, as
/// the group bits apply). Entering reveals nothing: the directory is empty, and once mounted
/// FUSE keeps other users out (no allow_other).
pub const PRIVATE_MOUNT_MODE: u32 = 0o711;

/// The directories root has to enter to mount and unmount at `mnt`: the mount point, and with
/// `managed` its parent `<mount-root>/<env-id>` (fusermount3 unmounts from the parent). Not
/// the mount root itself, which may hold the user's other files, and nothing above a
/// wrap-install stub (`managed == false`), which sits in the user's own directories.
fn dirs_to_enter(mnt: &Path, managed: bool) -> impl Iterator<Item = &Path> {
    mnt.ancestors().take(if managed { 2 } else { 1 })
}

/// Add the search bits root needs on NFS (see `PRIVATE_MOUNT_MODE`) to the unmounted mount
/// point `mnt` (and what else `dirs_to_enter` names). Repairs mount points made 0700 by cvenv
/// 0.6.2, `cvenv share --private` or a strict umask. Best effort: directories of others are
/// left alone.
pub(crate) fn make_enterable(mnt: &Path, managed: bool) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = unsafe { libc::geteuid() };
    for d in dirs_to_enter(mnt, managed) {
        if let Ok(md) = fs::metadata(d) {
            let mode = md.permissions().mode() & 0o7777;
            if md.is_dir() && md.uid() == uid && mode & 0o011 != 0o011 {
                let _ = fs::set_permissions(d, fs::Permissions::from_mode(mode | 0o011));
            }
        }
    }
}

/// A hint for a mount refused with EACCES: a directory `make_enterable` could not open (it
/// belongs to someone else, or the chmod failed).
fn permission_hint(e: anyhow::Error, mnt: &Path, managed: bool) -> anyhow::Error {
    use std::os::unix::fs::PermissionsExt;
    if !format!("{:#}", e).contains("Permission denied") {
        return e;
    }
    let closed: Vec<&Path> = dirs_to_enter(mnt, managed)
        .filter(|d| fs::metadata(d).is_ok_and(|md| md.permissions().mode() & 0o011 != 0o011))
        .collect();
    if closed.is_empty() {
        return e;
    }
    let not_mine = closed
        .iter()
        .any(|d| crate::util::owned_by_me(d) == Some(false));
    let closed: Vec<_> = closed.iter().map(|d| q(&d.display().to_string())).collect();
    let cmd = format!("chmod go+x {}", closed.join(" "));
    e.context(crate::util::Hinted {
        msg: format!(
            "fusermount3 mounts as root, which a file system with root squashing (NFS) treats \
             as another user: it can't enter {}",
            closed.join(", ")
        ),
        hint: if not_mine {
            format!("ask the env's owner to run `{}`", cmd)
        } else {
            cmd
        },
    })
}

/// Make sure `image` is mounted at `mnt` on this node (mounting it if needed). With
/// `create`, a missing mount point is created (cvenv-managed mount points are just empty
/// directories; wrap-install mount points are the user's own directories and are not).
pub fn ensure_mounted(image: &Path, mnt: &Path, create: bool) -> Result<()> {
    if state(mnt) == MountState::Mounted {
        return Ok(());
    }
    // in a cvenv command's user namespace fusermount can't mount: its holder does
    if crate::privns::in_holder_namespace() {
        if !image.is_file() {
            bail!("image {} is missing", image.display());
        }
        return crate::privns::mount_inside(&find_squashfuse()?, image, mnt);
    }
    let key = &sha256_bytes(canon(mnt).as_os_str().as_encoded_bytes())[..16];
    let _l = lock_file(
        &build_tmp_root()?
            .join("mounts")
            .join(format!("{}.lock", key)),
        true,
        "the mount lock",
    )?;
    // Other users of a shared env have their own lock above: also lock the mount point
    // itself, so two users can't both see "not mounted" and stack two FUSE mounts.
    if create && state(mnt) == MountState::NotMounted && fs::symlink_metadata(mnt).is_err() {
        fs::create_dir_all(mnt)
            .with_context(|| format!("recreating the mount point {}", mnt.display()))?;
    }
    let _dir_lock = lock_mount_point(mnt)?;
    let mut repairs = 0;
    loop {
        match state(mnt) {
            MountState::Mounted => return Ok(()),
            MountState::NotMounted => break,
            MountState::Foreign => crate::bail_hint!(
                "use another node, or wait until the mount is idle and goes away by itself",
                "{} is mounted by {} on this node",
                mnt.display(),
                mounted_by(mnt)
            ),
            MountState::Stale => {
                // left behind by a killed squashfuse (e.g. at the end of a Slurm job)
                repairs += 1;
                if repairs > 4 || !unmount(mnt, true) {
                    crate::bail_hint!(
                        format!("fusermount3 -uz {}", q(&mnt.display().to_string())),
                        "{} is a stale mount that could not be removed",
                        mnt.display()
                    );
                }
            }
        }
    }
    if !image.is_file() {
        bail!("image {} is missing", image.display());
    }
    if !mnt.is_dir() {
        if !create || fs::symlink_metadata(mnt).is_ok() {
            bail!("mount point {} is missing", mnt.display());
        }
        fs::create_dir_all(mnt)
            .with_context(|| format!("recreating the mount point {}", mnt.display()))?;
    }
    make_enterable(mnt, create);
    if !Path::new("/dev/fuse").exists() {
        bail!("/dev/fuse does not exist on this node: FUSE mounts are not possible here");
    }
    if find_fusermount().is_none() {
        bail!("fusermount3 (or fusermount) not found: FUSE mounts need it (package fuse3)");
    }
    let sq = find_squashfuse()?;
    let errf = build_tmp_root()?
        .join("mounts")
        .join(format!("{}-{}.err", key, std::process::id()));
    let mode = mount_mode()?;
    let runtime = if mode == MountMode::Direct {
        None
    } else {
        systemd_user_runtime()
    };
    let debug = std::env::var_os("CVENV_DEBUG").is_some();
    let attempt = |force_nonempty: bool| -> Result<()> {
        match (mode, runtime.as_deref()) {
            (MountMode::Systemd, None) => Err(anyhow!(
                "mount-mode is 'systemd' but no systemd user instance is running on this node"
            )),
            (_, Some(rt)) => match mount_systemd(&sq, rt, image, mnt, &errf, force_nonempty) {
                Ok(()) => {
                    if debug {
                        info(&format!(
                            "mounted {} at {} (systemd user unit)",
                            image.display(),
                            mnt.display()
                        ));
                    }
                    Ok(())
                }
                Err(e) if mode == MountMode::Auto => {
                    if debug {
                        warn(&format!(
                            "mounting through systemd failed ({:#}); mounting directly",
                            e
                        ));
                    }
                    mount_direct(&sq, image, mnt, &errf, force_nonempty)
                }
                Err(e) => Err(e),
            },
            (_, None) => mount_direct(&sq, image, mnt, &errf, force_nonempty),
        }
    };
    let mut res = attempt(false);
    // a squashfuse whose FUSE version wasn't recognizable: FUSE 2 needs -o nonempty for a
    // non-empty mount point (FUSE 3 never refuses one, so this only ever retries on FUSE 2)
    if matches!(&res, Err(e) if is_nonempty_refusal(e))
        && fuse_major(&sq).is_none()
        && dir_has_entries(mnt)
    {
        res = attempt(true);
    }
    let _ = fs::remove_file(&errf);
    res.map_err(|e| permission_hint(explain_mount_error(e, &sq, mnt), mnt, create))
        .with_context(|| format!("mounting {} at {} failed", image.display(), mnt.display()))?;
    if debug {
        info(&format!("mounted {} at {}", image.display(), mnt.display()));
    }
    Ok(())
}

/// Make the image of `env` available at `mnt` for a command this process is about to run: in
/// the user's private namespace on this node (joining it) where that works, else as a shared
/// mount. wrap-install envs always use shared mounts: their mount point is the original tree,
/// which programs outside cvenv may read.
fn ensure_mounted_for_command(env: &Env, mnt: &Path) -> Result<()> {
    let managed = env.kind != Kind::WrapInstall;
    // already there for this process (a shared mount, or the namespace it runs in)
    if state(mnt) == MountState::Mounted {
        return Ok(());
    }
    let mode = mount_mode()?;
    // in a user namespace (a cvenv command's, or a container's) fusermount can't mount:
    // wrap-install envs mount privately too, whatever `mount-mode` says
    let userns = crate::privns::in_user_namespace();
    if userns || (managed && matches!(mode, MountMode::Auto | MountMode::Private)) {
        let image = env.image();
        if !image.is_file() {
            bail!("image {} is missing", image.display());
        }
        // a stale shared mount of ours (its squashfuse killed, e.g. at the end of a job)
        if state(mnt) == MountState::Stale {
            unmount(mnt, true);
        }
        // (an empty directory of our own: created again if missing, as for shared mounts; not
        // where something is mounted: a stale or another user's mount can't be stat'ed)
        if managed && state(mnt) == MountState::NotMounted && fs::symlink_metadata(mnt).is_err() {
            fs::create_dir_all(mnt)
                .with_context(|| format!("recreating the mount point {}", mnt.display()))?;
        }
        let sq = find_squashfuse()?;
        if crate::privns::mount(&sq, &image, mnt, mode == MountMode::Private)? {
            return Ok(());
        }
    }
    ensure_mounted(&env.image(), mnt, managed)
}

/// pixi leaves `<workspace>/.pixi/envs` as a symlink to the install location. While the
/// image is mounted, host pixi (`cvenv add`, ...) would follow it, find an env it thinks was
/// moved and refuse to work, so the link is removed after builds and before host pixi runs.
pub fn drop_pixi_envs_link(env: &Env) {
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

/// Where a wrap-install env's squashed tree must be mounted, or None when the original
/// tree is still in place (then commands run from it directly).
fn wrap_install_mount(env: &Env, meta: &Meta) -> Result<Option<PathBuf>> {
    let ip = meta
        .install_path
        .clone()
        .ok_or_else(|| anyhow!("env '{}' has no recorded installation path", env.name))?;
    let replaced = crate::share::is_stub(meta.replaced, &ip)
        || fs::read_dir(&ip)
            .map(|mut d| d.next().is_none())
            .unwrap_or(false);
    if replaced || state(&ip) != MountState::NotMounted {
        Ok(Some(ip))
    } else if ip.is_dir() {
        Ok(None)
    } else {
        bail!(
            "{} (the mount point of env '{}') does not exist; recreate the directory",
            ip.display(),
            env.name
        )
    }
}

/// The mount point of a built env (None: wrap-install whose original tree is in place).
pub fn mount_point(env: &Env) -> Result<Option<PathBuf>> {
    let meta = env.meta().ok_or_else(|| {
        anyhow!(
            "env '{}' has no build metadata - run `{}`",
            env.name,
            env.rebuild_hint()
        )
    })?;
    if env.kind == Kind::WrapInstall {
        return wrap_install_mount(env, &meta);
    }
    match meta.mount_dir {
        Some(m) => Ok(Some(m)),
        None => bail!(
            "env '{}' has no mount point recorded - run `{}`",
            env.name,
            env.rebuild_hint()
        ),
    }
}

// ---------------------------------------------------------------------------
// running commands
// ---------------------------------------------------------------------------

/// Replace the current process with `args` running from the env's mounted image.
/// The command that runs `args` (mode "exec") or an interactive bash ("shell") with the
/// mounted image of `env`.
pub fn command(env: &Env, args: &[String], mode: &str) -> Result<Command> {
    let depth: u32 = std::env::var(DEPTH_VAR)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if depth >= MAX_DEPTH {
        crate::bail_hint!(
            format!(
                "check the image's mount with `cvenv info --env {}`",
                env.selector()
            ),
            "env '{}': the command keeps resolving back to a cvenv shim",
            env.name
        );
    }
    let meta = env.meta().ok_or_else(|| {
        anyhow!(
            "env '{}' has no build metadata - run `{}`",
            env.name,
            env.rebuild_hint()
        )
    })?;
    if let Some(mnt) = mount_point(env)? {
        ensure_mounted_for_command(env, &mnt)?;
    }
    let cfg = env.cfg();
    let mut penv: BTreeMap<String, String> = std::env::vars().collect();
    crate::runtime::drop_host_vars(env, &mut penv, false);
    let mut prepend: Vec<String> = vec![];
    let mut conda_activate: Option<PathBuf> = None;
    if env.kind == Kind::WrapInstall {
        let ip = meta.install_path.clone().unwrap_or_default();
        prepend.extend(
            meta.bin_dirs
                .iter()
                .map(|d| ip.join(d).display().to_string()),
        );
        if meta.conda {
            penv.insert("CONDA_PREFIX".into(), ip.display().to_string());
            conda_activate = Some(ip);
        }
    } else {
        penv.extend(meta.activation.clone());
        prepend.extend(meta.path_prepend.clone());
    }
    if let Some(t) = cfg.get("env").and_then(|v| v.as_table()) {
        for (k, v) in t {
            penv.insert(k.clone(), toml_to_string(v));
        }
    }
    penv.insert("CVENV_ENV".into(), env.name.clone());
    penv.insert("CVENV_IMAGE".into(), env.image().display().to_string());
    penv.insert(DEPTH_VAR.into(), (depth + 1).to_string());
    if cfg
        .get("isolate-user-site")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
    {
        penv.insert("PYTHONNOUSERSITE".into(), "1".into());
    }
    // pip can't write to the read-only image; never let it fall back to ~/.local
    if std::env::var_os("CVENV_ALLOW_PIP").is_none() {
        penv.insert("PIP_USER".into(), "0".into());
    }
    // another env's shims (it is active in this shell) must not stand in for commands this
    // env lacks; this env's own shim dir stays (its pip guards)
    let mut host_path = penv.get("PATH").cloned().unwrap_or_default();
    if let Some(other) = std::env::var_os("CVENV_SHIM_DIR").filter(|d| !d.is_empty()) {
        let other = PathBuf::from(other);
        if crate::util::normalize(&other) != crate::util::normalize(&env.shim_dir()) {
            host_path = crate::runtime::path_without(&host_path, &[other]);
        }
    }
    let mut path: Vec<String> = prepend.clone();
    path.extend(
        host_path
            .split(':')
            .filter(|p| !p.is_empty() && !prepend.iter().any(|x| x == p))
            .map(String::from),
    );
    penv.insert("PATH".into(), path.join(":"));

    let mut argv: Vec<String> = if mode == "shell" {
        penv.insert("PS1".into(), format!("({}) \\w \\$ ", env.name));
        let mut v = vec!["bash".to_string(), "--norc".into()];
        v.extend(args.iter().cloned());
        v
    } else {
        args.to_vec()
    };
    if argv.is_empty() {
        bail!("no command given");
    }
    let cmd = argv[0].clone();
    if !argv[0].contains('/') {
        if let Some(p) = meta.exec_paths.get(&argv[0]) {
            argv[0] = p.clone();
        }
    }
    // a command that should come from the image but resolves to a shim (e.g. the stub's
    // bin/ of a wrap-install env whose image is not mounted) would only call us again
    let resolved = if argv[0].contains('/') {
        Some(PathBuf::from(&argv[0]))
    } else {
        penv.get("PATH").and_then(|p| {
            std::env::split_paths(p)
                .map(|d| d.join(&argv[0]))
                .find(|c| is_executable(c))
        })
    };
    if let Some(r) = &resolved {
        let expected_in_image = meta.exec_paths.contains_key(&cmd)
            || meta
                .install_path
                .as_ref()
                .is_some_and(|ip| crate::util::is_under(r, ip));
        if expected_in_image && crate::runtime::is_shim(r) {
            crate::bail_hint!(
                format!(
                    "check the image's mount with `cvenv info --env {}`",
                    env.selector()
                ),
                "env '{}': {} resolves to a cvenv shim, not to the image's command",
                env.name,
                cmd
            );
        }
    }
    if let Some(ip) = conda_activate {
        // conda envs: run the packages' activate.d scripts like `conda activate` would
        let mut w = vec![
            "/bin/bash".to_string(),
            "-c".into(),
            format!("for f in {}/etc/conda/activate.d/*.sh; do [ -f \"$f\" ] && . \"$f\"; done; exec \"$@\"", q(&ip.display().to_string())),
            "cvenv-activate".into(),
        ];
        w.extend(argv);
        argv = w;
    }
    if std::env::var_os("CVENV_DEBUG").is_some() {
        info(&format!(
            "exec (squashfuse): {}",
            argv.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ")
        ));
    }
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).env_clear().envs(&penv);
    Ok(c)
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
pub fn task_pixi_home(env: &Env) -> Result<PathBuf> {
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

/// Split `pixi shell-hook --json` variables into (variables to set, PATH entries to prepend).
fn split_activation(
    vars: &serde_json::Map<String, serde_json::Value>,
    base_path: &str,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut set = BTreeMap::new();
    let mut prepend = vec![];
    let base: Vec<&str> = base_path.split(':').collect();
    for (k, v) in vars {
        let v = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => continue, // unset, not the string "null"
            other => other.to_string(),
        };
        if k == "PATH" {
            prepend = v
                .split(':')
                .filter(|p| !p.is_empty() && !base.contains(p))
                .map(String::from)
                .collect();
        } else if !ACTIVATION_SKIP.contains(&k.as_str()) {
            set.insert(k.clone(), v);
        }
    }
    (set, prepend)
}

/// Whether this mksquashfs knows `-quiet` (squashfs-tools 4.3 exits with "invalid option").
fn mksquashfs_has_quiet(mk: &Path) -> bool {
    Command::new(mk)
        .arg("-help")
        .stdin(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains("-quiet")
                || String::from_utf8_lossy(&o.stderr).contains("-quiet")
        })
        .unwrap_or(false)
}

/// Whether `version` (image.json `cvenv_version`) is older than 0.6.0, which started recording
/// sharing. Unknown or missing counts as older.
fn built_before_0_6(version: &str) -> bool {
    let mut it = version.split('.').map(|p| p.parse::<u64>().ok());
    match (it.next().flatten(), it.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) < (0, 6),
        _ => true,
    }
}

/// Whether `version` is 0.6.0 or 0.6.1, which kept unrecorded envs' mount point bits.
fn built_by_0_6_0_or_1(version: &str) -> bool {
    matches!(
        version.split('.').take(3).collect::<Vec<_>>()[..],
        ["0", "6", "0" | "1"]
    )
}

/// pixi must record the mount point, not the scratch directory behind the build symlink.
fn check_no_stage_leak(prefix: &Path, stage: &Path) -> Result<()> {
    let needle = stage.display().to_string();
    let mut files: Vec<PathBuf> = fs::read_dir(prefix.join("bin"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    files.truncate(300);
    files.push(prefix.join("conda-meta").join("history"));
    let mut buf = vec![0u8; 4096];
    for f in files {
        if !fs::symlink_metadata(&f)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        if let Ok(mut fh) = fs::File::open(&f) {
            let n = fh.read(&mut buf).unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n]).contains(&needle) {
                crate::bail_hint!(
                    "this pixi version resolves the build symlink; use another one (`cvenv config set pixi PATH`)",
                    "{} refers to the build directory {}, not the mount point",
                    f.display(),
                    needle
                );
            }
        }
    }
    Ok(())
}

const STAGE_DIR: &str = "root";

struct StagedEnv {
    prefix: PathBuf,
    bins: Vec<String>,
    activation: BTreeMap<String, String>,
    path_prepend: Vec<String>,
    packages: Vec<u8>,
}

fn capture_activation(
    env: &Env,
    pixi: &Path,
    home_dir: &Path,
    cache: &Path,
    work: &Path,
    cuda: Option<&str>,
    log: &mut fs::File,
) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let manifest = env.manifest.display().to_string();
    let mut hook = Command::new(pixi);
    hook.args([
        "shell-hook",
        "--json",
        "--frozen",
        "--manifest-path",
        &manifest,
        "-e",
        &env.pixi_env,
    ])
    .current_dir(env.manifest_dir())
    .env_clear()
    .env("HOME", home())
    .env("USER", crate::util::username())
    .env("PATH", BASE_PATH)
    .env("PIXI_HOME", home_dir)
    .env("PIXI_CACHE_DIR", cache)
    .env("TMPDIR", work)
    .stdin(Stdio::null());
    if let Some(cu) = cuda {
        hook.env("CONDA_OVERRIDE_CUDA", cu);
    }
    let out = hook.output().context("running `pixi shell-hook`")?;
    log.write_all(&out.stderr)?;
    if !out.status.success() {
        bail!(
            "capturing the pixi activation failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parsing `pixi shell-hook --json` output")?;
    let vars = v
        .get("environment_variables")
        .and_then(|x| x.as_object())
        .ok_or_else(|| anyhow!("unexpected `pixi shell-hook --json` output"))?;
    let (activation, path_prepend) = split_activation(vars, BASE_PATH);
    writeln!(
        log,
        "# activation: {} variables, PATH += {}",
        activation.len(),
        path_prepend.join(":")
    )?;

    Ok((activation, path_prepend))
}

/// Install through the mount symlink so embedded paths survive publication.
fn stage_pixi(
    env: &Env,
    pixi: &Path,
    work: &Path,
    cache: &Path,
    mnt: &Path,
    update: bool,
    log: &mut fs::File,
) -> Result<StagedEnv> {
    let stage = work.join(STAGE_DIR);
    let home_dir = pixi_home_for(&work.join("pixi-home"), mnt)?;
    let cuda = std::env::var("CONDA_OVERRIDE_CUDA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| cuda_requirement(env));
    let manifest = env.manifest.display().to_string();
    let pixi_cmd = |args: &[&str]| -> Command {
        let mut c = Command::new(pixi);
        c.args(args)
            .current_dir(env.manifest_dir())
            .env("PIXI_HOME", &home_dir)
            .env("PIXI_CACHE_DIR", cache)
            .env("RATTLER_CACHE_DIR", cache)
            .env("UV_CACHE_DIR", cache.join("uv"))
            .env("PIXI_NO_PROGRESS", "true")
            .env("TMPDIR", work);
        for k in HOST_ENV_DROP {
            c.env_remove(k);
        }
        // host settings that would override PIXI_HOME's config (install location)
        c.env_remove("PIXI_CONFIG_FILE")
            .env_remove("PIXI_NO_CONFIG");
        if let Some(cu) = &cuda {
            // pixi checks [system-requirements] against the build machine, which usually has no GPU
            c.env("CONDA_OVERRIDE_CUDA", cu);
        }
        c
    };
    if update
        && !run_logged(
            &mut pixi_cmd(&["update", "--manifest-path", &manifest]),
            log,
        )?
        .success()
    {
        bail!("`pixi update` failed");
    }
    if !run_logged(
        &mut pixi_cmd(&["install", "--manifest-path", &manifest, "-e", &env.pixi_env]),
        log,
    )?
    .success()
    {
        bail!("`pixi install` failed");
    }
    let proj = fs::read_dir(mnt)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .find(|n| {
            mnt.join(n)
                .join("envs")
                .join(&env.pixi_env)
                .join("conda-meta")
                .is_dir()
        })
        .ok_or_else(|| anyhow!("pixi did not install the env under {}", mnt.display()))?;
    let prefix = mnt.join(proj).join("envs").join(&env.pixi_env);
    check_no_stage_leak(&prefix, &stage)?;

    let (activation, path_prepend) =
        capture_activation(env, pixi, &home_dir, cache, work, cuda.as_deref(), log)?;
    let mut bins: Vec<String> = fs::read_dir(prefix.join("bin"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    bins.sort();
    let pkgs = pixi_cmd(&[
        "list",
        "--frozen",
        "--manifest-path",
        &manifest,
        "-e",
        &env.pixi_env,
    ])
    .stdin(Stdio::null())
    .output()?;
    // pixi's task cache goes next to the env, which is read-only once squashed: a link to
    // the directory `cvenv run` opens on TASK_CACHE_FD
    let workspace_dir = prefix.parent().and_then(Path::parent).unwrap_or(mnt);
    let tc = workspace_dir.join(crate::runtime::TASK_CACHE_DIR);
    if fs::symlink_metadata(&tc).is_ok() {
        remove_tree(&tc);
        let _ = fs::remove_file(&tc);
    }
    std::os::unix::fs::symlink(
        format!("/proc/self/fd/{}", crate::runtime::TASK_CACHE_FD),
        &tc,
    )?;
    let src = stage.join(".cvenv-src");
    fs::create_dir_all(&src)?;
    fs::copy(
        &env.manifest,
        src.join(env.manifest.file_name().unwrap_or_default()),
    )?;
    if env.lock_path().is_file() {
        fs::copy(env.lock_path(), src.join("pixi.lock"))?;
    }
    fs::write(src.join("packages.txt"), &pkgs.stdout)?;

    Ok(StagedEnv {
        prefix,
        bins,
        activation,
        path_prepend,
        packages: pkgs.stdout,
    })
}

fn create_image(
    mksquashfs: &Path,
    stage: &Path,
    partial: &Path,
    log: &mut fs::File,
) -> Result<crate::compression::Compression> {
    let compression = crate::compression::for_squashfuse(mksquashfs);
    let mut mk = Command::new(mksquashfs);
    mk.arg(stage)
        .arg(partial)
        .args(["-noappend", "-no-progress", "-no-xattrs"])
        .args(compression.mksquashfs_args());
    if mksquashfs_has_quiet(mksquashfs) {
        mk.arg("-quiet"); // squashfs-tools >= 4.4; older ones (e.g. EL8's 4.3) reject it
    }
    if !run_logged(&mut mk, log)?.success() {
        bail!("mksquashfs failed");
    }
    Ok(compression)
}

/// Stage and package the workspace before switching the active image.
pub fn build(
    env: &Env,
    update: bool,
    fresh_cache: bool,
    keep_build_dir: bool,
    incremental: bool,
) -> Result<()> {
    let pixi = find_pixi()?;
    let mksquashfs = crate::wrap::find_mksquashfs()?;
    if let Err(e) = find_squashfuse() {
        warn(&format!(
            "{:#}. The image will be built, but can't be used until squashfuse is available",
            e
        ));
    }
    if !env.manifest.is_file() {
        bail!("manifest not found: {}", env.manifest.display());
    }
    crate::build::check_workspace_pixi_config(env)?;
    env.ensure_art()?;
    let _lock = lock_file(
        &env.art().join(".build.lock"),
        false,
        &format!("env '{}' (another build is running?)", env.name),
    )?;
    if incremental {
        info("--incremental has no effect with the squashfuse backend (builds reuse the package cache)");
    }
    // the squashfuse backend runs on the host OS: no base image, nothing to run commands in
    for key in ["post-commands", "base-image"] {
        if env.cfg().contains_key(key) {
            warn(&format!(
                "[tool.cvenv] {} is ignored by the squashfuse backend (it runs on the host OS)",
                key
            ));
        }
    }

    let tmp_root = build_tmp_root()?;
    let work = tmp_root.join(format!("build-{}-{}", env.name, std::process::id()));
    remove_tree(&work);
    let stage = work.join(STAGE_DIR);
    fs::create_dir_all(&stage)?;
    let (cache, _cache_lock) = crate::cache::prepare(&work, fresh_cache)?;

    let id = format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d%H%M%S"),
        std::process::id()
    );
    let id_dir = mount_root().join(env.ensure_env_id()?);
    let mnt = id_dir.join(&id);
    if mnt.as_os_str().len() > 180 {
        crate::bail_hint!(
            "use a shorter mount root: `cvenv config set mount-root DIR`",
            "the mount path {} is too long ({} characters; conda packages allow about 200)",
            mnt.display(),
            mnt.as_os_str().len()
        );
    }
    fs::create_dir_all(&id_dir).with_context(|| format!("creating {}", id_dir.display()))?;
    let _ = fs::remove_file(&mnt);
    std::os::unix::fs::symlink(&stage, &mnt)
        .with_context(|| format!("creating {}", mnt.display()))?;
    let image_name = format!("image-{}.sqfs", id);
    let image = env.art().join(&image_name);
    let partial = PathBuf::from(format!("{}.partial", image.display()));
    let log_path = env.art().join("build.log");

    info(&format!(
        "building env '{}' (pixi env '{}', squashfuse backend)",
        env.name, env.pixi_env
    ));
    info(&format!("  manifest   : {}", env.manifest.display()));
    info(&format!("  build dir  : {}", work.display()));
    info(&format!("  image      : {}", image.display()));
    let t0 = Instant::now();

    let res = (|| -> Result<(Vec<u8>, Meta)> {
        let mut log = fs::File::create(&log_path)
            .with_context(|| format!("creating {}", log_path.display()))?;
        writeln!(
            log,
            "# {}\n# squashfuse build of '{}': installs into {} (staged in {})\n",
            now_iso(),
            env.name,
            mnt.display(),
            stage.display()
        )?;
        let StagedEnv {
            prefix,
            bins,
            activation,
            path_prepend,
            packages,
        } = stage_pixi(env, &pixi, &work, &cache, &mnt, update, &mut log)?;
        info(&format!(
            "squashing {} (single file for the whole env)",
            prefix.display()
        ));
        let compression = create_image(&mksquashfs, &stage, &partial, &mut log)?;
        fs::rename(&partial, &image)?;
        // the build symlink becomes the (empty) mount point: private unless shared below
        // (create_dir would leave it 0775 under umask 0002)
        fs::remove_file(&mnt)?;
        fs::create_dir(&mnt)?;
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mnt, fs::Permissions::from_mode(PRIVATE_MOUNT_MODE))?;
        }

        let fresh = Env::new(&env.name, &env.record()); // re-read the manifest: pixi may have touched it
        let image_size = fs::metadata(&image)?.len();
        Ok((
            packages,
            Meta {
                kind: Kind::Pixi,
                backend: Backend::Squashfuse,
                task_cache: true,
                name: env.name.clone(),
                pixi_env: env.pixi_env.clone(),
                manifest: env.manifest.clone(),
                built_at: now_iso(),
                build_seconds: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                base_image: "none (runs on the host OS)".into(),
                pixi_version: pixi_version(&pixi),
                cvenv_version: env!("CARGO_PKG_VERSION").into(),
                image_size,
                fingerprint: compute_fingerprint(&fresh)?,
                stat: stat_sig(&fresh),
                exec_paths: bins
                    .iter()
                    .map(|b| (b.clone(), prefix.join("bin").join(b).display().to_string()))
                    .collect(),
                bins,
                prefix: Some(prefix.display().to_string()),
                squash_image: Some(image_name.clone()),
                mount_dir: Some(mnt.clone()),
                activation,
                path_prepend,
                compression: Some(compression.name().into()),
                ..Default::default()
            },
        ))
    })();

    let (packages, meta) = match res {
        Ok(m) => m,
        Err(e) => {
            match fs::symlink_metadata(&mnt) {
                Ok(m) if m.file_type().is_symlink() => {
                    let _ = fs::remove_file(&mnt);
                }
                // already turned into the (empty) mount point: nothing refers to it yet
                Ok(m) if m.is_dir() => {
                    let _ = fs::remove_dir(&mnt);
                }
                _ => {}
            }
            let _ = fs::remove_file(&partial);
            let _ = fs::remove_file(&image); // new id: nothing refers to it yet
            drop_pixi_envs_link_under(env, &id_dir);
            if !keep_build_dir {
                remove_tree(&work);
            }
            bail!(
                "build failed: {:#}\nThe previous image (if any) is untouched. Log: {}",
                e,
                log_path.display()
            );
        }
    };
    let previous = env
        .meta()
        .filter(|m| m.backend == Backend::Squashfuse && m.kind == Kind::Pixi);
    apply_build_sharing(env, previous.as_ref(), &mnt, &image);
    // switch: new processes use the new image from here on; running ones keep the old mount
    env.save_meta(&meta)?;
    // only now: a failed build leaves the previous build's package list
    fs::write(env.art().join("packages.txt"), &packages)?;
    env.write_env_file()?;
    let n = write_shims(env, &meta.bins)?;
    drop_pixi_envs_link_under(env, &id_dir);
    if let Some(old) = previous.as_ref().and_then(|m| m.mount_dir.as_ref()) {
        if *old != mnt {
            retire_mount(old);
        }
    }
    remove_artifacts(env, Some(&meta));
    gc_mount_root(&mount_root());
    crate::share::reapply(env);
    if !keep_build_dir {
        remove_tree(&work);
    }
    info(&format!(
        "built '{}' in {:.0}s: {} ({}, {} commands shimmed)",
        env.name,
        t0.elapsed().as_secs_f64(),
        env.image().display(),
        human_size(meta.image_size),
        n
    ));
    Ok(())
}

/// Where squashfuse images are mounted: `<mount-root>/<env-id>/<build-id>`.
pub fn mount_root() -> PathBuf {
    config::value("mount-root")
        .map(|v| expand(&v))
        .unwrap_or_else(|| config::store_dir().join(".cvenv-mnt"))
}

fn retention() -> Duration {
    let days = config::value("mount-retention")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_MOUNT_RETENTION_DAYS);
    Duration::from_secs(days.saturating_mul(86400))
}

/// Whether the mount point `m` is a replaced build of the env whose builds are in
/// `<mount-root>/<id>`, under any mount root (an env moved by `share --rebuild` leaves its
/// older builds under the old one): its parent is named `id`, and a retire marker is next to it.
pub fn retired_build_of(m: &Path, id: &std::ffi::OsStr) -> bool {
    m.parent().and_then(Path::file_name) == Some(id)
        && retired_marker(m).is_some_and(|r| r.exists())
}

fn retired_marker(mnt: &Path) -> Option<PathBuf> {
    let name = mnt.file_name()?.to_string_lossy().to_string();
    Some(mnt.with_file_name(format!("{}{}", name, RETIRED_SUFFIX)))
}

/// Mark a mount point as no longer current; `gc_mount_root` removes it after the retention
/// period. Never removes anything itself.
pub fn retire_mount(mnt: &Path) {
    if let Some(m) = retired_marker(mnt) {
        if !m.exists() && mnt.parent().map(Path::is_dir).unwrap_or(false) {
            let _ = fs::write(&m, format!("retired {}\n", now_iso()));
        }
    }
}

/// Remove retired mount points older than the retention period. Only ever removes empty
/// directories (rmdir) that are not mounted on this node, plus leftover build symlinks whose
/// scratch directory is gone. Safe to run at any time.
pub fn gc_mount_root(root: &Path) {
    gc_mount_root_with(root, retention());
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

/// Open a newly built squashfuse mount point and image according to the env's sharing
/// record, or preserve permissions from cvenv <= 0.6.1 (which recorded no sharing).
fn apply_build_sharing(env: &Env, previous: Option<&Meta>, mnt: &Path, image: &Path) {
    if env.share().is_some() && !crate::share::shareable_here() {
        // (said by the re-apply after the build)
    } else if let Some(spec) = env.share() {
        // and the image: mksquashfs wrote it under the umask
        let mount_point_ok = crate::share::open_mount_point(mnt, &spec, false);
        let image_ok = crate::share::open_file(image, &spec);
        if !mount_point_ok || !image_ok {
            warn(&format!(
                "could not open the new image or its mount point {} to the users the env is \
                 shared with",
                mnt.display()
            ));
        }
    } else if env.share_record().is_none() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // recorded by an earlier rebuild: applied as is (the old mount point may be busy)
        let recorded = env.legacy_share();
        let version = previous.map(|m| m.cvenv_version.as_str());
        // the mount point to check: one an earlier rebuild couldn't (in use), else the
        // previous one if cvenv <= 0.6.1 made it
        let probe = if recorded.is_some() {
            None
        } else {
            env.legacy_share_probe().or_else(|| {
                previous
                    .filter(|_| {
                        version.is_some_and(|v| built_before_0_6(v) || built_by_0_6_0_or_1(v))
                    })
                    .and_then(|m| m.mount_dir.clone())
            })
        };
        // a mounted directory shows the image's root, not its own mode: release it first
        let old = match probe {
            Some(d) => {
                if state(&d) != MountState::NotMounted {
                    unmount(&d, false);
                }
                if state(&d) == MountState::NotMounted {
                    // checked now (also if gone): nothing left to check later
                    let _ = env.set_legacy_share_probe(None);
                    fs::metadata(&d)
                        .ok()
                        .map(|md| (md.permissions().mode() & 0o077, md.gid()))
                } else {
                    // keep it for the next rebuild (this image is from 0.6.2: it wouldn't)
                    let _ = env.set_legacy_share_probe(Some(d.clone()));
                    warn_hint(
                        &format!(
                            "could not check whether env '{}' was shared by an older cvenv: \
                             {} is in use",
                            env.name,
                            d.display()
                        ),
                        &format!(
                            "the next rebuild checks again; if others use the env meanwhile, run \
                             `cvenv share {} [--group GRP] [--world]`",
                            env.name
                        ),
                    );
                    None
                }
            }
            None => None,
        };
        // sharing always made the mount point writable for others (fusermount needs it); the
        // default umask doesn't, so read-only bits (0755) are not a share, nor group write
        // for the user's own private group (umask 0002 with user private groups). Under
        // umask 0002 with a shared primary group it was group-writable in 0.6.1 too: kept,
        // with the warning.
        let found = old
            .filter(|&(bits, gid)| {
                bits & 0o002 != 0
                    || (bits & 0o020 != 0 && !crate::util::is_private_primary_group(gid))
            })
            .map(|(bits, gid)| crate::env::LegacyShare {
                mode: 0o700 | bits,
                gid: Some(gid),
            });
        if let Some(ls) = found {
            let _ = env.set_legacy_share(ls);
        }
        if let Some(ls) = recorded.or(found) {
            // the old share's group (`--group GRP`); where it can't be set, no group bits: they
            // would open it to our primary group instead
            let group_ok = |f: &Path| ls.gid.is_none_or(|g| crate::util::keep_group(f, g));
            let mode = PRIVATE_MOUNT_MODE | (ls.mode & 0o077);
            let without_group = |ok: bool| {
                if ok {
                    mode
                } else {
                    crate::util::group_as_other(mode)
                }
            };
            let mnt_mode = without_group(group_ok(mnt));
            let _ = fs::set_permissions(mnt, fs::Permissions::from_mode(mnt_mode));
            // the image readable for the same users (`share::reapply` doesn't run: no record)
            let img_mode = 0o600 | (without_group(group_ok(image)) & 0o044);
            let _ = fs::set_permissions(image, fs::Permissions::from_mode(img_mode));
            warn_hint(
                &format!(
                    "env '{}' has no recorded sharing; its mount point keeps the permissions \
                     it had with an older cvenv ({:o})",
                    env.name, mnt_mode
                ),
                &format!(
                    "record it: `cvenv share {n} [--group GRP] [--world]`, or `cvenv share {n} \
                     --private`",
                    n = env.name
                ),
            );
        }
    }
}

/// An env stops using the squashfuse image described by `meta` (deleted, or switched to
/// Apptainer): retire its mount point; `gc_mount_root` removes it later.
pub fn retire_image(meta: Option<&Meta>) {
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
pub fn remove_artifacts(env: &Env, current: Option<&Meta>) {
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
    fn sharing_was_recorded_from_0_6() {
        assert!(built_before_0_6("0.5.4"));
        assert!(built_before_0_6(""));
        assert!(!built_before_0_6("0.6.0"));
        assert!(!built_before_0_6("0.6.2"));
        assert!(!built_before_0_6("1.0.0"));
        assert!(built_by_0_6_0_or_1("0.6.0") && built_by_0_6_0_or_1("0.6.1"));
        assert!(!built_by_0_6_0_or_1("0.6.2") && !built_by_0_6_0_or_1("0.5.4"));
    }

    #[test]
    fn mount_table_parsing() {
        assert_eq!(unescape_mount_field("/a\\040b/c"), "/a b/c");
        assert_eq!(unescape_mount_field("/plain"), "/plain");
        assert_eq!(unescape_mount_field("/trailing\\04"), "/trailing\\04");
        let table = "proc /proc proc rw 0 0\nsquashfuse_ll /x/my\\040env/.cvenv/mnt/1 fuse.squashfuse_ll ro 0 0\n\
                     squashfuse_ll /x/my\\040env/.cvenv/mnt/1 fuse.squashfuse_ll ro 0 0\n";
        assert_eq!(
            mount_count_in(table, Path::new("/x/my env/.cvenv/mnt/1")),
            2
        );
        assert_eq!(mount_count_in(table, Path::new("/x/my env/.cvenv/mnt")), 0);
        // whose mount it is: `user_id=`, of the top one when two are stacked
        let table =
            "squashfuse_ll /m/b1 fuse.squashfuse_ll ro,nosuid,user_id=1001,group_id=50 0 0\n\
                     squashfuse_ll /m/b1 fuse.squashfuse_ll ro,user_id=1002,group_id=50 0 0\n\
                     proc /proc proc rw 0 0\n";
        assert_eq!(owner_in(table, Path::new("/m/b1")), Some(1002));
        assert_eq!(owner_in(table, Path::new("/proc")), None);
        assert_eq!(owner_in(table, Path::new("/m")), None);
    }

    #[test]
    fn activation_split() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"PATH": "/e/bin:/e/sbin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                "CONDA_PREFIX": "/e", "PIXI_IN_SHELL": "1", "HOME": "/h", "CONDA_SHLVL": 1,
                "UNSET_ME": null}"#,
        )
        .unwrap();
        let (set, pre) = split_activation(v.as_object().unwrap(), BASE_PATH);
        assert_eq!(pre, vec!["/e/bin", "/e/sbin"]);
        assert_eq!(set.get("CONDA_PREFIX").map(String::as_str), Some("/e"));
        assert_eq!(set.get("CONDA_SHLVL").map(String::as_str), Some("1"));
        assert!(!set.contains_key("UNSET_ME")); // null: not the string "null"
        assert!(
            !set.contains_key("PIXI_IN_SHELL")
                && !set.contains_key("HOME")
                && !set.contains_key("PATH")
        );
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

        let keep = Duration::from_secs(DEFAULT_MOUNT_RETENTION_DAYS * 86400);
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
    fn mount_option_choice() {
        let sq = Path::new("/x/squashfuse_ll");
        let fuse3 =
            "squashfuse 0.6.5\n    -o timeout=N  idle N seconds\nFUSE options:\n    -o clone_fd\n";
        // (a FUSE 2 squashfuse's --help looks the same: its FUSE version is found from the binary)
        let fuse2 = "squashfuse 0.6.1\n    -o timeout=N  idle N seconds\nFUSE options:\n    -f\n";
        let old = "squashfuse 0.1.100\nFUSE options:\n    -f\n";
        let o = |h: &str, t: u64, ne: bool| mount_options(h, t, ne, sq);
        assert_eq!(o(fuse3, 600, false), vec!["-o", "timeout=600"]);
        assert_eq!(o(fuse2, 600, true), vec!["-o", "timeout=600,nonempty"]);
        assert_eq!(o(old, 600, true), vec!["-o", "nonempty"]);
        assert!(o(fuse3, 0, false).is_empty());
    }

    #[test]
    fn fuse_version_of_a_squashfuse() {
        let d = TempDir::new("fusever");
        let bin = |name: &str, content: &[u8]| {
            let p = d.join(name);
            fs::write(&p, content).unwrap();
            p
        };
        // what the dynamic section of real builds names
        assert_eq!(
            fuse_major(&bin("f3", b"\x7fELF..libfuse3.so.3\0..fusermount3")),
            Some(3)
        );
        assert_eq!(
            fuse_major(&bin("f2", b"\x7fELF..libfuse.so.2\0..")),
            Some(2)
        );
        assert_eq!(fuse_major(&bin("static", b"\x7fELF..nothing")), None);
        assert_eq!(fuse_major(&d.join("missing")), None);
        // a FUSE 2 mount point only gets -o nonempty when it isn't empty
        let mnt = d.join("mnt");
        fs::create_dir_all(&mnt).unwrap();
        let help = "squashfuse 0.6.1\n    -o timeout=N\n";
        let f2 = d.join("f2");
        assert!(!squashfuse_args_with(&f2, &mnt, false, help, 600)
            .concat()
            .contains("nonempty"));
        fs::write(mnt.join(".cvenv-wrapped"), "").unwrap();
        assert!(squashfuse_args_with(&f2, &mnt, false, help, 600)
            .concat()
            .contains("nonempty"));
        assert!(!squashfuse_args_with(&d.join("f3"), &mnt, false, help, 600)
            .concat()
            .contains("nonempty"));
        assert!(
            squashfuse_args_with(&d.join("static"), &mnt, true, help, 600)
                .concat()
                .contains("nonempty")
        );
    }

    #[test]
    fn mount_points_are_made_enterable() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new("enter");
        let mnt = root.join("id").join("build");
        fs::create_dir_all(&mnt).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let set = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        for d in [root.path(), &root.join("id"), &mnt] {
            set(d, 0o700);
        }
        let denied = || anyhow!("fusermount3: mount failed: Permission denied");
        let hint = |e: &anyhow::Error| {
            e.downcast_ref::<crate::util::Hinted>()
                .map(|h| h.hint.clone())
        };
        // the hint names what `make_enterable` changes: never the mount root, and for a
        // wrap-install stub (not managed) nothing above it
        let e = permission_hint(denied(), &mnt, true);
        assert!(format!("{:#}", e).contains("can't enter"), "{:#}", e);
        assert_eq!(
            hint(&e).unwrap(),
            format!(
                "chmod go+x {} {}",
                q(&mnt.display().to_string()),
                q(&root.join("id").display().to_string())
            )
        );
        let e = permission_hint(denied(), &mnt, false);
        assert_eq!(
            hint(&e).unwrap(),
            format!("chmod go+x {}", q(&mnt.display().to_string()))
        );
        // not managed (a wrap-install stub): only the mount point itself
        make_enterable(&mnt, false);
        assert_eq!(mode(&mnt), PRIVATE_MOUNT_MODE);
        assert_eq!(mode(&root.join("id")), 0o700);
        // managed: the parent too (unmounting needs it), the mount root stays closed
        make_enterable(&mnt, true);
        assert_eq!(mode(&root.join("id")), 0o711);
        assert_eq!(mode(&root), 0o700);
        // open modes stay as they are
        set(&mnt, 0o775);
        make_enterable(&mnt, true);
        assert_eq!(mode(&mnt), 0o775);
        let e = permission_hint(denied(), &mnt, true);
        assert!(!format!("{:#}", e).contains("can't enter"), "{:#}", e);
    }

    #[test]
    fn nonempty_mount_errors_are_explained() {
        let sq = Path::new("/x/squashfuse_ll");
        let e = anyhow!("fusermount: mountpoint is not empty\nfusermount: if you are sure this is safe, use the 'nonempty' mount option");
        let msg = format!("{:#}", explain_mount_error(e, sq, Path::new("/t/env")));
        assert!(msg.contains("can't mount over /t/env"), "{}", msg);
        let e = explain_mount_error(
            anyhow!("Squashfs image uses zstd compression, this version supports only zlib."),
            sq,
            Path::new("/t/env"),
        );
        assert!(format!("{:#}", e).contains("can't read this image's compression"));
        let e = explain_mount_error(anyhow!("mountpoint is not empty"), sq, Path::new("/t/env"));
        let hint = e
            .downcast_ref::<crate::util::Hinted>()
            .map(|h| h.hint.clone());
        assert!(hint.is_some_and(|h| h.contains("fusermount3")));
        let other = format!(
            "{:#}",
            explain_mount_error(anyhow!("no such device"), sq, Path::new("/t"))
        );
        assert_eq!(other, "no such device");
    }

    #[test]
    fn distro_lib_dirs() {
        let root_tmp = TempDir::new("sqfs");
        let triple = format!("{}-linux-gnu", std::env::consts::ARCH);
        fs::create_dir_all(root_tmp.join("usr/bin")).unwrap();
        fs::create_dir_all(root_tmp.join("usr/lib").join(&triple)).unwrap();
        fs::create_dir_all(root_tmp.join("lib").join(&triple)).unwrap();
        fs::write(
            root_tmp
                .join("usr/lib")
                .join(&triple)
                .join("libsquashfuse_ll.so.0"),
            "",
        )
        .unwrap();
        fs::write(root_tmp.join("lib").join(&triple).join("libfuse3.so.3"), "").unwrap();
        let bin = root_tmp.join("usr/bin/squashfuse_ll");
        fs::write(&bin, "").unwrap();
        let dirs = squashfuse_lib_dirs(&bin);
        let root = realpath(&root_tmp);
        assert!(dirs.contains(&root.join("usr/lib").join(&triple)));
        assert!(dirs.contains(&root.join("lib").join(&triple)));
        assert!(squashfuse_lib_dirs(Path::new("/usr/bin/squashfuse_ll")).is_empty());
        // like /usr/local/bin/squashfuse_ll: lib dirs exist but hold no FUSE libraries, so
        // nothing is added to LD_LIBRARY_PATH (the system's libraries are used)
        let plain = root.join("other/local/bin");
        fs::create_dir_all(&plain).unwrap();
        fs::create_dir_all(root.join("other/local/lib")).unwrap();
        fs::create_dir_all(root.join("other/lib").join(&triple)).unwrap();
        fs::write(root.join("other/local/lib/libz.so.1"), "").unwrap();
        fs::write(plain.join("squashfuse_ll"), "").unwrap();
        assert!(squashfuse_lib_dirs(&plain.join("squashfuse_ll")).is_empty());
    }

    #[test]
    fn legacy_share_policy_preserves_shares_and_ignores_private_envs() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("legacy-share");
        let env_dir = d.join("env");
        fs::create_dir_all(env_dir.join(crate::env::ART_DIR)).unwrap();
        let make_env = || {
            Env::new(
                "demo",
                &crate::env::Record {
                    path: env_dir.clone(),
                    manifest: env_dir.join("pixi.toml"),
                    kind: Kind::Pixi,
                    pixi_env: "default".into(),
                    created: None,
                },
            )
        };
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let fresh_pair = |name: &str| {
            let mnt = d.join(format!("mnt-{name}"));
            let img = env_dir
                .join(crate::env::ART_DIR)
                .join(format!("image-{name}.sqfs"));
            fs::create_dir_all(&mnt).unwrap();
            fs::set_permissions(&mnt, fs::Permissions::from_mode(PRIVATE_MOUNT_MODE)).unwrap();
            fs::write(&img, "sqfs").unwrap();
            fs::set_permissions(&img, fs::Permissions::from_mode(0o600)).unwrap();
            (mnt, img)
        };

        // 1. world-shared by 0.5.4 (old mount 0777, no share record): keeps bits & records legacy_share
        let old_mnt = d.join("old-054");
        fs::create_dir_all(&old_mnt).unwrap();
        fs::set_permissions(&old_mnt, fs::Permissions::from_mode(0o777)).unwrap();
        let env = make_env();
        env.write_env_file().unwrap();
        let prev_054 = Meta {
            backend: Backend::Squashfuse,
            kind: Kind::Pixi,
            cvenv_version: "0.5.4".into(),
            mount_dir: Some(old_mnt.clone()),
            ..Default::default()
        };
        let (mnt1, img1) = fresh_pair("1");
        apply_build_sharing(&env, Some(&prev_054), &mnt1, &img1);
        assert_eq!(mode(&mnt1), 0o777);
        assert_eq!(mode(&img1), 0o644);
        assert!(env.share_record().is_none()); // never fabricates `share`
        assert!(env.legacy_share().is_some());

        // 2. recorded legacy_share re-applies without inspecting the old mount point
        fs::set_permissions(&mnt1, fs::Permissions::from_mode(0o700)).unwrap();
        let prev_new = Meta {
            backend: Backend::Squashfuse,
            kind: Kind::Pixi,
            cvenv_version: "0.9.0".into(),
            mount_dir: Some(mnt1.clone()),
            ..Default::default()
        };
        let (mnt2, img2) = fresh_pair("2");
        apply_build_sharing(&env, Some(&prev_new), &mnt2, &img2);
        assert_eq!(mode(&mnt2), 0o777);
        assert_eq!(mode(&img2), 0o644);

        // 3. env explicitly marked private (`share: null`): stays 0711 even if prev was 0.6.1
        env.set_share(None).unwrap();
        assert!(env.legacy_share().is_none());
        let prev_061 = Meta {
            cvenv_version: "0.6.1".into(),
            mount_dir: Some(old_mnt.clone()),
            ..prev_054.clone()
        };
        let (mnt3, img3) = fresh_pair("3");
        apply_build_sharing(&env, Some(&prev_061), &mnt3, &img3);
        assert_eq!(mode(&mnt3), PRIVATE_MOUNT_MODE);
        assert_eq!(mode(&img3), 0o600);

        // 4. never-shared 0.5.4 env under umask 0022 (old mount 0755): NOT treated as shared
        fs::remove_file(env.art().join(crate::env::ENV_FILE)).unwrap();
        env.write_env_file().unwrap();
        fs::set_permissions(&old_mnt, fs::Permissions::from_mode(0o755)).unwrap();
        let (mnt4, img4) = fresh_pair("4");
        apply_build_sharing(&env, Some(&prev_054), &mnt4, &img4);
        assert_eq!(mode(&mnt4), PRIVATE_MOUNT_MODE);
        assert_eq!(mode(&img4), 0o600);
        assert!(env.legacy_share().is_none());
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
    fn check_no_stage_leak_catches_leaks_and_skips_symlinks() {
        let d = TempDir::new("stageleak");
        let stage = Path::new("/tmp/cvenv-stage-999");
        let prefix = d.join("prefix");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        fs::write(prefix.join("bin/ok"), "#!/mnt/env/bin/python\n").unwrap();
        // symlinks are skipped even if target contains stage path
        std::os::unix::fs::symlink(stage.join("bin/x"), prefix.join("bin/link")).unwrap();
        assert!(check_no_stage_leak(&prefix, stage).is_ok());

        fs::write(
            prefix.join("bin/bad"),
            format!("#!{}/bin/python\n", stage.display()),
        )
        .unwrap();
        let err = check_no_stage_leak(&prefix, stage).unwrap_err();
        assert!(err.downcast_ref::<crate::util::Hinted>().is_some());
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
