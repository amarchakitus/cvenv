//! `cvenv self-update`: replace the running binary with a GitHub release.
//!
//! Downloads go through curl (or wget), like installation.sh, so the static binary needs no
//! HTTPS client. The new binary is verified (sha256 published next to it, and it must run
//! and report the expected version) before it atomically replaces the current one; shims are
//! symlinks to the binary, so they follow automatically. The new binary then lists the
//! breaking changes since the version it replaced, from the changelog it was built with.

use crate::config;
use crate::diagnostics::{info, warn};
use crate::util::{is_writable, sha256_file, which};
use anyhow::{anyhow, bail, Context, Result};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(crate) const DEFAULT_REPO: &str = "amarchakitus/cvenv";

/// The internal command a newly installed binary runs for `self-update` and installation.sh:
/// `cvenv __breaking-changes VERSION` warns about its breaking changes since VERSION.
pub(crate) const BREAKING_CMD: &str = "__breaking-changes";

/// The changelog of this release: its entries that start with `Breaking:` are listed after an
/// update to it.
const CHANGELOG: &str = include_str!("../CHANGELOG.md");

/// How many breaking changes an update lists; the rest are counted.
const BREAKING_SHOWN: usize = 5;

/// Base URL of the releases: `$CVENV_RELEASES_URL`, or `https://github.com/<repo>/releases`.
fn releases_url() -> String {
    if let Ok(u) = std::env::var("CVENV_RELEASES_URL") {
        if !u.is_empty() {
            return u.trim_end_matches('/').to_string();
        }
    }
    let repo = config::value("repo").unwrap_or_else(|| DEFAULT_REPO.into());
    format!("https://github.com/{}/releases", repo.trim_matches('/'))
}

/// Release asset name suffix for this machine.
fn triple() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("x86_64-unknown-linux-gnu"),
        "aarch64" => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

/// A release version: the numeric part and an optional pre-release (`rc.1` in `0.6.0-rc.1`).
/// Ordered like semver: a pre-release sorts below its release, pre-release identifiers are
/// compared one by one (numeric ones numerically, and below alphanumeric ones).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    nums: Vec<u64>,
    pre: Option<String>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.nums
            .cmp(&other.nums)
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => cmp_pre(a, b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Compare pre-release strings identifier by identifier (semver §11). Falls back to a plain
/// string comparison so that `Ord` agrees with `Eq` (e.g. `rc.01` vs `rc.1`).
fn cmp_pre(a: &str, b: &str) -> Ordering {
    let ident = |x: &str, y: &str| match (x.parse::<u64>(), y.parse::<u64>()) {
        (Ok(m), Ok(n)) => m.cmp(&n),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => x.cmp(y),
    };
    let (mut xs, mut ys) = (a.split('.'), b.split('.'));
    loop {
        match (xs.next(), ys.next()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match ident(x, y) {
                Ordering::Equal => {}
                o => return o,
            },
        }
    }
}

/// "v0.3.0", "0.3.0", "cvenv 0.3.0", "0.6.0-rc.1" or "0.6.0+build.5" -> a `Version`
/// (build metadata after `+` is ignored). `None` if it isn't a version.
fn parse_version(s: &str) -> Option<Version> {
    let word = s.split_whitespace().last()?;
    let v = word.strip_prefix('v').unwrap_or(word);
    let v = match v.split_once('+') {
        Some((v, build)) if !build.is_empty() => v,
        Some(_) => return None,
        None => v,
    };
    let (core, pre) = match v.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (v, None),
    };
    let valid_ident =
        |i: &str| !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if let Some(p) = pre {
        if !p.split('.').all(valid_ident) {
            return None;
        }
    }
    let nums = core
        .split('.')
        .map(|p| {
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                p.parse().ok()
            } else {
                None
            }
        })
        .collect::<Option<Vec<u64>>>()?;
    Some(Version {
        nums,
        pre: pre.map(str::to_string),
    })
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn normalize_tag(v: &str) -> String {
    let v = v.trim();
    if v.starts_with('v') {
        v.to_string()
    } else {
        format!("v{}", v)
    }
}

/// The tag in a `.../releases/tag/<tag>` URL.
fn tag_from_url(url: &str) -> Option<String> {
    let (_, tag) = url.trim().trim_end_matches('/').rsplit_once("/tag/")?;
    (!tag.is_empty() && !tag.contains('/')).then(|| tag.to_string())
}

