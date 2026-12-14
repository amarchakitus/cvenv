//! Building an env's image: definition file generation + `apptainer build`.

use crate::config;
use crate::diagnostics::{info, warn};
use crate::env::{
    compute_fingerprint, cuda_requirement, stat_sig, Backend, Env, Kind, Meta, BUILD_CFG_KEYS,
};
use crate::runtime::{
    find_pixi, pixi_version, select_backend, write_layer, write_shims, HOST_ENV_DROP, IMG_ENVS,
    IMG_PIXI, IMG_PIXI_HOME, IMG_ROOT,
};
use crate::util::{
    expand, human_size, now_iso, q, qp, remove_tree, sha256_bytes, split_shell_words, username,
};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Instant;

/// (Bootstrap, From) for an image reference.
pub(crate) fn parse_base_image(r: &str) -> (String, String) {
    for kind in [
        "docker-daemon",
        "docker",
        "oras",
        "library",
        "shub",
        "localimage",
    ] {
        if let Some(rest) = r.strip_prefix(&format!("{}://", kind)) {
            return (kind.to_string(), rest.to_string());
        }
    }
    if r.ends_with(".sif") || expand(r).is_file() {
        return ("localimage".into(), expand(r).to_string_lossy().to_string());
    }
    ("docker".into(), r.to_string())
}

/// Base image of Apptainer builds unless `base-image` is set. Pinned (not `latest`, not the
/// host pixi's version): `%setup` copies the host pixi into the image, so this only provides
/// the OS. Bump it deliberately in releases (check the tag exists for amd64 and arm64).
pub(crate) const DEFAULT_BASE_IMAGE: &str = "docker://ghcr.io/prefix-dev/pixi:0.84.2-noble";

/// PATH while capturing the pixi activation in `%post`; only entries in front of it are kept.
pub(crate) const ACTIVATION_BASE_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Runs (with bash, in a clean environment) inside `%post`: evaluates the pixi activation and
/// writes it as a POSIX sh script (`$OUT/activate.sh`, becomes 91-cvenv.sh) plus the env
/// prefix (`$OUT/prefix`). Values are single-quoted, so multi-line values survive, and PATH
/// is extended, not replaced (the base image's PATH, e.g. /usr/local/cuda/bin, stays).
const CAPTURE_SCRIPT: &str = r#"set -eu
h="$("$_CVENV_PIXI" shell-hook --frozen --manifest-path "$_CVENV_M" -e "$_CVENV_E" --shell bash)" || exit 1
eval "$h"
unset CONDA_OVERRIDE_CUDA
if [ -z "${CONDA_PREFIX:-}" ]; then
    echo 'cvenv: capturing the pixi activation failed' >&2
    exit 1
fi
printf '%s\n' "$CONDA_PREFIX" > "$_CVENV_OUT/prefix"
_cvenv_sq() { local q="'" r="'\\''"; local v="${1//"$q"/"$r"}"; printf "'%s'" "$v"; }
pre=""
IFS=: read -r -a _cvenv_parts <<< "$PATH"
for p in "${_cvenv_parts[@]}"; do
    [ -n "$p" ] || continue
    case ":$_CVENV_BASE_PATH:" in
        *":$p:"*) ;;
        *) pre="${pre:+$pre:}$p" ;;
    esac
done
{
    printf '# cvenv: pixi activation of environment %s (generated at build time)\n' "$_CVENV_E"
    for v in $(compgen -e | LC_ALL=C sort); do
        case "$v" in
            PATH|PWD|OLDPWD|SHLVL|_|HOME|PS1|CONDA_OVERRIDE_CUDA|_CVENV_*) continue ;;
            PIXI_HOME|PIXI_CONFIG_FILE|PIXI_NO_CONFIG) continue ;;
        esac
        printf 'export %s=%s\n' "$v" "$(_cvenv_sq "${!v}")"
    done
    if [ -n "$pre" ]; then
        printf 'export PATH=%s:"$PATH:/opt/cvenv/bin"\n' "$(_cvenv_sq "$pre")"
    else
        printf 'export PATH="$PATH:/opt/cvenv/bin"\n'
    fi
} > "$_CVENV_OUT/activate.sh"
"#;

/// `incremental_from`: start from this existing image of the env (only the pixi
/// install delta is applied; post-commands already ran when it was built).
/// `manifest`: the manifest's path in the container.
fn make_deffile(
    env: &Env,
    manifest: &Path,
    pixi_host: &Path,
    base: &str,
    update: bool,
    incremental_from: Option<&Path>,
) -> String {
    let (bootstrap, from) = match incremental_from {
        Some(img) => ("localimage".to_string(), img.display().to_string()),
        None => parse_base_image(base),
    };
    let post = if incremental_from.is_some() {
        vec![]
    } else {
        env.cfg_str_list("post-commands")
    };
    let proj = manifest.parent().unwrap_or(Path::new("/"));
    let cuda = std::env::var("CONDA_OVERRIDE_CUDA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| cuda_requirement(env));
    let mut l: Vec<String> = vec![
        format!("Bootstrap: {}", bootstrap),
        format!("From: {}", from),
        String::new(),
        "%labels".into(),
        format!("    cvenv.env {}", env.name),
        format!("    cvenv.pixi-env {}", env.pixi_env),
        format!("    cvenv.manifest {}", env.manifest.display()),
        format!("    cvenv.version {}", env!("CARGO_PKG_VERSION")),
        String::new(),
        "%setup".into(),
        "    set -e".into(),
        // Apptainer sets APPTAINER_ROOTFS, SingularityCE only SINGULARITY_ROOTFS; an empty
        // value would make every path below point into the host's /
        "    R=\"${APPTAINER_ROOTFS:-${SINGULARITY_ROOTFS:-}}\"".into(),
        "    [ -n \"$R\" ] || { echo 'cvenv: rootfs variable is not set' >&2; exit 1; }".into(),
        format!("    mkdir -p \"$R\"{}", qp(proj)),
        format!(
            "    mkdir -p \"$R/cvenv-build/cache\" \"$R/cvenv-build/out\" \"$R{}/bin\"",
            IMG_ROOT
        ),
        format!("    cp {} \"$R{}\"", qp(pixi_host), IMG_PIXI),
        format!("    chmod 755 \"$R{}\"", IMG_PIXI),
        String::new(),
        "%post".into(),
        "    set -eu".into(),
        "    export HOME=/root".into(),
        "    export PIXI_CACHE_DIR=/cvenv-build/cache RATTLER_CACHE_DIR=/cvenv-build/cache UV_CACHE_DIR=/cvenv-build/cache/uv".into(),
        "    export PIXI_NO_PROGRESS=true".into(),
    ];
    if let Some(c) = &cuda {
        // pixi checks [system-requirements] against the build machine, which usually has no GPU
        l.push(format!("    export CONDA_OVERRIDE_CUDA={}", q(c)));
    }
    if !post.is_empty() {
        l.push("    # ---- [tool.cvenv] post-commands ----".into());
        l.extend(post.iter().map(|c| format!("    {}", c)));
        l.push("    # ------------------------------------".into());
    }
    l.extend([
        "    mkdir -p /etc/pixi".to_string(),
        format!(
            "    printf 'detached-environments = \"{}\"\\n' > /etc/pixi/config.toml",
            IMG_ENVS
        ),
        // the image's own pixi home and config: a user's ~/.pixi or ~/.config/pixi config
        // (bound in at run time) must not move pixi's envs out of /opt/cvenv/envs
        format!("    mkdir -p {}", IMG_PIXI_HOME),
        format!("    cp /etc/pixi/config.toml {}/config.toml", IMG_PIXI_HOME),
        format!(
            "    export PIXI_HOME={} PIXI_CONFIG_FILE=/etc/pixi/config.toml",
            IMG_PIXI_HOME
        ),
        "    unset PIXI_NO_CONFIG".to_string(),
        format!("    PIXI={}", IMG_PIXI),
        format!("    M={}", qp(manifest)),
        format!("    E={}", q(&env.pixi_env)),
        "    OUT=/cvenv-build/out".to_string(),
        format!("    cd {}", qp(proj)),
    ]);
    if update {
        l.push("    \"$PIXI\" update --manifest-path \"$M\"".into());
    }
    l.extend([
        "    \"$PIXI\" install --manifest-path \"$M\" -e \"$E\"".to_string(),
        "    # Capture the pixi activation (incl. activate.d scripts) as a static env script"
            .to_string(),
        format!("    BASE_PATH={}", ACTIVATION_BASE_PATH),
        "    cat > \"$OUT/capture.sh\" <<'CVENV_CAPTURE_EOF'".to_string(),
    ]);
    // at column 0: the heredoc body and its terminator
    l.push(CAPTURE_SCRIPT.trim_end().to_string());
    l.push("CVENV_CAPTURE_EOF".to_string());
    // a clean environment, every value quoted (paths may contain spaces)
    let mut envi = String::from(
        "env -i HOME=/root PATH=\"$BASE_PATH\" _CVENV_PIXI=\"$PIXI\" _CVENV_M=\"$M\" _CVENV_E=\"$E\" \
         _CVENV_OUT=\"$OUT\" _CVENV_BASE_PATH=\"$BASE_PATH\"",
    );
    if let Some(c) = &cuda {
        envi.push_str(&format!(" CONDA_OVERRIDE_CUDA={}", q(c)));
    }
    l.extend([
        format!("    _run_clean() {{ {} \"$@\"; }}", envi),
        "    _run_clean bash --noprofile --norc \"$OUT/capture.sh\"".to_string(),
        "    PREFIX=\"$(cat \"$OUT/prefix\")\"".to_string(),
        // pixi's task cache goes next to the env (<detached>/<workspace>/): a directory that
        // `cvenv run` binds a writable one over
        format!(
            "    mkdir -p \"$(dirname \"$(dirname \"$PREFIX\")\")/{}\"",
            crate::runtime::TASK_CACHE_DIR
        ),
        format!("    ln -sfn \"$PREFIX\" {}/env", IMG_ROOT),
        "    cp \"$OUT/activate.sh\" /.singularity.d/env/91-cvenv.sh".to_string(),
        "    chmod 644 /.singularity.d/env/91-cvenv.sh".to_string(),
        "    ls -1 \"$PREFIX/bin\" > \"$OUT/bin-list\" 2>/dev/null || true".to_string(),
        "    \"$PIXI\" list --frozen --manifest-path \"$M\" -e \"$E\" > \"$OUT/packages.txt\" 2>&1 || true".to_string(),
        format!("    mkdir -p {}/src", IMG_ROOT),
        format!("    cp \"$M\" {}/src/", IMG_ROOT),
        format!("    if [ -f pixi.lock ]; then cp pixi.lock {}/src/; fi", IMG_ROOT),
        format!("    cp \"$OUT/packages.txt\" {}/src/ 2>/dev/null || true", IMG_ROOT),
        "    rm -rf /root/.cache".to_string(),
        String::new(),
        "%runscript".to_string(),
        "    if [ \"$#\" -eq 0 ]; then exec /bin/bash; fi".to_string(),
        "    exec \"$@\"".to_string(),
        String::new(),
    ]);
    l.join("\n")
}

/// `<build-tmpdir>/cvenv-$USER`: node-local scratch for builds and caches.
pub(crate) fn build_tmp_root() -> Result<PathBuf> {
    scratch_dir(build_tmp_path())
}

/// Where `build_tmp_root` is, without creating it.
pub(crate) fn build_tmp_path() -> PathBuf {
    build_tmp_path_in(&config::load_config())
}

pub(crate) fn build_tmp_path_in(cfg: &config::Snapshot) -> PathBuf {
    config::build_tmpdir(cfg).join(format!("cvenv-{}", username()))
}

/// Create the scratch directory with private permissions.
pub(crate) fn scratch_dir(d: PathBuf) -> Result<PathBuf> {
    if !d.is_dir() {
        if let Err(e) = fs::create_dir_all(&d) {
            return Err(crate::diagnostics::hinted(
                format!("can't create the scratch directory {}: {}", d.display(), e),
                "`cvenv config set build-tmpdir DIR` with a node-local directory you can write \
                 (not shared storage)",
            ));
        }
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700))?;
    }
    Ok(d)
}

