//! Registration, name and path lookup, and shell selection rules.

use super::{ART_DIR, ENV_FILE, Env, EnvFile, Kind, default_pixi_env, is_pixi};
use crate::config::{config_dir, registry_path};
use crate::diagnostics::{info, warn};
use crate::util::{is_under, lock_file, read_json, read_optional_json, realpath, write_json};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Record {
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
pub(crate) struct Registry {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub envs: BTreeMap<String, Record>,
}

pub(crate) fn load_registry() -> Result<Registry> {
    let mut r: Registry = read_optional_json(&registry_path())?.unwrap_or_default();
    r.version = 1;
    Ok(r)
}

pub(crate) enum Registration {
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
            return Err(crate::diagnostics::hinted(err.to_string(), hint));
        }
        self.envs.insert(name.to_owned(), record);
        Ok(())
    }
}

/// Check the destination before creating files. Registration checks again under lock.
pub(crate) fn new_env_dir(name: &str, path: Option<String>) -> Result<PathBuf> {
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
    Env::read_descriptor(&dir)?;
    Ok(dir)
}

pub(crate) fn register(name: &str, record: Record, registration: Registration) -> Result<()> {
    update_registry(|r| r.insert(name, record, registration))
}

/// Locked read-modify-write of the registry.
pub(crate) fn update_registry<F: FnOnce(&mut Registry) -> Result<()>>(f: F) -> Result<()> {
    let _l = lock_file(
        &config_dir().join("registry.json.lock"),
        true,
        "the registry",
    )?;
    let mut reg = load_registry()?;
    f(&mut reg)?;
    write_json(&registry_path(), &reg)
}

impl Env {
    /// Read an environment descriptor and resolve any registered alias.
    pub(crate) fn from_dir(dir: &Path) -> Result<Env> {
        Self::from_dir_with_registry(dir, &load_registry()?)
    }

    fn from_dir_with_registry(dir: &Path, reg: &Registry) -> Result<Env> {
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
        // registered under its own name (the usual case: one realpath), else under an alias
        // (`cvenv register PATH --name ALIAS`)
        let own = reg
            .envs
            .get(&ef.name)
            .is_some_and(|r| realpath(&r.path) == rec.path);
        let name = if own {
            Some(ef.name.clone())
        } else {
            registered_at(reg, &rec.path).map(|(n, _)| n.clone())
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
}

/// A valid env name derived from a directory name (`My Project` -> `My-Project`).
pub(crate) fn name_from_dir(dir: &Path) -> Option<String> {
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

pub(crate) fn valid_name(n: &str) -> bool {
    let mut chars = n.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Look up an explicit selector without falling back to the current project.
pub(crate) fn resolve_explicit(n: &str) -> Result<Env> {
    resolve_explicit_in(n, &load_registry()?)
}

fn resolve_explicit_in(n: &str, reg: &Registry) -> Result<Env> {
    // a path selects an env by its directory (works for envs shared by other users)
    if n.contains('/') || n == "." || n == ".." {
        return Env::from_dir_with_registry(&crate::util::expand(n), reg);
    }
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

pub(crate) enum Fallback {
    DirectoryOnly,
    DirectoryOrActive,
}

/// Prefer an explicit selector, then the current directory, then an active shell.
pub(crate) fn resolve_env(name: Option<&str>, fallback: Fallback) -> Result<Env> {
    resolve_env_in(name, fallback, &load_registry()?)
}

pub(crate) fn resolve_env_in(
    name: Option<&str>,
    fallback: Fallback,
    reg: &Registry,
) -> Result<Env> {
    if let Some(n) = name {
        return resolve_explicit_in(n, reg);
    }
    let active = match fallback {
        Fallback::DirectoryOnly => None,
        Fallback::DirectoryOrActive => active_env(reg),
    };
    let here = std::env::current_dir()
        .ok()
        .and_then(|cwd| env_for_dir(&cwd, reg));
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
        if let Ok(e) = Env::from_dir_with_registry(Path::new(&dir), reg) {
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

fn env_for_dir(d: &Path, reg: &Registry) -> Option<Env> {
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
pub(crate) fn env_for_shim_dir(shim_dir: &Path) -> Option<Env> {
    let real = realpath(shim_dir);
    let env_dir = real.parent()?.parent()?.to_path_buf();
    // A shared shim can run from its descriptor even if the personal registry is broken.
    let reg = load_registry().unwrap_or_default();
    if let Some((n, rec)) = registered_at(&reg, &env_dir) {
        return Some(Env::new(n, rec));
    }
    Env::from_dir_with_registry(&env_dir, &reg).ok()
}

/// The registered env that already uses directory `path` (for `init` and `wrap`): by the
/// path as given (also an alias link), by `registered_at` (no realpath of every entry: one on
/// a hung filesystem would stall this), or by the env.json there (an env registered through a
/// link whose name differs from the directory's).
fn env_using_dir<'a>(reg: &'a Registry, path: &Path) -> Option<&'a String> {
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
fn registered_at<'a>(reg: &'a Registry, dir: &Path) -> Option<(&'a String, &'a Record)> {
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

#[cfg(test)]
mod tests {
    use super::super::rec;
    use super::*;
    use crate::test_support::TempDir;
    use std::fs;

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
        let hint = &lost
            .downcast_ref::<crate::diagnostics::Hinted>()
            .unwrap()
            .hint;
        assert!(hint.contains(other.to_str().unwrap()));
        assert!(hint.contains("Remove the directory only if"));
        assert!(
            reg.insert("ml", rec(&other), Registration::Existing)
                .is_err()
        );
        let shared = reg
            .insert("second", rec(&first), Registration::Create)
            .unwrap_err();
        let hint = &shared
            .downcast_ref::<crate::diagnostics::Hinted>()
            .unwrap()
            .hint;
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