/// `OWNER/REPO` of a `https://github.com/OWNER/REPO/releases` base URL.
fn github_repo(base: &str) -> Option<String> {
    let repo = base
        .trim()
        .trim_end_matches('/')
        .strip_prefix("https://github.com/")?
        .strip_suffix("/releases")?;
    let (owner, name) = repo.split_once('/')?;
    let ok = |s: &str| !s.is_empty() && !s.contains('/');
    (ok(owner) && ok(name)).then(|| repo.to_string())
}

/// The last `Location:` header in wget's `--server-response` output.
fn last_location(wget_output: &str) -> Option<String> {
    wget_output
        .lines()
        .rev()
        .find_map(|l| {
            let (key, rest) = l.trim().split_once(':')?;
            key.eq_ignore_ascii_case("location")
                .then(|| rest.split_whitespace().next())
                .flatten()
        })
        .map(str::to_string)
}

/// Fetch `url` with curl or wget and return the body (read from stdout: no temp file).
fn fetch(url: &str) -> Result<String> {
    let out = if let Some(curl) = which("curl") {
        Command::new(curl)
            .args(["-fsL", "--retry", "3"])
            .arg(url)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?
    } else if let Some(wget) = which("wget") {
        Command::new(wget)
            .args(["-q", "-O", "-"])
            .arg(url)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?
    } else {
        bail!("curl or wget is needed to download updates");
    };
    if !out.status.success() {
        bail!("download failed: {}", url);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Download `url` to `dest` with curl or wget.
fn download(url: &str, dest: &Path) -> Result<()> {
    let ok = if let Some(curl) = which("curl") {
        // -s without -S: cvenv reports failures itself
        Command::new(curl)
            .args(["-fsL", "--retry", "3", "-o"])
            .arg(dest)
            .arg(url)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
    } else if let Some(wget) = which("wget") {
        Command::new(wget)
            .args(["-q", "-O"])
            .arg(dest)
            .arg(url)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
    } else {
        bail!("curl or wget is needed to download updates");
    };
    if !ok {
        let _ = fs::remove_file(dest);
        bail!("download failed: {}", url);
    }
    Ok(())
}

/// The newest release tag: follow the `releases/latest` redirect (no API rate limit), or,
/// without curl, ask the GitHub API (GitHub URLs) or follow the redirect with wget.
fn latest_tag(base: &str) -> Result<String> {
    if let Some(curl) = which("curl") {
        let out = Command::new(curl)
            .args([
                "-fsSLI",
                "--retry",
                "3",
                "-o",
                "/dev/null",
                "-w",
                "%{url_effective}",
            ])
            .arg(format!("{}/latest", base))
            .stdin(Stdio::null())
            .output()?;
        if let Some(tag) = out
            .status
            .success()
            .then(|| tag_from_url(&String::from_utf8_lossy(&out.stdout)))
            .flatten()
        {
            return Ok(tag);
        }
    }
    if let Some(repo) = github_repo(base) {
        let text = fetch(&format!(
            "https://api.github.com/repos/{}/releases/latest",
            repo
        ))?;
        let v: serde_json::Value =
            serde_json::from_str(&text).context("parsing the GitHub API response")?;
        if let Some(t) = v.get("tag_name").and_then(|t| t.as_str()) {
            return Ok(t.to_string());
        }
    } else if which("curl").is_none() {
        if let Some(wget) = which("wget") {
            // The headers (and wget's own "Location: ... [following]" lines) go to stderr.
            let out = Command::new(wget)
                .args(["--max-redirect=20", "--spider", "--server-response"])
                .arg(format!("{}/latest", base))
                .stdin(Stdio::null())
                .output()?;
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some(tag) = last_location(&text).and_then(|l| tag_from_url(&l)) {
                return Ok(tag);
            }
        }
    }
    bail!("could not find the latest release at {}", base)
}

/// Removes the file on drop unless disarmed.
struct TempFile(Option<PathBuf>);
impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Check the GitHub artifact attestation of `bin` with `gh attestation verify`: it must have
/// been built by `repo`'s CI workflow.
fn check_attestation(gh: &Path, bin: &Path, repo: &str) -> Result<()> {
    let out = Command::new(gh)
        .args(["attestation", "verify"])
        .arg(bin)
        .args(["--repo", repo, "--signer-workflow"])
        .arg(format!("{}/.github/workflows/ci.yml", repo))
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", gh.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let lower = err.to_lowercase();
    let auth = ["auth", "login", "401", "403", "token", "credential"]
        .iter()
        .any(|k| lower.contains(k));
    bail!(
        "attestation verification failed for the downloaded binary{}{}",
        if err.is_empty() {
            String::new()
        } else {
            format!(":\n{}", err)
        },
        if auth {
            "\n(is the GitHub CLI logged in? run `gh auth login`)"
        } else {
            ""
        }
    )
}

fn is_plain_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        && parse_version(tag).is_some()
}

/// Download release `tag` from `base`, verify it (sha256; with `verify_attestation` also its
/// GitHub attestation, before the binary is ever run) and atomically replace `target` with
/// it. Returns the new binary's version string. On any error `target` is left untouched.
fn install_release(
    base: &str,
    tag: &str,
    triple: &str,
    target: &Path,
    verify_attestation: bool,
) -> Result<String> {
    if !is_plain_release_tag(tag) {
        bail!("'{}' is not a release version", tag);
    }
    let attest = if verify_attestation {
        let repo = github_repo(base).ok_or_else(|| {
            anyhow!(
                "--verify-attestation needs a GitHub releases URL, not {}",
                base
            )
        })?;
        let gh = which("gh").ok_or_else(|| {
            crate::diagnostics::hinted(
                "--verify-attestation needs the GitHub CLI (gh), which is not on PATH",
                "install it and run `gh auth login`",
            )
        })?;
        Some((gh, repo))
    } else {
        None
    };
    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", target.display()))?;
    let url = format!("{}/download/{}/cvenv-{}", base, tag, triple);
    let new = TempFile(Some(
        dir.join(format!(".cvenv-update-{}", std::process::id())),
    ));
    let sum = TempFile(Some(
        dir.join(format!(".cvenv-update-{}.sha256", std::process::id())),
    ));
    let (new_path, sum_path) = (new.0.clone().unwrap(), sum.0.clone().unwrap());

    download(&url, &new_path)
        .with_context(|| format!("release {} has no binary for {}", tag, triple))?;
    download(&format!("{}.sha256", url), &sum_path)
        .context("the release publishes no checksum; refusing to install it")?;
    let want = fs::read_to_string(&sum_path)?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let got = sha256_file(&new_path)?;
    if want != got {
        bail!(
            "checksum mismatch for {} (expected {}, got {})",
            url,
            want,
            got
        );
    }
    if let Some((gh, repo)) = &attest {
        check_attestation(gh, &new_path, repo)?;
    }

    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&new_path, fs::Permissions::from_mode(0o755))?;
    let out = Command::new(&new_path)
        .arg("--version")
        .stdin(Stdio::null())
        .output();
    let version = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => bail!("the downloaded binary does not run on this machine"),
    };
    if parse_version(&version) != parse_version(tag) {
        bail!("the downloaded binary reports '{}', not {}", version, tag);
    }
    // rename(2) over the old binary: atomic; running commands keep the old file
    fs::rename(&new_path, target).with_context(|| format!("replacing {}", target.display()))?;
    let mut new = new;
    new.0 = None;
    Ok(version)
}