/// The bind-path variable for `app` (SingularityCE reads SINGULARITY_BINDPATH; setting both
/// makes Apptainer complain) and its value: binds already set by the site or user, then ours.
fn build_bind_path(app: &Path, binds: &[String]) -> (&'static str, &'static str, String) {
    bind_path_with(app, binds, |k| std::env::var(k).ok())
}

/// `build_bind_path` with the caller's environment lookup (tests).
fn bind_path_with(
    app: &Path,
    binds: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> (&'static str, &'static str, String) {
    let (var, other) = if is_singularity(app) {
        ("SINGULARITY_BINDPATH", "APPTAINER_BINDPATH")
    } else {
        ("APPTAINER_BINDPATH", "SINGULARITY_BINDPATH")
    };
    // a site's binds may be in the other runtime's variable (removed from the build's
    // environment: Apptainer warns when both are set)
    let existing = lookup(var)
        .filter(|v| !v.trim().is_empty())
        .or_else(|| lookup(other).filter(|v| !v.trim().is_empty()));
    let value = existing
        .into_iter()
        .chain(binds.iter().cloned())
        .collect::<Vec<_>>()
        .join(",");
    (var, other, value)
}

/// The `base-image` setting, else `DEFAULT_BASE_IMAGE`.
pub(crate) fn default_base_image() -> String {
    config::value("base-image")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_IMAGE.to_string())
}

/// A hint for a failed `apptainer build`, from its log: SingularityCE (and Apptainer without
/// user namespaces) refuse unprivileged builds unless asked for `--fakeroot`.
fn build_failure_hint(log: &str, args: &[String]) -> Option<&'static str> {
    let needs_fakeroot = log.contains("required to build this source as a non-root user");
    (needs_fakeroot && !args.iter().any(|a| a == "--fakeroot")).then_some(
        "`cvenv config set build-apptainer-args --fakeroot`, or per env \
         `build-apptainer-args = [\"--fakeroot\"]` under `[tool.cvenv]`",
    )
}

/// Extra `apptainer build` arguments: the `build-apptainer-args` setting (shell words), then
/// the env's `[tool.cvenv] build-apptainer-args` list (e.g. `--fakeroot` where unprivileged
/// user namespaces are disabled). Not part of `build_cfg_hash`: they don't change the image.
fn build_apptainer_args(env: &Env) -> Vec<String> {
    let mut v: Vec<String> = config::value("build-apptainer-args")
        .map(|a| split_shell_words(&a))
        .unwrap_or_default();
    v.extend(env.cfg_str_list("build-apptainer-args"));
    v
}

/// Scratch and cache locations for `app` (apptainer or singularity): its TMPDIR and the
/// image cache go to node-local scratch, never to `$HOME/.apptainer/cache` on the quota'd
/// filesystem. Only the variables of `app`'s own prefix are set (the other prefix is removed:
/// Apptainer warns when both are set); an existing CACHEDIR of either prefix is kept.
pub(crate) fn apply_apptainer_scratch_env(
    cmd: &mut Command,
    app: &Path,
    work: &Path,
    tmp_root: &Path,
) -> Result<()> {
    scratch_env_with(cmd, app, work, tmp_root, |k| std::env::var(k).ok())
}

/// `apply_apptainer_scratch_env` with the caller's environment lookup (tests).
fn scratch_env_with(
    cmd: &mut Command,
    app: &Path,
    work: &Path,
    tmp_root: &Path,
    var: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    let (on, off) = if is_singularity(app) {
        ("SINGULARITY_", "APPTAINER_")
    } else {
        ("APPTAINER_", "SINGULARITY_")
    };
    let set = |name: &str| {
        var(name)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };
    let cache = match set(&format!("{}CACHEDIR", on)).or_else(|| set(&format!("{}CACHEDIR", off))) {
        Some(c) => c,
        None => {
            let c = tmp_root.join("apptainer-cache");
            fs::create_dir_all(&c).with_context(|| format!("creating {}", c.display()))?;
            c
        }
    };
    cmd.env_remove(format!("{}TMPDIR", off))
        .env_remove(format!("{}CACHEDIR", off))
        .env(format!("{}TMPDIR", on), work)
        .env(format!("{}CACHEDIR", on), cache)
        .env("TMPDIR", work);
    Ok(())
}

/// `SINGULARITY_*` instead of `APPTAINER_*` variables for `app`? A `singularity` may be
/// Apptainer's (a link to `apptainer`, a hard link or a wrapper) or SingularityCE (maybe
/// behind a site's wrapper): a link to `apptainer` is Apptainer; anything else named
/// `singularity` says what it is in `--version` (asked once per binary: see
/// `runtime_version`).
pub(crate) fn is_singularity(app: &Path) -> bool {
    is_singularity_with(app, runtime_version)
}

