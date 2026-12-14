//! Environment identity, descriptors, image metadata and artifact paths.

use crate::util::{is_under, read_json, read_optional_json, realpath, sha256_bytes, write_json};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::{OnceCell, RefCell};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

mod manifest;
mod registry;
mod staleness;

pub(crate) use manifest::{
    TaskDef, cuda_requirement, find_manifest, host_platform, pyproject_has_pixi, tasks_for,
    toml_to_string,
};
pub(crate) use registry::{
    Fallback, Record, Registration, Registry, env_for_shim_dir, load_registry, name_from_dir,
    new_env_dir, register, resolve_env, resolve_env_in, resolve_explicit, update_registry,
    valid_name,
};
pub(crate) use staleness::{
    BUILD_CFG_KEYS, Staleness, compute_fingerprint, image_staleness, lock_conda_packages,
    move_breaks, moved_from, staleness, stat_sig, warn_if_stale,
};
use staleness::{Fingerprint, STAT_CACHE, StatSig};

pub(crate) const ART_DIR: &str = ".cvenv";
pub(crate) const IMAGE_NAME: &str = "image.sif";
const META_NAME: &str = "image.json";
pub(crate) const SHIM_LINK: &str = ".cvenv-shim";
/// Per-env descriptor next to the image, so an env can be used from its directory
/// alone (shared envs, other users, no registry entry).
pub(crate) const ENV_FILE: &str = "env.json";
/// Settings file of wrapped envs (they have no pixi manifest).
pub(crate) const WRAP_CFG: &str = "cvenv.toml";

fn default_pixi_env() -> String {
    "default".into()
}

fn is_pixi(k: &Kind) -> bool {
    *k == Kind::Pixi
}

/// What an env is built from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    /// a pixi workspace installed into an image by `cvenv rebuild`
    #[default]
    Pixi,
    /// an existing container image (`cvenv wrap`)
    Wrap,
    /// an existing on-disk installation squashed into an image (`cvenv wrap-install`)
    WrapInstall,
}

impl Kind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Pixi => "pixi",
            Kind::Wrap => "wrap",
            Kind::WrapInstall => "wrap-install",
        }
    }
}

/// How an env's image is stored and run.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Backend {
    /// a .sif image; commands run inside an Apptainer container
    #[default]
    Apptainer,
    /// a SquashFS image mounted with squashfuse (no root, no Apptainer); commands run on
    /// the host from the mount point
    Squashfuse,
}