/// What installing `tag` over `current` does: (message, is it a downgrade?).
fn action_message(current: &str, tag: &str) -> (String, bool) {
    let target = tag.trim_start_matches('v');
    if is_newer(tag, current) {
        (format!("updating cvenv {} -> {}", current, target), false)
    } else if parse_version(tag) == parse_version(current) {
        (format!("reinstalling cvenv {}", current), false)
    } else {
        (format!("downgrading cvenv {} -> {}", current, target), true)
    }
}

#[derive(clap::Args)]
pub(crate) struct UpdateOpts {
    /// Only report whether an update is available
    #[arg(long)]
    check: bool,
    /// Install this release instead of the latest (e.g. v0.3.0; also downgrades)
    #[arg(long, value_name = "VER")]
    version: Option<String>,
    /// Reinstall the same version, or replace a binary built from a checkout
    #[arg(long)]
    force: bool,
    /// Also verify the release's signed build provenance with `gh attestation verify`
    /// (needs the GitHub CLI, logged in)
    #[arg(long)]
    verify_attestation: bool,
}

pub(crate) fn self_update(opts: UpdateOpts) -> Result<()> {
    let UpdateOpts {
        check,
        version,
        force,
        verify_attestation,
    } = opts;
    let current = env!("CARGO_PKG_VERSION");
    let exe = config::exe_path();
    let base = releases_url();
    let triple = triple().ok_or_else(|| {
        anyhow!(
            "no prebuilt binaries for {}; build from source",
            std::env::consts::ARCH
        )
    })?;

    let explicit = version.is_some();
    let tag = match version {
        Some(v) => normalize_tag(&v),
        None => latest_tag(&base)?,
    };
    // it goes into the download URL: only a plain version
    if !is_plain_release_tag(&tag) {
        bail!("'{}' is not a release version (e.g. v0.6.1)", tag);
    }
    let newer = is_newer(&tag, current);
    let same = parse_version(&tag) == parse_version(current);
    if check {
        if newer {
            println!(
                "cvenv {} is available (installed: {}). Update with `cvenv self-update`.",
                tag.trim_start_matches('v'),
                current
            );
        } else {
            println!("cvenv {} is up to date.", current);
        }
        return Ok(());
    }
    if !explicit && !newer && !force {
        info(&format!(
            "cvenv {} is up to date (latest release: {})",
            current, tag
        ));
        return Ok(());
    }
    if explicit && same && !force {
        info(&format!(
            "cvenv {} is already installed (use --force to reinstall it)",
            current
        ));
        return Ok(());
    }
    if let Some(repo) = config::repo_dir() {
        if repo.join("Cargo.toml").is_file() && repo.join(".git").exists() && !force {
            crate::bail_hint!(
                "update it with `git pull && pixi run build`, or use --force to install the release binary",
                "{} was built from the checkout {}",
                exe.display(),
                repo.display()
            );
        }
    }
    let dir = exe.parent().unwrap_or(Path::new("/"));
    if !is_writable(dir) {
        crate::bail_hint!(
            "ask its owner to update it, or install your own copy with installation.sh",
            "no write access to {}",
            dir.display()
        );
    }
    match action_message(current, &tag) {
        (msg, false) => info(&msg),
        (msg, true) => warn(&msg),
    }
    // for the `shared-install` copy: once replaced, the running binary can't be resolved
    let repo = config::repo_dir();
    let squashfuse = config::value("squashfuse").map(|v| crate::util::expand(&v));
    let new_version = install_release(&base, &tag, triple, &exe, verify_attestation)?;
    info(&format!("installed {} at {}", new_version, exe.display()));
    // shared envs' shims run the copy: keep it at the same version
    if let Some(s) = crate::share::update_shared_install(&exe, repo.as_deref(), squashfuse) {
        if s.changed {
            info(&format!("updated the shared copy {}", s.exe.display()));
        }
    }
    info("pixi, squashfuse and your settings are unchanged (installation.sh updates them)");
    // the new binary knows its release notes (best effort: the update itself is done)
    if is_newer(&new_version, current) {
        let _ = Command::new(&exe)
            .arg(BREAKING_CMD)
            .arg(current)
            .stdin(Stdio::null())
            .status();
    }
    Ok(())
}