/// `is_singularity` with the caller's version lookup (tests).
fn is_singularity_with(app: &Path, version: impl Fn(&Path) -> Option<String>) -> bool {
    let name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    };
    let real = crate::util::realpath(app);
    if name(&real).starts_with("apptainer") {
        return false;
    }
    if !name(app).starts_with("singularity") && !name(&real).starts_with("singularity") {
        return false;
    }
    // "apptainer version 1.3.4" vs "singularity-ce version 4.1.0"; unknown: by its name
    version(app).is_none_or(|v| !v.contains("apptainer"))
}

/// `APP --version`, remembered in `<config dir>/runtimes.json` by the binary's path, size and
/// modification time (shims run often: no probe each time), and asked with a time limit.
fn runtime_version(app: &Path) -> Option<String> {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq)]
    struct Seen {
        stamp: (u64, i64),
        version: String,
    }
    use std::os::unix::fs::MetadataExt;
    let real = crate::util::realpath(app);
    let stamp = fs::metadata(&real).ok().map(|m| (m.size(), m.mtime()))?;
    let key = app.display().to_string();
    let file = config::config_dir().join("runtimes.json");
    let mut seen: BTreeMap<String, Seen> = crate::util::read_json(&file).unwrap_or_default();
    if let Some(s) = seen.get(&key).filter(|s| s.stamp == stamp) {
        return Some(s.version.clone());
    }
    let out = crate::util::output_within(
        Command::new(app).arg("--version"),
        std::time::Duration::from_secs(5),
    )?;
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    seen.insert(
        key,
        Seen {
            stamp,
            version: version.clone(),
        },
    );
    let _ = crate::util::write_json(&file, &seen); // best effort
    Some(version)
}

/// Hash of what the image's base layer depends on (base image + build-relevant settings).
fn build_cfg_hash(env: &Env, base: &str) -> String {
    let cfg = env.cfg();
    let mut m = BTreeMap::new();
    for k in BUILD_CFG_KEYS {
        if let Some(v) = cfg.get(*k) {
            m.insert(k.to_string(), v.to_string());
        }
    }
    m.insert("__base__".into(), base.to_string());
    // pixi names its env directory after the workspace: a rename can't be applied in place
    if let Some(w) = env.workspace_name() {
        m.insert("__workspace__".into(), w);
    }
    sha256_bytes(serde_json::to_string(&m).unwrap_or_default().as_bytes())
}

/// Why an incremental build is not possible (None = it is).
fn incremental_blocker(env: &Env, base_hash: &str) -> Option<String> {
    let meta = match env.meta() {
        Some(m) => m,
        None if !env.built() => return Some("there is no previous image".into()),
        None => return Some("the previous image has no build metadata".into()),
    };
    if meta.backend != Backend::Apptainer {
        return Some("the previous image was built with the squashfuse backend".into());
    }
    if !env.built() {
        return Some("there is no previous image".into());
    }
    if meta.build_cfg.as_deref() != Some(base_hash) {
        return Some(
            "the base image or post-commands changed (or the image predates incremental support)"
                .into(),
        );
    }
    if !crate::util::same_path(&meta.manifest, &env.manifest) {
        return Some("the env was moved since the last build".into());
    }
    if meta.pixi_env != env.pixi_env {
        return Some("the pixi environment changed".into());
    }
    None
}

/// Run `cmd`, copying its stdout+stderr to `log` and to our stderr.
pub(crate) fn run_logged(cmd: &mut Command, log: &mut fs::File) -> Result<ExitStatus> {
    let (reader, writer) = std::io::pipe()?;
    cmd.stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let prog = cmd.get_program().to_string_lossy().to_string();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not run {}", prog))?;
    // close our copies of the pipe's write end (they live in `cmd`)
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let mut stderr = std::io::stderr();
    for line in BufReader::new(reader).split(b'\n') {
        let mut line = line?;
        line.push(b'\n');
        let _ = log.write_all(&line);
        let _ = stderr.write_all(&line);
    }
    Ok(child.wait()?)
}

/// A workspace's own `.pixi/config.toml` outranks every config cvenv can set: if it sets
/// `detached-environments`, pixi would install the env outside the image (or mount point).
fn check_workspace_pixi_config(env: &Env) -> Result<()> {
    let p = env.manifest_dir().join(".pixi").join("config.toml");
    let Ok(text) = fs::read_to_string(&p) else {
        return Ok(());
    };
    // any value: even `false` overrides cvenv's setting (pixi then installs into
    // <workspace>/.pixi/envs)
    let sets_it = toml::from_str::<toml::Table>(&text)
        .map(|t| t.contains_key("detached-environments"))
        .unwrap_or(false);
    if sets_it {
        crate::bail_hint!(
            "remove `detached-environments` from it, or move the setting to ~/.pixi/config.toml \
             (which keeps your own pixi envs where you want them; cvenv ignores it inside builds)",
            "{} sets `detached-environments`, which would make pixi install the env outside cvenv's image",
            p.display()
        );
    }
    Ok(())
}

/// Only the owner rebuilds an env: a build points its shims at the builder's cvenv binary
/// and (squashfuse) mounts it under the builder's mount root.
fn require_owner(env: &Env) -> Result<()> {
    if env.unregistered {
        crate::bail_hint!(
            "ask its owner to rebuild it, or register it first if it is yours",
            "env '{}' is not in your registry",
            env.name
        );
    }
    if !env.is_owner() {
        crate::bail_hint!(
            "ask its owner to rebuild it, or make your own copy: `cvenv init NAME --manifest PATH`",
            "env '{}' belongs to another user; only its owner can rebuild it",
            env.name
        );
    }
    Ok(())
}

/// Builds with less free scratch space than this get a warning.
const LOW_SCRATCH_SPACE: u64 = 5 << 30;

/// How a build ran out of disk: a full filesystem or a quota.
#[derive(Debug, PartialEq)]
enum DiskFull {
    NoSpace,
    Quota,
}

/// Whether a failed build ran out of disk space or quota: its error says so, or the log it
/// wrote.
fn disk_full(e: &anyhow::Error, log: Option<&str>) -> Option<DiskFull> {
    let says = |text: &str, errno: i32, words: &str| {
        e.chain().any(|c| {
            c.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.raw_os_error() == Some(errno))
                || c.to_string().contains(words)
        }) || text.contains(words)
    };
    let log = log.unwrap_or("");
    if says(log, libc::ENOSPC, "No space left on device") {
        Some(DiskFull::NoSpace)
    } else if says(log, libc::EDQUOT, "Disk quota exceeded") {
        Some(DiskFull::Quota)
    } else {
        None
    }
}

/// `path`'s text if it was written since `since`, give or take a minute (a build's own log, not
/// an older one's; the log may be on a file server whose clock differs from this node's).
fn written_since(path: &Path, since: std::time::SystemTime) -> Option<String> {
    let since = since - std::time::Duration::from_secs(60);
    let modified = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    (modified >= since).then(|| fs::read_to_string(path).ok())?
}

/// Warn (once per process: a rebuild also builds the companions) if the scratch directory is
/// short of space.
fn warn_if_low_scratch_space() {
    static CHECKED: std::sync::Once = std::sync::Once::new();
    CHECKED.call_once(|| {
        let Ok(tmp) = build_tmp_root() else { return };
        if let Some(free) = crate::util::free_space(&tmp).filter(|f| *f < LOW_SCRATCH_SPACE) {
            crate::diagnostics::warn_hint(
                &format!(
                    "only {} free in {}, where the build puts its files",
                    human_size(free),
                    crate::util::tilde(&tmp)
                ),
                "a large env may not fit: `cvenv config set build-tmpdir DIR` builds in another \
                 node-local directory",
            );
        }
    });
}

