//! How new images are compressed (the `compression` setting). gzip, mksquashfs's default, is
//! the slowest to read back, and every new mount decompresses whatever a command reads (about a
//! gigabyte of libraries for `import torch`). zstd reads back several times faster at about the
//! same size, so `auto` picks it wherever whatever reads the image can open it: cvenv packs a
//! tiny zstd image and mounts it the way the env's images will be mounted. SingularityCE can't
//! be told how to compress (and can't read zstd), so its images stay gzip.

use crate::config;
use crate::diagnostics::{info, warn};
use crate::env::Backend;
use crate::util::{realpath, which};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Compression {
    Zstd,
    Lz4,
    Gzip,
}

impl Compression {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Compression::Zstd => "zstd",
            Compression::Lz4 => "lz4",
            Compression::Gzip => "gzip",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "zstd" => Some(Compression::Zstd),
            "lz4" => Some(Compression::Lz4),
            "gzip" => Some(Compression::Gzip),
            _ => None,
        }
    }

    /// The mksquashfs arguments. zstd level 3: about gzip's size, and faster to pack (the
    /// default, 15, takes several times longer for a few percent).
    pub(crate) fn mksquashfs_args(self) -> Vec<String> {
        let a: &[&str] = match self {
            Compression::Zstd => &["-comp", "zstd", "-Xcompression-level", "3"],
            Compression::Lz4 => &["-comp", "lz4"],
            Compression::Gzip => &["-comp", "gzip"],
        };
        a.iter().map(|s| s.to_string()).collect()
    }
}

/// The `compression` setting: None is `auto`. A value that doesn't parse (`config set` checks
/// it, but not the environment variable, install.conf or a hand-edited config.json) is reported
/// and treated as `auto`.
fn setting(cfg: &config::Snapshot) -> Option<Compression> {
    let v = cfg.value("compression")?;
    if v.trim().eq_ignore_ascii_case("auto") {
        return None;
    }
    let c = Compression::parse(&v);
    if c.is_none() {
        warn(&format!(
            "invalid compression '{}' (expected auto, zstd, lz4 or gzip); using auto",
            v
        ));
    }
    c
}

/// What opens an image when it is used.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Reader {
    /// the squashfuse of cvenv's squashfuse backend (mounts as `mount-mode` says)
    Squashfuse(PathBuf),
    /// the squashfuse of an unprivileged Apptainer (it doesn't go by `mount-mode`)
    ApptainerFuse(PathBuf),
    /// the kernel's squashfs (Apptainer installed setuid)
    Kernel,
}

/// The compression of a new squashfuse-backend image (packed with `mksquashfs`).
pub(crate) fn for_squashfuse(mksquashfs: &Path) -> Compression {
    let cfg = &config::load_config();
    setting(cfg).unwrap_or_else(|| {
        let reader = Backend::Squashfuse
            .locate_tool_in(cfg)
            .map(Reader::Squashfuse);
        auto(cfg, mksquashfs, reader.as_ref())
    })
}

/// How a SIF built by `app` is compressed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ApptainerChoice {
    /// what to pass with `--mksquashfs-args` (None: nothing; Apptainer uses gzip)
    pub pass: Option<Compression>,
    /// what the image will be (None: the user's own mksquashfs arguments decide)
    pub image: Option<Compression>,
}