impl Backend {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Backend::Apptainer => "apptainer",
            Backend::Squashfuse => "squashfuse",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Backend> {
        match s.trim().to_lowercase().as_str() {
            "apptainer" | "singularity" | "sif" => Some(Backend::Apptainer),
            "squashfuse" | "squashfs" | "sqfs" => Some(Backend::Squashfuse),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct Meta {
    pub kind: Kind,
    /// absent in metadata written before backends existed (= apptainer)
    pub backend: Backend,
    pub name: String,
    pub pixi_env: String,
    pub manifest: PathBuf,
    pub built_at: String,
    pub build_seconds: f64,
    pub base_image: String,
    pub pixi_version: Option<String>,
    pub apptainer: String,
    pub cvenv_version: String,
    pub image_size: u64,
    pub fingerprint: Fingerprint,
    pub stat: StatSig,
    pub bins: Vec<String>,
    /// pixi env prefix inside the image (for the host-valid path layer)
    pub prefix: Option<String>,
    /// command name -> absolute path inside the container (host-valid path layer)
    pub exec_paths: BTreeMap<String, String>,
    /// hash of base image + build settings, to decide whether an incremental build is possible
    pub build_cfg: Option<String>,
    /// wrap: the image reference it came from; wrap-install: the wrapped directory
    pub source: Option<String>,
    /// wrap-install: where the squashed tree is mounted (= its original path)
    pub install_path: Option<PathBuf>,
    /// wrap-install: directories (relative to install_path) whose executables are exposed
    pub bin_dirs: Vec<String>,
    /// wrap-install: the tree is a conda env (CONDA_PREFIX + activate.d scripts)
    pub conda: bool,
    /// wrap: extra command names to expose
    pub commands: Vec<String>,
    /// wrap: image.sif is a symlink to the source image
    pub link: bool,
    /// squashfuse: image file name in `.cvenv/` (`image-<build-id>.sqfs`)
    pub squash_image: Option<String>,
    /// squashfuse: where the image is mounted (= the directory pixi installed into)
    pub mount_dir: Option<PathBuf>,
    /// squashfuse: variables set by the pixi activation (PATH excluded)
    pub activation: BTreeMap<String, String>,
    /// squashfuse: directories the activation puts in front of PATH
    pub path_prepend: Vec<String>,
    /// wrap-install: the original tree was replaced by a stub (`--replace`)
    pub replaced: bool,
    /// apptainer pixi envs: the manifest path the build used in the container (symlinks
    /// resolved). Absent for images built by cvenv <= 0.6.1, which used `manifest` as is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_manifest: Option<PathBuf>,
    /// pixi envs: the image has a `task-cache-v0` entry next to the env (pixi writes its task
    /// cache there, in the read-only image otherwise): squashfuse a link to
    /// `/proc/self/fd/TASK_CACHE_FD`, apptainer an empty directory to bind over. False for
    /// images built by cvenv <= 0.6.3.
    pub task_cache: bool,
    /// How the image was compressed (`gzip`, `zstd`, `lz4`). None: built by cvenv <= 0.9.4
    /// (gzip), or left to Apptainer (gzip, or the user's `--mksquashfs-args`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
}

/// How `cvenv share` opened an env to others (re-applied after every build).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShareSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default)]
    pub world: bool,
    /// Remove write permission for those it is shared with (`cvenv share` without
    /// `--writable`). False in records written by cvenv <= 0.8.1, which kept the write bits.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

/// `<env>/.cvenv/env.json`
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct EnvFile {
    pub name: String,
    #[serde(default)]
    pub kind: Kind,
    /// relative to the env directory when inside it
    pub manifest: PathBuf,
    #[serde(default = "default_pixi_env")]
    pub pixi_env: String,
    /// permanent id (survives `cvenv move`); names the env's squashfuse mount directory
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Sharing, in three states: absent (not recorded: never shared, or made private or
    /// shared by cvenv <= 0.6.1), `null` (`cvenv share --private`), or the spec `cvenv share`
    /// applied.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub share: Option<Option<ShareSpec>>,
    /// Shared by cvenv <= 0.5.x (which recorded nothing): the mount point's mode and group,
    /// found by the first rebuild and given to every later mount point (so a busy old mount
    /// point can't lose them). Cleared by `cvenv share`.
    #[serde(
        default,
        deserialize_with = "legacy_share_compat",
        skip_serializing_if = "Option::is_none"
    )]
    pub legacy_share: Option<LegacyShare>,
    /// A mount point left by cvenv <= 0.6.1 that a rebuild couldn't check for legacy sharing
    /// (in use): the next rebuild checks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_share_probe: Option<PathBuf>,
    /// pixi envs: the manifest's `[tool.cvenv]` settings, for those who can run the env but
    /// can't read its manifest (shared from a private directory). Kept up to date by builds,
    /// `cvenv share`, and the owner's commands of a shared env.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Value>,
}

/// Mount point permissions of an env shared by cvenv <= 0.5.x (see `EnvFile::legacy_share`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LegacyShare {
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<u32>,
}

/// `legacy_share` as written by development builds (`true`): read as unknown (None), so the
/// next rebuild records it properly; a value that isn't an object doesn't break env.json.
fn legacy_share_compat<'de, D>(d: D) -> std::result::Result<Option<LegacyShare>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok()))
}

/// For `Option<Option<T>>` fields: a present `null` is `Some(None)`, an absent key `None`.
fn present<'de, D, T>(d: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

pub(crate) struct Env {
    pub name: String,
    pub path: PathBuf,
    pub manifest: PathBuf,
    pub pixi_env: String,
    pub kind: Kind,
    /// found via its directory (env.json), not this user's registry
    pub unregistered: bool,
    /// a companion env (`companion.rs`): the env it belongs to
    pub companion_of: Option<CompanionOf>,
    data: OnceCell<toml::Table>,
    /// image.json as this process last read or wrote it, as one command asks many times
    /// (None: not read yet; Some(None): there is none)
    meta: RefCell<Option<Option<Meta>>>,
}