/// Build `env`'s image (or refresh a wrap); a failure that ran out of disk space or quota says
/// where to look.
pub(crate) fn build_env(env: &Env, opts: &BuildOpts) -> Result<()> {
    let started = std::time::SystemTime::now();
    // what it installs counts as used, for the pruning of the package cache: before the build
    // (the lock as it was) and after it (as it is now), whether or not it succeeds
    let mark = || {
        if env.kind == Kind::Pixi && !opts.no_cache {
            crate::cache::mark_used(&crate::cache::dir(), env);
        }
    };
    mark();
    let built = build_env_here(env, opts);
    mark();
    built.map_err(|e| {
        if e.downcast_ref::<crate::diagnostics::Hinted>().is_some() {
            return e;
        }
        let log = written_since(&env.art().join("build.log"), started);
        let tmp = build_tmp_root().map_or("build-tmpdir".into(), |t| qp(&t));
        let hint = match disk_full(&e, log.as_deref()) {
            None => return e,
            Some(DiskFull::NoSpace) => format!(
                "a disk filled up: `df -h {} {}` shows which; `cvenv config set build-tmpdir DIR` \
                 builds in another node-local directory",
                tmp,
                qp(&env.path)
            ),
            Some(DiskFull::Quota) => format!(
                "you are over a disk quota, where the env lives ({}) or in {} (your site's \
                 quota command shows which); `cvenv move` moves the env elsewhere",
                qp(&env.path),
                tmp
            ),
        };
        crate::diagnostics::hinted(format!("{:#}", e), hint)
    })
}

fn build_env_here(env: &Env, opts: &BuildOpts) -> Result<()> {
    require_owner(env)?;
    Env::read_descriptor(&env.path)?;
    if env.kind != Kind::Wrap {
        warn_if_low_scratch_space();
    }
    match env.kind {
        Kind::Wrap => return crate::wrap::refresh_wrap(env),
        Kind::WrapInstall => return crate::wrap::refresh_install(env, opts.backend),
        Kind::Pixi => {}
    }
    match select_backend(Some(env), opts.backend, Kind::Pixi)? {
        Backend::Squashfuse => crate::squash::build(env, opts),
        Backend::Apptainer => build_apptainer(env, opts),
    }
}

/// Both locks must outlive the build, including metadata and shim publication.
pub(crate) struct BuildWorkspace {
    root: PathBuf,
    pub work: PathBuf,
    pub output: PathBuf,
    pub cache: PathBuf,
    _cache_lock: Option<crate::util::FileLock>,
    _build_lock: crate::util::FileLock,
}

impl BuildWorkspace {
    pub(crate) fn prepare(env: &Env, opts: &BuildOpts, output_dir: &str) -> Result<Self> {
        if !env.manifest.is_file() {
            bail!("manifest not found: {}", env.manifest.display());
        }
        check_workspace_pixi_config(env)?;
        env.ensure_art()?;
        let _build_lock = env.lock_build_with_hint(" (another build is running?)")?;

        let root = build_tmp_root()?;
        let work = root.join(format!("build-{}-{}", env.name, std::process::id()));
        remove_tree(&work);
        let output = work.join(output_dir);
        fs::create_dir_all(&output)?;
        let (cache, _cache_lock) = crate::cache::prepare(&work, opts.no_cache)?;
        Ok(Self {
            root,
            work,
            output,
            cache,
            _cache_lock,
            _build_lock,
        })
    }
}

fn build_apptainer(env: &Env, opts: &BuildOpts) -> Result<()> {
    let app = Backend::Apptainer.require_tool()?;
    let pixi_host = find_pixi()?;
    let previous = env.meta();
    let ws = BuildWorkspace::prepare(env, opts, "out")?;
    let base = env
        .cfg()
        .get("base-image")
        .map(crate::env::toml_to_string)
        .unwrap_or_else(default_base_image);
    let base_hash = build_cfg_hash(env, &base);
    // copy of the current image to build from (the build replaces image.sif at the end)
    let mut from_image: Option<PathBuf> = None;
    if opts.incremental {
        match incremental_blocker(env, &base_hash) {
            None => from_image = Some(env.image()),
            Some(why) => info(&format!(
                "incremental build not possible ({}); doing a full build",
                why
            )),
        }
    }
    // the manifest by its real path (SingularityCE can't bind through symlinks); an
    // incremental build keeps the path of the image it starts from (pixi finds its env by it)
    let in_container = if from_image.is_some() {
        env.container_manifest()
    } else {
        env.real_manifest()
    };
    let def = make_deffile(
        env,
        &in_container,
        &pixi_host,
        &base,
        opts.update,
        from_image.as_deref(),
    );

    // not env.image(): while switching from squashfuse that still names the .sqfs image
    let target_image = env.art().join(crate::env::IMAGE_NAME);
    info(&format!(
        "building env '{}' (pixi env '{}'){}",
        env.name,
        env.pixi_env,
        if from_image.is_some() {
            " incrementally from the current image"
        } else {
            ""
        }
    ));
    info(&format!("  manifest   : {}", env.manifest.display()));
    info(&format!("  base image : {}", base));
    info(&format!("  build dir  : {}", ws.work.display()));
    info(&format!("  image      : {}", target_image.display()));
    let t0 = Instant::now();

    let compression =
        run_apptainer_build(env, &app, &ws, &in_container, &def, &target_image, opts)?;
    let (bins, prefix) = collect_apptainer_output(env, &ws.output)?;
    let image_size = fs::metadata(&target_image)?.len();
    let fresh = Env::new(&env.name, &env.record()); // re-read the manifest: the build may have touched it
    let exec_paths: BTreeMap<String, String> = match &prefix {
        Some(p) => bins
            .iter()
            .map(|b| (b.clone(), format!("{}/bin/{}", p, b)))
            .collect(),
        None => BTreeMap::new(),
    };
    let meta = Meta {
        kind: Kind::Pixi,
        task_cache: prefix.is_some(),
        prefix,
        exec_paths,
        build_cfg: Some(base_hash),
        name: env.name.clone(),
        pixi_env: env.pixi_env.clone(),
        manifest: env.manifest.clone(),
        built_at: now_iso(),
        build_seconds: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        base_image: base,
        pixi_version: pixi_version(&pixi_host),
        apptainer: app.to_string_lossy().to_string(),
        cvenv_version: env!("CARGO_PKG_VERSION").into(),
        image_size,
        fingerprint: compute_fingerprint(&fresh)?,
        stat: stat_sig(&fresh),
        bins,
        container_manifest: Some(in_container),
        compression: compression.map(|c| c.name().into()),
        ..Default::default()
    };
    env.save_meta(&meta)?;
    write_layer(env, &meta.exec_paths)?;
    env.write_env_file()?;
    let n = write_shims(env, &meta.bins)?;
    // switched from the squashfuse backend: drop its images, retire its mount point
    crate::squash::remove_artifacts(env, None);
    crate::squash::retire_image(previous.as_ref());
    crate::share::reapply(env);
    if !opts.keep_build_dir {
        remove_tree(&ws.work);
    }
    info(&format!(
        "built '{}' in {:.0}s: {} ({}, {} commands shimmed)",
        env.name,
        t0.elapsed().as_secs_f64(),
        target_image.display(),
        human_size(image_size),
        n
    ));
    Ok(())
}

fn run_apptainer_build(
    env: &Env,
    app: &Path,
    ws: &BuildWorkspace,
    manifest: &Path,
    def: &str,
    target_image: &Path,
    opts: &BuildOpts,
) -> Result<Option<crate::compression::Compression>> {
    let deffile = ws.work.join("cvenv.def");
    fs::write(&deffile, def)?;
    let partial = PathBuf::from(format!("{}.partial", target_image.display()));
    let log_path = env.art().join("build.log");
    let mut args: Vec<String> = vec!["build".into(), "--force".into()];
    let user_args = build_apptainer_args(env);
    let compression = crate::compression::for_apptainer(app, &user_args);
    args.extend(user_args);
    if let Some(c) = compression.pass {
        args.push("--mksquashfs-args".into());
        args.push(c.mksquashfs_args().join(" "));
    }
    args.push(partial.to_string_lossy().to_string());
    args.push(deffile.to_string_lossy().to_string());
    // Binds for %post go through APPTAINER_BINDPATH, not `build --bind`: Apptainer passes
    // `build --bind` paths to the nested %post exec both as -B and as APPTAINER_BINDPATH,
    // so each would be mounted twice ("destination is already in the mount point list").
    let (bind_var, other_bind_var, bind_path) = build_bind_path(
        app,
        &[
            manifest
                .parent()
                .unwrap_or(Path::new("/"))
                .to_string_lossy()
                .to_string(),
            format!("{}:/cvenv-build/cache", ws.cache.display()),
            format!("{}:/cvenv-build/out", ws.output.display()),
        ],
    );

    let mut log =
        fs::File::create(&log_path).with_context(|| format!("creating {}", log_path.display()))?;
    writeln!(
        log,
        "# {}\n# {}={} {} {}\n\n{}\n# ---- build output ----",
        now_iso(),
        bind_var,
        bind_path,
        app.display(),
        args.join(" "),
        def
    )?;

    let mut cmd = Command::new(app);
    cmd.args(&args)
        .current_dir(&ws.work)
        .env_remove(other_bind_var)
        .env(bind_var, &bind_path);
    // Apptainer unpacks the base image and runs the build in its TMPDIR: keep those (many)
    // files, and the image cache, on node-local disk, never on the quota'd filesystem
    apply_apptainer_scratch_env(&mut cmd, app, &ws.work, &ws.root)?;
    for k in HOST_ENV_DROP {
        cmd.env_remove(k);
    }
    let status = run_logged(&mut cmd, &mut log)?;
    if !status.success() {
        let _ = fs::remove_file(&partial);
        if !opts.keep_build_dir {
            remove_tree(&ws.work);
        }
        let msg = format!(
            "build failed ({}); the previous image (if any) is untouched. Log: {}",
            status,
            log_path.display()
        );
        let log_text = fs::read_to_string(&log_path).unwrap_or_default();
        if let Some(h) = build_failure_hint(&log_text, &args) {
            return Err(crate::diagnostics::hinted(msg, h));
        }
        bail!(msg);
    }

    // Atomic swap: running jobs keep using the old (now unlinked) image.
    fs::rename(&partial, target_image)?;
    Ok(compression.image)
}