/// The changelog entries marked `Breaking:` of the releases after `since`, up to `until`, as
/// (version, entry on one line without the marker), newest first. Versions compare without
/// their pre-release part: an rc of X lists X's section, and X after its rc doesn't again.
fn breaking_changes(changelog: &str, since: &Version, until: &Version) -> Vec<(String, String)> {
    let mut found = vec![];
    let mut version: Option<String> = None; // of the section, while in the range
    let mut entry: Option<String> = None;
    for line in changelog.lines() {
        let continues = line.starts_with("  ") && !line.trim().is_empty();
        if !continues {
            if let (Some(v), Some(e)) = (&version, entry.take()) {
                found.push((v.clone(), e));
            }
        }
        if let Some(rest) = line.strip_prefix("## [") {
            let v = rest.split(']').next().unwrap_or("");
            version = parse_version(v)
                .filter(|p| p.nums > since.nums && p.nums <= until.nums)
                .map(|_| v.to_string());
        } else if version.is_some() {
            if let Some(text) = line.strip_prefix("- ") {
                entry = text.strip_prefix("Breaking:").map(|t| t.trim().to_string());
            } else if let (true, Some(e)) = (continues, entry.as_mut()) {
                e.push(' ');
                e.push_str(line.trim());
            }
        }
    }
    if let (Some(v), Some(e)) = (version, entry) {
        found.push((v, e));
    }
    found
}