/// The user's own mksquashfs arguments for Apptainer: in `build-apptainer-args`, or Apptainer's
/// `*_MKSQUASHFS_ARGS` variables.
fn user_decides(user_args: &[String]) -> bool {
    user_args
        .iter()
        .any(|a| a == "--mksquashfs-args" || a.starts_with("--mksquashfs-args="))
        || ["APPTAINER_MKSQUASHFS_ARGS", "SINGULARITY_MKSQUASHFS_ARGS"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// The compression of a SIF built by `app`, with the user's `build-apptainer-args`
/// `user_args`. Apptainer's gzip stays when it can't be told otherwise (SingularityCE, an
/// Apptainer without `--mksquashfs-args`), and the user's own mksquashfs arguments (in
/// `user_args`, or Apptainer's `*_MKSQUASHFS_ARGS` variables) take precedence.
pub(crate) fn for_apptainer(app: &Path, user_args: &[String]) -> ApptainerChoice {
    apptainer_choice(app, user_args, &config::load_config())
}

fn apptainer_choice(app: &Path, user_args: &[String], cfg: &config::Snapshot) -> ApptainerChoice {
    if user_decides(user_args) {
        return ApptainerChoice {
            pass: None,
            image: None,
        };
    }
    let gzip = ApptainerChoice {
        pass: None,
        image: Some(Compression::Gzip),
    };
    let fixed = setting(cfg);
    let can_set = !crate::build::is_singularity(app) && build_has_mksquashfs_args(app);
    if !can_set {
        if fixed.is_some_and(|c| c != Compression::Gzip) {
            warn(&format!(
                "{} can't be told how to compress images; this one stays gzip",
                app.display()
            ));
        }
        return gzip;
    }
    let c = match fixed {
        Some(c) => c,
        None => match apptainer_mksquashfs(app, cfg) {
            Some(mk) => auto(cfg, &mk, apptainer_reader(app, cfg).as_ref()),
            None => Compression::Gzip,
        },
    };
    if c == Compression::Gzip {
        return gzip; // what Apptainer does anyway
    }
    ApptainerChoice {
        pass: Some(c),
        image: Some(c),
    }
}

/// The mksquashfs `apptainer build` runs, found as Apptainer finds it: its own copy, then
/// `mksquashfs path` in its configuration (SingularityCE, older Apptainer), then PATH.
fn apptainer_mksquashfs(app: &Path, cfg: &config::Snapshot) -> Option<PathBuf> {
    let bundled = apptainer_libexecs(app)
        .into_iter()
        .map(|d| d.join("bin/mksquashfs"))
        .find(|p| crate::util::is_executable(p));
    let configured = || {
        let text = fs::read_to_string(crate::runtime::apptainer_conf_in(app, cfg)?).ok()?;
        let v = conf_value(&text, "mksquashfs path")?;
        let p = PathBuf::from(v);
        Some(if p.is_dir() { p.join("mksquashfs") } else { p })
    };
    bundled
        .or_else(configured)
        .or_else(|| which("mksquashfs"))
        .or_else(|| crate::wrap::find_mksquashfs_with(|| Some(app.to_path_buf())).ok())
}

/// `<prefix>/libexec/apptainer` of the Apptainer `app` (and the per-architecture layout of
/// unprivileged installations).
fn apptainer_libexecs(app: &Path) -> Vec<PathBuf> {
    let real = realpath(app);
    match real.parent().and_then(Path::parent) {
        Some(base) => vec![
            base.join("libexec/apptainer"),
            base.join(std::env::consts::ARCH).join("libexec/apptainer"),
        ],
        None => vec![],
    }
}

/// The value of `key = value` in apptainer.conf (comments skipped).
fn conf_value<'a>(conf: &'a str, key: &str) -> Option<&'a str> {
    conf.lines().find_map(|l| {
        let l = l.trim();
        if l.starts_with('#') {
            return None;
        }
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// The compression of an image cvenv packs itself for Apptainer to mount (a wrap-install
/// tree). SingularityCE can't read zstd: a `zstd` setting falls back to gzip there.
pub(crate) fn for_apptainer_mount(app: &Path, mksquashfs: &Path) -> Compression {
    let cfg = &config::load_config();
    let singularity = crate::build::is_singularity(app);
    match setting(cfg) {
        Some(Compression::Zstd) if singularity => {
            warn("SingularityCE can't read zstd images; this one is gzip");
            Compression::Gzip
        }
        Some(c) => c,
        None if singularity => Compression::Gzip,
        None => auto(cfg, mksquashfs, apptainer_reader(app, cfg).as_ref()),
    }
}

/// For a Slurm build submitted from this node: gzip, and why, when `compression` is `auto` and
/// this node can't read zstd images of `backend`, so the job (which only checks its own node)
/// builds an image this node can mount too. None: let the job decide.
pub(crate) fn for_slurm_job(
    backend: crate::env::Backend,
    user_args: &[String],
) -> Option<(Compression, &'static str)> {
    let cfg = &config::load_config();
    if cfg
        .value("compression")
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("auto"))
    {
        return None;
    }
    let gzip = |why| Some((Compression::Gzip, why));
    match backend {
        crate::env::Backend::Squashfuse => {
            // without the tools here, this node can't tell
            let mk = crate::wrap::find_mksquashfs_with(|| Backend::Apptainer.locate_tool_in(cfg))
                .ok()?;
            let sq = Backend::Squashfuse.locate_tool_in(cfg)?;
            match auto(cfg, &mk, Some(&Reader::Squashfuse(sq))) {
                Compression::Gzip => gzip("this node's squashfuse can't read zstd images"),
                _ => None,
            }
        }
        crate::env::Backend::Apptainer => {
            let app = Backend::Apptainer.locate_tool_in(cfg)?;
            if user_decides(user_args) {
                return None;
            }
            // (compute nodes may run an Apptainer that can make zstd images)
            if crate::build::is_singularity(&app) {
                return gzip("SingularityCE here can't read zstd images");
            }
            let mk = apptainer_mksquashfs(&app, cfg)?;
            match auto(cfg, &mk, apptainer_reader(&app, cfg).as_ref()) {
                Compression::Gzip => gzip("this node's Apptainer can't read zstd images"),
                _ => None,
            }
        }
    }
}

/// What `auto` picks on this node, for the `cvenv config` listing: e.g. `auto (on this node:
/// zstd for squashfuse, gzip for apptainer)`.
pub(crate) fn auto_summary(cfg: &config::Snapshot) -> String {
    let app = Backend::Apptainer.locate_tool_in(cfg);
    let mk = crate::wrap::find_mksquashfs_with(|| app.clone()).ok();
    let mut parts = vec![];
    if let (Some(mk), Some(sq)) = (&mk, Backend::Squashfuse.locate_tool_in(cfg)) {
        let c = auto(cfg, mk, Some(&Reader::Squashfuse(sq)));
        parts.push(format!("{} for squashfuse", c.name()));
    }
    if let Some(app) = app {
        let args: Vec<String> = cfg
            .value("build-apptainer-args")
            .map(|a| crate::util::split_shell_words(&a))
            .unwrap_or_default();
        let name = match apptainer_choice(&app, &args, cfg).image {
            Some(c) => c.name(),
            None => "your --mksquashfs-args",
        };
        parts.push(format!("{} for apptainer", name));
    }
    if parts.is_empty() {
        "auto (zstd where it can be read, else gzip)".into()
    } else {
        format!("auto (on this node: {})", parts.join(", "))
    }
}

/// `auto`: zstd if `reader` opens a zstd image packed by `mksquashfs`, else gzip.
fn auto(cfg: &config::Snapshot, mksquashfs: &Path, reader: Option<&Reader>) -> Compression {
    match reader {
        Some(r) if reads(cfg, mksquashfs, r, Compression::Zstd) => Compression::Zstd,
        _ => Compression::Gzip,
    }
}

/// Whether `apptainer build --help` lists `--mksquashfs-args` (Apptainer >= 1.1).
fn build_has_mksquashfs_args(app: &Path) -> bool {
    Command::new(app)
        .args(["build", "--help"])
        .stdin(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("--mksquashfs-args"))
        .unwrap_or(false)
}

/// How the Apptainer `app` opens images: through the kernel when it is installed setuid (and
/// its configuration allows that), else with squashfuse (its own copy first, as Apptainer
/// does). None: no squashfuse found (Apptainer would unpack the image instead).
fn apptainer_reader(app: &Path, cfg: &config::Snapshot) -> Option<Reader> {
    use std::os::unix::fs::MetadataExt;
    let libexecs = apptainer_libexecs(app);
    let setuid_allowed = crate::runtime::apptainer_conf_in(app, cfg)
        .and_then(|c| fs::read_to_string(c).ok())
        .is_none_or(|text| setuid_allowed(&text));
    for d in &libexecs {
        let suid = d.join("bin/starter-suid");
        if setuid_allowed
            && fs::metadata(&suid).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o4000 != 0)
        {
            return Some(Reader::Kernel);
        }
    }
    libexecs
        .iter()
        .map(|d| d.join("bin/squashfuse_ll"))
        .find(|p| crate::util::is_executable(p))
        .or_else(|| ["squashfuse_ll", "squashfuse"].into_iter().find_map(which))
        .map(Reader::ApptainerFuse)
}

/// `allow setuid` in apptainer.conf (default yes).
fn setuid_allowed(conf: &str) -> bool {
    !conf_value(conf, "allow setuid").is_some_and(|v| v.eq_ignore_ascii_case("no"))
}

/// Where squashfuse probe results are kept, by `probe_key`: a probe runs mksquashfs and mounts
/// an image, too slow for every `cvenv config` listing.
const PROBES_FILE: &str = "compression-probes.json";

/// The key of a squashfuse probe: both tools by path, then the size and modification time of
/// the file the path resolves to (an update replaces it; Apptainer's tools are all links to one
/// wrapper script, so the path tells them apart), and the compression.
fn probe_key(mksquashfs: &Path, sq: &Path, c: Compression) -> String {
    let stamp = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        let real = realpath(p);
        let (size, mtime) = fs::metadata(&real)
            .map(|m| (m.size(), m.mtime()))
            .unwrap_or_default();
        format!("{}={}:{}:{}", p.display(), real.display(), size, mtime)
    };
    format!("{} | {} | {}", stamp(mksquashfs), stamp(sq), c.name())
}