fn collect_apptainer_output(env: &Env, out: &Path) -> Result<(Vec<String>, Option<String>)> {
    let bins: Vec<String> = match fs::read_to_string(out.join("bin-list")) {
        Ok(s) => s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        Err(_) => {
            warn("could not read the list of executables from the build");
            vec![]
        }
    };
    for f in ["packages.txt", "activate.sh"] {
        let src = out.join(f);
        if src.is_file() {
            fs::copy(&src, env.art().join(f))?;
        }
    }

    let prefix = fs::read_to_string(out.join("prefix"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok((bins, prefix))
}

/// Slurm job states after which the job no longer runs (`squeue -o %T`).
const SLURM_TERMINAL: &[&str] = &[
    "COMPLETED",
    "FAILED",
    "CANCELLED",
    "TIMEOUT",
    "OUT_OF_MEMORY",
    "NODE_FAIL",
    "PREEMPTED",
    "BOOT_FAIL",
    "DEADLINE",
    "REVOKED",
];

#[derive(Debug, PartialEq, Eq)]
enum SlurmJob {
    /// queued, running or otherwise not finished (state as squeue prints it)
    Active(String),
    /// finished, or purged from squeue: forget the job id
    Done,
    /// squeue failed for another reason (e.g. the controller is unreachable): assume active
    Unknown,
}

/// Classify `squeue -h -j JOB -o %T` output.
fn classify_squeue(success: bool, stdout: &str, stderr: &str) -> SlurmJob {
    if !success {
        return if stderr.contains("Invalid job id") {
            SlurmJob::Done
        } else {
            SlurmJob::Unknown
        };
    }
    let state = stdout.lines().next().unwrap_or("").trim();
    // "CANCELLED by 1234"
    let word = state.split_whitespace().next().unwrap_or("");
    if word.is_empty() || SLURM_TERMINAL.contains(&word) {
        SlurmJob::Done
    } else {
        SlurmJob::Active(state.to_string())
    }
}

/// State of a submitted Slurm build ("PENDING", "RUNNING", ...) if it is still queued/running.
/// Forgets the job (removes `.cvenv/slurm-job`) once Slurm reports it finished or gone.
pub(crate) fn slurm_build_state(env: &Env) -> Option<(String, String)> {
    let job_file = env.art().join("slurm-job");
    let job = fs::read_to_string(&job_file).ok()?.trim().to_string();
    if job.is_empty() {
        return None;
    }
    let out = Command::new(crate::util::which("squeue")?)
        .args(["-h", "-j", &job, "-o", "%T"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    match classify_squeue(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    ) {
        SlurmJob::Active(state) => Some((job, state)),
        SlurmJob::Unknown => Some((job, "UNKNOWN (squeue failed)".into())),
        SlurmJob::Done => {
            let _ = fs::remove_file(&job_file); // best effort (shared envs: not ours to remove)
            None
        }
    }
}

/// True while a build runs: a local build holding the lock, or a queued/running Slurm job
/// (flock is not reliable across nodes on parallel filesystems, so jobs are tracked by id).
pub(crate) fn is_building(env: &Env) -> bool {
    slurm_build_state(env).is_some() || build_lock_held(env)
}

/// True while a local build holds the env's build lock (no `squeue`).
pub(crate) fn build_lock_held(env: &Env) -> bool {
    let p = env.build_lock_path();
    if !p.exists() {
        return false;
    }
    // read-only: others with a read-only share can't open it for writing (flock doesn't care)
    match fs::File::open(&p) {
        Ok(f) => {
            use std::os::unix::io::AsRawFd;
            // shared: two probes don't conflict (a build's lock_file retries briefly)
            let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
            if rc == 0 {
                unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
                false
            } else {
                std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
            }
        }
        Err(_) => false,
    }
}

/// What a build does (a build job passes these on to `cvenv rebuild --local`).
#[derive(clap::Args, Default)]
pub(crate) struct BuildOpts {
    /// Re-solve dependencies (`pixi update`) before installing
    #[arg(long)]
    pub update: bool,
    /// Use a fresh, temporary package cache (implies --companions)
    #[arg(long)]
    pub no_cache: bool,
    /// Also rebuild the images of the other pixi environments the env's tasks use, even if
    /// they are up to date
    #[arg(long)]
    pub companions: bool,
    /// Start from the current image and only install what changed (falls back to a
    /// full build when that's not possible)
    #[arg(long)]
    pub incremental: bool,
    /// apptainer or squashfuse (default: the `backend` setting, else the env's current
    /// backend, else auto-detection)
    #[arg(long, value_parser = crate::parse_backend)]
    pub backend: Option<Backend>,
    #[arg(long, hide = true)]
    pub keep_build_dir: bool,
}

impl BuildOpts {
    /// These options as `cvenv rebuild` arguments.
    pub(crate) fn to_args(&self) -> Vec<String> {
        // (destructured: a new option must be passed on here, or build jobs would drop it)
        let BuildOpts {
            update,
            no_cache,
            companions,
            incremental,
            backend,
            keep_build_dir,
        } = self;
        let mut args: Vec<String> = [
            (update, "--update"),
            (no_cache, "--no-cache"),
            (companions, "--companions"),
            (incremental, "--incremental"),
            (keep_build_dir, "--keep-build-dir"),
        ]
        .into_iter()
        .filter(|(on, _)| **on)
        .map(|(_, flag)| flag.to_string())
        .collect();
        if let Some(b) = backend {
            args.extend(["--backend".to_string(), b.label().to_string()]);
        }
        args
    }
}

/// `cvenv rebuild`'s options: what to build, and where.
#[derive(clap::Args, Default)]
pub(crate) struct RebuildOpts {
    #[command(flatten)]
    pub build: BuildOpts,
    /// Build in a Slurm batch job (default when `rebuild-mode = slurm`)
    #[arg(long, conflicts_with = "local")]
    pub slurm: bool,
    /// Build right here, even if `rebuild-mode = slurm`
    #[arg(long)]
    pub local: bool,
    /// Extra sbatch arguments (added after the `slurm-args` config)
    #[arg(long, value_name = "ARGS", allow_hyphen_values = true)]
    pub slurm_args: Option<String>,
    /// With --slurm: wait for the job to finish (sbatch --wait)
    #[arg(long)]
    pub wait: bool,
}

/// `cvenv rebuild`: here, or in a Slurm job (`--slurm`, or `rebuild-mode = slurm` outside a
/// job).
pub(crate) fn rebuild(env: &Env, o: &RebuildOpts) -> Result<()> {
    let mode = config::value("rebuild-mode");
    let mode_slurm = mode
        .as_deref()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("slurm"));
    // inside a Slurm job (e.g. the submitted build itself) always build locally
    let in_job = std::env::var_os("SLURM_JOB_ID").is_some();
    if o.slurm || (mode_slurm && !o.local && !in_job) {
        return submit_slurm(env, o);
    }
    // a tip until the user has chosen where builds run
    if !in_job && !o.local && mode.is_none() && crate::util::which("sbatch").is_some() {
        info("building on this node (`--slurm` builds in a job; set the default with `cvenv config set rebuild-mode`)");
    }
    rebuild_here(env, &o.build)
}

/// Build `env` on this node, with the images of the other pixi environments its tasks run in.
pub(crate) fn rebuild_here(env: &Env, o: &BuildOpts) -> Result<()> {
    build_env(env, o)?;
    crate::companion::build_required(env, o)?;
    crate::companion::remove_unused(env);
    if !o.no_cache {
        crate::cache::prune_after_build();
    }
    Ok(())
}

/// The resources a build job asks for before `slurm-args` and `--slurm-args`, which can
/// override them. `installation.sh` repeats them for its check of `slurm-args`.
const SLURM_DEFAULT_ARGS: &[&str] = &["--cpus-per-task=8", "--mem=32G", "--time=02:00:00"];

/// Warn if Slurm would reject a build job with `slurm_args` (`sbatch --test-only`, which
/// submits nothing). Silent without sbatch.
pub(crate) fn check_slurm_args(slurm_args: &str) {
    let Some(sbatch) = crate::util::which("sbatch") else {
        return;
    };
    let out = crate::util::output_within(
        Command::new(sbatch)
            .arg("--test-only")
            .args(SLURM_DEFAULT_ARGS)
            .args(split_shell_words(slurm_args))
            .arg("--wrap=true"),
        std::time::Duration::from_secs(30),
    );
    let Some(out) = out else {
        warn("sbatch --test-only did not answer within 30s: slurm-args were not checked");
        return;
    };
    let msg = sbatch_message(&out.stderr);
    if out.status.success() {
        let detail = if msg.is_empty() {
            String::new()
        } else {
            format!(" ({})", msg)
        };
        info(&format!("sbatch --test-only accepts slurm-args{}", detail));
    } else {
        crate::diagnostics::warn_hint(
            &format!(
                "sbatch --test-only rejects a build job with these slurm-args: {}",
                if msg.is_empty() {
                    format!("sbatch {}", out.status)
                } else {
                    msg
                }
            ),
            &format!(
                "cvenv asks for {} first and slurm-args can override that (e.g. --mem=16G); \
                 change them with `cvenv config set slurm-args ARGS`",
                SLURM_DEFAULT_ARGS.join(" ")
            ),
        );
    }
}

/// sbatch's messages on one line, without its `sbatch: [error: ]` prefixes.
fn sbatch_message(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(|l| l.trim())
        .map(|l| l.strip_prefix("sbatch:").unwrap_or(l).trim_start())
        .map(|l| l.strip_prefix("error:").unwrap_or(l).trim_start())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Submit `cvenv rebuild --local` for `env` as a Slurm batch job, with the options `o` that
/// apply to the build itself.
fn submit_slurm(env: &Env, o: &RebuildOpts) -> Result<()> {
    let wait = o.wait;
    let sbatch = crate::util::which("sbatch")
        .ok_or_else(|| anyhow::anyhow!("sbatch not found: Slurm builds need a Slurm cluster"))?;
    if let Some((job, state)) = slurm_build_state(env) {
        bail!(
            "env '{}' is already being built by Slurm job {} ({})",
            env.name,
            job,
            state
        );
    }
    if is_building(env) {
        bail!("env '{}' is already being built", env.name);
    }
    require_owner(env)?;
    // fail now, not in the job
    if env.is_pixi() {
        check_workspace_pixi_config(env)?;
    }
    env.ensure_art()?;
    let exe = crate::config::exe_path();
    let mut cmd_line = format!("{} rebuild --local --env {}", qp(&exe), q(&env.name));
    for a in o.build.to_args() {
        cmd_line.push(' ');
        cmd_line.push_str(&q(&a));
    }
    // the job only checks that its own node reads the image: this one must too
    let backend = crate::runtime::planned_backend(env, o.build.backend);
    let compression = crate::compression::for_slurm_job(backend, &build_apptainer_args(env));
    let export = match compression {
        Some((c, why)) => {
            info(&format!("{}: the job builds a {} image", why, c.name()));
            format!("export CVENV_COMPRESSION={}\n", c.name())
        }
        None => String::new(),
    };
    let script = env.art().join("build-job.sh");
    // sbatch expands %j, %u, ... in --output: escape any '%' in the path itself
    let log = format!(
        "{}/build-%j.log",
        env.art().display().to_string().replace('%', "%%")
    );
    let body = format!(
        "#!/bin/bash\n\
         #SBATCH --job-name=cvenv-build-{name}\n\
         # generated by `cvenv rebuild --slurm`\n\
         echo \"cvenv: building '{name}' on $(hostname) (job $SLURM_JOB_ID)\"\n\
         {export}exec {cmd}\n",
        name = env.name,
        export = export,
        cmd = cmd_line
    );
    crate::util::write_atomic(&script, body.as_bytes(), Some(0o755))?;

    // defaults < `slurm-args` config < --slurm-args
    let mut args: Vec<String> = vec![
        "--parsable".into(),
        // an argument, not an #SBATCH line: no quoting issues with spaces in the path
        format!("--output={}", log),
    ];
    args.extend(SLURM_DEFAULT_ARGS.iter().map(|a| a.to_string()));
    if let Some(a) = crate::config::value("slurm-args") {
        args.extend(split_shell_words(&a));
    }
    if let Some(a) = o.slurm_args.as_deref() {
        args.extend(split_shell_words(a));
    }
    if wait {
        args.push("--wait".into());
    }
    args.push(script.to_string_lossy().to_string());

    info(&format!(
        "submitting build of '{}': sbatch {}",
        env.name,
        args.join(" ")
    ));
    let mut child = Command::new(&sbatch)
        .args(&args)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", sbatch.display()))?;
    // with --parsable the job id is the first line; print it before --wait blocks
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first)?;
    let job = first.trim().split(';').next().unwrap_or("").to_string();
    if !job.is_empty() {
        let _ = fs::write(env.art().join("slurm-job"), format!("{}\n", job));
        let logfile = env.art().join(format!("build-{}.log", job));
        info(&format!(
            "job {} submitted; log: {}",
            job,
            logfile.display()
        ));
        if wait {
            info("waiting for the job to finish (Ctrl-C stops waiting; the job keeps running)");
        } else {
            info(&format!(
                "follow it with: tail -f {}   (`cvenv envs` shows 'building' meanwhile)",
                logfile.display()
            ));
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!(
            "sbatch failed ({}){}",
            status,
            if job.is_empty() {
                ""
            } else {
                "; see the job log"
            }
        );
    }
    if wait {
        info(&format!("build job {} finished", job));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn build_options_pass_on_to_jobs() {
        assert!(BuildOpts::default().to_args().is_empty());
        let o = BuildOpts {
            update: true,
            no_cache: true,
            companions: true,
            incremental: true,
            backend: Some(Backend::Squashfuse),
            keep_build_dir: true,
        };
        assert_eq!(
            o.to_args(),
            [
                "--update",
                "--no-cache",
                "--companions",
                "--incremental",
                "--keep-build-dir",
                "--backend",
                "squashfuse"
            ]
        );
    }

    #[test]
    fn scratch_dir_failure_points_at_build_tmpdir() {
        let d = TempDir::new("scratch");
        let file = d.join("not-a-dir");
        fs::write(&file, "").unwrap();
        let e = scratch_dir(file.join("scratch")).unwrap_err();
        let h = e.downcast_ref::<crate::diagnostics::Hinted>().unwrap();
        assert!(
            h.msg.starts_with("can't create the scratch directory"),
            "{}",
            h.msg
        );
        assert!(h.hint.contains("build-tmpdir"));
        assert!(scratch_dir(d.join("scratch")).unwrap().is_dir());
    }

    #[test]
    fn running_out_of_space_or_quota_is_recognized() {
        let io = |errno| {
            anyhow::Error::new(std::io::Error::from_raw_os_error(errno))
                .context("writing the image")
        };
        assert_eq!(disk_full(&io(libc::ENOSPC), None), Some(DiskFull::NoSpace));
        assert_eq!(disk_full(&io(libc::EDQUOT), None), Some(DiskFull::Quota));
        let other = anyhow::anyhow!("`pixi install` failed");
        assert_eq!(disk_full(&other, None), None);
        assert_eq!(
            disk_full(
                &other,
                Some("FATAL: write /tmp/x: No space left on device\n")
            ),
            Some(DiskFull::NoSpace)
        );
        assert_eq!(
            disk_full(&other, Some("error: Disk quota exceeded (os error 122)\n")),
            Some(DiskFull::Quota)
        );
        assert_eq!(disk_full(&other, Some("FATAL: something else\n")), None);

        let d = TempDir::new("logage");
        let log = d.join("build.log");
        fs::write(&log, "No space left on device").unwrap();
        assert!(written_since(&log, std::time::UNIX_EPOCH).is_some());
        // a file server's clock a little behind this node's
        let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(20);
        assert!(written_since(&log, soon).is_some());
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        assert!(written_since(&log, later).is_none());
        assert!(written_since(&d.join("missing"), std::time::UNIX_EPOCH).is_none());
    }

    #[test]
    fn deffile_quotes_paths_and_extends_path() {
        let root = TempDir::new("def");
        let dir = root.join("My Project");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("pixi.toml"), "[workspace]\nname = \"p\"\n").unwrap();
        let env = Env::new(
            "p",
            &crate::env::Record {
                path: dir.clone(),
                manifest: dir.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let def = make_deffile(
            &env,
            &env.manifest,
            Path::new("/opt/pixi bin/pixi"),
            DEFAULT_BASE_IMAGE,
            false,
            None,
        );
        // every path is quoted; no unquoted variable holds the env -i command line
        assert!(def.contains(&format!("    M={}", qp(&dir.join("pixi.toml")))));
        assert!(def.contains("cp '/opt/pixi bin/pixi'"));
        assert!(!def.contains("$_ENVI"));
        assert!(def.contains("_CVENV_M=\"$M\""));
        // the prefix comes from the activation, not a directory listing
        assert!(!def.contains("ls -d"));
        assert!(def.contains("printf '%s\\n' \"$CONDA_PREFIX\""));
        // PATH is extended at runtime, never replaced by the build-time value
        assert!(def.contains("export PATH=%s:\"$PATH:/opt/cvenv/bin\""));
        // SingularityCE only sets SINGULARITY_ROOTFS
        assert!(def.contains("${APPTAINER_ROOTFS:-${SINGULARITY_ROOTFS:-}}"));
        assert!(!def.contains("\"${APPTAINER_ROOTFS}"));
        // the heredoc terminator is at column 0
        assert!(def.lines().any(|l| l == "CVENV_CAPTURE_EOF"));
    }

    #[test]
    fn scratch_env_uses_one_prefix() {
        let tmp = TempDir::new("scratch");
        let work = tmp.join("work");
        let envs = |app: &str| -> BTreeMap<String, Option<String>> {
            let mut c = Command::new("true");
            // nothing set by the user (no process-wide remove_var: tests run in parallel)
            scratch_env_with(&mut c, Path::new(app), &work, &tmp, |_| None).unwrap();
            c.get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().to_string(),
                        v.map(|v| v.to_string_lossy().to_string()),
                    )
                })
                .collect()
        };
        let cache = tmp.join("apptainer-cache").display().to_string();
        let a = envs("/usr/bin/apptainer");
        assert_eq!(a["APPTAINER_CACHEDIR"].as_deref(), Some(cache.as_str()));
        assert_eq!(
            a["APPTAINER_TMPDIR"].as_deref(),
            Some(work.to_str().unwrap())
        );
        assert_eq!(a["SINGULARITY_TMPDIR"], None); // removed
        let s = envs("/opt/bin/singularity");
        assert_eq!(s["SINGULARITY_CACHEDIR"].as_deref(), Some(cache.as_str()));
        assert_eq!(s["APPTAINER_CACHEDIR"], None);
    }

    #[test]
    fn build_lock_seen_without_write_access() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("blk");
        fs::create_dir_all(d.join(crate::env::ART_DIR)).unwrap();
        let env = Env::new(
            "p",
            &crate::env::Record {
                path: d.path().to_path_buf(),
                manifest: d.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let lock = env.build_lock_path();
        let held = crate::util::lock_file(&lock, false, "test").unwrap();
        // as a reader of a read-only share sees it
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(build_lock_held(&env));
        drop(held);
        assert!(!build_lock_held(&env));
    }

    #[test]
    fn workspace_detached_environments_is_refused() {
        let d = TempDir::new("wscfg");
        fs::create_dir_all(d.join(".pixi")).unwrap();
        fs::write(d.join("pixi.toml"), "[workspace]\nname = \"p\"\n").unwrap();
        let env = Env::new(
            "p",
            &crate::env::Record {
                path: d.path().to_path_buf(),
                manifest: d.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let cfg = d.join(".pixi").join("config.toml");
        assert!(check_workspace_pixi_config(&env).is_ok()); // no config
        fs::write(&cfg, "[mirrors]\n").unwrap();
        assert!(check_workspace_pixi_config(&env).is_ok()); // unrelated settings
        fs::write(&cfg, "[pypi-config]\nindex-url = \"https://x/simple\"\n").unwrap();
        assert!(check_workspace_pixi_config(&env).is_ok());
        // any value (`false`, `true`, path) overrides cvenv's detached-environments
        for line in [
            "detached-environments = false\n",
            "detached-environments = true\n",
            "detached-environments = \"/x\"\n",
        ] {
            fs::write(&cfg, line).unwrap();
            let e = check_workspace_pixi_config(&env).unwrap_err();
            assert!(
                e.downcast_ref::<crate::diagnostics::Hinted>().is_some(),
                "{}: {:#}",
                line.trim(),
                e
            );
        }
    }

    #[test]
    fn sbatch_messages_on_one_line() {
        assert_eq!(
            sbatch_message(
                b"sbatch: error: invalid partition specified: x\n\
                  sbatch: error: Batch job submission failed: Invalid partition name specified\n"
            ),
            "invalid partition specified: x; Batch job submission failed: Invalid partition name specified"
        );
        assert_eq!(
            sbatch_message(b"sbatch: Job 7 to start at now\n"),
            "Job 7 to start at now"
        );
        assert_eq!(sbatch_message(b"\n"), "");
    }

    #[test]
    fn installer_checks_slurm_args_with_the_same_defaults() {
        let line = format!("SLURM_DEFAULT_ARGS=({})", SLURM_DEFAULT_ARGS.join(" "));
        assert!(
            include_str!("../installation.sh").contains(&line),
            "installation.sh must define {line}"
        );
    }

    #[test]
    fn squeue_states() {
        use SlurmJob::*;
        assert_eq!(
            classify_squeue(true, "PENDING\n", ""),
            Active("PENDING".into())
        );
        assert_eq!(
            classify_squeue(true, "REQUEUE_HOLD\n", ""),
            Active("REQUEUE_HOLD".into())
        );
        assert_eq!(classify_squeue(true, "COMPLETED\n", ""), Done);
        assert_eq!(classify_squeue(true, "CANCELLED by 123\n", ""), Done);
        assert_eq!(classify_squeue(true, "", ""), Done);
        assert_eq!(
            classify_squeue(false, "", "slurm_load_jobs error: Invalid job id specified"),
            Done
        );
        assert_eq!(
            classify_squeue(
                false,
                "",
                "slurm_load_jobs error: Unable to contact slurm controller"
            ),
            Unknown
        );
    }

    #[test]
    fn default_base_image_is_pinned() {
        assert!(!DEFAULT_BASE_IMAGE.ends_with(":latest"));
        assert!(DEFAULT_BASE_IMAGE.starts_with("docker://"));
    }

    #[test]
    fn bind_path_variable_and_value() {
        let binds = ["/a".to_string(), "/c:/cvenv-build/cache".to_string()];
        // the variable matches the executable; the user's binds come first
        let (v, o, val) = bind_path_with(Path::new("/usr/bin/apptainer"), &binds, |_| None);
        assert_eq!(
            (v, o, val.as_str()),
            (
                "APPTAINER_BINDPATH",
                "SINGULARITY_BINDPATH",
                "/a,/c:/cvenv-build/cache"
            )
        );
        let (v, _, val) = bind_path_with(Path::new("/opt/bin/singularity"), &binds, |k| {
            (k == "SINGULARITY_BINDPATH").then(|| "/site".to_string())
        });
        assert_eq!(
            (v, val.as_str()),
            ("SINGULARITY_BINDPATH", "/site,/a,/c:/cvenv-build/cache")
        );
        // the site's binds in the other runtime's variable count too
        let (_, _, val) = bind_path_with(Path::new("/usr/bin/apptainer"), &binds, |k| {
            (k == "SINGULARITY_BINDPATH").then(|| "/site".to_string())
        });
        assert_eq!(val, "/site,/a,/c:/cvenv-build/cache");
    }

    #[test]
    fn fakeroot_hint_only_when_missing() {
        let log = "FATAL:   --remote, --fakeroot, or the proot command are required to build \
                   this source as a non-root user\n";
        assert!(build_failure_hint(log, &["build".into()]).is_some());
        assert!(build_failure_hint(log, &["build".into(), "--fakeroot".into()]).is_none());
        assert!(build_failure_hint("FATAL: some other error", &[]).is_none());
    }

    #[test]
    fn singularity_detection() {
        let ce = |_: &Path| Some("singularity-ce version 4.1.0".to_string());
        let app = |_: &Path| Some("apptainer version 1.3.4".to_string());
        // by its name if it can't say
        assert!(is_singularity_with(
            Path::new("/opt/bin/singularity"),
            |_| None
        ));
        assert!(!is_singularity_with(Path::new("/usr/bin/apptainer"), ce));
        // a wrapper (or hard link) named singularity: by what it says it is
        assert!(is_singularity_with(Path::new("/opt/bin/singularity"), ce));
        assert!(!is_singularity_with(Path::new("/opt/bin/singularity"), app));
        // Apptainer's `singularity` link is Apptainer, without asking
        let d = TempDir::new("sing");
        fs::write(d.join("apptainer"), "").unwrap();
        std::os::unix::fs::symlink("apptainer", d.join("singularity")).unwrap();
        assert!(!is_singularity_with(&d.join("singularity"), |_| {
            panic!("asked a link to apptainer for its version")
        }));
    }

    #[test]
    fn parse_base_image_handles_schemes_and_local_files() {
        let d = TempDir::new("baseimg");
        let raw_file = d.join("custom.img");
        fs::write(&raw_file, "").unwrap();
        assert_eq!(
            parse_base_image("docker://ubuntu:24.04"),
            ("docker".into(), "ubuntu:24.04".into())
        );
        assert_eq!(
            parse_base_image("oras://ghcr.io/o/i:1"),
            ("oras".into(), "ghcr.io/o/i:1".into())
        );
        assert_eq!(
            parse_base_image("docker-daemon://my:tag"),
            ("docker-daemon".into(), "my:tag".into())
        );
        assert_eq!(
            parse_base_image("ubuntu:24.04"),
            ("docker".into(), "ubuntu:24.04".into())
        );
        assert_eq!(
            parse_base_image("/opt/img.sif"),
            ("localimage".into(), "/opt/img.sif".into())
        );
        assert_eq!(
            parse_base_image(raw_file.to_str().unwrap()),
            ("localimage".into(), raw_file.to_string_lossy().into())
        );
    }

    #[test]
    fn incremental_blocker_checks_all_preconditions() {
        let d = TempDir::new("incr");
        fs::create_dir_all(d.join(crate::env::ART_DIR)).unwrap();
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"p\"\n[tool.cvenv]\ngpu = true\n",
        )
        .unwrap();
        let make_env = || {
            Env::new(
                "p",
                &crate::env::Record {
                    path: d.path().to_path_buf(),
                    manifest: d.join("pixi.toml"),
                    kind: Kind::Pixi,
                    pixi_env: "default".into(),
                    created: None,
                },
            )
        };
        let env = make_env();
        let hash = build_cfg_hash(&env, DEFAULT_BASE_IMAGE);
        // 1. no previous image
        assert!(incremental_blocker(&env, &hash)
            .unwrap()
            .contains("no previous image"));

        // 2. image exists without metadata
        fs::write(env.art().join(crate::env::IMAGE_NAME), "").unwrap();
        assert!(incremental_blocker(&env, &hash)
            .unwrap()
            .contains("no build metadata"));

        // 3. squashfuse backend
        let mut meta = Meta {
            backend: Backend::Squashfuse,
            pixi_env: "default".into(),
            manifest: env.manifest.clone(),
            build_cfg: Some(hash.clone()),
            ..Default::default()
        };
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        assert!(incremental_blocker(&env, &hash)
            .unwrap()
            .contains("squashfuse"));

        // 4. base image / build_cfg mismatch
        meta.backend = Backend::Apptainer;
        meta.build_cfg = Some("different".into());
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        assert!(incremental_blocker(&env, &hash)
            .unwrap()
            .contains("base image"));

        // 5. moved env
        meta.build_cfg = Some(hash.clone());
        meta.manifest = PathBuf::from("/elsewhere/pixi.toml");
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        assert!(incremental_blocker(&env, &hash).unwrap().contains("moved"));

        // 6. pixi_env changed
        meta.manifest = env.manifest.clone();
        meta.pixi_env = "gpu".into();
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        assert!(incremental_blocker(&env, &hash)
            .unwrap()
            .contains("pixi environment"));

        // 7. eligible when everything matches (even if runtime-only [tool.cvenv] keys change)
        meta.pixi_env = "default".into();
        crate::util::write_json(&env.meta_path(), &meta).unwrap();
        assert_eq!(incremental_blocker(&env, &hash), None);
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"p\"\n[tool.cvenv]\ngpu = false\nunset-env = [\"X\"]\n",
        )
        .unwrap();
        assert_eq!(build_cfg_hash(&make_env(), DEFAULT_BASE_IMAGE), hash);
    }

    #[test]
    fn deffile_incremental_update_and_post_commands() {
        let d = TempDir::new("deffile-modes");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"p\"\n[system-requirements]\ncuda = \"12.4\"\n\
             [tool.cvenv]\npost-commands = [\"echo custom-post\"]\n",
        )
        .unwrap();
        let env = Env::new(
            "p",
            &crate::env::Record {
                path: d.path().to_path_buf(),
                manifest: d.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let full = make_deffile(
            &env,
            &env.manifest,
            Path::new("/usr/bin/pixi"),
            DEFAULT_BASE_IMAGE,
            true,
            None,
        );
        assert!(full.contains("Bootstrap: docker\n"));
        assert!(full.contains("\"$PIXI\" update --manifest-path"));
        assert!(full.contains("echo custom-post"));
        assert!(full.contains("CONDA_OVERRIDE_CUDA=12.4"));

        let incr = make_deffile(
            &env,
            &env.manifest,
            Path::new("/usr/bin/pixi"),
            DEFAULT_BASE_IMAGE,
            false,
            Some(Path::new("/img/prev.sif")),
        );
        assert!(incr.contains("Bootstrap: localimage\nFrom: /img/prev.sif\n"));
        assert!(!incr.contains("echo custom-post"));
        assert!(!incr.contains("pixi\" update"));
    }

    #[test]
    fn capture_script_quotes_values_and_extends_path() {
        let d = TempDir::new("capture");
        let fake_pixi = d.join("pixi");
        crate::test_support::write_executable(
            &fake_pixi,
            "#!/bin/sh\ncat <<'EOF'\n\
             export CONDA_PREFIX='/opt/my env'\n\
             export PATH=\"/opt/my env/bin:$PATH\"\n\
             export QUOTED=\"it's\nmultiline\"\n\
             export CONDA_OVERRIDE_CUDA=12.0\n\
             EOF\n",
        );
        let out = d.join("out");
        fs::create_dir_all(&out).unwrap();
        let status = Command::new("bash")
            .args(["--noprofile", "--norc", "-c", CAPTURE_SCRIPT])
            .env_clear()
            .env("PATH", ACTIVATION_BASE_PATH)
            .env("_CVENV_PIXI", &fake_pixi)
            .env("_CVENV_M", d.join("pixi.toml"))
            .env("_CVENV_E", "default")
            .env("_CVENV_OUT", &out)
            .env("_CVENV_BASE_PATH", ACTIVATION_BASE_PATH)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(out.join("prefix")).unwrap().trim(),
            "/opt/my env"
        );
        let act = fs::read_to_string(out.join("activate.sh")).unwrap();
        assert!(!act.contains("CONDA_OVERRIDE_CUDA"));
        assert!(act.contains("export PATH='/opt/my env/bin':\"$PATH:/opt/cvenv/bin\""));
        // verify generated POSIX sh script parses and restores the quoted multi-line value
        let check = Command::new("/bin/sh")
            .args([
                "-c",
                &format!(
                    "PATH=/base/bin; . {}; printf '%s|%s' \"$QUOTED\" \"$PATH\"",
                    qp(&out.join("activate.sh"))
                ),
            ])
            .output()
            .unwrap();
        assert!(check.status.success());
        assert_eq!(
            String::from_utf8(check.stdout).unwrap(),
            "it's\nmultiline|/opt/my env/bin:/base/bin:/opt/cvenv/bin"
        );
    }
}
