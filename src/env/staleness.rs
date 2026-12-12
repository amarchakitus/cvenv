//! Build fingerprints, lockfile dependencies and checks after a move.

use super::{tasks_for, Env, Meta};
use crate::diagnostics::warn;
use crate::util::{read_json, sha256_bytes, write_json};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::manifest::env_features;

/// `<env>/.cvenv/stat.json`: manifest/lock stat signature known to match the image, so the
/// staleness check can skip re-hashing (kept out of image.json, which only builds write).
pub(super) const STAT_CACHE: &str = "stat.json";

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
pub(crate) const BUILD_CFG_KEYS: &[&str] = &["base-image", "post-commands"];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub(crate) struct Fingerprint {
    pub deps: String,
    pub lock: Option<String>,
    /// The same for the env's pixi environment alone, which changes to other environments of
    /// the manifest leave as they are. Absent in images built before it existed and for a lock
    /// cvenv can't read: then `deps` and `lock` decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<EnvFingerprint>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub(crate) struct EnvFingerprint {
    pub deps: String,
    pub lock: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub(crate) struct StatSig {
    pub manifest: Option<[i64; 2]>,
    pub lock: Option<[i64; 2]>,
}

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
fn deps_view(env: &Env) -> Result<J> {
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

pub(crate) fn compute_fingerprint(env: &Env) -> Result<Fingerprint> {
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

pub(crate) fn stat_sig(env: &Env) -> StatSig {
    StatSig {
        manifest: stat_one(&env.manifest),
        lock: stat_one(&env.lock_path()),
    }
}

#[derive(Default)]
pub(crate) struct Staleness {
    pub reasons: Vec<String>,
    /// The image content no longer matches the manifest/lock.
    pub changed: bool,
    pub not_built: bool,
    pub moved: bool,
}

/// Whether the env's image (and the images of the companion envs its tasks need) match the
/// manifest.
pub(crate) fn staleness(env: &Env, registry: Option<&super::Registry>) -> Result<Staleness> {
    let mut s = image_staleness(env);
    if !s.not_built {
        let more = crate::companion::issues(env, registry)?;
        if !more.is_empty() {
            s.changed = true;
            s.reasons.extend(more);
        }
    }
    Ok(s)
}

/// Whether the env's own image matches the manifest.
pub(crate) fn image_staleness(env: &Env) -> Staleness {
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
pub(crate) fn moved_from(env: &Env, meta: &Meta) -> Option<PathBuf> {
    (env.is_pixi() && !crate::util::same_path(&meta.manifest, &env.manifest))
        .then(|| meta.manifest.clone())
}

/// Whether the move of `env` since the build of `meta` (`moved_from`) breaks part of it
/// (`move_matters`). Checked once: the owner records a harmless move in stat.json, and it is
/// only checked again when the manifest's path, the manifest or the lock change (a task or a
/// path dependency added later is found then). Others check on every command.
pub(crate) fn move_breaks(env: &Env, meta: &Meta) -> Option<MoveBreaks> {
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
pub(crate) enum MoveBreaks {
    /// pixi tasks (and the companion envs that are only there for them)
    Tasks,
    /// editable/path dependencies, found in pixi.lock
    PathDeps,
    /// maybe editable/path dependencies: pixi.lock can't be read to rule them out
    NoLock,
}

impl MoveBreaks {
    /// What needs a rebuild, for "... need `cvenv rebuild`".
    pub(crate) fn what(self) -> &'static str {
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
fn move_matters(env: &Env) -> Option<MoveBreaks> {
    let platform = crate::env::host_platform();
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
fn lock_has_path_deps(lock: &Path, pixi_env: &str, platform: &str) -> Option<bool> {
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
pub(crate) fn lock_conda_packages(lock: &Path, pixi_env: &str, platform: &str) -> Vec<String> {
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

pub(crate) fn warn_if_stale(env: &Env) -> Result<()> {
    if std::env::var_os("CVENV_NO_STALE_WARNING").is_some() {
        return Ok(());
    }
    let s = staleness(env, None)?;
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::rec;
    use super::super::Kind;
    use super::*;
    use crate::env::{Record, ART_DIR, IMAGE_NAME};
    use crate::test_support::TempDir;
    use crate::util::realpath;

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
        assert!(staleness(&env, None).unwrap().reasons.is_empty());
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
            assert!(staleness(&env, None).unwrap().reasons.is_empty());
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
        let plat = crate::env::host_platform();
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
    fn moves_matter_for_tasks_and_path_deps_only() {
        let d = TempDir::new("mmatter");
        let e = Env::new("t", &rec(&d));
        fs::write(d.join("pixi.toml"), "[workspace]\nname = \"t\"\n").unwrap();
        // no lock: can't tell
        assert_eq!(move_matters(&e), Some(MoveBreaks::NoLock));
        let plat = crate::env::host_platform();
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
}
