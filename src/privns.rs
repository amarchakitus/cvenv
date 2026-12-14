//! Private mounts: squashfuse images mounted in a private user and mount namespace, one per
//! user per node, which every cvenv command of that user on the node joins.
//!
//! A shared mount (`squash::ensure_mounted`) is visible to everyone on the node but belongs
//! to whoever mounted it: FUSE keeps other users out, so two users can't use one env on the
//! same node at once, and the mount point has to be writable for everyone who mounts it. In a
//! namespace of its own, each user mounts the image at the same path (the one the image was
//! built for) without anyone else seeing it, and with no setuid fusermount: the mount point
//! only has to be enterable. Mounts of the node still reach the namespace (it is a slave of the
//! node's mount tree: automounts, later mounts), its own mounts don't leave it.
//!
//! One namespace per user per node, not one per command: every mount keeps its own cache of
//! what has been read, so the tasks of a job (e.g. 8 `srun` ranks importing torch) would
//! otherwise each decompress and hold their own copy of the same libraries.
//!
//! The namespace is held by a small cvenv process (`cvenv __mount-ns`, the holder). It mounts
//! images on request (over a socket in node-local scratch) and runs their squashfuse
//! processes, and unmounts an image once no process in the namespace has used it (a program,
//! working directory, open or mapped file under it) for `mount-timeout` seconds; commands
//! join its namespace (setns) and then run. It quits once no process has been in the
//! namespace for `mount-timeout` seconds. Where the user's systemd instance runs (in the same
//! mount namespace as the command: not with a per-job /tmp) it is started through
//! `systemd-run --user`, so it outlives the batch job that started it (like shared mounts).
//! Otherwise a holder started in a job dies with it (with its job step under Slurm), so each
//! job (step) gets its own (its tasks still share it).
//!
//! A process in the namespace has no privileges left once it runs a program: a cvenv command
//! run from inside one (a shim called by a script) mounts through the holder too, never with
//! fusermount, which doesn't work there. With `hidepid`, processes in the namespace can't see
//! the holder in /proc, so it is found through its socket, and it reports its namespace.
//!
//! Where user namespaces are unavailable (disabled, or restricted as on Ubuntu 24.04), or the
//! squashfuse is built for FUSE 2 (which can't take a mounted /dev/fuse descriptor), commands
//! use shared mounts as before.

use crate::config;
use crate::diagnostics::info;
use crate::squash::{state, MountState};
use crate::util::{sha256_bytes, which};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The hidden subcommand the holder runs as.
pub(crate) const HOLDER_CMD: &str = "__mount-ns";
const SOCK: &str = "sock";
const PID: &str = "pid";
/// Written by a holder that could not set up its namespace (read by the client starting it).
const ERR: &str = "holder.err";
/// `<scratch>/<UNSUPPORTED>`: user namespaces were refused on this node since it booted.
const UNSUPPORTED: &str = "private-mounts-unsupported";
/// The longest path of a Unix socket (`sun_path`, with its terminating NUL).
const SOCKET_PATH_MAX: usize = 107;
/// How long a starting holder, or a busy one, may take to answer.
const HOLDER_WAIT: Duration = Duration::from_secs(30);

fn debug() -> bool {
    std::env::var_os("CVENV_DEBUG").is_some()
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return "host".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

pub(crate) fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Which holder a command on this node uses: the user's own, unless it would die with a batch
/// job or Slurm job step (no usable systemd instance to start it in): then one per job (step).
/// A PBS job id names its server (`1234.pbs01.cluster.example.org`): only the number goes in,
/// which is unique on a node and keeps the holder's socket path short.
fn holder_key(systemd: bool, job: Option<&str>, step: Option<&str>) -> String {
    match (systemd, job) {
        (false, Some(j)) => format!(
            "job{}.{}",
            j.split('.').next().unwrap_or(j),
            step.unwrap_or("0")
        ),
        _ => "user".into(),
    }
}

/// The directory of the holder a command started here would use (node-local scratch; the
/// host name guards against a `build-tmpdir` on shared storage): `<scratch>/ns-<host>-<key>`.
fn holder_dir(systemd: bool) -> Result<PathBuf> {
    let job = crate::batch::current_job();
    let step = std::env::var("SLURM_STEP_ID")
        .ok()
        .filter(|s| !s.is_empty());
    let mut key = holder_key(systemd, job.as_deref(), step.as_deref());
    // in another user namespace (a container's) the node's holders can't be joined (nor seen
    // in /proc): one of its own, started from in it
    if foreign_user_namespace() {
        if let Some(ns) = ns_inode("self", "user") {
            key = format!("{}{}{}", key, USERNS_KEY, ns);
        }
    }
    Ok(crate::build::build_tmp_root()?.join(format!("ns-{}-{}", hostname(), key)))
}

/// The user's systemd instance, if a holder may run under it: it must share this process's
/// mount namespace, which it doesn't where Slurm gives each job a /tmp of its own
/// (`job_container/tmpfs`) or PAM a session (`pam_namespace`). The holder would see another
/// /tmp than the command, and a command joining it would lose the job's.
fn usable_systemd() -> Option<PathBuf> {
    let rt = crate::squash::mount::systemd_user_runtime()?;
    match user_manager_pid() {
        Some(pid) if ns_inode(&pid, "mnt") != ns_inode("self", "mnt") => None,
        _ => Some(rt), // not found: assume it shares ours
    }
}

/// The pid of this user's `systemd --user` (from /proc: visible to its own user).
fn user_manager_pid() -> Option<String> {
    let me = unsafe { libc::getuid() };
    fs::read_dir("/proc")
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|p| p.bytes().all(|b| b.is_ascii_digit()))
        .find(|p| {
            fs::metadata(format!("/proc/{}", p)).is_ok_and(|m| m.uid() == me)
                && fs::read(format!("/proc/{}/cmdline", p)).is_ok_and(|c| is_user_manager(&c))
        })
}

/// A `systemd --user` command line (NUL-separated).
fn is_user_manager(cmdline: &[u8]) -> bool {
    let mut args = cmdline.split(|&b| b == 0);
    let prog = args.next().unwrap_or_default();
    (prog == b"systemd" || prog.ends_with(b"/systemd")) && args.any(|a| a == b"--user")
}

/// Whether this process runs in a user namespace other than the node's: a cvenv holder's
/// (`in_holder_namespace`), or e.g. a container's or a sandbox's. Its uids and groups may be
/// mapped only in part there.
pub(crate) fn in_user_namespace() -> bool {
    fs::read_to_string("/proc/self/uid_map").is_ok_and(|m| !is_init_uid_map(&m))
}

/// The part of a holder's key that names the user namespace it serves (`holder_dir`).
const USERNS_KEY: &str = "-userns";

