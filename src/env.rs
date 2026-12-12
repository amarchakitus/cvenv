//! Registry of envs, the `Env` model, manifest access, fingerprints and staleness.

use crate::config::{config_dir, registry_path};
use crate::util::{
    absolute, info, is_under, lock_file, read_json, read_optional_json, realpath, sha256_bytes,
    warn, write_json,
};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const MANIFEST_NAMES: &[&str] = &["pixi.toml", "pyproject.toml"];
pub const ART_DIR: &str = ".cvenv";
pub const IMAGE_NAME: &str = "image.sif";
pub const META_NAME: &str = "image.json";
pub const SHIM_LINK: &str = ".cvenv-shim";
/// Per-env descriptor next to the image, so an env can be used from its directory
/// alone (shared envs, other users, no registry entry).
pub const ENV_FILE: &str = "env.json";
/// `<env>/.cvenv/stat.json`: manifest/lock stat signature known to match the image, so the
/// staleness check can skip re-hashing (kept out of image.json, which only builds write).
pub const STAT_CACHE: &str = "stat.json";

#[derive(Serialize, Deserialize)]
struct StatCache {
    built_at: String,
    fingerprint: Fingerprint,
    stat: StatSig,
    /// A move since the build found harmless (`move_breaks`), and what it was checked with
    #[serde(default, skip_serializing_if = "Option::is_none")]
    move_ok: Option<MoveOk>,
}

/// The manifest's path and manifest/lock signature a harmless move was checked with: only a
/// change of either (another move, a new task or path dependency) needs a new check.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct MoveOk {
    manifest: PathBuf,
    stat: StatSig,
}
/// Settings file of wrapped envs (they have no pixi manifest).
pub const WRAP_CFG: &str = "cvenv.toml";

/// Workspace metadata that does not influence what gets installed.
const NON_DEP_WORKSPACE_KEYS: &[&str] = &[
    "description",
    "authors",
    "version",
    "license",
    "license-file",
    "readme",
    "homepage",
    "repository",
    "documentation",
];
/// `[tool.cvenv]` keys that change the image (everything else is runtime-only).
pub const BUILD_CFG_KEYS: &[&str] = &["base-image", "post-commands"];

fn default_pixi_env() -> String {
    "default".into()
}

fn is_pixi(k: &Kind) -> bool {
    *k == Kind::Pixi
}

/// What an env is built from.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// a pixi workspace installed into an image by `cvenv rebuild`
    #[default]
    Pixi,
    /// an existing container image (`cvenv wrap`)
    Wrap,
    /// an existing on-disk installation squashed into an image (`cvenv wrap-install`)
    WrapInstall,
}