/// The env a companion env belongs to.
#[derive(Clone, Debug)]
pub(crate) struct CompanionOf {
    pub name: String,
    /// rebuilding that env rebuilds its companions
    pub rebuild_hint: String,
}

impl Env {
    pub(crate) fn new(name: &str, rec: &Record) -> Env {
        Env {
            name: name.to_string(),
            path: rec.path.clone(),
            manifest: rec.manifest.clone(),
            pixi_env: rec.pixi_env.clone(),
            kind: rec.kind,
            unregistered: false,
            companion_of: None,
            data: OnceCell::new(),
            meta: RefCell::new(None),
        }
    }

    /// Whether the current user owns the env (its `.cvenv/`, else its directory; true if
    /// neither exists yet). Only the owner rebuilds, moves, deletes or shares it: a build
    /// points the shims at the builder's own cvenv binary and, on squashfuse, mounts under
    /// the builder's mount root.
    pub(crate) fn is_owner(&self) -> bool {
        crate::util::owned_by_me(&self.art())
            .or_else(|| crate::util::owned_by_me(&self.path))
            .unwrap_or(true)
    }

    pub(crate) fn record(&self) -> Record {
        Record {
            path: self.path.clone(),
            manifest: self.manifest.clone(),
            kind: self.kind,
            pixi_env: self.pixi_env.clone(),
            created: None,
        }
    }

    /// A missing descriptor can be created, but a damaged one may hold identity or sharing data.
    pub(crate) fn read_descriptor(dir: &Path) -> Result<Option<EnvFile>> {
        read_optional_json(&dir.join(ART_DIR).join(ENV_FILE))
    }