/// In a user namespace other than the node's and a holder's (e.g. a container's).
fn foreign_user_namespace() -> bool {
    in_user_namespace() && !in_holder_namespace()
}

/// Whether this process is in the mount namespace of one of this user's holders on this node
/// (a cvenv command, or a process it started): its mounts go through that holder (fusermount
/// doesn't work in a user namespace). Not for other user namespaces (a container's).
pub(crate) fn in_holder_namespace() -> bool {
    // (by mount namespace: joining a holder changes the answer; a busy holder may answer
    // slowly, hence the full wait)
    static SEEN: std::sync::Mutex<Option<(u64, bool)>> = std::sync::Mutex::new(None);
    let Some(ns) = ns_inode("self", "mnt") else {
        return false;
    };
    let mut seen = SEEN.lock().unwrap();
    match *seen {
        Some((n, inside)) if n == ns => inside,
        _ => {
            let inside =
                in_user_namespace() && holder_of_this_namespace(HOLDER_WAIT, false).is_some();
            *seen = Some((ns, inside));
            inside
        }
    }
}

fn is_init_uid_map(m: &str) -> bool {
    m.split_whitespace().collect::<Vec<_>>() == ["0", "0", "4294967295"]
}

/// Private mounts failed on this node since it booted because user namespaces were refused.
pub(crate) fn known_unsupported() -> bool {
    known_unsupported_in(&config::load_config())
}

pub(crate) fn known_unsupported_in(cfg: &config::Snapshot) -> bool {
    let f = crate::build::build_tmp_path_in(cfg).join(UNSUPPORTED);
    fs::read_to_string(f).is_ok_and(|s| s.lines().next() == Some(boot_id().as_str()))
}

fn mark_unsupported(why: &str) {
    // (a refusal in a container's user namespace says nothing about the node)
    if in_user_namespace() {
        return;
    }
    if debug() {
        info(&format!(
            "private mounts don't work on this node ({}); using shared mounts",
            why
        ));
    }
    if let Ok(root) = crate::build::build_tmp_root() {
        let _ = fs::write(root.join(UNSUPPORTED), format!("{}\n{}\n", boot_id(), why));
    }
}

/// An error of the holder that means user namespaces don't work here (rather than a passing
/// problem): remembered, so later commands don't try again until the node reboots.
fn refused(why: &str) -> bool {
    why.contains("creating a user namespace failed")
        || why.contains("writing /proc/self/")
        || why.contains("making the namespace's mounts")
        || why.contains("mounting failed: Operation not permitted")
}

/// Mount `image` (squashfuse `sq`) at `mnt` in this user's private namespace on this node and
/// join it. `forced`: `mount-mode = private` (errors aren't a reason to fall back). Ok(false):
/// private mounts are unavailable here, use a shared mount. A process already in a user
/// namespace can't use shared mounts: its errors are returned whatever `forced` says.
pub(crate) fn mount(sq: &Path, image: &Path, mnt: &Path, forced: bool) -> Result<bool> {
    let inside = in_holder_namespace();
    let unavailable = |why: String| -> Result<bool> {
        if inside {
            crate::bail_hint!(
                "run the command from outside cvenv (e.g. a new login shell)",
                "can't mount {} from inside this user namespace: {}",
                mnt.display(),
                why
            )
        }
        if forced {
            crate::bail_hint!(
                "`cvenv config set mount-mode auto` uses shared mounts where private ones fail",
                "private mounts don't work here: {}",
                why
            )
        }
        if debug() {
            info(&format!(
                "not mounting privately ({}): using a shared mount",
                why
            ));
        }
        Ok(false)
    };
    if !forced && !inside && known_unsupported() {
        return Ok(false);
    }
    if crate::squash::mount::fuse_major(sq) == Some(2) {
        return unavailable(format!(
            "{} is built for FUSE 2, which can't take a mounted /dev/fuse",
            sq.display()
        ));
    }
    if !Path::new("/dev/fuse").exists() {
        return unavailable("/dev/fuse does not exist on this node".into());
    }
    if !inside && threads() != 1 {
        // setns into a user namespace needs a single-threaded process
        return unavailable("this cvenv process runs several threads".into());
    }
    let holder = match find_or_start_holder(inside) {
        Ok(h) => h,
        Err(e) => {
            let why = format!("{:#}", e);
            if !forced && !inside && refused(&why) {
                mark_unsupported(&why);
            }
            return unavailable(why);
        }
    };
    if let Err(e) = holder_mount(&holder, sq, image, mnt) {
        let why = format!("{:#}", e);
        if !forced && !inside && refused(&why) {
            mark_unsupported(&why);
        }
        return unavailable(why);
    }
    join(&holder)?;
    if state(mnt) != MountState::Mounted {
        bail!(
            "{} is not mounted in the private namespace (see {})",
            mnt.display(),
            holder.dir.join("squashfuse.log").display()
        );
    }
    Ok(true)
}

/// Mount `image` at `mnt` through the holder of the namespace this process is in (a process
/// in a user namespace, which can't mount with fusermount).
pub(crate) fn mount_inside(sq: &Path, image: &Path, mnt: &Path) -> Result<()> {
    let holder = find_or_start_holder(true)?;
    holder_mount(&holder, sq, image, mnt)
}

/// Mount `image` at `mnt` in this user's namespace (from outside it), check that the file
/// `name` there reads `want` (through /proc/<holder>/root, its view of the files), and unmount
/// it again: the compression probe where shared mounts don't work.
pub(crate) fn probe_from_outside(
    sq: &Path,
    image: &Path,
    mnt: &Path,
    name: &str,
    want: &str,
) -> bool {
    // (as for commands: with `mount-mode = private` a refusal is not remembered, nor heeded)
    let forced = crate::squash::private_mounts_forced();
    if (!forced && known_unsupported())
        || in_holder_namespace()
        || crate::squash::mount::fuse_major(sq) == Some(2)
        || !Path::new("/dev/fuse").exists()
    {
        return false;
    }
    // (a refusal of user namespaces is remembered, as for commands: not tried again until the
    // node reboots)
    let fail = |e: anyhow::Error| {
        let why = format!("{:#}", e);
        if !forced && refused(&why) {
            mark_unsupported(&why);
        }
        false
    };
    let holder = match find_or_start_holder(false) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    // resolved: an absolute link on the way would lead back to this namespace's view
    let real = fs::canonicalize(mnt).unwrap_or_else(|_| mnt.to_path_buf());
    if let Err(e) = holder_mount(&holder, sq, image, &real) {
        return fail(e);
    }
    let seen = PathBuf::from(format!("/proc/{}/root", holder.pid))
        .join(real.strip_prefix("/").unwrap_or(&real))
        .join(name);
    // (on a thread: a squashfuse that hangs must not hang `cvenv config`)
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(fs::read_to_string(seen));
    });
    let want = want.to_string();
    let ok = rx
        .recv_timeout(Duration::from_secs(20))
        .is_ok_and(|r| r.is_ok_and(|s| s == want));
    let _ = request(
        &holder.dir,
        &format!("UNMOUNT\t{}", real.display()),
        HOLDER_WAIT,
    );
    ok
}