impl Kind {
    pub fn label(self) -> &'static str {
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
pub enum Backend {
    /// a .sif image; commands run inside an Apptainer container
    #[default]
    Apptainer,
    /// a SquashFS image mounted with squashfuse (no root, no Apptainer); commands run on
    /// the host from the mount point
    Squashfuse,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Backend::Apptainer => "apptainer",
            Backend::Squashfuse => "squashfuse",
        }
    }

    pub fn parse(s: &str) -> Option<Backend> {
        match s.trim().to_lowercase().as_str() {
            "apptainer" | "singularity" | "sif" => Some(Backend::Apptainer),
            "squashfuse" | "squashfs" | "sqfs" => Some(Backend::Squashfuse),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Record {
    pub path: PathBuf,
    /// pixi manifest (pixi envs) or `<env>/cvenv.toml` (wrapped envs)
    pub manifest: PathBuf,
    #[serde(default, skip_serializing_if = "is_pixi")]
    pub kind: Kind,
    #[serde(default = "default_pixi_env")]
    pub pixi_env: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Registry {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub envs: BTreeMap<String, Record>,
}

pub fn load_registry() -> Result<Registry> {
    let mut r: Registry = read_optional_json(&registry_path())?.unwrap_or_default();
    r.version = 1;
    Ok(r)
}

pub enum Registration {
    Create,
    Existing,
}

impl Registry {
    fn check_destination(&self, name: &str, path: &Path, registration: Registration) -> Result<()> {
        if let Some(r) = self.envs.get(name) {
            if matches!(registration, Registration::Existing) {
                anyhow::bail!(
                    "you already have an env named '{}' ({}); pick another with --name",
                    name,
                    r.path.display()
                );
            }
            anyhow::bail!("env '{}' already exists at {}", name, r.path.display());
        }
        if matches!(registration, Registration::Create) {
            if let Some(n) = env_using_dir(self, path) {
                anyhow::bail!("{} is already used by env '{}'", path.display(), n);
            }
        }
        Ok(())
    }

    fn insert(&mut self, name: &str, record: Record, registration: Registration) -> Result<()> {
        let creating = matches!(registration, Registration::Create);
        if let Err(err) = self.check_destination(name, &record.path, registration) {
            if !creating {
                return Err(err);
            }
            let dir = record.path.display();
            let hint = match env_using_dir(self, &record.path) {
                Some(owner) => format!(
                    "inspect the files left in {dir} before cleanup, as env '{owner}' uses this directory"
                ),
                None => format!(
                    "files were left in {dir}. Remove the directory only if it contains nothing you need"
                ),
            };
            return Err(crate::util::hinted(err.to_string(), hint));
        }
        self.envs.insert(name.to_owned(), record);
        Ok(())
    }
}

/// Check the destination before creating files. Registration checks again under lock.
pub fn new_env_dir(name: &str, path: Option<String>) -> Result<PathBuf> {
    if !valid_name(name) {
        anyhow::bail!(
            "invalid env name '{}' (use letters, digits, '.', '_' and '-')",
            name
        );
    }
    let dir = path
        .map(|p| crate::util::expand(&p))
        .unwrap_or_else(|| crate::config::store_dir().join(name));
    load_registry()?.check_destination(name, &dir, Registration::Create)?;
    Ok(dir)
}

pub fn register(name: &str, record: Record, registration: Registration) -> Result<()> {
    update_registry(|r| r.insert(name, record, registration))
}

/// Locked read-modify-write of the registry.
pub fn update_registry<F: FnOnce(&mut Registry) -> Result<()>>(f: F) -> Result<()> {
    let _l = lock_file(
        &config_dir().join("registry.json.lock"),
        true,
        "the registry",
    )?;
    let mut reg = load_registry()?;
    f(&mut reg)?;
    write_json(&registry_path(), &reg)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Fingerprint {
    pub deps: String,
    pub lock: Option<String>,
    /// The same for the env's pixi environment alone, which changes to other environments of
    /// the manifest leave as they are. Absent in images built before it existed and for a lock
    /// cvenv can't read: then `deps` and `lock` decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<EnvFingerprint>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct EnvFingerprint {
    pub deps: String,
    pub lock: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct StatSig {
    pub manifest: Option<[i64; 2]>,
    pub lock: Option<[i64; 2]>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Meta {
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
pub struct ShareSpec {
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
pub struct EnvFile {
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
pub struct LegacyShare {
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

pub struct Env {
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
}

/// The env a companion env belongs to.
#[derive(Clone, Debug)]
pub struct CompanionOf {
    pub name: String,
    /// rebuilding that env rebuilds its companions
    pub rebuild_hint: String,
}

impl Env {
    pub fn new(name: &str, rec: &Record) -> Env {
        Env {
            name: name.to_string(),
            path: rec.path.clone(),
            manifest: rec.manifest.clone(),
            pixi_env: rec.pixi_env.clone(),
            kind: rec.kind,
            unregistered: false,
            companion_of: None,
            data: OnceCell::new(),
        }
    }

    /// Load an env from its directory via `.cvenv/env.json` (no registry needed).
    pub fn from_dir(dir: &Path) -> Result<Env> {
        let dir = realpath(dir);
        let f = dir.join(ART_DIR).join(ENV_FILE);
        let ef: EnvFile = read_json(&f).ok_or_else(|| {
            anyhow!(
                "{} is not a cvenv env (no readable {})",
                dir.display(),
                f.display()
            )
        })?;
        let manifest = if ef.manifest.is_absolute() {
            ef.manifest.clone()
        } else {
            dir.join(&ef.manifest)
        };
        let rec = Record {
            path: dir,
            manifest,
            kind: ef.kind,
            pixi_env: ef.pixi_env,
            created: None,
        };
        let reg = load_registry()?;
        // registered under its own name (the usual case: one realpath), else under an alias
        // (`cvenv register PATH --name ALIAS`)
        let own = reg
            .envs
            .get(&ef.name)
            .is_some_and(|r| realpath(&r.path) == rec.path);
        let name = if own {
            Some(ef.name.clone())
        } else {
            registered_at(&reg, &rec.path).map(|(n, _)| n.clone())
        };
        // registered: the registry's record, as for a lookup by name (its paths as stored,
        // which may go through symlinks)
        if let Some(r) = name.as_ref().and_then(|n| reg.envs.get(n)) {
            return Ok(Env::new(name.as_deref().unwrap(), r));
        }
        let mut e = Env::new(&ef.name, &rec);
        e.unregistered = true;
        Ok(e)
    }

    /// Whether the current user owns the env (its `.cvenv/`, else its directory; true if
    /// neither exists yet). Only the owner rebuilds, moves, deletes or shares it: a build
    /// points the shims at the builder's own cvenv binary and, on squashfuse, mounts under
    /// the builder's mount root.
    pub fn is_owner(&self) -> bool {
        crate::util::owned_by_me(&self.art())
            .or_else(|| crate::util::owned_by_me(&self.path))
            .unwrap_or(true)
    }

    pub fn record(&self) -> Record {
        Record {
            path: self.path.clone(),
            manifest: self.manifest.clone(),
            kind: self.kind,
            pixi_env: self.pixi_env.clone(),
            created: None,
        }
    }

    /// Refresh the descriptor while retaining identity and sharing metadata.
    pub fn write_env_file(&self) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        let ef = self.descriptor(read_optional_json(&path)?);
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
    pub fn refresh_saved_settings(&self) {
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
        if let Some(mut ef) = read_json::<EnvFile>(&path) {
            if ef.settings.as_ref() != Some(&now) {
                ef.settings = Some(now);
                let _ = write_json(&path, &ef);
            }
        }
    }

    /// The sharing recorded in env.json: None if not recorded (see `EnvFile::share`),
    /// Some(None) if made private, Some(Some(spec)) if shared.
    pub fn share_record(&self) -> Option<Option<ShareSpec>> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.share)
    }

    /// The sharing to (re-)apply, if the env is recorded as shared.
    pub fn share(&self) -> Option<ShareSpec> {
        self.share_record().flatten()
    }

    /// Record the sharing in env.json: `Some(spec)` shared, `None` private.
    pub fn set_share(&self, share: Option<ShareSpec>) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        let mut ef = read_optional_json(&path)?.unwrap_or_else(|| self.descriptor(None));
        ef.share = Some(share);
        ef.legacy_share = None;
        ef.legacy_share_probe = None;
        ef.settings = self.settings_to_save().or(ef.settings);
        write_json(&path, &ef)
    }

    /// See `EnvFile::legacy_share`.
    pub fn legacy_share(&self) -> Option<LegacyShare> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.legacy_share)
    }

    pub fn set_legacy_share(&self, ls: LegacyShare) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        if let Some(mut ef) = read_optional_json::<EnvFile>(&path)? {
            ef.legacy_share = Some(ls);
            ef.legacy_share_probe = None;
            write_json(&path, &ef)?;
        }
        Ok(())
    }

    /// See `EnvFile::legacy_share_probe`.
    pub fn legacy_share_probe(&self) -> Option<PathBuf> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE)).and_then(|f| f.legacy_share_probe)
    }

    pub fn set_legacy_share_probe(&self, dir: Option<PathBuf>) -> Result<()> {
        let path = self.art().join(ENV_FILE);
        if let Some(mut ef) = read_optional_json::<EnvFile>(&path)? {
            if ef.legacy_share_probe != dir {
                ef.legacy_share_probe = dir;
                write_json(&path, &ef)?;
            }
        }
        Ok(())
    }

    /// The env's permanent id, if it has one (see `ensure_env_id`).
    pub fn env_id(&self) -> Option<String> {
        read_json::<EnvFile>(&self.art().join(ENV_FILE))
            .and_then(|f| f.id)
            .filter(|i| valid_name(i))
    }

    /// The env's permanent id, created (and saved in env.json) on first use.
    pub fn ensure_env_id(&self) -> Result<String> {
        let path = self.art().join(ENV_FILE);
        let previous: Option<EnvFile> = read_optional_json(&path)?;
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

    pub fn is_pixi(&self) -> bool {
        self.kind == Kind::Pixi
    }

    /// The `--env` value that selects this env for the current user.
    pub fn selector(&self) -> String {
        if self.unregistered {
            self.path.display().to_string()
        } else {
            self.name.clone()
        }
    }

    pub fn art(&self) -> PathBuf {
        self.path.join(ART_DIR)
    }
    /// Create `.cvenv/` (see `ensure_art_dir`).
    pub fn ensure_art(&self) -> Result<PathBuf> {
        ensure_art_dir(&self.path)
    }
    /// The backend of the current image (apptainer when there is none yet).
    pub fn backend(&self) -> Backend {
        self.meta().map(|m| m.backend).unwrap_or_default()
    }
    /// The file whose presence means "built": the .sif (apptainer), the SquashFS image
    /// (squashfuse) or the squashed tree (squashfuse wrap-install).
    pub fn image(&self) -> PathBuf {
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
    pub fn meta_path(&self) -> PathBuf {
        self.art().join(META_NAME)
    }
    pub fn shim_dir(&self) -> PathBuf {
        self.art().join("bin")
    }
    /// The manifest's directory with symlinks resolved, as pixi records it (`PIXI_PROJECT_ROOT`,
    /// the hash in detached env names). Builds bind and use this path: SingularityCE refuses
    /// bind destinations that lead through a symlink.
    pub fn real_manifest_dir(&self) -> PathBuf {
        crate::util::canonical(&self.manifest_dir())
    }

    /// The manifest in `real_manifest_dir()`.
    pub fn real_manifest(&self) -> PathBuf {
        self.real_manifest_dir()
            .join(self.manifest.file_name().unwrap_or_default())
    }

    /// The manifest path inside the container: what the image's build used (pixi finds its
    /// env by it), or its real path now if the env has moved since.
    pub fn container_manifest(&self) -> PathBuf {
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

    pub fn manifest_dir(&self) -> PathBuf {
        self.manifest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
    pub fn lock_path(&self) -> PathBuf {
        self.manifest_dir().join("pixi.lock")
    }
    pub fn is_pyproject(&self) -> bool {
        self.manifest
            .file_name()
            .map(|n| n == "pyproject.toml")
            .unwrap_or(false)
    }
    pub fn manifest_inside(&self) -> bool {
        is_under(&self.manifest, &self.path)
    }
    pub fn built(&self) -> bool {
        self.image().is_file()
    }
    pub fn meta(&self) -> Option<Meta> {
        read_json(&self.meta_path())
    }

    /// Write the build metadata of a new image. Only builds call this (so `image.json` is never
    /// rewritten from a stale read); the stat cache of the previous image goes, and old temp
    /// files are swept.
    pub fn save_meta(&self, meta: &Meta) -> Result<()> {
        write_json(&self.meta_path(), meta)?;
        let _ = fs::remove_file(self.art().join(STAT_CACHE));
        crate::util::remove_stale_temps(&self.art());
        Ok(())
    }
    pub fn is_active(&self) -> bool {
        // the directory identifies the env (another user's shared env may share a name)
        if let Some(dir) = std::env::var_os("CVENV_ACTIVE_DIR").filter(|d| !d.is_empty()) {
            return realpath(Path::new(&dir)) == realpath(&self.path);
        }
        std::env::var("CVENV_ACTIVE")
            .map(|a| a == self.name)
            .unwrap_or(false)
    }
    /// `cvenv rebuild` or `cvenv rebuild --env NAME`, depending on what is active.
    pub fn rebuild_hint(&self) -> String {
        if let Some(c) = &self.companion_of {
            return c.rebuild_hint.clone();
        }
        if self.is_active() {
            "cvenv rebuild".into()
        } else {
            format!("cvenv rebuild --env {}", self.selector())
        }
    }

    pub fn data(&self) -> Result<&toml::Table> {
        if let Some(d) = self.data.get() {
            return Ok(d);
        }
        if !self.is_pixi() && !self.manifest.is_file() {
            // wrapped envs: the settings file is optional
            let _ = self.data.set(toml::Table::new());
            return Ok(self.data.get().unwrap());
        }
        let text = fs::read_to_string(&self.manifest).with_context(|| {
            format!(
                "manifest of env '{}' not found: {}",
                self.name,
                self.manifest.display()
            )
        })?;
        let t: toml::Table = toml::from_str(&text)
            .map_err(|e| anyhow!("could not parse {}: {}", self.manifest.display(), e))?;
        let _ = self.data.set(t);
        Ok(self.data.get().unwrap())
    }

    /// The `[tool.cvenv]` table (pixi envs) or the whole `cvenv.toml` (wrapped envs).
    pub fn cfg(&self) -> toml::Table {
        if !self.is_pixi() {
            return self.data().cloned().unwrap_or_default();
        }
        match self.data() {
            Ok(d) => d
                .get("tool")
                .and_then(|t| t.get("cvenv"))
                .and_then(|c| c.as_table())
                .cloned()
                .unwrap_or_default(),
            // shared from a directory this user can't read: the copy kept in the env
            Err(_) => self.saved_settings().unwrap_or_default(),
        }
    }

    /// The table holding pixi keys (whole file for pixi.toml, `[tool.pixi]` for pyproject).
    pub fn pixi_table(&self) -> toml::Table {
        let d = match self.data() {
            Ok(d) => d,
            Err(_) => return toml::Table::new(),
        };
        if self.is_pyproject() {
            d.get("tool")
                .and_then(|t| t.get("pixi"))
                .and_then(|p| p.as_table())
                .cloned()
                .unwrap_or_default()
        } else {
            d.clone()
        }
    }

    /// The pixi workspace name (it names pixi's detached env directory `<name>-<hash>`).
    pub fn workspace_name(&self) -> Option<String> {
        let t = self.pixi_table();
        let name = |tab: Option<&toml::Value>| {
            tab.and_then(|w| w.get("name"))
                .and_then(|n| n.as_str())
                .map(String::from)
        };
        name(t.get("workspace"))
            .or_else(|| name(t.get("project")))
            .or_else(|| {
                // pyproject.toml: [project] name
                self.is_pyproject()
                    .then(|| self.data().ok().and_then(|d| name(d.get("project"))))
                    .flatten()
            })
    }

    pub fn cfg_str_list(&self, key: &str) -> Vec<String> {
        match self.cfg().get(key) {
            Some(toml::Value::Array(a)) => a.iter().map(toml_to_string).collect(),
            Some(toml::Value::String(s)) => vec![s.clone()],
            _ => vec![],
        }
    }
}

pub fn toml_to_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Create `<dir>/.cvenv/` with a `.gitignore` of `*`, so images, shims and logs stay out
/// of git without touching the project's own .gitignore (like uv's `.venv`).
pub fn ensure_art_dir(dir: &Path) -> Result<PathBuf> {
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

/// A valid env name derived from a directory name (`My Project` -> `My-Project`).
pub fn name_from_dir(dir: &Path) -> Option<String> {
    let base = dir.file_name()?.to_string_lossy();
    let n: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let n = n.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    valid_name(n).then(|| n.to_string())
}

pub fn valid_name(n: &str) -> bool {
    let mut chars = n.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Look up an explicit selector without falling back to the current project.
pub fn resolve_explicit(n: &str) -> Result<Env> {
    // a path selects an env by its directory (works for envs shared by other users)
    if n.contains('/') || n == "." || n == ".." {
        return Env::from_dir(&crate::util::expand(n));
    }
    let reg = load_registry()?;
    match reg.envs.get(n) {
        Some(rec) => Ok(Env::new(n, rec)),
        None => {
            let known: Vec<&str> = reg.envs.keys().map(String::as_str).collect();
            if known.is_empty() {
                crate::bail_hint!(
                    format!("create one with `cvenv init {}`", n),
                    "unknown env '{}': no envs are registered yet",
                    n
                );
            }
            crate::bail_hint!(
                format!(
                    "registered envs: {} (`cvenv envs` lists them)",
                    known.join(", ")
                ),
                "unknown env '{}'",
                n
            )
        }
    }
}

pub enum Fallback {
    DirectoryOnly,
    DirectoryOrActive,
}

/// Prefer an explicit selector, then the current directory, then an active shell.
pub fn resolve_env(name: Option<&str>, fallback: Fallback) -> Result<Env> {
    if let Some(n) = name {
        return resolve_explicit(n);
    }
    let reg = load_registry()?;
    let active = match fallback {
        Fallback::DirectoryOnly => None,
        Fallback::DirectoryOrActive => active_env(&reg),
    };
    let here = std::env::current_dir()
        .ok()
        .and_then(|cwd| env_for_dir(&cwd, &reg));
    match (active, here) {
        // the directory's env wins, as with pixi or uv: `cvenv add` in a project edits it
        (Some(a), Some(h)) => {
            if realpath(&a.path) != realpath(&h.path) {
                info(&format!(
                    "using '{}' (this directory's env), not the active '{}' (`--env {}` for that)",
                    h.name,
                    a.name,
                    a.selector()
                ));
            }
            return Ok(h);
        }
        (Some(e), None) | (None, Some(e)) => return Ok(e),
        (None, None) => {}
    }
    crate::bail_hint!(
        "pass --env NAME (or a path), activate one with `cvenv activate NAME`, or run from inside an env directory",
        "no env selected"
    )
}

/// The env activated in this shell (`CVENV_ACTIVE`, `CVENV_ACTIVE_DIR`).
fn active_env(reg: &Registry) -> Option<Env> {
    let n = std::env::var("CVENV_ACTIVE")
        .ok()
        .filter(|n| !n.is_empty())?;
    if let Ok(dir) = std::env::var("CVENV_ACTIVE_DIR") {
        if let Ok(e) = Env::from_dir(Path::new(&dir)) {
            // its registered name (maybe an alias) or its own (env.json): a registry entry
            // of that name may be another env
            let own = read_json::<EnvFile>(&e.art().join(ENV_FILE)).is_some_and(|f| f.name == n);
            if e.name == n || own {
                return Some(e);
            }
        }
    }
    if let Some(rec) = reg.envs.get(&n) {
        return Some(Env::new(&n, rec));
    }
    warn(&format!("active env '{}' is not registered any more", n));
    None
}

pub fn env_for_dir(d: &Path, reg: &Registry) -> Option<Env> {
    let d = realpath(d);
    let mut best: Option<(&String, usize)> = None;
    for (n, rec) in &reg.envs {
        let mdir = rec
            .manifest
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        for root in [&rec.path, &mdir] {
            let r = realpath(root);
            if is_under(&d, &r) {
                let len = r.as_os_str().len();
                if best.map(|b| len > b.1).unwrap_or(true) {
                    best = Some((n, len));
                }
            }
        }
    }
    best.map(|(n, _)| Env::new(n, &reg.envs[n]))
}

/// Find the env owning a shim directory (`<env>/.cvenv/bin`, possibly reached through
/// symlinks): this user's registry first, then the env's own `env.json`.
pub fn env_for_shim_dir(shim_dir: &Path) -> Option<Env> {
    let real = realpath(shim_dir);
    let env_dir = real.parent()?.parent()?.to_path_buf();
    let reg = load_registry().ok()?;
    if let Some((n, rec)) = registered_at(&reg, &env_dir) {
        return Some(Env::new(n, rec));
    }
    Env::from_dir(&env_dir).ok()
}

/// The registered env that already uses directory `path` (for `init` and `wrap`): by the
/// path as given (also an alias link), by `registered_at` (no realpath of every entry: one on
/// a hung filesystem would stall this), or by the env.json there (an env registered through a
/// link whose name differs from the directory's).
pub fn env_using_dir<'a>(reg: &'a Registry, path: &Path) -> Option<&'a String> {
    let abs = crate::util::absolute(path);
    let real = crate::util::canonical(path);
    reg.envs
        .iter()
        .find(|(_, r)| crate::util::absolute(&r.path) == abs)
        .or_else(|| registered_at(reg, &real))
        .map(|(n, _)| n)
        .or_else(|| {
            let ef = read_json::<EnvFile>(&path.join(ART_DIR).join(ENV_FILE))?;
            let (n, r) = reg.envs.get_key_value(&ef.name)?;
            (crate::util::canonical(&r.path) == real).then_some(n)
        })
}

/// The registry entry for the env directory `dir` (canonical). Cheap string comparisons
/// first; `realpath` only for entries whose last component matches, so an entry on a hung
/// or unmounted filesystem can't stall every lookup. An alias registered through a link
/// with a different last name isn't found (the env then counts as unregistered).
pub fn registered_at<'a>(reg: &'a Registry, dir: &Path) -> Option<(&'a String, &'a Record)> {
    reg.envs
        .iter()
        .find(|(_, r)| crate::util::absolute(&r.path) == dir)
        .or_else(|| {
            reg.envs
                .iter()
                .filter(|(_, r)| r.path.file_name() == dir.file_name())
                // canonical: also an entry whose directory is gone, stored through a link
                .find(|(_, r)| crate::util::canonical(&r.path) == dir)
        })
}

/// The pixi manifest `p` (a file, used as given) or in directory `p`. In a directory, a
/// `pyproject.toml` only counts if it configures pixi (`[tool.pixi]`): a plain PEP 621 /
/// Poetry / uv project gets its own pixi.toml next to it.
pub fn find_manifest(p: &Path) -> Option<PathBuf> {
    let p = absolute(p);
    if p.is_file() {
        return Some(p);
    }
    MANIFEST_NAMES
        .iter()
        .map(|n| p.join(n))
        .find(|c| c.is_file() && (!is_pyproject_path(c) || pyproject_has_pixi(c)))
}

fn is_pyproject_path(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n == "pyproject.toml")
}

/// Whether the pyproject.toml at `p` has a `[tool.pixi]` table.
pub fn pyproject_has_pixi(p: &Path) -> bool {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
        .is_some_and(|t| t.get("tool").and_then(|t| t.get("pixi")).is_some())
}

// ---------------------------------------------------------------------------
// fingerprint / staleness
// ---------------------------------------------------------------------------

fn strip_tasks(v: &mut J) {
    if let J::Object(m) = v {
        m.remove("tasks");
        if let Some(J::Object(targets)) = m.get_mut("target") {
            for t in targets.values_mut() {
                strip_tasks(t);
            }
        }
    }
}

/// The parts of the manifest that determine what ends up in the image.
pub fn deps_view(env: &Env) -> Result<J> {
    let data = serde_json::to_value(env.data()?)?;
    let pyproject = env.is_pyproject();
    let mut view = if pyproject {
        let proj = data.get("project").cloned().unwrap_or(J::Null);
        let mut sub = serde_json::Map::new();
        for k in [
            "name",
            "dependencies",
            "optional-dependencies",
            "requires-python",
        ] {
            if let Some(v) = proj.get(k) {
                sub.insert(k.into(), v.clone());
            }
        }
        json!({
            "pixi": data.get("tool").and_then(|t| t.get("pixi")).cloned().unwrap_or(json!({})),
            "project": sub,
            "dependency-groups": data.get("dependency-groups").cloned().unwrap_or(J::Null),
        })
    } else {
        let mut d = data.clone();
        if let J::Object(m) = &mut d {
            m.remove("tool");
        }
        d
    };
    {
        let pix: &mut J = if pyproject {
            view.get_mut("pixi").unwrap()
        } else {
            &mut view
        };
        for ws in ["workspace", "project"] {
            if ws == "workspace" || !pyproject {
                if let Some(J::Object(w)) = pix.get_mut(ws) {
                    for k in NON_DEP_WORKSPACE_KEYS {
                        w.remove(*k);
                    }
                }
            }
        }
        strip_tasks(pix);
        if let Some(J::Object(features)) = pix.get_mut("feature") {
            for f in features.values_mut() {
                strip_tasks(f);
            }
        }
    }
    let cfg = serde_json::to_value(env.cfg())?;
    let mut build = serde_json::Map::new();
    for k in BUILD_CFG_KEYS {
        if let Some(v) = cfg.get(*k) {
            build.insert((*k).into(), v.clone());
        }
    }
    if let J::Object(m) = &mut view {
        m.insert("__cvenv_build__".into(), J::Object(build));
        m.insert("__pixi_env__".into(), J::String(env.pixi_env.clone()));
    }
    Ok(view)
}

/// Default-feature tables that only matter to environments that include the default feature.
const DEFAULT_FEATURE_DEP_KEYS: &[&str] = &[
    "dependencies",
    "pypi-dependencies",
    "host-dependencies",
    "build-dependencies",
    "target",
];

/// The pixi environments solved together with `name` (its `solve-group`), `name` first.
fn solve_group(pix: &toml::Table, name: &str) -> Vec<String> {
    let envs = pix.get("environments").and_then(|e| e.as_table());
    let group_of = |n: &str| {
        envs.and_then(|e| e.get(n))
            .and_then(|v| v.get("solve-group"))
            .and_then(|g| g.as_str())
            .map(String::from)
    };
    let mut out = vec![name.to_string()];
    if let (Some(g), Some(envs)) = (group_of(name), envs) {
        out.extend(
            envs.keys()
                .filter(|n| *n != name && group_of(n).as_deref() == Some(g.as_str()))
                .cloned(),
        );
    }
    out
}

/// `deps_view` narrowed to pixi environment `env.pixi_env`: without the features and
/// `[environments]` entries of environments not solved with it, and without the default
/// feature's dependencies if none of those include it. Everything else stays, since a change
/// there may matter (pyproject.toml's `[project]` tables, say).
fn env_deps_view(env: &Env, mut view: J) -> J {
    let pix_t = env.pixi_table();
    let group = solve_group(&pix_t, &env.pixi_env);
    let mut features = BTreeSet::new();
    let mut with_default = false;
    for n in &group {
        let (f, d) = env_features(&pix_t, n);
        features.extend(f);
        with_default |= d;
    }
    let pix = if env.is_pyproject() {
        view.get_mut("pixi")
    } else {
        Some(&mut view)
    };
    if let Some(J::Object(p)) = pix {
        if let Some(J::Object(fs)) = p.get_mut("feature") {
            fs.retain(|k, _| features.contains(k));
        }
        if let Some(J::Object(es)) = p.get_mut("environments") {
            es.retain(|k, _| group.contains(k));
        }
        if !with_default {
            for k in DEFAULT_FEATURE_DEP_KEYS {
                p.remove(*k);
            }
        }
    }
    view
}

/// Lock formats whose `environments` entries refer to `packages` records by their first line
/// (`- conda: URL`, `- pypi: URL`); earlier ones start records with `- kind: conda`.
const ENV_LOCK_VERSIONS: &[&str] = &["6", "7"];

/// A hash of what `pixi.lock` locks for pixi environment `pixi_env`: the top-level sections
/// other than `environments` and `packages` (`version`, `platforms`), its
/// `environments.<pixi_env>` entry, and the `packages` records that entry refers to. None
/// (the whole lock decides) for a format not in `ENV_LOCK_VERSIONS`, without that entry, or
/// when a package the entry refers to has no record cvenv can find.
fn env_lock_hash(lock: &str, pixi_env: &str) -> Option<String> {
    #[derive(PartialEq)]
    enum Section {
        Other,
        Envs,
        Packages,
    }
    let mut section = Section::Other;
    let mut header = String::new();
    let mut entry = String::new();
    let mut found = false;
    let mut in_entry = false;
    let mut child_indent = None;
    // `packages` records: their first line without `- ` (`conda: URL`) and their text
    let mut records: Vec<(String, String)> = vec![];
    for line in lock.lines() {
        let t = line.trim_start();
        if t.is_empty() {
            continue;
        }
        let indent = line.len() - t.len();
        if indent == 0 && !t.starts_with("- ") {
            section = match t {
                "environments:" => Section::Envs,
                "packages:" => Section::Packages,
                _ => Section::Other,
            };
            if section == Section::Other {
                header.push_str(line);
                header.push('\n');
            }
            continue;
        }
        match section {
            Section::Other => {
                header.push_str(line);
                header.push('\n');
            }
            Section::Envs => {
                let ci = *child_indent.get_or_insert(indent);
                if indent == ci {
                    let name = t.strip_suffix(':').unwrap_or(t);
                    in_entry = name.trim_matches(|c| c == '"' || c == '\'') == pixi_env;
                    found |= in_entry;
                } else if in_entry {
                    entry.push_str(line);
                    entry.push('\n');
                }
            }
            Section::Packages => {
                if indent == 0 {
                    records.push((t[2..].to_string(), String::new()));
                }
                if let Some((_, text)) = records.last_mut() {
                    text.push_str(line);
                    text.push('\n');
                }
            }
        }
    }
    let version = header
        .lines()
        .find_map(|l| l.strip_prefix("version:"))
        .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\''));
    if !found || !version.is_some_and(|v| ENV_LOCK_VERSIONS.contains(&v)) {
        return None;
    }
    // packages, not the channel (`- url: ...`) and index (`- https://...`) lines
    let refs: BTreeSet<&str> = entry
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("- "))
        .filter(|r| r.starts_with("conda: ") || r.starts_with("pypi: "))
        .collect();
    let mut blob = format!("{header}\0{entry}\0");
    let mut matched = BTreeSet::new();
    for (key, text) in &records {
        if let Some(r) = refs.get(key.as_str()) {
            matched.insert(*r);
            blob.push_str(text);
        }
    }
    // a record missed (laid out differently) would let its changes go unnoticed
    if matched.len() != refs.len() {
        return None;
    }
    Some(sha256_bytes(blob.as_bytes()))
}