    /// Refresh the descriptor while retaining identity and sharing metadata.
    pub(crate) fn write_env_file(&self) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        let ef = self.descriptor(Self::read_descriptor(&self.path)?);
        write_json(&path, &ef)
    }

    fn descriptor(&self, previous: Option<EnvFile>) -> EnvFile {
        let manifest = self
            .manifest
            .strip_prefix(&self.path)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| self.manifest.clone());
        let (id, share, legacy_share, legacy_share_probe) = previous
            .map(|f| (f.id, f.share, f.legacy_share, f.legacy_share_probe))
            .unwrap_or_default();
        EnvFile {
            name: self.name.clone(),
            kind: self.kind,
            manifest,
            pixi_env: self.pixi_env.clone(),
            id: id.filter(|id| valid_name(id)),
            share,
            legacy_share,
            legacy_share_probe,
            settings: self.settings_to_save(),
        }
    }

    /// The `[tool.cvenv]` settings to keep in env.json (None: not a pixi env, or its manifest
    /// can't be read here).
    fn settings_to_save(&self) -> Option<serde_json::Value> {
        if !self.is_pixi() {
            return None;
        }
        self.data().ok()?;
        serde_json::to_value(self.cfg()).ok()
    }

    /// The settings kept in env.json (see `EnvFile::settings`).
    fn saved_settings(&self) -> Option<toml::Table> {
        let v = read_json::<EnvFile>(&self.art().join(ENV_FILE))?.settings?;
        serde_json::from_value(v).ok()
    }

    /// Bring the settings kept in env.json of a shared env up to date with its manifest (they
    /// change without a rebuild). Best effort, and only by the owner (a member of a group it is
    /// shared with `--writable` with would make env.json theirs).
    pub(crate) fn refresh_saved_settings(&self) {
        // (not inside a private mount namespace: the file's group can't be kept there)
        if self.share().is_none()
            || !crate::share::shareable_here()
            || !self.is_owner()
            || !crate::util::is_writable(&self.art())
        {
            return;
        }
        let Some(now) = self.settings_to_save() else {
            return;
        };
        let path = self.art().join(ENV_FILE);
        if let Some(mut ef) = read_json::<EnvFile>(&path)
            && ef.settings.as_ref() != Some(&now)
        {
            ef.settings = Some(now);
            let _ = write_json(&path, &ef);
        }
    }

    /// The sharing recorded in env.json: None if not recorded (see `EnvFile::share`),
    /// Some(None) if made private, Some(Some(spec)) if shared.
    pub(crate) fn share_record(&self) -> Option<Option<ShareSpec>> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.share)
    }

    /// The sharing to (re-)apply, if the env is recorded as shared.
    pub(crate) fn share(&self) -> Option<ShareSpec> {
        self.share_record().flatten()
    }

    /// Record the sharing in env.json: `Some(spec)` shared, `None` private.
    pub(crate) fn set_share(&self, share: Option<ShareSpec>) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        let mut ef = Self::read_descriptor(&self.path)?.unwrap_or_else(|| self.descriptor(None));
        ef.share = Some(share);
        ef.legacy_share = None;
        ef.legacy_share_probe = None;
        ef.settings = self.settings_to_save().or(ef.settings);
        write_json(&path, &ef)
    }

    /// See `EnvFile::legacy_share`.
    pub(crate) fn legacy_share(&self) -> Option<LegacyShare> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.legacy_share)
    }

    pub(crate) fn set_legacy_share(&self, ls: LegacyShare) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        if let Some(mut ef) = Self::read_descriptor(&self.path)? {
            ef.legacy_share = Some(ls);
            ef.legacy_share_probe = None;
            write_json(&path, &ef)?;
        }
        Ok(())
    }

    /// See `EnvFile::legacy_share_probe`.
    pub(crate) fn legacy_share_probe(&self) -> Option<PathBuf> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.legacy_share_probe)
    }

    pub(crate) fn set_legacy_share_probe(&self, dir: Option<PathBuf>) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        if let Some(mut ef) = Self::read_descriptor(&self.path)?
            && ef.legacy_share_probe != dir
        {
            ef.legacy_share_probe = dir;
            write_json(&path, &ef)?;
        }
        Ok(())
    }

    /// The env's permanent id, if it has one (see `ensure_env_id`).
    pub(crate) fn env_id(&self) -> Option<String> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE))
            .and_then(|f| f.id)
            .filter(|i| valid_name(i))
    }

    /// The env's permanent id, created (and saved in env.json) on first use.
    pub(crate) fn ensure_env_id(&self) -> Result<String> {
        let path = self.art().join(ENV_FILE);
        let previous: Option<EnvFile> = Self::read_descriptor(&self.path)?;
        if let Some(id) = previous
            .as_ref()
            .and_then(|f| f.id.as_ref())
            .filter(|id| valid_name(id))
        {
            return Ok(id.clone());
        }
        let seed = format!(
            "{}|{}|{}|{:?}",
            self.path.display(),
            crate::util::now_iso(),
            std::process::id(),
            std::time::SystemTime::now()
        );
        let id = sha256_bytes(seed.as_bytes())[..16].to_string();
        let mut ef = self.descriptor(previous);
        ef.id = Some(id.clone());
        write_json(&path, &ef)?;
        Ok(id)
    }

    pub(crate) fn is_pixi(&self) -> bool {
        self.kind == Kind::Pixi
    }

    /// The `--env` value that selects this env for the current user.
    pub(crate) fn selector(&self) -> String {
        if self.unregistered {
            self.path.display().to_string()
        } else {
            self.name.clone()
        }
    }

    pub(crate) fn art(&self) -> PathBuf {
        self.path.join(ART_DIR)
    }
    /// Create `.cvenv/` (see `ensure_art_dir`).
    pub(crate) fn ensure_art(&self) -> Result<PathBuf> {
        ensure_art_dir(&self.path)
    }
    /// The backend of the current image (apptainer when there is none yet).
    pub(crate) fn backend(&self) -> Backend {
        self.meta().map(|m| m.backend).unwrap_or_default()
    }
    /// The file whose presence means "built": the .sif (apptainer), the SquashFS image
    /// (squashfuse) or the squashed tree (squashfuse wrap-install).
    pub(crate) fn image(&self) -> PathBuf {
        let meta = self.meta();
        match meta.as_ref().map(|m| m.backend).unwrap_or_default() {
            Backend::Apptainer => self.art().join(IMAGE_NAME),
            Backend::Squashfuse => match self.kind {
                Kind::WrapInstall => self.art().join(crate::runtime::INSTALL_SQFS),
                _ => self.art().join(
                    meta.and_then(|m| m.squash_image)
                        .unwrap_or_else(|| "image.sqfs".into()),
                ),
            },
        }
    }
    pub(crate) fn build_lock_path(&self) -> PathBuf {
        self.art().join(".build.lock")
    }

    pub(crate) fn lock_build(&self) -> Result<crate::util::FileLock> {
        self.lock_build_with_hint("")
    }

    /// Take the build lock, and read image.json again: a build may have written it meanwhile.
    pub(crate) fn lock_build_with_hint(&self, hint: &str) -> Result<crate::util::FileLock> {
        let lock = crate::util::lock_file(
            &self.build_lock_path(),
            false,
            &format!("env '{}'{}", self.name, hint),
        )?;
        self.reload_meta();
        Ok(lock)
    }

    pub(crate) fn meta_path(&self) -> PathBuf {
        self.art().join(META_NAME)
    }
    /// The log of the last build on a node (batch builds log to `build-<jobid>.log`).
    pub(crate) fn build_log_path(&self) -> PathBuf {
        self.art().join("build.log")
    }
    pub(crate) fn shim_dir(&self) -> PathBuf {
        self.art().join("bin")
    }
    /// The manifest's directory with symlinks resolved, as pixi records it (`PIXI_PROJECT_ROOT`,
    /// the hash in detached env names). Builds bind and use this path: SingularityCE refuses
    /// bind destinations that lead through a symlink.
    fn real_manifest_dir(&self) -> PathBuf {
        crate::util::canonical(&self.manifest_dir())
    }

    /// The manifest in `real_manifest_dir()`.
    pub(crate) fn real_manifest(&self) -> PathBuf {
        self.real_manifest_dir()
            .join(self.manifest.file_name().unwrap_or_default())
    }

    /// The manifest path inside the container: what the image's build used (pixi finds its
    /// env by it), or its real path now if the env has moved since.
    pub(crate) fn container_manifest(&self) -> PathBuf {
        // only pixi's env lookup depends on the path a build used
        if !self.is_pixi() {
            return self.real_manifest();
        }
        match self.meta() {
            Some(m) => {
                // cvenv <= 0.6.1 used the manifest path as registered (and an incremental
                // build of such an image keeps it)
                let built = m.container_manifest.unwrap_or(m.manifest);
                if crate::util::same_path(&built, &self.manifest) {
                    built
                } else {
                    // moved since: the new real path (a symlinked one can't be bound everywhere)
                    self.real_manifest()
                }
            }
            None => self.real_manifest(),
        }
    }

    pub(crate) fn manifest_dir(&self) -> PathBuf {
        self.manifest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
    pub(crate) fn lock_path(&self) -> PathBuf {
        self.manifest_dir().join("pixi.lock")
    }
    pub(crate) fn is_pyproject(&self) -> bool {
        self.manifest
            .file_name()
            .map(|n| n == "pyproject.toml")
            .unwrap_or(false)
    }
    pub(crate) fn manifest_inside(&self) -> bool {
        is_under(&self.manifest, &self.path)
    }
    pub(crate) fn built(&self) -> bool {
        crate::util::is_file(&self.image())
    }
    /// The build metadata (image.json), read once per process.
    pub(crate) fn meta(&self) -> Option<Meta> {
        let cached = self.meta.borrow().clone();
        cached.unwrap_or_else(|| self.reload_meta())
    }

    /// Read image.json again, for when another process may have written it (taking the build
    /// lock does).
    pub(crate) fn reload_meta(&self) -> Option<Meta> {
        let m: Option<Meta> = read_json(&self.meta_path());
        *self.meta.borrow_mut() = Some(m.clone());
        m
    }

    /// Write image.json (builds go through `save_meta`).
    pub(crate) fn write_meta(&self, meta: &Meta) -> Result<()> {
        write_json(&self.meta_path(), meta)?;
        *self.meta.borrow_mut() = Some(Some(meta.clone()));
        Ok(())
    }

    /// Write the build metadata of a new image. Only builds call this (so `image.json` is never
    /// rewritten from a stale read); the stat cache of the previous image goes, and old temp
    /// files are swept.
    pub(crate) fn save_meta(&self, meta: &Meta) -> Result<()> {
        self.write_meta(meta)?;
        let _ = fs::remove_file(self.art().join(STAT_CACHE));
        crate::util::remove_stale_temps(&self.art());
        Ok(())
    }
    pub(crate) fn is_active(&self) -> bool {
        // the directory identifies the env (another user's shared env may share a name)
        if let Some(dir) = std::env::var_os("CVENV_ACTIVE_DIR").filter(|d| !d.is_empty()) {
            return realpath(Path::new(&dir)) == realpath(&self.path);
        }
        std::env::var("CVENV_ACTIVE")
            .map(|a| a == self.name)
            .unwrap_or(false)
    }
    /// `cvenv rebuild` or `cvenv rebuild --env NAME`, depending on what is active.
    pub(crate) fn rebuild_hint(&self) -> String {
        if let Some(c) = &self.companion_of {
            return c.rebuild_hint.clone();
        }
        if self.is_active() {
            "cvenv rebuild".into()
        } else {
            format!("cvenv rebuild --env {}", self.selector())
        }
    }
}