/// Unmount `mnt` in the holder's namespace this process is in.
pub(crate) fn unmount_inside(mnt: &Path) -> Result<()> {
    let holder = find_or_start_holder(true)?;
    match request(
        &holder.dir,
        &format!("UNMOUNT\t{}", mnt.display()),
        HOLDER_WAIT,
    )? {
        r if r == "OK" => Ok(()),
        r => bail!("{}", r.strip_prefix("ERR ").unwrap_or(&r)),
    }
}

fn holder_mount(holder: &Holder, sq: &Path, image: &Path, mnt: &Path) -> Result<()> {
    let req = format!(
        "MOUNT\t{}\t{}\t{}",
        sq.display(),
        image.display(),
        mnt.display()
    );
    // a first mount reads the image once: give it time
    match request(&holder.dir, &req, Duration::from_secs(60))? {
        r if r == "OK" => Ok(()),
        r => bail!("{}", r.strip_prefix("ERR ").unwrap_or(&r)),
    }
}

/// The number of threads of this process.
fn threads() -> usize {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Threads:"))
                .and_then(|n| n.trim().parse().ok())
        })
        .unwrap_or(0)
}

struct Holder {
    pid: i32,
    /// the inode of its mount namespace
    ns: u64,
    dir: PathBuf,
}

/// The holder to use: inside a user namespace, the one whose namespace this process is in;
/// otherwise this user's for this node (started if there is none).
fn find_or_start_holder(inside: bool) -> Result<Holder> {
    if inside {
        return own_namespace_holder();
    }
    // (the user's systemd would start it outside a container's user namespace)
    let systemd = usable_systemd().filter(|_| !foreign_user_namespace());
    // a job step whose systemd-run failed before uses its own holder: don't try (and wait for)
    // systemd again for every command of the step
    if systemd.is_some() && crate::batch::current_job().is_some() {
        if let Ok(dir) = holder_dir(false) {
            if let Some((pid, ns)) = alive_to_join(&dir, Duration::from_secs(5)) {
                return Ok(Holder { pid, ns, dir });
            }
        }
    }
    join_or_start(systemd)
}