pub fn compute_fingerprint(env: &Env) -> Result<Fingerprint> {
    // serde_json maps are ordered (BTreeMap), so this serialisation is canonical.
    let view = deps_view(env)?;
    let blob = serde_json::to_string(&view)?;
    let env_blob = serde_json::to_string(&env_deps_view(env, view))?;
    let lock_path = env.lock_path();
    let lock = if lock_path.is_file() {
        Some(fs::read(&lock_path).with_context(|| format!("reading {}", lock_path.display()))?)
    } else {
        None
    };
    // no lock: the env's deps alone; an unreadable one: the whole lock decides
    let env_lock = match &lock {
        None => Some(None),
        Some(b) => std::str::from_utf8(b)
            .ok()
            .and_then(|s| env_lock_hash(s, &env.pixi_env))
            .map(Some),
    };
    Ok(Fingerprint {
        deps: sha256_bytes(blob.as_bytes()),
        lock: lock.as_deref().map(sha256_bytes),
        env: env_lock.map(|lock| EnvFingerprint {
            deps: sha256_bytes(env_blob.as_bytes()),
            lock,
        }),
    })
}

fn stat_one(p: &Path) -> Option<[i64; 2]> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p).ok()?;
    Some([
        m.mtime() * 1_000_000 + m.mtime_nsec() / 1000,
        m.size() as i64,
    ])
}

