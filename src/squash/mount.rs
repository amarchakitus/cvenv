//! FUSE discovery, mount inspection, locking and startup.
//!
//! Commands join a private mount namespace where available. Shared mounts
//! (including wrap-install) use the user's systemd service when possible so
//! batch job cleanup (Slurm, PBS) cannot tear down a mount that another job still uses.

use crate::build::build_tmp_root;
use crate::config::{self, MountMode, mount_mode, mount_mode_in};
use crate::diagnostics::{info, warn, warn_hint};
use crate::env::{Backend, Env, Kind, Meta};
use crate::util::{is_executable, lock_file, q, realpath, sha256_bytes, which};
use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(crate) fn find_fusermount() -> Option<PathBuf> {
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
    if let Ok(old) = std::env::var("LD_LIBRARY_PATH")
        && !old.is_empty()
    {
        v.push(old);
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

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum MountState {
    NotMounted,
    Mounted,
    /// listed, but the squashfuse process is gone ("Transport endpoint is not connected")
    Stale,
    /// mounted by another user (FUSE mounts are private to their owner)
    Foreign,
}

impl MountState {
    pub(crate) fn label(self) -> &'static str {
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
fn mount_owner(mnt: &Path) -> Option<u32> {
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
pub(crate) fn fuse_mounts_here() -> Vec<PathBuf> {
    let ours = Backend::Squashfuse.locate_tool().and_then(|p| {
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
pub(crate) fn mounted_by(mnt: &Path) -> String {
    match mount_owner(mnt) {
        Some(uid) => crate::util::user_label(uid),
        None => "another user".into(),
    }
}

pub(crate) fn state(mnt: &Path) -> MountState {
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

pub(crate) fn unmount(mnt: &Path, lazy: bool) -> bool {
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

/// Whether `mount-mode` is `private` (private mounts only, no fallback).
pub(crate) fn private_mounts_forced() -> bool {
    matches!(mount_mode(), Ok(MountMode::Private))
}

/// Whether `mount-mode` lets commands mount privately (`auto` or `private`).
pub(crate) fn private_mounts_allowed(cfg: &crate::config::Snapshot) -> bool {
    matches!(
        crate::config::mount_mode_in(cfg),
        Ok(MountMode::Auto | MountMode::Private)
    )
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
        config::mount_timeout(),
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
        return e.context(crate::diagnostics::Hinted {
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
    e.context(crate::diagnostics::Hinted {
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
pub(crate) fn timeout_problem(sq: &Path) -> Option<String> {
    (config::mount_timeout() > 0 && !supports_timeout(sq)).then(|| {
        format!(
            "{} has no `-o timeout=`: mounts stay until unmounted",
            sq.display()
        )
    })
}

/// The user bus of *this* node: a DBUS_SESSION_BUS_ADDRESS inherited from the login node
/// (batch jobs export the submitting shell's environment) can point at a bus that doesn't
/// exist here, which makes `systemd-run --user` fail.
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
/// systemd instance instead of the current batch job, so it outlives the job.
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

/// Mount from this process: squashfuse daemonizes, but stays in the current batch job and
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
pub(crate) const PRIVATE_MOUNT_MODE: u32 = 0o711;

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
    e.context(crate::diagnostics::Hinted {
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
pub(crate) fn ensure_mounted(image: &Path, mnt: &Path, create: bool) -> Result<()> {
    if state(mnt) == MountState::Mounted {
        return Ok(());
    }
    // in a cvenv command's user namespace fusermount can't mount: its holder does
    if crate::privns::in_holder_namespace() {
        if !crate::util::is_file(image) {
            bail!("image {} is missing", image.display());
        }
        return crate::privns::mount_inside(&Backend::Squashfuse.require_tool()?, image, mnt);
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
                // left behind by a killed squashfuse (e.g. at the end of a batch job)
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
    if !crate::util::is_file(image) {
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
    let sq = Backend::Squashfuse.require_tool()?;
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
pub(super) fn ensure_mounted_for_command(env: &Env, mnt: &Path) -> Result<()> {
    let managed = env.kind != Kind::WrapInstall;
    // already there for this process (a shared mount, or the namespace it runs in)
    if state(mnt) == MountState::Mounted {
        return Ok(());
    }
    // one snapshot of the settings for the whole mount (each lookup would read them again)
    let cfg = config::load_config();
    let mode = mount_mode_in(&cfg)?;
    // in a user namespace (a cvenv command's, or a container's) fusermount can't mount:
    // wrap-install envs mount privately too, whatever `mount-mode` says
    let userns = crate::privns::in_user_namespace();
    if userns || (managed && matches!(mode, MountMode::Auto | MountMode::Private)) {
        let image = env.image();
        if !crate::util::is_file(&image) {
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
        let sq = Backend::Squashfuse.require_tool_in(&cfg)?;
        if crate::privns::mount(&sq, &image, mnt, mode == MountMode::Private, &cfg)? {
            return Ok(());
        }
    }
    ensure_mounted(&env.image(), mnt, managed)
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
pub(crate) fn mount_point(env: &Env) -> Result<Option<PathBuf>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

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
        let table = "squashfuse_ll /m/b1 fuse.squashfuse_ll ro,nosuid,user_id=1001,group_id=50 0 0\n\
                     squashfuse_ll /m/b1 fuse.squashfuse_ll ro,user_id=1002,group_id=50 0 0\n\
                     proc /proc proc rw 0 0\n";
        assert_eq!(owner_in(table, Path::new("/m/b1")), Some(1002));
        assert_eq!(owner_in(table, Path::new("/proc")), None);
        assert_eq!(owner_in(table, Path::new("/m")), None);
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
        assert!(
            !squashfuse_args_with(&f2, &mnt, false, help, 600)
                .concat()
                .contains("nonempty")
        );
        fs::write(mnt.join(".cvenv-wrapped"), "").unwrap();
        assert!(
            squashfuse_args_with(&f2, &mnt, false, help, 600)
                .concat()
                .contains("nonempty")
        );
        assert!(
            !squashfuse_args_with(&d.join("f3"), &mnt, false, help, 600)
                .concat()
                .contains("nonempty")
        );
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
            e.downcast_ref::<crate::diagnostics::Hinted>()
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
        let e = anyhow!(
            "fusermount: mountpoint is not empty\nfusermount: if you are sure this is safe, use the 'nonempty' mount option"
        );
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
            .downcast_ref::<crate::diagnostics::Hinted>()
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
}