/// The holder for `systemd` (the user's instance, or none) on this node, started if needed.
fn join_or_start(systemd: Option<PathBuf>) -> Result<Holder> {
    let dir = holder_dir(systemd.is_some())?;
    if dir.join(SOCK).as_os_str().len() > SOCKET_PATH_MAX {
        crate::bail_hint!(
            "`cvenv config set build-tmpdir DIR` with a shorter path (node-local)",
            "the socket path {} is too long for a Unix socket",
            dir.join(SOCK).display()
        );
    }
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let _l = crate::util::lock_file(&dir.join("lock"), true, "the private mount holder")?;
    if let Some((pid, ns)) = alive_to_join(&dir, Duration::from_secs(5)) {
        return Ok(Holder { pid, ns, dir });
    }
    // a holder whose process still runs is busy or stuck, not gone: never start a second one
    // (it would take over the socket, and commands already in the first namespace couldn't
    // join the second)
    if let Some(pid) = holder_process(&dir) {
        return match alive_to_join(&dir, HOLDER_WAIT) {
            Some((pid, ns)) => Ok(Holder { pid, ns, dir }),
            None => bail!(
                "the private mount holder (process {}) doesn't answer (see {})",
                pid,
                dir.join("holder.log").display()
            ),
        };
    }
    let _ = fs::remove_file(dir.join(ERR));
    let _ = fs::remove_file(dir.join(PID));
    if let Some(rt) = &systemd {
        if let Err(e) = start(&dir, Some(rt)) {
            if debug() {
                info(&format!(
                    "{:#}: starting the private mount holder directly",
                    e
                ));
            }
            // started from a batch job, it dies with the job (step): then it must not be the
            // one every other job and login on the node joins, but the job's own
            if crate::batch::current_job().is_some() {
                drop(_l);
                return join_or_start(None);
            }
            start(&dir, None)?;
        }
    } else {
        start(&dir, None)?;
    }
    let t0 = Instant::now();
    loop {
        if let Some((pid, ns)) = alive_to_join(&dir, Duration::from_secs(5)) {
            return Ok(Holder { pid, ns, dir });
        }
        if let Ok(e) = fs::read_to_string(dir.join(ERR)) {
            bail!("{}", e.trim());
        }
        if t0.elapsed() > HOLDER_WAIT {
            bail!(
                "the private mount holder did not start (see {})",
                dir.join("holder.log").display()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The holder of the namespace this process is in: among this node's holders (whatever key
/// the command that joined it used), the one that reports this mount namespace.
fn own_namespace_holder() -> Result<Holder> {
    match holder_of_this_namespace(HOLDER_WAIT, true) {
        Some(h) => Ok(h),
        None => bail!("the private mount holder of this namespace is gone"),
    }
}

/// The holder whose mount namespace this process is in (each answers within `wait`; `join`:
/// to use it, see `alive_to_join`).
fn holder_of_this_namespace(wait: Duration, join: bool) -> Option<Holder> {
    let me = ns_inode("self", "mnt")?;
    holder_dirs().into_iter().find_map(|dir| {
        if join {
            alive_to_join(&dir, wait)
        } else {
            alive(&dir, wait)
        }
        .filter(|&(_, ns)| ns == me)
        .map(|(pid, ns)| Holder { pid, ns, dir })
    })
}

/// The directories of every holder of this user on this node (whatever their key: the user's,
/// or job steps' without systemd).
fn holder_dirs() -> Vec<PathBuf> {
    let prefix = format!("ns-{}-", hostname());
    fs::read_dir(crate::build::build_tmp_path())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// The pid of the holder in `dir` and the inode of its mount namespace, if it runs and answers
/// within `wait` (through its socket: with `hidepid`, processes in its namespace can't see it
/// in /proc).
fn alive(dir: &Path, wait: Duration) -> Option<(i32, u64)> {
    answers(dir, wait, "PING")
}

/// `alive`, for a command about to use the holder: HELLO, which (unlike PING) counts as a use,
/// so that it doesn't quit before the command's mount request arrives. (A holder of an older
/// cvenv only knows PING.)
fn alive_to_join(dir: &Path, wait: Duration) -> Option<(i32, u64)> {
    answers(dir, wait, "HELLO").or_else(|| alive(dir, wait))
}

fn answers(dir: &Path, wait: Duration, req: &str) -> Option<(i32, u64)> {
    let pid: i32 = fs::read_to_string(dir.join(PID))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let pong = request(dir, req, wait).ok()?;
    parse_pong(&pong).filter(|&(p, _)| p == pid)
}

/// The pid in `dir`'s pid file, if that process exists and is a holder of this user.
fn holder_process(dir: &Path) -> Option<i32> {
    let pid: i32 = fs::read_to_string(dir.join(PID))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let p = format!("/proc/{}", pid);
    let ours = fs::metadata(&p).is_ok_and(|m| m.uid() == unsafe { libc::getuid() });
    let holder = fs::read(format!("{}/cmdline", p))
        .is_ok_and(|c| c.split(|&b| b == 0).any(|a| a == HOLDER_CMD.as_bytes()));
    (ours && holder).then_some(pid)
}

/// `PONG <pid> <mount namespace inode>`
fn parse_pong(s: &str) -> Option<(i32, u64)> {
    let mut w = s.split(' ');
    match (w.next(), w.next(), w.next(), w.next()) {
        (Some("PONG"), Some(p), Some(n), None) => Some((p.parse().ok()?, n.parse().ok()?)),
        _ => None,
    }
}

/// Start a holder for `dir`: through systemd when `runtime` (the user instance) is given, else
/// as a process of its own session.
fn start(dir: &Path, runtime: Option<&Path>) -> Result<()> {
    let exe = config::exe_path();
    let timeout = crate::config::mount_timeout().to_string();
    let log = dir.join("holder.log");
    if let Some(rt) = runtime {
        let unit = format!(
            "cvenv-ns-{}-{}",
            &sha256_bytes(dir.as_os_str().as_encoded_bytes())[..12],
            std::process::id()
        );
        let mut c =
            Command::new(which("systemd-run").unwrap_or_else(|| PathBuf::from("systemd-run")));
        c.args(["--user", "--collect", "--quiet", "--unit", &unit])
            .arg("--property=StandardOutput=null")
            .arg(format!("--property=StandardError=file:{}", log.display()))
            .arg(&exe)
            .args([HOLDER_CMD, "--foreground"])
            .arg(dir)
            .arg(&timeout)
            .env("XDG_RUNTIME_DIR", rt)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        crate::squash::mount::user_bus_env(&mut c, rt);
        let out = c.output().context("running systemd-run")?;
        if !out.status.success() {
            bail!(
                "systemd-run failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        return Ok(());
    }
    let errf = fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
    // it outlives the command: it must not hold the caller's pipes (`$(cvenv run ...)`, a test
    // runner's or make's descriptors would never close) or its working directory
    let inherited = crate::squash::mount::inherited_fds();
    let mut c = Command::new(&exe);
    c.arg(HOLDER_CMD)
        .arg(dir)
        .arg(&timeout)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errf);
    unsafe {
        // its own session: a terminal's Ctrl-C (or hangup) must not take every command's
        // mounts with it
        c.pre_exec(move || {
            for &fd in &inherited {
                libc::close(fd);
            }
            libc::setsid();
            Ok(())
        });
    }
    c.spawn().context("starting the private mount holder")?;
    Ok(())
}

/// Send one request line to the holder in `dir`; its one-line answer.
fn request(dir: &Path, line: &str, timeout: Duration) -> Result<String> {
    let mut s = UnixStream::connect(dir.join(SOCK))
        .with_context(|| format!("connecting to {}", dir.join(SOCK).display()))?;
    s.set_read_timeout(Some(timeout))?;
    // the holder must be ours: anyone could have made a socket there if the directory were
    // writable for them
    if peer_uid(&s) != Some(unsafe { libc::getuid() }) {
        bail!("{} is not this user's", dir.join(SOCK).display());
    }
    writeln!(s, "{}", line)?;
    let mut answer = String::new();
    BufReader::new(&s).read_line(&mut answer)?;
    if answer.is_empty() {
        bail!("the private mount holder closed the connection");
    }
    Ok(answer.trim_end().to_string())
}

fn peer_uid(s: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

fn ns_inode(pid: &str, ns: &str) -> Option<u64> {
    fs::metadata(format!("/proc/{}/ns/{}", pid, ns))
        .ok()
        .map(|m| m.ino())
}

/// Move this process into the namespaces of `holder` (nothing if it is in them: a cvenv
/// command run by another one).
fn join(holder: &Holder) -> Result<()> {
    let pid = holder.pid;
    if ns_inode("self", "mnt") == Some(holder.ns) {
        return Ok(());
    }
    let open = |ns: &str| {
        fs::File::open(format!("/proc/{}/ns/{}", pid, ns))
            .with_context(|| format!("opening the namespace of the private mount holder ({})", ns))
    };
    let (user, mnt) = (open("user")?, open("mnt")?);
    // joining a mount namespace moves the working directory to its root: come back to it by
    // path (a descriptor opened before would keep resolving through the node's mounts, without
    // the private ones), or through the descriptor if the path doesn't lead there any more
    let cwd_path = std::env::current_dir().ok();
    let cwd = fs::File::open(".").ok();
    let setns = |f: &fs::File, kind: libc::c_int, what: &str| -> Result<()> {
        if unsafe { libc::setns(f.as_raw_fd(), kind) } != 0 {
            bail!(
                "joining the private mount namespace ({}) failed: {}",
                what,
                std::io::Error::last_os_error()
            );
        }
        Ok(())
    };
    setns(&user, libc::CLONE_NEWUSER, "user")?;
    setns(&mnt, libc::CLONE_NEWNS, "mount")?;
    let back_by_path = cwd_path
        .as_ref()
        .is_some_and(|p| std::env::set_current_dir(p).is_ok());
    if !back_by_path {
        if let Some(d) = &cwd {
            unsafe {
                libc::fchdir(d.as_raw_fd());
            }
        }
    }
    Ok(())
}

/// What `cvenv unmount` did to a private mount.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unmounted {
    Done,
    /// a process in the namespace uses it
    Busy,
    /// not mounted in this user's namespace on this node (or there is none)
    NotMounted,
}

/// Unmount `mnt` from this user's private namespace on this node (from outside it): only if
/// nothing uses it, or with `lazy` detached at once (what still has files open there keeps
/// them).
pub(crate) fn unmount_private(mnt: &Path, lazy: bool) -> Result<Unmounted> {
    let req = format!(
        "{}\t{}",
        if lazy { "UNMOUNT_LAZY" } else { "UNMOUNT_IDLE" },
        mnt.display()
    );
    // every holder of this node: a job step's may have it too
    let mut out = Unmounted::NotMounted;
    for dir in holder_dirs() {
        if alive(&dir, Duration::from_secs(5)).is_none() {
            continue;
        }
        match request(&dir, &req, HOLDER_WAIT)?.as_str() {
            "OK" if out != Unmounted::Busy => out = Unmounted::Done,
            "OK" | "NOT_MOUNTED" => {}
            "BUSY" => out = Unmounted::Busy,
            r => bail!("{}", r.strip_prefix("ERR ").unwrap_or(r)),
        }
    }
    Ok(out)
}

/// The mount points (resolved) of this user's holder on this node, as seen from the node's
/// mount namespace (for `cvenv info` and the cleanup of old mount points).
pub(crate) fn holder_mounts() -> Vec<PathBuf> {
    if in_holder_namespace() {
        return vec![]; // its /proc entry is hidden from here; `state` sees the mounts anyway
    }
    let mut out = vec![];
    for dir in holder_dirs() {
        if let Some((pid, _)) = alive(&dir, Duration::from_secs(5)) {
            if let Ok(t) = fs::read_to_string(format!("/proc/{}/mountinfo", pid)) {
                out.extend(fuse_mounts(&t));
            }
        }
    }
    out
}

/// The mount points of a holder's own mounts in its mountinfo table: `fuse.squashfuse*` ones
/// of source `cvenv` (the node's shared mounts reach its namespace too).
fn fuse_mounts(mountinfo: &str) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(' ').collect();
            let sep = f.iter().position(|&x| x == "-")?;
            f.get(sep + 1)
                .filter(|t| t.starts_with("fuse.squashfuse"))
                .and(f.get(sep + 2))
                .filter(|&&source| source == "cvenv")
                .and(f.get(4))
                .map(|m| PathBuf::from(crate::squash::mount::unescape_mount_field(m)))
        })
        .collect()
}

/// `cvenv __mount-ns [--foreground] DIR TIMEOUT` (TIMEOUT 0: never quit, never unmount).
pub(crate) fn holder_main(args: &[String]) -> Result<()> {
    let args: Vec<&String> = args.iter().filter(|a| *a != "--foreground").collect();
    let (dir, timeout) = match args.as_slice() {
        [d, t] => (PathBuf::from(d), t.parse::<u64>().unwrap_or(600)),
        _ => bail!("usage: cvenv {} [--foreground] DIR TIMEOUT", HOLDER_CMD),
    };
    let fail = |e: anyhow::Error| -> anyhow::Error {
        let _ = fs::write(dir.join(ERR), format!("{:#}\n", e));
        e
    };
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    enter_new_namespace(uid, gid).map_err(fail)?;
    let sock = dir.join(SOCK);
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)
        .with_context(|| format!("listening on {}", sock.display()))
        .map_err(fail)?;
    fs::write(dir.join(PID), format!("{}\n", std::process::id())).map_err(|e| fail(e.into()))?;
    let state = Arc::new(Mutex::new(HolderState {
        dir: dir.clone(),
        uid,
        gid,
        timeout,
        children: BTreeMap::new(),
        used: BTreeMap::new(),
        aliases: BTreeMap::new(),
        detached: vec![],
    }));
    let mounter = start_mounter(state.clone());
    let res = serve(&state, &mounter, &listener, timeout);
    state.lock().unwrap().shut_down();
    // only remove what is still ours (a new holder may have replaced it)
    if fs::read_to_string(dir.join(PID)).is_ok_and(|p| p.trim() == std::process::id().to_string()) {
        let _ = fs::remove_file(dir.join(PID));
        let _ = fs::remove_file(&sock);
        // a container's user namespace (`holder_dir`) has one holder: its directory would
        // only pile up
        if dir
            .file_name()
            .is_some_and(|n| n.to_string_lossy().contains(USERNS_KEY))
        {
            crate::util::remove_tree(&dir);
        }
    }
    res
}

/// unshare a user and a mount namespace, mapping the user's uid and gid to themselves. Its
/// mounts become slaves of the node's: mounts made on the node later still appear in it
/// (automounted project directories, ...), its own stay inside.
fn enter_new_namespace(uid: u32, gid: u32) -> Result<()> {
    if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
        bail!(
            "creating a user namespace failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let write = |f: &str, s: String| fs::write(f, s).with_context(|| format!("writing {}", f));
    write("/proc/self/setgroups", "deny".into())?;
    write("/proc/self/uid_map", format!("{} {} 1", uid, uid))?;
    write("/proc/self/gid_map", format!("{} {} 1", gid, gid))?;
    let root = c"/";
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_SLAVE,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        bail!(
            "making the namespace's mounts slaves of the node's failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

/// Answer requests, each on its own thread (a slow mount mustn't keep a PING waiting: the
/// holder would be taken for gone), until the namespace has been unused for `timeout` seconds.
/// A mount request for the mounter thread, with where to send its answer.
type MountJob = (PathBuf, PathBuf, PathBuf, std::sync::mpsc::Sender<String>);

/// The thread that mounts. It lives as long as the holder: the squashfuse processes it starts
/// are killed when the *thread* that started them ends (PR_SET_PDEATHSIG), which must be the
/// holder ending, not a request's thread.
fn start_mounter(state: Arc<Mutex<HolderState>>) -> std::sync::mpsc::Sender<MountJob> {
    let (tx, rx) = std::sync::mpsc::channel::<MountJob>();
    std::thread::spawn(move || {
        for (sq, image, mnt, answer) in rx {
            let res = state.lock().unwrap().mount(&sq, &image, &mnt);
            let _ = answer.send(match res {
                Ok(()) => "OK".into(),
                Err(e) => format!("ERR {:#}", e),
            });
        }
    });
    tx
}

fn serve(
    state: &Arc<Mutex<HolderState>>,
    mounter: &std::sync::mpsc::Sender<MountJob>,
    listener: &UnixListener,
    timeout: u64,
) -> Result<()> {
    let me = std::process::id().to_string();
    let my_ns = ns_inode("self", "mnt").ok_or_else(|| anyhow!("no /proc/self/ns/mnt"))?;
    let pong = format!("PONG {} {}", me, my_ns);
    let uid = state.lock().unwrap().uid;
    let mut last_used = Instant::now();
    // when a command last said it is about to use the holder (HELLO)
    let hello = Arc::new(Mutex::new(Instant::now()));
    let mut last_check = Instant::now();
    let mut said_no_proc = false;
    loop {
        let mut pfd = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut pfd, 1, 2000) } > 0 {
            // (a request alone, e.g. a PING of `cvenv info`, doesn't keep it: a mount does)
            if let Ok((s, _)) = listener.accept() {
                let (state, mounter, pong) = (state.clone(), mounter.clone(), pong.clone());
                let hello = hello.clone();
                std::thread::spawn(move || {
                    let _ = handle(&state, &mounter, s, uid, &pong, &hello);
                });
            }
        }
        // (busy with a mount: next time; this loop must keep accepting)
        let Ok(mut st) = state.try_lock() else {
            continue;
        };
        st.reap();
        if last_check.elapsed() >= Duration::from_secs(15) {
            last_check = Instant::now();
            match st.members(&me, my_ns) {
                // can't tell who uses what: in use (said once, in holder.log)
                None => {
                    if !said_no_proc {
                        said_no_proc = true;
                        eprintln!(
                            "cvenv: can't read /proc: mounts stay until this holder is stopped"
                        );
                    }
                    last_used = Instant::now();
                }
                Some(members) => {
                    // a mount just handed out counts: its command may not have joined yet; so
                    // does a command about to ask for one
                    if let Some(&t) = st.used.values().max() {
                        last_used = last_used.max(t);
                    }
                    last_used = last_used.max(*hello.lock().unwrap());
                    if !members.is_empty() {
                        last_used = Instant::now();
                    } else if timeout > 0 && last_used.elapsed() >= Duration::from_secs(timeout) {
                        return Ok(());
                    }
                    st.unmount_idle(&members);
                }
            }
        }
    }
}

fn handle(
    state: &Mutex<HolderState>,
    mounter: &std::sync::mpsc::Sender<MountJob>,
    s: UnixStream,
    uid: u32,
    pong: &str,
    hello: &Mutex<Instant>,
) -> Result<()> {
    if peer_uid(&s) != Some(uid) {
        return Ok(());
    }
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line)?;
    // (only the line end: a path may end in a space)
    let line = line.trim_end_matches(['\r', '\n']);
    let fields: Vec<&str> = line.split('\t').collect();
    let answer = match fields.as_slice() {
        ["PING"] => pong.to_string(),
        ["HELLO"] => {
            *hello.lock().unwrap() = Instant::now();
            pong.to_string()
        }
        ["MOUNT", sq, image, mnt] => {
            let (tx, rx) = std::sync::mpsc::channel();
            let job = (sq.into(), image.into(), mnt.into(), tx);
            match mounter.send(job).ok().and_then(|()| rx.recv().ok()) {
                Some(a) => a,
                None => "ERR the holder is shutting down".into(),
            }
        }
        // (a probe's): unmounted, or, still in use (a squashfuse that hung while being read),
        // dropped
        ["UNMOUNT", mnt] => {
            let mnt = crate::squash::canon(Path::new(mnt));
            let mut st = state.lock().unwrap();
            if st.unmount(&mnt).is_err() {
                st.drop_mount(&mnt);
            }
            "OK".into()
        }
        // `cvenv unmount`: only if no process in the namespace uses it, or (lazy) detached
        // at once, its squashfuse serving those that still do
        ["UNMOUNT_IDLE", mnt] | ["UNMOUNT_LAZY", mnt] => {
            let mnt = crate::squash::canon(Path::new(mnt));
            let mut st = state.lock().unwrap();
            // just handed out: the command that asked may not use it yet
            let recent = st
                .used
                .get(&mnt)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
            if !st.children.contains_key(&mnt) {
                "NOT_MOUNTED".into()
            } else if fields[0] == "UNMOUNT_LAZY" {
                st.detach_lazily(&mnt);
                "OK".into()
            } else {
                let me = std::process::id().to_string();
                let ns = ns_inode("self", "mnt").unwrap_or(0);
                let in_use = match st.members(&me, ns) {
                    Some(members) => {
                        paths_in_use(&members, std::slice::from_ref(&mnt), &st.aliases)
                            .contains(&mnt)
                    }
                    None => true,
                };
                // (the kernel has the last word: a file opened since the scan keeps it busy; a
                // mount that can't be unmounted otherwise is dropped)
                if recent || in_use {
                    "BUSY".into()
                } else {
                    match st.unmount(&mnt) {
                        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => "BUSY".into(),
                        Err(_) => {
                            st.drop_mount(&mnt);
                            "OK".into()
                        }
                        Ok(()) => "OK".into(),
                    }
                }
            }
        }
        _ => "ERR unknown request".into(),
    };
    let mut s = s;
    writeln!(s, "{}", answer)?;
    Ok(())
}

struct HolderState {
    dir: PathBuf,
    uid: u32,
    gid: u32,
    /// `mount-timeout` (0: mounts never go idle)
    timeout: u64,
    /// mount point -> its squashfuse
    children: BTreeMap<PathBuf, Child>,
    /// mount point -> when a request or a process last used it
    used: BTreeMap<PathBuf, Instant>,
    /// mount point as a command asked for it (through a link in the mount root) -> its
    /// resolved path: a shell's PATH names it that way
    aliases: BTreeMap<PathBuf, PathBuf>,
    /// squashfuse processes of lazily detached mounts: they serve open files until the last
    /// one closes, then end
    detached: Vec<Child>,
}

impl HolderState {
    /// The pids of the processes in the namespace other than the holder and its squashfuse
    /// processes. None: /proc can't be read (then nothing may be taken for unused).
    fn members(&self, me: &str, ns: u64) -> Option<Vec<String>> {
        // (its squashfuse processes: also those of lazily detached mounts)
        let ours: Vec<String> = self
            .children
            .values()
            .chain(&self.detached)
            .map(|c| c.id().to_string())
            .collect();
        let rd = fs::read_dir("/proc").ok()?;
        Some(
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|p| p.bytes().all(|b| b.is_ascii_digit()) && p != me && !ours.contains(p))
                .filter(|p| ns_inode(p, "mnt") == Some(ns))
                .collect(),
        )
    }

    /// Unmount images no member has used for `timeout` seconds: like a shared mount's idle
    /// timeout (which squashfuse can't do for a mount it didn't make), so that replaced builds,
    /// whose image files are deleted but held open, don't stay mounted for as long as the
    /// holder lives. One with a file open there (opened since the scan) is kept.
    fn unmount_idle(&mut self, members: &[String]) {
        if self.timeout == 0 {
            return;
        }
        let mounts: Vec<PathBuf> = self.children.keys().cloned().collect();
        let in_use = paths_in_use(members, &mounts, &self.aliases);
        let now = Instant::now();
        for m in &mounts {
            if in_use.contains(m) {
                self.used.insert(m.clone(), now);
            }
        }
        let idle: Vec<PathBuf> = mounts
            .into_iter()
            .filter(|m| {
                self.used
                    .get(m)
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(self.timeout))
            })
            .collect();
        // a file opened there since the scan keeps it busy: it stays (used now); one that
        // can't be unmounted otherwise is detached, its squashfuse ending with the last
        // open file (`reap`)
        for m in idle {
            match self.unmount(&m) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                    self.used.insert(m, Instant::now());
                }
                Err(_) => self.detach_lazily(&m),
            }
        }
    }

    /// Squashfuse processes that ended (idle, or killed): their mounts would only fail
    /// (ENOTCONN), so detach them; the next request mounts again.
    fn reap(&mut self) {
        self.detached
            .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        let ended: Vec<PathBuf> = self
            .children
            .iter_mut()
            .filter_map(|(m, c)| (!matches!(c.try_wait(), Ok(None))).then(|| m.clone()))
            .collect();
        for m in ended {
            detach(&m);
            self.children.remove(&m);
            self.forget(&m);
        }
    }

    /// Mount `image` at `mnt` (as the command asked for it), with squashfuse `sq`. Mounts are
    /// known by their resolved path: what /proc shows of the processes using them, and what
    /// `cvenv unmount` asks for (a mount root may lead through a link); the path asked for is
    /// kept as an alias of it (`aliases`) once mounted.
    fn mount(&mut self, sq: &Path, image: &Path, mnt: &Path) -> Result<()> {
        let real = crate::squash::canon(mnt);
        self.mount_at(sq, image, &real)?;
        // its idle time starts again: it isn't unmounted just as the command asking for it
        // starts to use it (only once mounted: failed requests leave nothing behind)
        self.used.insert(real.clone(), Instant::now());
        if mnt != real {
            self.aliases.insert(mnt.to_path_buf(), real);
        }
        Ok(())
    }

    fn mount_at(&mut self, sq: &Path, image: &Path, mnt: &Path) -> Result<()> {
        self.reap();
        if self.children.contains_key(mnt) && state(mnt) == MountState::Mounted {
            return Ok(());
        }
        if !image.is_file() {
            bail!("image {} is missing", image.display());
        }
        match state(mnt) {
            MountState::NotMounted if !mnt.is_dir() => {
                bail!("mount point {} is missing", mnt.display());
            }
            MountState::NotMounted => {}
            // left over in here (e.g. a squashfuse that was killed); a stale shared mount of
            // the node's is locked into the namespace: then mounted over
            // (a squashfuse of ours that hangs: killed and reaped, not left running)
            MountState::Stale | MountState::Mounted => {
                if self.children.contains_key(mnt) {
                    self.drop_mount(mnt);
                } else {
                    detach(mnt);
                }
            }
            // another user's shared mount (it reaches the namespace from the node's): FUSE
            // keeps us out of it, but we can mount over it, which is the point of this
            MountState::Foreign => {}
        }
        let fuse = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")
            .context("opening /dev/fuse")?;
        let fd = fuse.as_raw_fd();
        let c = |s: &str| std::ffi::CString::new(s).map_err(|_| anyhow!("bad path {}", s));
        let target = c(&mnt.to_string_lossy())?;
        let opts = c(&format!(
            "fd={},rootmode=40000,user_id={},group_id={}",
            fd, self.uid, self.gid
        ))?;
        // (before mounting: a mount without its squashfuse would be left stale)
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("squashfuse.log"))?;
        let rc = unsafe {
            libc::mount(
                c"cvenv".as_ptr(),
                target.as_ptr(),
                c"fuse.squashfuse".as_ptr(),
                libc::MS_NOSUID | libc::MS_NODEV | libc::MS_RDONLY,
                opts.as_ptr().cast(),
            )
        };
        if rc != 0 {
            bail!("mounting failed: {}", std::io::Error::last_os_error());
        }
        let mut cmd = Command::new(sq);
        crate::squash::mount::squashfuse_env(&mut cmd, sq);
        // (no `-o timeout=`: squashfuse exits at once with it on a mount it didn't make;
        // `unmount_idle` does that)
        cmd.arg("-f")
            .arg(image)
            .arg(format!("/dev/fd/{}", fd))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        unsafe {
            cmd.pre_exec(move || {
                // the descriptor of the mount is the squashfuse's to serve
                if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // it serves only this holder's namespace: it goes when the holder does
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                detach(mnt);
                bail!("starting {} failed: {}", sq.display(), e);
            }
        };
        drop(fuse); // the squashfuse holds the connection now
        self.children.insert(mnt.to_path_buf(), child);
        // ready once it answers (a dead squashfuse makes this fail, not hang)
        let probe = mnt.to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fs::read_dir(&probe).map(|_| ()));
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.drop_mount(mnt);
                bail!(
                    "{} did not serve the image: {} (see {})",
                    sq.display(),
                    e,
                    self.dir.join("squashfuse.log").display()
                )
            }
            Err(_) => {
                self.drop_mount(mnt);
                bail!("{} did not answer within 20 s", sq.display())
            }
        }
    }

    /// No more `used` or `aliases` of `mnt` (unmounted).
    fn forget(&mut self, mnt: &Path) {
        self.used.remove(mnt);
        self.aliases.retain(|_, m| m != mnt);
    }

    /// Unmount `mnt` unless something has a file open there (the kernel decides: EBUSY);
    /// its squashfuse then ends.
    fn unmount(&mut self, mnt: &Path) -> std::io::Result<()> {
        let t = std::ffi::CString::new(mnt.to_string_lossy().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        if unsafe { libc::umount2(t.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        self.forget(mnt);
        if let Some(mut c) = self.children.remove(mnt) {
            let _ = c.kill();
            let _ = c.wait();
        }
        Ok(())
    }

    /// Detach `mnt` (new lookups no longer reach it) but leave its squashfuse to serve the
    /// files still open there.
    fn detach_lazily(&mut self, mnt: &Path) {
        self.forget(mnt);
        detach(mnt);
        if let Some(c) = self.children.remove(mnt) {
            self.detached.push(c);
        }
    }

    fn drop_mount(&mut self, mnt: &Path) {
        self.forget(mnt);
        if let Some(mut c) = self.children.remove(mnt) {
            let _ = c.kill();
            let _ = c.wait();
        }
        detach(mnt);
    }

    fn shut_down(&mut self) {
        let mnts: Vec<PathBuf> = self.children.keys().cloned().collect();
        for m in mnts {
            self.drop_mount(&m);
        }
        for mut c in self.detached.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The mount points among `mounts` that processes `pids` use: their program, working or root
/// directory, an open file or a mapped one (a library) is under one, or their environment
/// points into one (a `cvenv shell` at its prompt has nothing open there, but its PATH leads
/// there).
fn paths_in_use(
    pids: &[String],
    mounts: &[PathBuf],
    aliases: &BTreeMap<PathBuf, PathBuf>,
) -> std::collections::BTreeSet<PathBuf> {
    let mut used = std::collections::BTreeSet::new();
    // (/proc shows resolved paths; an environment may name a mount by an alias)
    let mut note = |p: &Path| {
        let m = mounts.iter().find(|m| p.starts_with(m)).or_else(|| {
            aliases
                .iter()
                .find(|(a, m)| p.starts_with(a) && mounts.contains(m))
                .map(|(_, m)| m)
        });
        if let Some(m) = m {
            used.insert(m.clone());
        }
    };
    for pid in pids {
        let base = PathBuf::from(format!("/proc/{}", pid));
        for l in ["exe", "cwd", "root"] {
            if let Ok(t) = fs::read_link(base.join(l)) {
                note(&t);
            }
        }
        if let Ok(rd) = fs::read_dir(base.join("fd")) {
            for e in rd.filter_map(|e| e.ok()) {
                if let Ok(t) = fs::read_link(e.path()) {
                    note(&t);
                }
            }
        }
        if let Ok(maps) = fs::read_to_string(base.join("maps")) {
            for p in maps_paths(&maps) {
                note(Path::new(p));
            }
        }
        if let Ok(env) = fs::read(base.join("environ")) {
            for p in environ_paths(&env) {
                note(Path::new(&p));
            }
        }
    }
    used
}

/// The absolute paths in a /proc/PID/environ block: each value, and each part of a
/// `:`-separated one (PATH, LD_LIBRARY_PATH, ...).
fn environ_paths(env: &[u8]) -> Vec<String> {
    env.split(|&b| b == 0)
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            kv.split_once('=').map(|(_, v)| v.to_string())
        })
        .flat_map(|v| {
            v.split(':')
                .filter(|p| p.starts_with('/'))
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The file paths in a /proc/PID/maps table: the sixth column runs to the end of the line
/// (a path may contain spaces).
fn maps_paths(maps: &str) -> impl Iterator<Item = &str> {
    maps.lines().filter_map(|l| {
        let mut rest = l;
        for _ in 0..5 {
            rest = rest.trim_start();
            rest = &rest[rest.find(char::is_whitespace)?..];
        }
        let path = rest.trim_start();
        path.starts_with('/').then_some(path)
    })
}

fn detach(mnt: &Path) {
    if let Ok(t) = std::ffi::CString::new(mnt.to_string_lossy().as_bytes()) {
        unsafe {
            libc::umount2(t.as_ptr(), libc::MNT_DETACH);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holders_are_per_user_unless_a_slurm_step_would_kill_them() {
        assert_eq!(holder_key(true, Some("12"), Some("0")), "user");
        assert_eq!(holder_key(true, None, None), "user");
        assert_eq!(holder_key(false, None, None), "user");
        assert_eq!(holder_key(false, Some("12"), Some("3")), "job12.3");
        assert_eq!(holder_key(false, Some("12"), None), "job12.0");
        assert_eq!(
            holder_key(false, Some("1234567.pbs01.cluster.example.org"), None),
            "job1234567.0"
        );
    }

    #[test]
    fn fuse_mounts_reads_mountinfo() {
        let t = "36 25 0:32 / /proc rw - proc proc rw\n\
                 112 111 0:51 / /m/a\\040b rw,nosuid - fuse.squashfuse cvenv rw,user_id=1\n\
                 113 111 0:52 / /m/c rw - fuse.sshfs x rw\n\
                 114 111 0:53 / /m/d rw,nosuid - fuse.squashfuse_ll squashfuse_ll rw,user_id=2\n";
        assert_eq!(fuse_mounts(t), vec![PathBuf::from("/m/a b")]);
    }

    #[test]
    fn pongs_name_the_holder_and_its_namespace() {
        assert_eq!(parse_pong("PONG 12 4026532"), Some((12, 4026532)));
        assert_eq!(parse_pong("PONG 12"), None);
        assert_eq!(parse_pong("PONG 12 x"), None);
        assert_eq!(parse_pong("ERR no"), None);
    }

    #[test]
    fn user_managers_and_the_init_namespace_are_recognized() {
        assert!(is_user_manager(b"/lib/systemd/systemd\0--user\0"));
        assert!(is_user_manager(b"systemd\0--user\0"));
        assert!(!is_user_manager(b"/lib/systemd/systemd\0--system\0"));
        assert!(!is_user_manager(b"/usr/bin/systemd-run\0--user\0"));
        assert!(is_init_uid_map("         0          0 4294967295\n"));
        assert!(!is_init_uid_map("     25549      25549          1\n"));
    }

    #[test]
    fn only_refusals_of_user_namespaces_are_remembered() {
        assert!(refused(
            "creating a user namespace failed: Operation not permitted"
        ));
        assert!(refused(
            "mounting failed: Operation not permitted (os error 1)"
        ));
        assert!(!refused("the private mount holder did not start (see x)"));
        assert!(!refused("systemd-run failed: Unit already exists"));
    }

    #[test]
    fn mapped_files_are_read_from_maps() {
        let maps = "7f00-7f01 r-xp 00000000 00:33 12 /m/b1/lib/libtorch.so\n\
                    7f02-7f03 rw-p 00000000 00:00 0 \n\
                    7ffd-7ffe rw-p 00000000 00:00 0 [stack]\n\
                    7f04-7f05 r--p 00000000 00:33 13     /x/my env/b1/lib/libfoo.so\n";
        assert_eq!(
            maps_paths(maps).collect::<Vec<_>>(),
            ["/m/b1/lib/libtorch.so", "/x/my env/b1/lib/libfoo.so"]
        );
    }

    #[test]
    fn a_process_uses_the_mounts_its_files_are_in() {
        let me = std::process::id().to_string();
        let cwd = std::env::current_dir().unwrap();
        let mounts = vec![PathBuf::from("/no/such/mount"), cwd.clone()];
        let used = paths_in_use(std::slice::from_ref(&me), &mounts, &BTreeMap::new());
        assert!(used.contains(&cwd));
        assert!(!used.contains(Path::new("/no/such/mount")));
        // a mount whose only use is an environment entry (PATH, HOME, ...) naming it through
        // a link of the mount root
        // (only absolute values are taken for paths)
        let Some(first) = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
        else {
            return;
        };
        let real = PathBuf::from("/resolved/mount");
        let aliases = BTreeMap::from([(first.clone(), real.clone())]);
        let used = paths_in_use(&[me], std::slice::from_ref(&real), &aliases);
        assert!(used.contains(&real));
    }

    #[test]
    fn paths_in_an_environment() {
        let env = b"PATH=/m/b1/env/bin:/usr/bin\0HOME=/home/me\0EMPTY=\0LANG=C\0";
        assert_eq!(
            environ_paths(env),
            ["/m/b1/env/bin", "/usr/bin", "/home/me"]
        );
    }

    #[test]
    fn this_process_counts_its_threads() {
        assert!(threads() >= 1);
    }
}