pub fn stat_sig(env: &Env) -> StatSig {
    StatSig {
        manifest: stat_one(&env.manifest),
        lock: stat_one(&env.lock_path()),
    }
}

#[derive(Default)]
pub struct Staleness {
    pub reasons: Vec<String>,
    /// The image content no longer matches the manifest/lock.
    pub changed: bool,
    pub not_built: bool,
    pub moved: bool,
}

/// Whether the env's image (and the images of the companion envs its tasks need) match the
/// manifest.
pub fn staleness(env: &Env) -> Staleness {
    let mut s = image_staleness(env);
    if !s.not_built {
        let more = crate::companion::issues(env);
        if !more.is_empty() {
            s.changed = true;
            s.reasons.extend(more);
        }
    }
    s
}

/// Whether the env's own image matches the manifest.
pub fn image_staleness(env: &Env) -> Staleness {
    let mut s = Staleness::default();
    if !env.built() {
        s.not_built = true;
        s.reasons.push(format!(
            "env '{}' has not been built yet - run `{}`",
            env.name,
            env.rebuild_hint()
        ));
        return s;
    }
    if !env.is_pixi() {
        return s;
    }
    let meta = match env.meta() {
        Some(m) => m,
        None => {
            s.changed = true;
            s.reasons.push(format!(
                "no build metadata found next to the image - run `{}`",
                env.rebuild_hint()
            ));
            return s;
        }
    };
    if meta.pixi_env != env.pixi_env {
        s.changed = true;
        s.reasons.push(format!(
            "image was built for pixi environment '{}' but the env now uses '{}'",
            meta.pixi_env, env.pixi_env
        ));
    }
    // a move that breaks nothing isn't worth a warning on every command
    let moved = moved_from(env, &meta).and_then(|old| Some((old, move_breaks(env, &meta)?)));
    if let Some((old, what)) = moved {
        s.moved = true;
        s.reasons.push(format!(
            "env was moved since it was built (from {}); it still works, but {} need `{}`",
            old.parent().unwrap_or(Path::new("?")).display(),
            what.what(),
            env.rebuild_hint()
        ));
    }
    let sig = stat_sig(env);
    // a cached signature counts only for this very image (built_at has 1 s resolution, so
    // the fingerprint must match too)
    let cache_path = env.art().join(STAT_CACHE);
    let cached = read_json::<StatCache>(&cache_path)
        .filter(|c| c.built_at == meta.built_at && c.fingerprint == meta.fingerprint);
    if sig == meta.stat || cached.as_ref().is_some_and(|c| c.stat == sig) {
        return s;
    }
    if !env.manifest.is_file() {
        s.changed = true;
        s.reasons
            .push(format!("manifest {} is missing", env.manifest.display()));
        return s;
    }
    let fp = match compute_fingerprint(env) {
        Ok(f) => f,
        Err(e) => {
            s.changed = true;
            s.reasons
                .push(format!("could not check the manifest: {:#}", e));
            return s;
        }
    };
    let manifest_name = env
        .manifest
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    // what the env's own pixi environment is made of, if the image recorded it
    let (deps_same, lock_same) = match (&meta.fingerprint.env, &fp.env) {
        (Some(m), Some(f)) => (m.deps == f.deps, m.lock == f.lock),
        _ => (
            fp.deps == meta.fingerprint.deps,
            fp.lock == meta.fingerprint.lock,
        ),
    };
    if !deps_same {
        s.changed = true;
        s.reasons.push(format!(
            "dependencies in {} changed since the image was built",
            manifest_name
        ));
    } else if !lock_same {
        s.changed = true;
        s.reasons
            .push("pixi.lock changed since the image was built".into());
    } else {
        // only irrelevant edits (tasks, description, ...): remember the new signature (never in
        // image.json: a rebuild may have replaced it since we read it)
        if env.is_owner() && crate::util::is_writable(&env.art()) {
            let c = StatCache {
                built_at: meta.built_at.clone(),
                fingerprint: meta.fingerprint.clone(),
                stat: sig,
                move_ok: cached.and_then(|c| c.move_ok),
            };
            let _ = write_json(&cache_path, &c);
        }
    }
    s
}

/// The manifest path the image of pixi env `env` was built with, if the manifest has moved
/// since: pixi finds an installed env by its manifest's (real) path.
pub fn moved_from(env: &Env, meta: &Meta) -> Option<PathBuf> {
    (env.is_pixi() && !crate::util::same_path(&meta.manifest, &env.manifest))
        .then(|| meta.manifest.clone())
}

/// Whether the move of `env` since the build of `meta` (`moved_from`) breaks part of it
/// (`move_matters`). Checked once: the owner records a harmless move in stat.json, and it is
/// only checked again when the manifest's path, the manifest or the lock change (a task or a
/// path dependency added later is found then). Others check on every command.
pub fn move_breaks(env: &Env, meta: &Meta) -> Option<MoveBreaks> {
    let path = env.art().join(STAT_CACHE);
    let cache = read_json::<StatCache>(&path)
        .filter(|c| c.built_at == meta.built_at && c.fingerprint == meta.fingerprint);
    let ok = MoveOk {
        manifest: env.manifest.clone(),
        stat: stat_sig(env),
    };
    if cache.as_ref().and_then(|c| c.move_ok.as_ref()) == Some(&ok) {
        return None;
    }
    if let Some(what) = move_matters(env) {
        return Some(what);
    }
    if env.is_owner() && crate::util::is_writable(&env.art()) {
        let mut c = cache.unwrap_or_else(|| StatCache {
            built_at: meta.built_at.clone(),
            fingerprint: meta.fingerprint.clone(),
            stat: meta.stat.clone(), // what the image was built from: matches it
            move_ok: None,
        });
        c.move_ok = Some(ok);
        let _ = write_json(&path, &c);
    }
    None
}