/// Whether `reader` opens an image of compression `c` packed by `mksquashfs`. Squashfuse probes
/// are kept in `PROBES_FILE` in the scratch directory (node-local, like the result): one that
/// worked for as long as the tools stay the same, one that failed until the node reboots.
fn reads(cfg: &config::Snapshot, mksquashfs: &Path, reader: &Reader, c: Compression) -> bool {
    let ok = match reader {
        Reader::Kernel => kernel_reads(c),
        Reader::Squashfuse(sq) | Reader::ApptainerFuse(sq) => {
            // where shared mounts fail, the probe may mount privately (cvenv's squashfuse: if
            // `mount-mode` lets it)
            let private = matches!(reader, Reader::ApptainerFuse(_))
                || crate::squash::private_mounts_allowed(cfg);
            // (a probe that could mount privately is kept apart from one that couldn't)
            let key = format!(
                "{} | {}",
                probe_key(mksquashfs, sq, c),
                if private {
                    "private mounts"
                } else {
                    "shared mounts only"
                }
            );
            // a failed probe holds until the node reboots (a probe may start a holder: not
            // again for every listing); tools that change get a new key anyway
            let failed_key = format!("{} | failed since boot {}", key, crate::privns::boot_id());
            let root = crate::build::build_tmp_path_in(cfg);
            let file = root.join(PROBES_FILE);
            let mut seen: BTreeMap<String, bool> =
                crate::util::read_json(&file).unwrap_or_default();
            if seen.get(&key) == Some(&true) {
                return true;
            }
            if seen.contains_key(&failed_key) {
                return false;
            }
            let ok = probe_mount(root, mksquashfs, sq, c, private);
            seen.insert(if ok { key } else { failed_key }, ok);
            // best effort: without it the next listing just probes again
            let _ = crate::util::write_json(&file, &seen);
            ok
        }
    };
    if std::env::var_os("CVENV_DEBUG").is_some() {
        info(&format!(
            "{} images {} readable here ({:?})",
            c.name(),
            if ok { "are" } else { "are not" },
            reader
        ));
    }
    ok
}

