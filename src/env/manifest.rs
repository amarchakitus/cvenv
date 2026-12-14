//! Pixi manifest access, task definitions and platform requirements.

use super::Env;
use crate::util::absolute;
use anyhow::{Context, Result, anyhow};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The conda platform of this machine (new manifests default to it; an aarch64 cluster
/// can't install a manifest that only lists linux-64).
pub(crate) fn host_platform() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "linux-aarch64",
        _ => "linux-64",
    }
}

const MANIFEST_NAMES: &[&str] = &["pixi.toml", "pyproject.toml"];

impl Env {
    pub(super) fn data(&self) -> Result<&toml::Table> {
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
    pub(crate) fn cfg(&self) -> toml::Table {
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
    pub(crate) fn pixi_table(&self) -> toml::Table {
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
    pub(crate) fn workspace_name(&self) -> Option<String> {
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

    pub(crate) fn cfg_str_list(&self, key: &str) -> Vec<String> {
        match self.cfg().get(key) {
            Some(toml::Value::Array(a)) => a.iter().map(toml_to_string).collect(),
            Some(toml::Value::String(s)) => vec![s.clone()],
            _ => vec![],
        }
    }
}

pub(crate) fn toml_to_string(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
/// The pixi manifest `p` (a file, used as given) or in directory `p`. In a directory, a
/// `pyproject.toml` only counts if it configures pixi (`[tool.pixi]`): a plain PEP 621 /
/// Poetry / uv project gets its own pixi.toml next to it.
pub(crate) fn find_manifest(p: &Path) -> Option<PathBuf> {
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
pub(crate) fn pyproject_has_pixi(p: &Path) -> bool {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| toml::from_str::<toml::Table>(&s).ok())
        .is_some_and(|t| t.get("tool").and_then(|t| t.get("pixi")).is_some())
}

/// A pixi task, as far as cvenv needs it: its name, what it depends on, and where it runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TaskDef {
    /// false for an alias (`{ depends-on = [...] }` without a command)
    pub has_cmd: bool,
    pub depends_on: Vec<TaskDep>,
    pub default_environment: Option<String>,
    /// pixi records it in its task cache (dependencies, inputs or outputs)
    pub writes_cache: bool,
}

/// One `depends-on` entry: `"name"` or `{ task = "name", args = [...], environment = "env" }`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskDep {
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
                };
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
pub(crate) fn tasks_for(env: &Env, pixi_env: &str, platform: &str) -> BTreeMap<String, TaskDef> {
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
pub(super) fn env_features(pix: &toml::Table, name: &str) -> (Vec<String>, bool) {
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
pub(crate) fn cuda_requirement(env: &Env) -> Option<String> {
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
    use super::super::rec;
    use super::*;
    use crate::test_support::TempDir;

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
        write(
            "[environments]\ncuda = [\"gpu\"]\nci = { features = [\"lint\"], no-default-feature = true }\n",
        );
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
}