/// What a move since the build breaks (`move_matters`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveBreaks {
    /// pixi tasks (and the companion envs that are only there for them)
    Tasks,
    /// editable/path dependencies, found in pixi.lock
    PathDeps,
    /// maybe editable/path dependencies: pixi.lock can't be read to rule them out
    NoLock,
}

impl MoveBreaks {
    /// What needs a rebuild, for "... need `cvenv rebuild`".
    pub fn what(self) -> &'static str {
        match self {
            MoveBreaks::Tasks => "its pixi tasks",
            MoveBreaks::PathDeps => "its editable/path dependencies",
            MoveBreaks::NoLock => {
                "editable/path dependencies, if it has any (pixi.lock can't be read),"
            }
        }
    }
}

/// Whether a move since the build breaks part of a pixi env: pixi tasks (pixi finds the
/// installed env by the manifest's path), companion envs (only there for tasks) and path or
/// editable dependencies (installed by absolute path). Without a lock, assume it does.
pub fn move_matters(env: &Env) -> Option<MoveBreaks> {
    let platform = crate::cmd::init::host_platform();
    if env.companion_of.is_some() || !tasks_for(env, &env.pixi_env, platform).is_empty() {
        return Some(MoveBreaks::Tasks);
    }
    match lock_has_path_deps(&env.lock_path(), &env.pixi_env, platform) {
        Some(true) => Some(MoveBreaks::PathDeps),
        Some(false) => None,
        None => Some(MoveBreaks::NoLock),
    }
}

/// Whether pixi environment `pixi_env` on `platform` installs a dependency from a local path
/// (a pypi path or editable dependency, a conda source package): an entry `- pypi: X` /
/// `- conda: X` with no URL under `environments.<pixi_env>.packages.<platform>` in
/// `pixi.lock` (anywhere in a lock without `environments`). None if it can't be read.
pub fn lock_has_path_deps(lock: &Path, pixi_env: &str, platform: &str) -> Option<bool> {
    let s = fs::read_to_string(lock).ok()?;
    let is_path_dep = |item: &str| {
        item.strip_prefix("- pypi:")
            .or_else(|| item.strip_prefix("- conda:"))
            .is_some_and(|v| !v.contains("://"))
    };
    Some(match lock_env_items(&s, pixi_env, platform) {
        Some(items) => items.into_iter().any(is_path_dep),
        None => s.lines().any(|l| is_path_dep(l.trim_start())),
    })
}

/// The items (`- conda: URL`, `- pypi: URL`) under `environments.<pixi_env>.packages.<platform>`
/// in the text of a `pixi.lock`, or None for a lock without `environments`.
fn lock_env_items<'a>(s: &'a str, pixi_env: &str, platform: &str) -> Option<Vec<&'a str>> {
    if !s.lines().any(|l| l == "environments:") {
        return None;
    }
    let want = ["environments", pixi_env, "packages", platform];
    let mut out = vec![];
    // the mapping keys leading to the current line, with their indentation
    let mut keys: Vec<(usize, &str)> = vec![];
    for line in s.lines() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let indent = line.len() - t.len();
        if t.starts_with("- ") {
            // a sequence under a key may be indented like the key itself
            keys.retain(|(i, _)| *i <= indent);
            if keys.iter().map(|(_, k)| *k).eq(want) {
                out.push(t);
            }
        } else if let Some(k) = t.strip_suffix(':') {
            keys.retain(|(i, _)| *i < indent);
            keys.push((indent, k.trim_matches(|c| c == '"' || c == '\'')));
        } else {
            keys.retain(|(i, _)| *i < indent);
        }
    }
    Some(out)
}

/// The conda packages pixi environment `pixi_env` installs on `platform`, as named in the
/// package cache (`python-3.12.0-h0` for `.../python-3.12.0-h0.conda`).
pub fn lock_conda_packages(lock: &Path, pixi_env: &str, platform: &str) -> Vec<String> {
    let Ok(s) = fs::read_to_string(lock) else {
        return vec![];
    };
    lock_env_items(&s, pixi_env, platform)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| i.strip_prefix("- conda:"))
        .filter_map(|url| url.trim().rsplit('/').next())
        .filter_map(|f| {
            f.strip_suffix(".conda")
                .or_else(|| f.strip_suffix(".tar.bz2"))
        })
        .map(String::from)
        .collect()
}

pub fn warn_if_stale(env: &Env) {
    if std::env::var_os("CVENV_NO_STALE_WARNING").is_some() {
        return;
    }
    let s = staleness(env);
    for r in &s.reasons {
        warn(&format!("[{}] {}", env.name, r));
    }
    if s.changed && env.built() {
        warn(&format!(
            "[{}] the image does not match the manifest; run `{}` to apply the changes",
            env.name,
            env.rebuild_hint()
        ));
    }
}

/// A pixi task, as far as cvenv needs it: its name, what it depends on, and where it runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskDef {
    /// false for an alias (`{ depends-on = [...] }` without a command)
    pub has_cmd: bool,
    pub depends_on: Vec<TaskDep>,
    pub default_environment: Option<String>,
    /// pixi records it in its task cache (dependencies, inputs or outputs)
    pub writes_cache: bool,
}

/// One `depends-on` entry: `"name"` or `{ task = "name", args = [...], environment = "env" }`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TaskDep {
    pub task: String,
    pub args: Vec<String>,
    pub environment: Option<String>,
}

impl TaskDef {
    fn parse(v: &toml::Value) -> TaskDef {
        let t = match v {
            // `name = "cmd"` or `name = ["cmd", "args"]`
            toml::Value::String(_) | toml::Value::Array(_) => {
                return TaskDef {
                    has_cmd: true,
                    ..Default::default()
                }
            }
            toml::Value::Table(t) => t,
            _ => return TaskDef::default(),
        };
        let deps = t.get("depends-on").or_else(|| t.get("depends_on"));
        let depends_on = match deps {
            Some(toml::Value::String(s)) => vec![TaskDep::named(s)],
            Some(toml::Value::Array(a)) => a.iter().filter_map(TaskDep::parse).collect(),
            _ => vec![],
        };
        TaskDef {
            has_cmd: t.contains_key("cmd"),
            writes_cache: !depends_on.is_empty()
                || t.contains_key("inputs")
                || t.contains_key("outputs"),
            depends_on,
            default_environment: t
                .get("default-environment")
                .and_then(|v| v.as_str())
                .map(String::from),
        }
    }
}

impl TaskDep {
    fn named(s: &str) -> TaskDep {
        TaskDep {
            task: s.to_string(),
            args: vec![],
            environment: None,
        }
    }