/// Create `<dir>/.cvenv/` with a `.gitignore` of `*`, so images, shims and logs stay out
/// of git without touching the project's own .gitignore (like uv's `.venv`).
pub(crate) fn ensure_art_dir(dir: &Path) -> Result<PathBuf> {
    let art = dir.join(ART_DIR);
    fs::create_dir_all(&art).with_context(|| format!("creating {}", art.display()))?;
    let gi = art.join(".gitignore");
    if !gi.exists() {
        // best effort: shared envs may not be writable by us
        let _ = fs::write(
            &gi,
            "# created by cvenv: keep images, shims and logs out of git\n*\n",
        );
    }
    Ok(art)
}

#[cfg(test)]
fn rec(path: &Path) -> Record {
    Record {
        path: path.to_path_buf(),
        manifest: path.join("pixi.toml"),
        kind: Kind::Pixi,
        pixi_env: "default".into(),
        created: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn legacy_share_reads_old_flags_as_unknown() {
        let parse = |extra: &str| {
            serde_json::from_str::<EnvFile>(&format!(
                r#"{{"name": "x", "manifest": "pixi.toml"{}}}"#,
                extra
            ))
            .unwrap()
            .legacy_share
        };
        assert_eq!(parse(""), None);
        assert_eq!(parse(r#", "legacy_share": true"#), None);
        assert_eq!(
            parse(r#", "legacy_share": {"mode": 504, "gid": 7}"#),
            Some(LegacyShare {
                mode: 0o770,
                gid: Some(7)
            })
        );
    }

    #[test]
    fn descriptor_preserves_identity_sharing_and_manifest_location() {
        let d = TempDir::new("descriptor");
        let mut e = Env::new("test", &rec(&d));
        e.ensure_art().unwrap();
        let path = e.art().join(ENV_FILE);
        e.write_env_file().unwrap();
        let mut file: EnvFile = read_json(&path).unwrap();
        assert_eq!(file.manifest, Path::new("pixi.toml"));
        file.share = Some(None);
        file.legacy_share = Some(LegacyShare {
            mode: 0o750,
            gid: Some(42),
        });
        file.legacy_share_probe = Some(d.join("old"));
        write_json(&path, &file).unwrap();
        let id = e.ensure_env_id().unwrap();
        e.manifest = d.with_extension("toml");
        e.write_env_file().unwrap();
        assert_eq!(e.ensure_env_id().unwrap(), id);
        let saved: EnvFile = read_json(&path).unwrap();
        assert_eq!(saved.manifest, e.manifest);
        assert_eq!(saved.share, file.share);
        assert_eq!(saved.legacy_share, file.legacy_share);
        assert_eq!(saved.legacy_share_probe, file.legacy_share_probe);
        fs::write(&path, "{").unwrap();
        assert!(e.write_env_file().is_err());
        assert!(e.ensure_env_id().is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "{");
    }

    #[test]
    fn image_json_is_read_once_and_again_under_the_build_lock() {
        let d = TempDir::new("meta");
        let e = Env::new("t", &rec(&d));
        fs::create_dir_all(e.art()).unwrap();
        let meta = |s: &str| Meta {
            built_at: s.into(),
            ..Default::default()
        };
        e.write_meta(&meta("1")).unwrap();
        // another process writes it: this one keeps what it has
        write_json(&e.meta_path(), &meta("2")).unwrap();
        assert_eq!(e.meta().unwrap().built_at, "1");
        // until it takes the build lock
        let _lock = e.lock_build().unwrap();
        assert_eq!(e.meta().unwrap().built_at, "2");
    }

    #[test]
    fn share_record_has_three_states() {
        let parse = |s: &str| -> Option<Option<ShareSpec>> {
            serde_json::from_str::<EnvFile>(&format!(
                r#"{{"name": "x", "manifest": "pixi.toml"{}}}"#,
                s
            ))
            .unwrap()
            .share
        };
        assert_eq!(parse(""), None); // never recorded
        assert_eq!(parse(r#", "share": null"#), Some(None)); // private
        let spec = ShareSpec {
            group: Some("lab".into()),
            world: false,
            read_only: false,
        };
        // an older record (no read_only): the write bits stay as they were
        assert_eq!(
            parse(r#", "share": {"group": "lab"}"#),
            Some(Some(spec.clone()))
        );
        let ro = ShareSpec {
            read_only: true,
            ..spec.clone()
        };
        assert_eq!(
            parse(r#", "share": {"group": "lab", "read_only": true}"#),
            Some(Some(ro.clone()))
        );
        assert!(
            serde_json::to_string(&ro)
                .unwrap()
                .contains(r#""read_only":true"#)
        );
        assert!(!serde_json::to_string(&spec).unwrap().contains("read_only"));
        // and back: absent stays absent, private stays null
        let ef = |share| EnvFile {
            name: "x".into(),
            kind: Kind::Pixi,
            manifest: "pixi.toml".into(),
            pixi_env: "default".into(),
            id: None,
            share,
            legacy_share: None,
            legacy_share_probe: None,
            settings: None,
        };
        assert!(!serde_json::to_string(&ef(None)).unwrap().contains("share"));
        assert!(
            serde_json::to_string(&ef(Some(None)))
                .unwrap()
                .contains(r#""share":null"#)
        );
        assert!(
            serde_json::to_string(&ef(Some(Some(spec))))
                .unwrap()
                .contains(r#""group":"lab""#)
        );
    }

    #[test]
    fn settings_are_kept_for_those_who_cant_read_the_manifest() {
        let d = TempDir::new("settings");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\nunset-env = [\"LD_LIBRARY_PATH\"]\n",
        )
        .unwrap();
        let e = Env::new("t", &rec(&d));
        fs::create_dir_all(e.art()).unwrap();
        e.write_env_file().unwrap();
        // the manifest gone (as for someone who can't enter its directory): the kept copy
        fs::remove_file(d.join("pixi.toml")).unwrap();
        let other = Env::new("t", &rec(&d));
        assert_eq!(other.cfg_str_list("unset-env"), ["LD_LIBRARY_PATH"]);
        // a shared env's copy follows the manifest when the owner runs something
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tool.cvenv]\nunset-env = [\"PYTHONPATH\"]\n",
        )
        .unwrap();
        let owner = Env::new("t", &rec(&d));
        owner
            .set_share(Some(ShareSpec {
                group: None,
                world: false,
                read_only: true,
            }))
            .unwrap();
        owner.refresh_saved_settings();
        fs::remove_file(d.join("pixi.toml")).unwrap();
        assert_eq!(
            Env::new("t", &rec(&d)).cfg_str_list("unset-env"),
            ["PYTHONPATH"]
        );
    }
}