/// `text` wrapped at `width` columns, its first line after `first`, the others after `rest`.
fn wrap(text: &str, width: usize, first: &str, rest: &str) -> String {
    let mut out = first.to_string();
    let mut col = first.len();
    for (i, word) in text.split_whitespace().enumerate() {
        if i > 0 && col + 1 + word.len() > width {
            out.push('\n');
            out.push_str(rest);
            col = rest.len();
        } else if i > 0 {
            out.push(' ');
            col += 1;
        }
        out.push_str(word);
        col += word.len();
    }
    out
}

/// `cvenv __breaking-changes VERSION`: warn about the breaking changes of this release and the
/// ones between it and VERSION (the version an update replaced), with where to read more.
pub(crate) fn breaking_changes_main(args: &[String]) -> Result<()> {
    let since_arg = args.first().map(String::as_str).unwrap_or_default();
    let Some(since) = parse_version(since_arg) else {
        bail!("'{}' is not a version", since_arg);
    };
    let this = env!("CARGO_PKG_VERSION");
    let changes = breaking_changes(
        CHANGELOG,
        &since,
        &parse_version(this).expect("own version"),
    );
    if changes.is_empty() {
        return Ok(());
    }
    let n = changes.len();
    warn(&format!(
        "{} since {}:",
        if n == 1 {
            "1 breaking change".to_string()
        } else {
            format!("{} breaking changes", n)
        },
        since_arg
    ));
    let on = crate::style::enabled(std::io::stderr());
    for (v, text) in changes.iter().take(BREAKING_SHOWN) {
        let item = wrap(&format!("{}: {}", v, text), 100, "  - ", "    ");
        eprintln!("{}", crate::style::code_spans(on, &item));
    }
    if n > BREAKING_SHOWN {
        eprintln!("  ... and {} more", n - BREAKING_SHOWN);
    }
    let notes = match github_repo(&releases_url()) {
        Some(repo) => format!("https://github.com/{}/blob/v{}/CHANGELOG.md", repo, this),
        None => format!("CHANGELOG.md of release v{}", this),
    };
    crate::diagnostics::hint(&format!("what to change: {}", notes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breaking_changes_of_the_releases_since() {
        let log = "# Changelog\n\n## [Unreleased]\n\n### Changed\n\n- Breaking: not released yet.\n\n\
                   ## [0.3.0] - 2026-03-01\n\n### Changed\n\n- Breaking: `--old` is now\n  `--new`, everywhere.\n\
                   - Not breaking.\n\n### Fixed\n\n- Breaking: a fix that breaks.\n\n\
                   ## [0.2.0] - 2026-02-01\n\n- Breaking: the 0.2 change.\n\n\
                   ## [0.1.0] - 2026-01-01\n\n- Breaking: too old.\n";
        let v = |s: &str| parse_version(s).unwrap();
        let entry = |ver: &str, text: &str| (ver.to_string(), text.to_string());
        assert_eq!(
            breaking_changes(log, &v("0.1.0"), &v("0.3.0")),
            vec![
                entry("0.3.0", "`--old` is now `--new`, everywhere."),
                entry("0.3.0", "a fix that breaks."),
                entry("0.2.0", "the 0.2 change."),
            ]
        );
        // since is excluded, until included
        assert_eq!(
            breaking_changes(log, &v("0.2.0"), &v("0.2.0")),
            Vec::<(String, String)>::new()
        );
        assert_eq!(breaking_changes(log, &v("0.1.0"), &v("0.2.0")).len(), 1);
        // an rc lists its release's section, and that release after the rc doesn't again
        assert_eq!(
            breaking_changes(log, &v("0.2.0"), &v("0.3.0-rc.1")).len(),
            2
        );
        assert!(breaking_changes(log, &v("0.3.0-rc.1"), &v("0.3.0")).is_empty());
        // the changelog built in marks the 0.11.0 rename
        let real = breaking_changes(CHANGELOG, &v("0.10.0"), &v("0.11.0"));
        assert_eq!(real.len(), 1, "{real:?}");
        assert!(real[0].1.starts_with("`cvenv rebuild --slurm`"), "{real:?}");
    }

    #[test]
    fn wraps_items() {
        assert_eq!(wrap("aa bb cc", 9, "- ", "  "), "- aa bb\n  cc");
        assert_eq!(wrap("x", 9, "- ", "  "), "- x");
    }

    #[test]
    fn versions() {
        let v = |nums: &[u64], pre: Option<&str>| {
            Some(Version {
                nums: nums.to_vec(),
                pre: pre.map(str::to_string),
            })
        };
        assert_eq!(parse_version("v0.3.0"), v(&[0, 3, 0], None));
        assert_eq!(parse_version("cvenv 0.10.1"), v(&[0, 10, 1], None));
        assert_eq!(parse_version("latest"), None);
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("v1.0.0", "0.3.0"));
        assert!(!is_newer("v0.3.0", "0.3.0"));
        assert!(!is_newer("v0.2.0", "0.3.0"));
        assert!(!is_newer("garbage", "0.3.0"));
        assert_eq!(normalize_tag("0.3.0"), "v0.3.0");
        assert_eq!(normalize_tag("v0.3.0"), "v0.3.0");
    }

    #[test]
    fn pre_release_versions() {
        let p = |s: &str| parse_version(s).unwrap();
        assert_eq!(p("v0.6.0-rc.1").nums, vec![0, 6, 0]);
        assert_eq!(p("v0.6.0-rc.1").pre.as_deref(), Some("rc.1"));
        assert_eq!(p("cvenv 0.6.0-rc.1"), p("v0.6.0-rc.1"));
        assert!(p("v0.6.0-rc.1") < p("v0.6.0"));
        assert!(p("0.6.0-rc.1") < p("0.6.0-rc.2"));
        assert!(p("0.6.0-rc.2") < p("0.6.0-rc.10"));
        assert!(p("0.6.0-1") < p("0.6.0-alpha"));
        assert!(p("0.6.0-alpha") < p("0.6.0-alpha.1"));
        assert!(p("0.6.0-alpha.1") < p("0.6.0-beta"));
        assert!(p("0.5.9") < p("0.6.0-rc.1"));
        assert!(p("0.10.0") > p("0.9.0"));
        // build metadata is ignored
        assert_eq!(p("0.6.0+abc.1"), p("0.6.0"));
        assert_eq!(p("v0.6.0-rc.1+build.5"), p("0.6.0-rc.1"));
        assert!(is_newer("v0.6.0", "0.6.0-rc.1"));
        assert!(is_newer("v0.6.0-rc.2", "0.6.0-rc.1"));
        assert!(!is_newer("v0.6.0-rc.1", "0.6.0"));
        for bad in [
            "garbage",
            "",
            "v",
            "0.6.0-",
            "0.6.0+",
            "0.6.0-rc..1",
            "0.6.0-rc_1",
            "0..6",
            "0.6.x",
            "+1.2",
            "1.+2",
            "-1.2",
            "cvenv: error: something broke",
        ] {
            assert_eq!(parse_version(bad), None, "{:?}", bad);
        }
    }

    #[test]
    fn github_repos() {
        assert_eq!(
            github_repo("https://github.com/o/r/releases").as_deref(),
            Some("o/r")
        );
        assert_eq!(
            github_repo("https://github.com/o/r/releases/").as_deref(),
            Some("o/r")
        );
        assert_eq!(github_repo("https://github.com/o/releases"), None);
        assert_eq!(github_repo("https://github.com/o/r/x/releases"), None);
        assert_eq!(github_repo("https://mirror.example.com/o/r/releases"), None);
        assert_eq!(github_repo("file:///tmp/releases"), None);
    }

    #[test]
    fn wget_locations() {
        let out = "Spider mode enabled.\n  HTTP/1.1 302 Found\n  Location: https://github.com/o/r/releases/tag/v0.5.0 [following]\n\
                   Location: https://example.com/r/releases/tag/v0.6.0 [following]\n  HTTP/1.1 200 OK\n";
        assert_eq!(
            last_location(out).and_then(|l| tag_from_url(&l)).as_deref(),
            Some("v0.6.0")
        );
        assert_eq!(last_location("HTTP/1.1 200 OK\n"), None);
    }

    #[test]
    fn action_messages() {
        assert_eq!(
            action_message("0.4.0", "v0.5.0"),
            ("updating cvenv 0.4.0 -> 0.5.0".to_string(), false)
        );
        assert_eq!(
            action_message("0.4.0", "v0.4.0"),
            ("reinstalling cvenv 0.4.0".to_string(), false)
        );
        assert_eq!(
            action_message("0.4.0", "v0.3.0"),
            ("downgrading cvenv 0.4.0 -> 0.3.0".to_string(), true)
        );
    }

    #[test]
    fn latest_redirect() {
        assert_eq!(
            tag_from_url("https://github.com/o/r/releases/tag/v0.3.0").as_deref(),
            Some("v0.3.0")
        );
        assert_eq!(
            tag_from_url("https://github.com/o/r/releases/tag/v0.3.0/\n").as_deref(),
            Some("v0.3.0")
        );
        assert_eq!(tag_from_url("https://github.com/o/r/releases"), None);
        assert_eq!(
            tag_from_url("https://github.com/o/r/releases/tag/v0.3.0/extra"),
            None
        );
        assert_eq!(
            last_location("location: https://github.com/o/r/releases/tag/v0.4.0\r\n").as_deref(),
            Some("https://github.com/o/r/releases/tag/v0.4.0")
        );
    }

    /// A fake release directory served through file:// URLs (curl supports them).
    struct FakeRelease {
        root: crate::test_support::TempDir,
    }

    impl FakeRelease {
        fn new(name: &str) -> FakeRelease {
            let root = crate::test_support::TempDir::new(&format!("update-{}", name));
            fs::create_dir_all(root.join("install")).unwrap();
            FakeRelease { root }
        }
        fn base(&self) -> String {
            format!("file://{}", self.root.join("releases").display())
        }
        /// Publish `script` as the binary of `tag` (with a correct checksum unless `bad_sum`).
        fn publish(&self, tag: &str, script: &str, bad_sum: bool) {
            let d = self.root.join("releases/download").join(tag);
            fs::create_dir_all(&d).unwrap();
            let bin = d.join("cvenv-test-triple");
            fs::write(&bin, script).unwrap();
            let sum = if bad_sum {
                "0".repeat(64)
            } else {
                sha256_file(&bin).unwrap()
            };
            fs::write(
                d.join("cvenv-test-triple.sha256"),
                format!("{}  cvenv-test-triple\n", sum),
            )
            .unwrap();
        }
        fn target(&self) -> PathBuf {
            let t = self.root.join("install/cvenv");
            if !t.exists() {
                fs::write(&t, "old binary").unwrap();
            }
            t
        }
    }

    fn no_leftovers(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".cvenv-update")
        })
    }

    #[test]
    fn install_replaces_binary() {
        if which("curl").is_none() {
            return;
        }
        let r = FakeRelease::new("ok");
        r.publish("v9.9.9", "#!/bin/sh\necho 'cvenv 9.9.9'\n", false);
        let t = r.target();
        let v = install_release(&r.base(), "v9.9.9", "test-triple", &t, false).unwrap();
        assert_eq!(v, "cvenv 9.9.9");
        assert!(fs::read_to_string(&t).unwrap().contains("9.9.9"));
        assert!(no_leftovers(t.parent().unwrap()));
    }

    #[test]
    fn install_rejects_bad_releases() {
        if which("curl").is_none() {
            return;
        }
        let r = FakeRelease::new("bad");
        let t = r.target();
        r.publish("v1.0.0", "#!/bin/sh\necho 'cvenv 1.0.0'\n", true); // wrong checksum
        r.publish("v2.0.0", "#!/bin/sh\nexit 1\n", false); // doesn't run
        r.publish("v3.0.0", "#!/bin/sh\necho 'cvenv 2.9.0'\n", false); // wrong version
        for (tag, why) in [
            ("v1.0.0", "checksum"),
            ("v2.0.0", "does not run"),
            ("v3.0.0", "reports"),
            ("v4.0.0", "no binary"),
        ] {
            let e = install_release(&r.base(), tag, "test-triple", &t, false).unwrap_err();
            assert!(format!("{:#}", e).contains(why), "{}: {:#}", tag, e);
            assert_eq!(
                fs::read_to_string(&t).unwrap(),
                "old binary",
                "{} touched the binary",
                tag
            );
        }
        assert!(no_leftovers(t.parent().unwrap()));
    }

    #[test]
    fn install_rejects_non_version_tags_and_bad_attestation_urls() {
        let r = FakeRelease::new("attest");
        let t = r.target();
        r.publish("latest", "#!/bin/sh\necho garbage\n", false);
        r.publish("v1.0.0", "#!/bin/sh\necho 'cvenv 1.0.0'\n", false);
        let e = install_release(&r.base(), "latest", "test-triple", &t, false).unwrap_err();
        assert!(
            format!("{:#}", e).contains("not a release version"),
            "{:#}",
            e
        );
        for bad in ["../evil v1.0.0", "v1.0.0?x=1", "v1.0.0/extra", ""] {
            let e = install_release(&r.base(), bad, "test-triple", &t, false).unwrap_err();
            assert!(
                format!("{:#}", e).contains("not a release version"),
                "{}: {:#}",
                bad,
                e
            );
        }
        let e = install_release(&r.base(), "v1.0.0", "test-triple", &t, true).unwrap_err();
        assert!(
            format!("{:#}", e).contains("GitHub releases URL"),
            "{:#}",
            e
        );
        assert_eq!(fs::read_to_string(&t).unwrap(), "old binary");
        assert!(no_leftovers(t.parent().unwrap()));
    }

    #[test]
    fn install_handles_missing_and_uppercase_checksums() {
        if which("curl").is_none() {
            return;
        }
        let r = FakeRelease::new("checksums");
        let t = r.target();
        r.publish("v1.1.0", "#!/bin/sh\necho 'cvenv 1.1.0'\n", false);
        fs::remove_file(
            r.root
                .join("releases/download/v1.1.0/cvenv-test-triple.sha256"),
        )
        .unwrap();
        let e = install_release(&r.base(), "v1.1.0", "test-triple", &t, false).unwrap_err();
        assert!(format!("{:#}", e).contains("checksum"), "{:#}", e);
        assert_eq!(fs::read_to_string(&t).unwrap(), "old binary");

        r.publish("v1.2.0", "#!/bin/sh\necho 'cvenv 1.2.0'\n", false);
        let sum_path = r
            .root
            .join("releases/download/v1.2.0/cvenv-test-triple.sha256");
        let upper = fs::read_to_string(&sum_path).unwrap().to_uppercase();
        fs::write(&sum_path, upper).unwrap();
        let v = install_release(&r.base(), "v1.2.0", "test-triple", &t, false).unwrap();
        assert_eq!(v, "cvenv 1.2.0");
        assert!(no_leftovers(t.parent().unwrap()));
    }

    #[test]
    fn attestation_checks_args_and_auth_hints() {
        use crate::test_support::write_executable;
        let r = FakeRelease::new("gh-stub");
        let bin = r.target();
        let args_log = r.root.join("gh-args.txt");
        let gh_ok = r.root.join("gh-ok");
        write_executable(
            &gh_ok,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 0\n",
                crate::util::qp(&args_log)
            ),
        );
        check_attestation(&gh_ok, &bin, "owner/cvenv").unwrap();
        let got: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(
            got,
            vec![
                "attestation",
                "verify",
                bin.to_str().unwrap(),
                "--repo",
                "owner/cvenv",
                "--signer-workflow",
                "owner/cvenv/.github/workflows/ci.yml",
            ]
        );

        let gh_auth = r.root.join("gh-auth");
        write_executable(
            &gh_auth,
            "#!/bin/sh\necho 'HTTP 401: bad token' >&2\nexit 1\n",
        );
        let err = format!(
            "{:#}",
            check_attestation(&gh_auth, &bin, "o/r").unwrap_err()
        );
        assert!(err.contains("gh auth login"), "{}", err);

        let gh_fail = r.root.join("gh-fail");
        write_executable(&gh_fail, "#!/bin/sh\necho 'digest mismatch' >&2\nexit 1\n");
        let err = format!(
            "{:#}",
            check_attestation(&gh_fail, &bin, "o/r").unwrap_err()
        );
        assert!(
            err.contains("digest mismatch") && !err.contains("gh auth login"),
            "{}",
            err
        );
    }
}