    fn parse(v: &toml::Value) -> Option<TaskDep> {
        match v {
            toml::Value::String(s) => Some(TaskDep::named(s)),
            toml::Value::Table(t) => Some(TaskDep {
                task: t.get("task")?.as_str()?.to_string(),
                // positional (`["a"]`) or named (`[{ name = "a" }]`): pixi passes them in order
                args: t
                    .get("args")
                    .and_then(|a| a.as_array())
                    .map(|a| {
                        a.iter()
                            .flat_map(|x| match x {
                                toml::Value::Table(n) => n.values().map(toml_to_string).collect(),
                                other => vec![toml_to_string(other)],
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                environment: t
                    .get("environment")
                    .and_then(|e| e.as_str())
                    .map(String::from),
            }),
            _ => None,
        }
    }
}

/// Whether the `[target.SEL]` table applies on `platform` (pixi's selectors: a platform, or
/// `linux`, `osx`, `win`, `unix`).
fn target_applies(sel: &str, platform: &str) -> bool {
    let os = platform.split('-').next().unwrap_or("");
    sel == platform || sel == os || (sel == "unix" && (os == "linux" || os == "osx"))
}

/// The tasks of pixi environment `pixi_env` on `platform`: its features' tasks plus those of the
/// targets that apply there (which win over the plain ones, as in pixi).
pub fn tasks_for(env: &Env, pixi_env: &str, platform: &str) -> BTreeMap<String, TaskDef> {
    fn collect(t: &toml::Table, platform: &str, out: &mut BTreeMap<String, TaskDef>) {
        let mut add = |t: &toml::Table| {
            if let Some(tasks) = t.get("tasks").and_then(|v| v.as_table()) {
                for (name, v) in tasks {
                    out.insert(name.clone(), TaskDef::parse(v));
                }
            }
        };
        add(t);
        if let Some(targets) = t.get("target").and_then(|v| v.as_table()) {
            for (sel, tv) in targets {
                if let Some(tt) = tv.as_table().filter(|_| target_applies(sel, platform)) {
                    add(tt);
                }
            }
        }
    }
    let pix = env.pixi_table();
    let (features, with_default) = env_features(&pix, pixi_env);
    let mut out = BTreeMap::new();
    if with_default {
        collect(&pix, platform, &mut out); // the default feature: top-level tasks
    }
    if let Some(table) = pix.get("feature").and_then(|v| v.as_table()) {
        for f in &features {
            if let Some(ft) = table.get(f).and_then(|v| v.as_table()) {
                collect(ft, platform, &mut out);
            }
        }
    }
    out
}

/// The features pixi environment `name` is made of, and whether it includes the default
/// feature: `[environments] name = ["a", "b"]` or `{ features = [...], no-default-feature =
/// true }`. `default` is the default feature alone unless `[environments]` defines it.
fn env_features(pix: &toml::Table, name: &str) -> (Vec<String>, bool) {
    let strings = |v: Option<&toml::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    match pix.get("environments").and_then(|e| e.get(name)) {
        Some(toml::Value::Array(_)) => (
            strings(pix.get("environments").and_then(|e| e.get(name))),
            true,
        ),
        Some(toml::Value::Table(t)) => (
            strings(t.get("features")),
            !t.get("no-default-feature")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        ),
        _ => (vec![], true),
    }
}

/// Highest CUDA version declared in `[system-requirements]` (top level or features).
pub fn cuda_requirement(env: &Env) -> Option<String> {
    fn grab(t: &toml::Table, out: &mut Vec<String>) {
        if let Some(sr) = t.get("system-requirements").and_then(|v| v.as_table()) {
            match sr.get("cuda") {
                Some(toml::Value::String(s)) => out.push(s.clone()),
                Some(toml::Value::Table(c)) => {
                    if let Some(v) = c.get("version") {
                        out.push(toml_to_string(v));
                    }
                }
                Some(other) => out.push(toml_to_string(other)),
                None => {}
            }
        }
    }
    let pix = env.pixi_table();
    let mut vals = vec![];
    grab(&pix, &mut vals);
    // newer pixi: platforms = [{ platform = "linux-64", cuda = "12.0" }, ...]
    for ws in ["workspace", "project"] {
        if let Some(plats) = pix
            .get(ws)
            .and_then(|w| w.get("platforms"))
            .and_then(|p| p.as_array())
        {
            for p in plats {
                if let Some(c) = p.as_table().and_then(|t| t.get("cuda")) {
                    vals.push(toml_to_string(c));
                }
            }
        }
    }
    if let Some(features) = pix.get("feature").and_then(|v| v.as_table()) {
        for f in features.values() {
            if let Some(ft) = f.as_table() {
                grab(ft, &mut vals);
            }
        }
    }
    let key = |v: &String| -> Vec<u64> {
        v.split(|c: char| !c.is_ascii_digit())
            .filter_map(|x| x.parse().ok())
            .collect()
    };
    vals.into_iter().max_by(|a, b| key(a).cmp(&key(b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    fn rec(path: &Path) -> Record {
        Record {
            path: path.to_path_buf(),
            manifest: path.join("pixi.toml"),
            kind: Kind::Pixi,
            pixi_env: "default".into(),
            created: None,
        }
    }

    #[test]
    fn registration_rechecks_stale_destinations() {
        let d = TempDir::new("registration");
        let first = d.join("first");
        let other = d.join("other");
        let mut reg = Registry::default();
        reg.check_destination("ml", &other, Registration::Create)
            .unwrap();
        reg.insert("ml", rec(&first), Registration::Create).unwrap();
        let lost = reg
            .insert("ml", rec(&other), Registration::Create)
            .unwrap_err();
        let hint = &lost.downcast_ref::<crate::util::Hinted>().unwrap().hint;
        assert!(hint.contains(other.to_str().unwrap()));
        assert!(hint.contains("Remove the directory only if"));
        assert!(reg
            .insert("ml", rec(&other), Registration::Existing)
            .is_err());
        let shared = reg
            .insert("second", rec(&first), Registration::Create)
            .unwrap_err();
        let hint = &shared.downcast_ref::<crate::util::Hinted>().unwrap().hint;
        assert!(hint.contains("env 'ml' uses this directory"));
        assert_eq!(reg.envs["ml"].path, first);
        reg.insert("alias", rec(&first), Registration::Existing)
            .unwrap();
    }

    #[test]
    fn registry_lookup_by_directory() {
        let d = TempDir::new("reg");
        fs::create_dir_all(d.join("real/ml")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let real = realpath(&d.join("real/ml"));
        let mut reg = Registry::default();
        // registered under an alias, through a symlinked parent
        reg.envs.insert("alias".into(), rec(&d.join("link/ml")));
        reg.envs.insert("other".into(), rec(&d.join("real/other")));
        assert_eq!(
            registered_at(&reg, &real).map(|(n, _)| n.as_str()),
            Some("alias")
        );
        // a link with a different last name isn't followed (documented limit)
        std::os::unix::fs::symlink(&real, d.join("latest")).unwrap();
        let mut reg2 = Registry::default();
        reg2.envs.insert("v".into(), rec(&d.join("latest")));
        assert!(registered_at(&reg2, &real).is_none());
    }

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
        assert!(serde_json::to_string(&ro)
            .unwrap()
            .contains(r#""read_only":true"#));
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
        assert!(serde_json::to_string(&ef(Some(None)))
            .unwrap()
            .contains(r#""share":null"#));
        assert!(serde_json::to_string(&ef(Some(Some(spec))))
            .unwrap()
            .contains(r#""group":"lab""#));
    }

    #[test]
    fn staleness_never_rewrites_image_json() {
        let d = TempDir::new("stat");
        fs::create_dir_all(d.join(ART_DIR)).unwrap();
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\n[dependencies]\npython = \"*\"\n",
        )
        .unwrap();
        let env = Env::new("t", &rec(&d));
        fs::write(env.art().join(IMAGE_NAME), "").unwrap();
        let meta = Meta {
            pixi_env: "default".into(),
            manifest: env.manifest.clone(),
            built_at: "2026-12-03T12:00:00+0000".into(),
            fingerprint: compute_fingerprint(&env).unwrap(),
            stat: StatSig::default(), // differs from the file's: forces the slow path
            ..Default::default()
        };
        write_json(&env.meta_path(), &meta).unwrap();
        let image_json = fs::read(env.meta_path()).unwrap();
        // irrelevant edit (tasks): still up to date; the signature goes to stat.json only
        fs::write(
            &env.manifest,
            format!(
                "{}\n[tasks]\nhi = \"echo hi\"\n",
                fs::read_to_string(&env.manifest).unwrap()
            ),
        )
        .unwrap();
        let env = Env::new("t", &rec(&d));
        assert!(staleness(&env).reasons.is_empty());
        assert_eq!(fs::read(env.meta_path()).unwrap(), image_json);
        let cache: StatCache = read_json(&env.art().join(STAT_CACHE)).unwrap();
        assert_eq!(cache.stat, stat_sig(&env));
        // a cache of another image (built_at or fingerprint differ) is ignored and replaced
        for (built_at, deps) in [
            ("2026-01-01T00:00:00+0000", meta.fingerprint.deps.clone()),
            (meta.built_at.clone().as_str(), "other".to_string()),
        ] {
            let stale = StatCache {
                built_at: built_at.to_string(),
                fingerprint: Fingerprint {
                    deps,
                    lock: meta.fingerprint.lock.clone(),
                    env: meta.fingerprint.env.clone(),
                },
                stat: stat_sig(&env),
                move_ok: None,
            };
            write_json(&env.art().join(STAT_CACHE), &stale).unwrap();
            assert!(staleness(&env).reasons.is_empty());
            let c: StatCache = read_json(&env.art().join(STAT_CACHE)).unwrap();
            assert!(c.built_at == meta.built_at && c.fingerprint == meta.fingerprint);
        }
        // a new build drops the cache
        env.save_meta(&meta).unwrap();
        assert!(!env.art().join(STAT_CACHE).exists());
    }

    #[test]
    fn harmless_moves_are_checked_once() {
        let d = TempDir::new("moveonce");
        fs::create_dir_all(d.join(ART_DIR)).unwrap();
        let plat = crate::cmd::init::host_platform();
        let manifest = format!(
            "[workspace]\nname = \"t\"\nchannels = [\"conda-forge\"]\n\
             platforms = [\"{plat}\"]\n\n[dependencies]\npython = \"*\"\n"
        );
        fs::write(d.join("pixi.toml"), &manifest).unwrap();
        let lock_ok = format!(
            "version: 6\nenvironments:\n  default:\n    packages:\n      {plat}:\n      \
             - conda: https://conda.anaconda.org/conda-forge/{plat}/python-3.12.0-h0.conda\n"
        );
        let lock_path = d.join("pixi.lock");
        fs::write(&lock_path, &lock_ok).unwrap();
        let orig_mtime = fs::metadata(&lock_path).unwrap().modified().unwrap();
        let env = Env::new("t", &rec(&d));
        fs::write(env.art().join(IMAGE_NAME), "").unwrap();
        // built somewhere else: the env was copied here
        let meta = Meta {
            pixi_env: "default".into(),
            manifest: PathBuf::from("/old/place/t/pixi.toml"),
            built_at: "2026-12-03T12:00:00+0000".into(),
            fingerprint: compute_fingerprint(&env).unwrap(),
            stat: stat_sig(&env),
            ..Default::default()
        };
        write_json(&env.meta_path(), &meta).unwrap();
        let moved = |env: &Env| image_staleness(env).moved;
        assert!(!moved(&env));
        let cache: StatCache = read_json(&env.art().join(STAT_CACHE)).unwrap();
        assert_eq!(cache.move_ok.as_ref().unwrap().manifest, env.manifest);
        assert_eq!(cache.stat, meta.stat);
        // settled: overwrite pixi.lock with a path dep of identical length & mtime so
        // stat_sig matches — proves the cached move_ok skips re-reading the lock (even as root)
        let mut lock_bad = format!(
            "version: 6\nenvironments:\n  default:\n    packages:\n      {plat}:\n      - pypi: ./\n#"
        );
        assert!(lock_bad.len() < lock_ok.len());
        lock_bad.push_str(&" ".repeat(lock_ok.len() - lock_bad.len() - 1));
        lock_bad.push('\n');
        assert_eq!(lock_bad.len(), lock_ok.len());
        fs::write(&lock_path, &lock_bad).unwrap();
        fs::File::options()
            .write(true)
            .open(&lock_path)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        assert!(!moved(&env));
        // restore lock and add a task (not a dependency change): checked again, and it matters
        fs::write(&lock_path, &lock_ok).unwrap();
        fs::write(
            d.join("pixi.toml"),
            format!("{}\n[tasks]\nhi = \"echo hi\"\n", manifest),
        )
        .unwrap();
        let env = Env::new("t", &rec(&d));
        assert!(moved(&env));
        assert!(moved(&env));
    }

    #[test]
    fn plain_pyproject_is_not_a_manifest() {
        let d = TempDir::new("pyproj");
        let py = d.join("pyproject.toml");
        fs::write(&py, "[project]\nname = \"demo\"\n").unwrap();
        assert_eq!(find_manifest(&d), None); // a plain PEP 621 project
        assert_eq!(find_manifest(&py), Some(py.clone())); // explicit: used as given
        fs::write(
            &py,
            "[project]\nname = \"demo\"\n[tool.pixi.workspace]\nchannels = []\n",
        )
        .unwrap();
        assert_eq!(find_manifest(&d), Some(py.clone()));
        fs::write(d.join("pixi.toml"), "").unwrap();
        assert_eq!(find_manifest(&d), Some(d.join("pixi.toml"))); // pixi.toml first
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

    #[test]
    fn tasks_of_the_selected_environment() {
        let d = TempDir::new("tasks");
        let write = |extra: &str| {
            fs::write(
                d.join("pixi.toml"),
                format!(
                    "[workspace]\nname = \"t\"\n[tasks]\ntop = \"echo\"\n\
                     [feature.gpu.tasks]\ntrain = \"echo\"\n\
                     [feature.lint.tasks]\ncheck = \"echo\"\n{}",
                    extra
                ),
            )
            .unwrap();
        };
        let tasks = |pixi_env: &str| -> Vec<String> {
            tasks_for(&Env::new("t", &rec(&d)), pixi_env, "linux-64")
                .into_keys()
                .collect()
        };
        write("[environments]\ncuda = [\"gpu\"]\nci = { features = [\"lint\"], no-default-feature = true }\n");
        assert_eq!(tasks("default"), ["top"]); // other environments' features don't count
        assert_eq!(tasks("cuda"), ["top", "train"]);
        assert_eq!(tasks("ci"), ["check"]); // no-default-feature: no top-level tasks
        write("[environments]\ndefault = [\"gpu\"]\n");
        assert_eq!(tasks("default"), ["top", "train"]); // an explicit `default` counts
    }

    #[test]
    fn tasks_of_this_platform_only() {
        let d = TempDir::new("tplat");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tasks]\ntop = \"echo\"\n\
             [target.linux-64.tasks]\nx86 = \"echo\"\n\
             [target.linux-aarch64.tasks]\narm = \"echo\"\n\
             [target.osx-arm64.tasks]\nmac = \"echo\"\n\
             [target.unix.tasks]\nposix = \"echo\"\n\
             [target.win.tasks]\nwindows = \"echo\"\n\
             [feature.f.target.linux.tasks]\nflinux = \"echo\"\n\
             [environments]\nf = [\"f\"]\n",
        )
        .unwrap();
        let e = Env::new("t", &rec(&d));
        let names = |env: &str, plat: &str| -> Vec<String> {
            tasks_for(&e, env, plat).into_keys().collect()
        };
        assert_eq!(names("default", "linux-64"), ["posix", "top", "x86"]);
        assert_eq!(names("default", "linux-aarch64"), ["arm", "posix", "top"]);
        assert_eq!(names("f", "linux-64"), ["flinux", "posix", "top", "x86"]);
        assert_eq!(names("f", "osx-arm64"), ["mac", "posix", "top"]);
    }

    #[test]
    fn task_dependency_forms() {
        let v: toml::Table = toml::from_str(
            "plain = \"echo\"\n\
             list = [\"echo\", \"hi\"]\n\
             alias = { depends-on = [\"a\", { task = \"b\", args = [\"x\", { n = \"y\" }], environment = \"other\" }] }\n\
             one = { cmd = \"echo\", depends-on = \"a\", default-environment = \"gpu\" }\n\
             legacy = { cmd = \"echo\", depends_on = [\"a\"] }\n",
        )
        .unwrap();
        let t = |n: &str| TaskDef::parse(&v[n]);
        assert!(t("plain").has_cmd && t("list").has_cmd && t("plain").depends_on.is_empty());
        let alias = t("alias");
        assert!(!alias.has_cmd);
        assert_eq!(
            alias.depends_on,
            [
                TaskDep::named("a"),
                TaskDep {
                    task: "b".into(),
                    args: vec!["x".into(), "y".into()],
                    environment: Some("other".into()),
                },
            ]
        );
        assert_eq!(t("one").depends_on, [TaskDep::named("a")]);
        assert_eq!(t("one").default_environment.as_deref(), Some("gpu"));
        assert_eq!(t("legacy").depends_on, [TaskDep::named("a")]);
    }

    #[test]
    fn moves_matter_for_tasks_and_path_deps_only() {
        let d = TempDir::new("mmatter");
        let e = Env::new("t", &rec(&d));
        fs::write(d.join("pixi.toml"), "[workspace]\nname = \"t\"\n").unwrap();
        // no lock: can't tell
        assert_eq!(move_matters(&e), Some(MoveBreaks::NoLock));
        let plat = crate::cmd::init::host_platform();
        let other = if plat == "linux-64" {
            "linux-aarch64"
        } else {
            "linux-64"
        };
        // `default` only has URLs; `dev` (and `default` on another platform) a path dependency
        let lock = |extra: &str| {
            format!(
                "version: 6\nenvironments:\n  default:\n    channels:\n    - url: https://conda.anaconda.org/conda-forge/\n    \
                 packages:\n      {plat}:\n      \
                 - conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.0-h0.conda\n      \
                 - pypi: https://files.pythonhosted.org/packages/x/numpy-2.0-cp312.whl\n      \
                 - pypi: git+https://github.com/a/b.git?rev=1#abc\n{extra}      \
                 {other}:\n      - pypi: ./\n  \
                 dev:\n    packages:\n      {plat}:\n      - pypi: ./\n\
                 packages:\n- pypi: ./\n  name: t\n  editable: true\n"
            )
        };
        let path = d.join("pixi.lock");
        fs::write(&path, lock("")).unwrap();
        assert_eq!(lock_has_path_deps(&path, "default", plat), Some(false));
        assert_eq!(lock_has_path_deps(&path, "dev", plat), Some(true));
        assert_eq!(lock_has_path_deps(&path, "default", other), Some(true));
        assert_eq!(move_matters(&e), None);
        for dep in [
            "      - pypi: ./\n",
            "      - pypi: /src/pkg\n",
            "      - conda: .\n",
        ] {
            fs::write(&path, lock(dep)).unwrap();
            assert_eq!(move_matters(&e), Some(MoveBreaks::PathDeps), "{dep}");
        }
        // an old lock without `environments`: any path entry counts
        fs::write(&path, "version: 3\npackages:\n- kind: pypi\n- pypi: ./\n").unwrap();
        assert_eq!(move_matters(&e), Some(MoveBreaks::PathDeps));
        fs::write(&path, lock("")).unwrap();
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[tasks]\ntrain = \"python train.py\"\n",
        )
        .unwrap();
        // (a new Env: the manifest is read once)
        assert_eq!(
            move_matters(&Env::new("t", &rec(&d))),
            Some(MoveBreaks::Tasks)
        );
    }

    #[test]
    fn moved_from_resolves_symlinks() {
        let d = TempDir::new("moved");
        fs::create_dir_all(d.join("real/proj")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("home")).unwrap();
        let real_manifest = realpath(&d.join("real/proj")).join("pixi.toml");
        fs::write(&real_manifest, "[workspace]\nname = \"p\"\n").unwrap();
        // built through the symlink, now selected through its real path: not moved
        let env = Env::new(
            "p",
            &Record {
                path: d.join("real/proj"),
                manifest: real_manifest.clone(),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        let meta_via_link = Meta {
            manifest: d.join("home/proj/pixi.toml"),
            ..Default::default()
        };
        assert_eq!(moved_from(&env, &meta_via_link), None);
        // built at a different directory: reported as moved
        let meta_elsewhere = Meta {
            manifest: d.join("other/proj/pixi.toml"),
            ..Default::default()
        };
        assert_eq!(
            moved_from(&env, &meta_elsewhere),
            Some(d.join("other/proj/pixi.toml"))
        );
    }

    #[test]
    fn fingerprint_ignores_metadata_tasks_and_runtime_settings() {
        let d = TempDir::new("fp");
        let base = "[workspace]\nname = \"p\"\nversion = \"0.1.0\"\ndescription = \"old\"\n\
                    channels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\
                    [dependencies]\npython = \"3.12.*\"\n\
                    [tasks]\nhello = \"echo hi\"\n\
                    [tool.cvenv]\nunset-env = [\"LD_LIBRARY_PATH\"]\ngpu = true\n";
        fs::write(d.join("pixi.toml"), base).unwrap();
        let fp1 = compute_fingerprint(&Env::new("p", &rec(&d))).unwrap();

        // changing description, version, tasks, and runtime [tool.cvenv] keys must NOT change deps hash
        let harmless = "[workspace]\nname = \"p\"\nversion = \"9.9.9\"\ndescription = \"new\"\n\
                        channels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\
                        [dependencies]\npython = \"3.12.*\"\n\
                        [tasks]\nhello = \"echo changed\"\nother = \"true\"\n\
                        [tool.cvenv]\nunset-env = []\ngpu = false\nenv = { FOO = \"bar\" }\n";
        fs::write(d.join("pixi.toml"), harmless).unwrap();
        let fp2 = compute_fingerprint(&Env::new("p", &rec(&d))).unwrap();
        assert_eq!(fp1, fp2);

        // adding a build-time [tool.cvenv] key (post-commands) MUST change deps hash
        let with_post = format!("{harmless}post-commands = [\"echo hi\"]\n");
        fs::write(d.join("pixi.toml"), with_post).unwrap();
        let fp3 = compute_fingerprint(&Env::new("p", &rec(&d))).unwrap();
        assert_ne!(fp1.deps, fp3.deps);

        // adding a dependency MUST change deps hash
        let with_dep = harmless.replace("python = \"3.12.*\"", "python = \"3.12.*\"\nsix = \"*\"");
        fs::write(d.join("pixi.toml"), with_dep).unwrap();
        let fp4 = compute_fingerprint(&Env::new("p", &rec(&d))).unwrap();
        assert_ne!(fp1.deps, fp4.deps);

        // changing pixi.lock changes only the lock hash
        fs::write(d.join("pixi.toml"), base).unwrap();
        fs::write(d.join("pixi.lock"), "version: 6\n").unwrap();
        let fp_lock = compute_fingerprint(&Env::new("p", &rec(&d))).unwrap();
        assert_eq!(fp_lock.deps, fp1.deps);
        assert!(fp_lock.lock.is_some());
    }

    const TWO_ENV_LOCK: &str = "version: 6
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://x/python-3.12.conda
      - conda: https://x/six-1.0.conda
  old:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://x/python-3.11.conda
packages:
- conda: https://x/python-3.11.conda
  sha256: aaa
- conda: https://x/python-3.12.conda
  sha256: bbb
- conda: https://x/six-1.0.conda
  sha256: ccc
";

    #[test]
    fn env_lock_hash_covers_only_its_environment() {
        let h = |lock: &str, e: &str| env_lock_hash(lock, e);
        let old = h(TWO_ENV_LOCK, "old").unwrap();
        assert_ne!(Some(&old), h(TWO_ENV_LOCK, "default").as_ref());
        assert_eq!(h(TWO_ENV_LOCK, "nope"), None);
        // formats it can't read: the whole lock decides
        assert_eq!(
            h(&TWO_ENV_LOCK.replace("version: 6", "version: 5"), "old"),
            None
        );
        assert_eq!(
            h(&TWO_ENV_LOCK.replace("version: 6", "version: 8"), "old"),
            None
        );
        assert_eq!(h(&TWO_ENV_LOCK.replace("version: 6\n", ""), "old"), None);
        let v5 = "version: 5
environments:
  old:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://x/python-3.11.conda
packages:
- kind: conda
  name: python
  url: https://x/python-3.11.conda
  sha256: aaa
";
        assert_eq!(h(v5, "old"), None);
        assert_eq!(h(&v5.replace("version: 5", "version: 6"), "old"), None);
        // records laid out differently (indented), or one missing
        let indented = TWO_ENV_LOCK
            .replace("\n- conda:", "\n  - conda:")
            .replace("\n  sha256", "\n    sha256");
        assert_ne!(indented, TWO_ENV_LOCK);
        assert_eq!(h(&indented, "old"), None);
        let missing =
            TWO_ENV_LOCK.replace("- conda: https://x/python-3.11.conda\n  sha256: aaa\n", "");
        assert_ne!(missing, TWO_ENV_LOCK);
        assert_eq!(h(&missing, "old"), None);
        assert!(h(&missing, "default").is_some());
        // another environment's packages and records
        let other = TWO_ENV_LOCK
            .replace("six-1.0.conda", "six-1.1.conda")
            .replace("sha256: ccc", "sha256: ddd");
        assert_eq!(h(&other, "old").unwrap(), old);
        assert_ne!(h(&other, "default"), h(TWO_ENV_LOCK, "default"));
        // its own record, its channels, the lock format
        for changed in [
            TWO_ENV_LOCK.replace("sha256: aaa", "sha256: eee"),
            TWO_ENV_LOCK.replacen(
                "    - url: https://conda.anaconda.org/conda-forge/\n    packages:\n      linux-64:\n      - conda: https://x/python-3.11",
                "    - url: https://example.org/\n    packages:\n      linux-64:\n      - conda: https://x/python-3.11",
                1,
            ),
            TWO_ENV_LOCK.replace("version: 6", "version: 7"),
        ] {
            assert_ne!(changed, TWO_ENV_LOCK);
            assert_ne!(h(&changed, "old").unwrap(), old);
        }
    }

    #[test]
    fn image_staleness_is_per_pixi_environment() {
        let d = TempDir::new("envstale");
        fs::create_dir_all(d.join(ART_DIR)).unwrap();
        let manifest = |default_deps: &str, old_deps: &str, group: &str| {
            format!(
                "[workspace]\nname = \"t\"\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\
                 [dependencies]\npython = \"3.12.*\"\n{default_deps}\
                 [feature.old.dependencies]\npython = \"3.11.*\"\n{old_deps}\
                 [environments]\nold = {{ features = [\"old\"], no-default-feature = true{group} }}\n"
            )
        };
        let base = manifest("", "", "");
        let built = |pixi_env: &str| {
            let mut r = rec(&d);
            r.pixi_env = pixi_env.into();
            let env = Env::new("t", &r);
            fs::write(env.art().join(IMAGE_NAME), "").unwrap();
            let meta = Meta {
                pixi_env: pixi_env.into(),
                manifest: env.manifest.clone(),
                built_at: "2026-12-10T00:00:00+0000".into(),
                fingerprint: compute_fingerprint(&env).unwrap(),
                ..Default::default()
            };
            (env, meta)
        };
        let changed = |pixi_env: &str, meta: &Meta, toml: &str, lock: &str| {
            let mut r = rec(&d);
            r.pixi_env = pixi_env.into();
            let env = Env::new("t", &r);
            fs::write(&env.manifest, toml).unwrap();
            fs::write(env.lock_path(), lock).unwrap();
            let _ = fs::remove_file(env.art().join(STAT_CACHE));
            write_json(&env.meta_path(), meta).unwrap();
            image_staleness(&env).changed
        };
        fs::write(d.join("pixi.toml"), &base).unwrap();
        fs::write(d.join("pixi.lock"), TWO_ENV_LOCK).unwrap();
        let (_, old_meta) = built("old");
        let (_, default_meta) = built("default");
        assert!(old_meta.fingerprint.env.is_some());

        // a dependency of the default feature, locked: only `default` is stale
        let more = manifest("six = \"*\"\n", "", "");
        let more_lock = TWO_ENV_LOCK
            .replace("six-1.0.conda", "six-1.1.conda")
            .replace("sha256: ccc", "sha256: ddd");
        assert!(changed("default", &default_meta, &more, &more_lock));
        assert!(!changed("old", &old_meta, &more, &more_lock));
        // ... before the lock is updated too
        assert!(!changed("old", &old_meta, &more, TWO_ENV_LOCK));
        // an image from before per-environment fingerprints: any change counts
        let mut legacy = old_meta.clone();
        legacy.fingerprint.env = None;
        assert!(changed("old", &legacy, &more, &more_lock));
        // its own feature
        let own = manifest("", "toolz = \"*\"\n", "");
        assert!(changed("old", &old_meta, &own, TWO_ENV_LOCK));
        assert!(!changed("default", &default_meta, &own, TWO_ENV_LOCK));

        // solved together with `default`: its dependencies count
        let grouped = |deps: &str| {
            let m = manifest(deps, "", ", solve-group = \"g\"");
            m.replace(
                "[environments]\n",
                "[environments]\ndefault = { solve-group = \"g\" }\n",
            )
        };
        fs::write(d.join("pixi.toml"), grouped("")).unwrap();
        fs::write(d.join("pixi.lock"), TWO_ENV_LOCK).unwrap();
        let (_, old_meta) = built("old");
        assert!(changed(
            "old",
            &old_meta,
            &grouped("six = \"*\"\n"),
            TWO_ENV_LOCK
        ));
    }

    #[test]
    fn image_staleness_covers_missing_corrupt_and_changed_states() {
        let d = TempDir::new("istale");
        fs::create_dir_all(d.join(ART_DIR)).unwrap();
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"t\"\n[dependencies]\npython = \"*\"\n",
        )
        .unwrap();
        // not built
        let env = Env::new("t", &rec(&d));
        assert!(image_staleness(&env).not_built);

        // built without image.json
        fs::write(env.art().join(IMAGE_NAME), "").unwrap();
        let s = image_staleness(&env);
        assert!(!s.not_built && s.changed);
        assert!(s.reasons.iter().any(|r| r.contains("no build metadata")));

        // built with wrong pixi_env
        let good_meta = Meta {
            pixi_env: "other".into(),
            manifest: env.manifest.clone(),
            built_at: "2026-12-01T00:00:00+0000".into(),
            fingerprint: compute_fingerprint(&env).unwrap(),
            stat: stat_sig(&env),
            ..Default::default()
        };
        write_json(&env.meta_path(), &good_meta).unwrap();
        let s = image_staleness(&env);
        assert!(s.changed && s.reasons.iter().any(|r| r.contains("other")));

        // matching pixi_env, then manifest becomes invalid TOML
        let mut meta = good_meta;
        meta.pixi_env = "default".into();
        write_json(&env.meta_path(), &meta).unwrap();
        fs::write(d.join("pixi.toml"), "[broken").unwrap();
        let s = image_staleness(&Env::new("t", &rec(&d)));
        assert!(s.changed);

        // manifest deleted
        fs::remove_file(d.join("pixi.toml")).unwrap();
        let s = image_staleness(&Env::new("t", &rec(&d)));
        assert!(s.changed && s.reasons.iter().any(|r| r.contains("is missing")));

        // non-pixi env is never stale once built
        let mut wrec = rec(&d);
        wrec.kind = Kind::Wrap;
        let wenv = Env::new("w", &wrec);
        let s = image_staleness(&wenv);
        assert!(!s.not_built && !s.changed && !s.moved);
    }

    #[test]
    fn cuda_requirement_picks_highest_semantic_version() {
        let d = TempDir::new("cuda");
        fs::write(
            d.join("pixi.toml"),
            "[workspace]\nname = \"g\"\n\
             platforms = [{ platform = \"linux-64\", cuda = \"11.8\" }]\n\
             [system-requirements]\ncuda = \"12.2\"\n\
             [feature.hopper.system-requirements]\ncuda = { version = \"12.10\" }\n",
        )
        .unwrap();
        let e = Env::new("g", &rec(&d));
        // numeric comparison: 12.10 > 12.2 (lexicographic comparison would get this wrong)
        assert_eq!(cuda_requirement(&e).as_deref(), Some("12.10"));
    }

    #[test]
    fn env_for_dir_prefers_deepest_nested_project() {
        let d = TempDir::new("nested");
        let outer = d.join("outer");
        let inner = outer.join("sub");
        let leaf = inner.join("src");
        fs::create_dir_all(&leaf).unwrap();
        let mut reg = Registry::default();
        reg.envs.insert(
            "outer".into(),
            Record {
                path: d.join("store/outer"),
                manifest: outer.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        reg.envs.insert(
            "inner".into(),
            Record {
                path: d.join("store/inner"),
                manifest: inner.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        );
        assert_eq!(env_for_dir(&leaf, &reg).unwrap().name, "inner");
        assert_eq!(env_for_dir(&outer, &reg).unwrap().name, "outer");
        assert!(env_for_dir(&d, &reg).is_none());
    }

    #[test]
    fn valid_name_rejects_path_separators_and_leading_punctuation() {
        for ok in ["ml", "py3.12", "my_env-1", "A"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", ".hidden", "-dash", "_under", "a/b", "a b", "a:b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