/// The running kernel's squashfs reads `c` (from its build configuration; unknown: no).
fn kernel_reads(c: Compression) -> bool {
    let option = match c {
        Compression::Gzip => return true,
        Compression::Zstd => "CONFIG_SQUASHFS_ZSTD=y",
        Compression::Lz4 => "CONFIG_SQUASHFS_LZ4=y",
    };
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return false;
    }
    let release = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }.to_string_lossy();
    fs::read_to_string(format!("/boot/config-{}", release))
        .is_ok_and(|text| text.lines().any(|l| l.trim() == option))
}

/// Pack a one-file image with `c` and mount it with `sq`: whether the file reads back. No
/// FUSE on this node, or no scratch space: no.
fn probe_mount(root: PathBuf, mksquashfs: &Path, sq: &Path, c: Compression, private: bool) -> bool {
    let Ok(root) = crate::build::scratch_dir(root) else {
        return false;
    };
    let dir = root.join(format!("compression-probe-{}", std::process::id()));
    let ok = probe_mount_in(&dir, mksquashfs, sq, c, private);
    crate::util::remove_tree(&dir);
    ok
}

fn probe_mount_in(dir: &Path, mksquashfs: &Path, sq: &Path, c: Compression, private: bool) -> bool {
    use crate::squash::{state, unmount, MountState};
    let (src, img, mnt) = (dir.join("src"), dir.join("probe.sqfs"), dir.join("mnt"));
    if fs::create_dir_all(&src).is_err()
        || fs::create_dir_all(&mnt).is_err()
        || fs::write(src.join("probe"), "cvenv").is_err()
    {
        return false;
    }
    let quiet = |c: &mut Command| {
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    // an older mksquashfs without this compressor fails here
    let mut mk = Command::new(mksquashfs);
    mk.arg(&src)
        .arg(&img)
        .args(["-noappend", "-no-progress", "-no-xattrs"])
        .args(c.mksquashfs_args());
    if !quiet(&mut mk) {
        return false;
    }
    // in a cvenv command's user namespace fusermount doesn't work: mount through its holder
    if crate::privns::in_holder_namespace() {
        if crate::privns::mount_inside(sq, &img, &mnt).is_err() {
            return false;
        }
        let ok = fs::read_to_string(mnt.join("probe")).is_ok_and(|s| s == "cvenv");
        let _ = crate::privns::unmount_inside(&mnt);
        return ok;
    }
    let mut mount = Command::new(sq);
    crate::squash::mount::squashfuse_env(&mut mount, sq);
    mount.arg(&img).arg(&mnt);
    if !quiet(&mut mount) {
        // no shared mounts here (e.g. no setuid fusermount): the images may still be mounted
        // privately, so ask the holder (`private`). This may start a holder, even for a
        // `cvenv config` listing; it quits after `mount-timeout` like any other.
        return private && crate::privns::probe_from_outside(sq, &img, &mnt, "probe", "cvenv");
    }
    let ok = fs::read_to_string(mnt.join("probe")).is_ok_and(|s| s == "cvenv");
    if state(&mnt) != MountState::NotMounted && !unmount(&mnt, false) {
        unmount(&mnt, true);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_parse_back() {
        for c in [Compression::Zstd, Compression::Lz4, Compression::Gzip] {
            assert_eq!(Compression::parse(c.name()), Some(c));
            assert_eq!(
                c.mksquashfs_args()[..2],
                ["-comp".to_string(), c.name().into()]
            );
        }
        assert_eq!(Compression::parse(" ZSTD "), Some(Compression::Zstd));
        assert_eq!(Compression::parse("xz"), None);
        assert_eq!(Compression::parse("auto"), None);
    }

    #[test]
    fn setuid_follows_the_configuration() {
        assert!(setuid_allowed("# allow setuid = no\nallow pid ns = yes\n"));
        assert!(setuid_allowed("allow setuid = yes\n"));
        assert!(!setuid_allowed("  allow setuid = NO\n"));
    }

    #[test]
    fn apptainer_is_left_alone_when_the_user_passes_mksquashfs_args() {
        let app = Path::new("/no/such/apptainer");
        let left_alone = ApptainerChoice {
            pass: None,
            image: None,
        };
        for a in ["--mksquashfs-args", "--mksquashfs-args=-comp xz"] {
            assert_eq!(for_apptainer(app, &[a.to_string()]), left_alone);
        }
    }

    #[test]
    fn conf_values_skip_comments() {
        let conf = "# mksquashfs path = /old\nmksquashfs path = /opt/sq/bin/mksquashfs\n";
        assert_eq!(
            conf_value(conf, "mksquashfs path"),
            Some("/opt/sq/bin/mksquashfs")
        );
        assert_eq!(conf_value(conf, "mksquashfs mem"), None);
    }

    #[test]
    fn a_missing_squashfuse_or_mksquashfs_reads_nothing() {
        let d = crate::test_support::TempDir::new("compression");
        let none = Path::new("/no/such/binary");
        assert!(!probe_mount_in(
            &d.join("a"),
            none,
            none,
            Compression::Zstd,
            true
        ));
        assert_eq!(auto(&config::load_config(), none, None), Compression::Gzip);
    }
}
