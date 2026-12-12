//! Companion envs: images for the other pixi environments that a pixi env's tasks use
//! (`depends-on = [{ task = "x", environment = "other" }]`, or `default-environment`). An image
//! holds one pixi environment, so each of those gets an ordinary pixi env image of its own in
//! `<env>/.cvenv/companions/<pixi-env>/`, built (and removed once no task uses it) by
//! `cvenv rebuild` of the env, and moved, shared and deleted with it. A separately registered env for the same manifest and pixi
//! environment serves instead, if there is one.

use crate::build::{build_env, RebuildOpts};
use crate::diagnostics::{info, warn};
use crate::env::{
    host_platform, image_staleness, load_registry, tasks_for, CompanionOf, Env, Kind, Record,
    ShareSpec, TaskDef,
};
use crate::util::remove_tree;
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};

const COMPANIONS_DIR: &str = "companions";

/// The env that runs pixi environment `pixi_env` of `primary`'s manifest.
pub(crate) fn companion(primary: &Env, pixi_env: &str) -> Env {
    companion_in(primary, pixi_env, &load_registry().unwrap_or_default())
}

fn companion_in(primary: &Env, pixi_env: &str, reg: &crate::env::Registry) -> Env {
    if let Some((n, r)) = reg.envs.iter().find(|(n, r)| {
        r.kind == Kind::Pixi
            && r.pixi_env == pixi_env
            && **n != primary.name
            && crate::util::same_path(&r.manifest, &primary.manifest)
    }) {
        return Env::new(n, r);
    }
    own_companion(primary, pixi_env)
}

/// The companion env in `primary`'s own directory.
fn own_companion(primary: &Env, pixi_env: &str) -> Env {
    let rec = Record {
        path: primary.art().join(COMPANIONS_DIR).join(pixi_env),
        manifest: primary.manifest.clone(),
        kind: Kind::Pixi,
        pixi_env: pixi_env.to_string(),
        created: None,
    };
    let mut e = Env::new(&format!("{}.{}", primary.name, pixi_env), &rec);
    e.companion_of = Some(CompanionOf {
        name: primary.name.clone(),
        rebuild_hint: primary.rebuild_hint(),
    });
    e
}

/// The companion envs of `primary` that exist on disk (whether still needed or not).
pub(crate) fn existing(primary: &Env) -> Vec<Env> {
    let Ok(rd) = std::fs::read_dir(primary.art().join(COMPANIONS_DIR)) else {
        return vec![];
    };
    let mut names: Vec<String> = rd
        .filter_map(|d| d.ok())
        .filter(|d| d.file_type().is_ok_and(|t| t.is_dir()))
        .map(|d| d.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names.iter().map(|n| own_companion(primary, n)).collect()
}

/// The pixi environments the manifest defines.
fn defined_envs(e: &Env) -> BTreeSet<String> {
    let mut out = BTreeSet::from(["default".to_string()]);
    if let Some(t) = e
        .pixi_table()
        .get("environments")
        .and_then(|v| v.as_table())
    {
        out.extend(t.keys().cloned());
    }
    out
}

/// One task run: `pixi run -e ENV TASK ARGS...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    pub env: String,
    pub task: String,
    pub args: Vec<String>,
    /// false for an alias, which only has dependencies
    pub has_cmd: bool,
    /// pixi records it in its task cache
    pub writes_cache: bool,
}

/// What `cvenv run TASK ARGS` runs: TASK of pixi environment `env` and its dependencies,
/// dependencies first and each (task, environment, args) once, as pixi orders them.
pub(crate) fn plan(e: &Env, env: &str, task: &str, args: &[String]) -> Result<Vec<Node>> {
    struct Walk<'a> {
        e: &'a Env,
        tasks: BTreeMap<String, BTreeMap<String, TaskDef>>,
        done: Vec<Node>,
        stack: Vec<(String, String)>,
    }
    impl Walk<'_> {
        fn visit(&mut self, env: &str, task: &str, args: &[String]) -> Result<()> {
            let key = (env.to_string(), task.to_string());
            if self.stack.contains(&key) {
                bail!(
                    "task '{}' depends on itself (in pixi environment '{}')",
                    task,
                    env
                );
            }
            if self
                .done
                .iter()
                .any(|n| n.env == env && n.task == task && n.args == args)
            {
                return Ok(());
            }
            let e = self.e;
            let def = self
                .tasks
                .entry(env.to_string())
                .or_insert_with(|| tasks_for(e, env, host_platform()))
                .get(task)
                .cloned();
            let Some(def) = def else {
                bail!("pixi environment '{}' has no task '{}'", env, task);
            };
            self.stack.push(key);
            for d in &def.depends_on {
                let denv = d.environment.clone().unwrap_or_else(|| env.to_string());
                self.visit(&denv, &d.task, &d.args)?;
            }
            self.stack.pop();
            self.done.push(Node {
                env: env.to_string(),
                task: task.to_string(),
                args: args.to_vec(),
                has_cmd: def.has_cmd,
                writes_cache: def.writes_cache,
            });
            Ok(())
        }
    }
    let mut w = Walk {
        e,
        tasks: BTreeMap::new(),
        done: vec![],
        stack: vec![],
    };
    w.visit(env, task, args)?;
    Ok(w.done)
}

/// The pixi environment `cvenv run NAME` runs task NAME in: the env's own, else the
/// `default-environment` the task names. None: NAME is not a task here.
pub(crate) fn task_env(e: &Env, name: &str) -> Option<String> {
    if tasks_for(e, &e.pixi_env, host_platform()).contains_key(name) {
        return Some(e.pixi_env.clone());
    }
    let defined = defined_envs(e);
    defined.iter().find_map(|env| {
        let d = tasks_for(e, env, host_platform())
            .get(name)?
            .default_environment
            .clone()?;
        (defined.contains(&d) && tasks_for(e, &d, host_platform()).contains_key(name)).then_some(d)
    })
}

/// The other pixi environments the tasks of `e` run in (and so need companion envs).
pub(crate) fn required_envs(e: &Env) -> BTreeSet<String> {
    let mut starts: Vec<(String, String)> = tasks_for(e, &e.pixi_env, host_platform())
        .into_keys()
        .map(|t| (e.pixi_env.clone(), t))
        .collect();
    // tasks of other environments that `cvenv run` reaches through their default-environment
    let own = tasks_for(e, &e.pixi_env, host_platform());
    for env in defined_envs(e) {
        for name in tasks_for(e, &env, host_platform()).into_keys() {
            if !own.contains_key(&name) {
                if let Some(d) = task_env(e, &name) {
                    starts.push((d, name));
                }
            }
        }
    }
    let defined = defined_envs(e);
    let mut out = BTreeSet::new();
    for (env, task) in starts {
        // a broken task graph is pixi's to report, when that task runs
        for n in plan(e, &env, &task, &[]).unwrap_or_default() {
            if n.env != e.pixi_env && defined.contains(&n.env) {
                out.insert(n.env);
            }
        }
    }
    out
}

/// Problems with the companion envs `e` needs, for `staleness`.
pub(crate) fn issues(e: &Env) -> Vec<String> {
    if e.companion_of.is_some() || !e.is_pixi() {
        return vec![];
    }
    required_envs(e)
        .iter()
        .filter_map(|env| {
            let c = companion(e, env);
            let s = image_staleness(&c);
            let what = if s.not_built {
                "has no image yet"
            } else if s.changed {
                "is out of date"
            } else if s.moved {
                "was built before the env moved"
            } else {
                return None;
            };
            Some(format!(
                "pixi environment '{}' (used by tasks) {} - run `{}`",
                env,
                what,
                e.rebuild_hint()
            ))
        })
        .collect()
}

/// After `primary` was built: build the companion envs its tasks need that are missing or
/// out of date, with the same backend (a registered env that serves as one and was built keeps
/// its own). With `--companions` (or `--no-cache`, which builds from
/// scratch) its own companions are built even if they are up to date; a separately registered
/// env that serves as one is left to its own rebuild (it has its own backend, maybe its owner).
pub(crate) fn build_required(primary: &Env, o: &RebuildOpts) -> Result<()> {
    let force = o.companions || o.no_cache;
    let note = |why: &str| {
        if o.companions {
            info(&format!(
                "env '{}' {}: --companions has nothing more to build",
                primary.name, why
            ));
        }
    };
    if primary.kind != Kind::Pixi {
        note("is not a pixi env (it has no companions)");
        return Ok(());
    }
    if primary.companion_of.is_some() {
        note("is itself a companion");
        return Ok(());
    }
    let required = required_envs(primary);
    if required.is_empty() {
        note("uses no other pixi environments");
    }
    for env in required {
        let c = companion(primary, &env);
        let s = image_staleness(&c);
        let own = c.companion_of.is_some();
        if force && !own && !needs_build(&s, false) {
            info(&format!(
                "pixi environment '{}' runs in env '{}', which is up to date (`{}` rebuilds it)",
                env,
                c.name,
                c.rebuild_hint()
            ));
            continue;
        }
        if !needs_build(&s, force && own) {
            continue;
        }
        info(&format!(
            "building pixi environment '{}' for the tasks of '{}' (in {})",
            env,
            primary.name,
            c.path.display()
        ));
        if c.companion_of.is_some() {
            c.ensure_art()?;
            // shared like the env it belongs to
            if let Some(spec) = primary.share_record() {
                c.set_share(spec)?;
            }
        }
        // The primary already updated the lock. A built, registered companion keeps its backend.
        build_env(
            &c,
            &RebuildOpts {
                no_cache: o.no_cache,
                keep_build_dir: o.keep_build_dir,
                incremental: o.incremental,
                backend: (own || !c.built()).then(|| primary.backend()),
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

/// Whether `cvenv rebuild` builds a companion with this staleness.
fn needs_build(s: &crate::env::Staleness, force: bool) -> bool {
    force || s.not_built || s.changed || s.moved
}

/// `cvenv share` of `primary`: its companion envs too.
pub(crate) fn share(primary: &Env, spec: Option<&ShareSpec>) -> Result<()> {
    for c in existing(primary) {
        match spec {
            Some(spec) => {
                crate::share::apply(&c, spec, true)?;
                c.set_share(Some(spec.clone()))?;
                // (to a `shared-install` copy, once recorded as shared)
                crate::runtime::write_shim_link(&c)?;
                crate::runtime::write_activate_script(&c)?;
            }
            None => crate::share::make_private(&c)?,
        }
    }
    Ok(())
}

/// Before `primary`'s files are deleted: retire its companions' squashfuse mount points.
pub(crate) fn retire(primary: &Env) {
    for c in existing(primary) {
        crate::squash::retire_image(c.meta().as_ref());
    }
}

/// Remove the companions of `primary` no task uses any more (a squashfuse mount point is
/// retired first, as for any replaced image: jobs may still use it).
pub(crate) fn remove_unused(primary: &Env) {
    let needed = required_envs(primary);
    for c in existing(primary) {
        if needed.contains(&c.pixi_env) {
            continue;
        }
        crate::squash::retire_image(c.meta().as_ref());
        remove_tree(&c.path);
        if c.path.exists() {
            warn(&format!("could not remove {}", c.path.display()));
        } else {
            info(&format!(
                "removed the image of pixi environment '{}': no task uses it any more",
                c.pixi_env
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn env_with(dir: &std::path::Path, manifest: &str) -> Env {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("pixi.toml"), manifest).unwrap();
        Env::new(
            "p",
            &Record {
                path: dir.to_path_buf(),
                manifest: dir.join("pixi.toml"),
                kind: Kind::Pixi,
                pixi_env: "default".into(),
                created: None,
            },
        )
    }

    const MANIFEST: &str = "[workspace]\nname = \"t\"\n\
        [tasks]\n\
        prep = \"echo prep\"\n\
        build = { cmd = \"echo build\", depends-on = [\"prep\", { task = \"lint\", environment = \"ci\" }] }\n\
        all = { depends-on = [\"build\", { task = \"lint\", environment = \"ci\" }] }\n\
        solo = \"echo\"\n\
        [feature.ci.tasks]\n\
        lint = { cmd = \"echo lint\", depends-on = [{ task = \"fmt\", args = [\"x\"] }] }\n\
        fmt = \"echo fmt\"\n\
        [feature.gpu.tasks]\n\
        train = { cmd = \"echo\", default-environment = \"cuda\" }\n\
        [feature.loop.tasks]\n\
        a = { cmd = \"echo\", depends-on = [\"b\"] }\n\
        b = { cmd = \"echo\", depends-on = [\"a\"] }\n\
        [environments]\n\
        ci = { features = [\"ci\"], no-default-feature = true }\n\
        cuda = [\"gpu\"]\n\
        loop = [\"loop\"]\n";

    fn node(env: &str, task: &str, args: &[&str], has_cmd: bool) -> Node {
        Node {
            env: env.into(),
            task: task.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            has_cmd,
            writes_cache: false,
        }
    }

    #[test]
    fn rebuild_builds_companions_when_stale_or_forced() {
        use crate::env::Staleness;
        let up_to_date = Staleness::default();
        assert!(!needs_build(&up_to_date, false));
        assert!(needs_build(&up_to_date, true));
        for s in [
            Staleness {
                not_built: true,
                ..Default::default()
            },
            Staleness {
                changed: true,
                ..Default::default()
            },
            Staleness {
                moved: true,
                ..Default::default()
            },
        ] {
            assert!(needs_build(&s, false));
        }
    }

    #[test]
    fn plans_run_dependencies_first_and_once() {
        let d = crate::test_support::TempDir::new("plan");
        let e = env_with(&d, MANIFEST);
        let mut all = plan(&e, "default", "all", &[]).unwrap();
        // dependencies (and inputs/outputs) put a task in pixi's task cache
        let cached: Vec<bool> = all.iter().map(|n| n.writes_cache).collect();
        assert_eq!(cached, [false, false, true, true, true]);
        all.iter_mut().for_each(|n| n.writes_cache = false);
        assert_eq!(
            all,
            [
                node("default", "prep", &[], true),
                node("ci", "fmt", &["x"], true),
                node("ci", "lint", &[], true),
                node("default", "build", &[], true),
                node("default", "all", &[], false), // lint ran once
            ]
        );
        assert_eq!(
            plan(&e, "default", "solo", &["a".into()]).unwrap(),
            [node("default", "solo", &["a"], true)]
        );
        assert!(plan(&e, "loop", "a", &[]).is_err()); // a cycle
        assert!(plan(&e, "default", "lint", &[]).is_err()); // not a task of that environment
    }

    #[test]
    fn environments_tasks_need() {
        let d = crate::test_support::TempDir::new("compreq");
        let e = env_with(&d, MANIFEST);
        assert_eq!(task_env(&e, "build").as_deref(), Some("default"));
        assert_eq!(task_env(&e, "train").as_deref(), Some("cuda")); // its default-environment
        assert_eq!(task_env(&e, "lint"), None); // only in ci, no default-environment
        assert_eq!(task_env(&e, "python"), None);
        assert_eq!(
            required_envs(&e),
            BTreeSet::from(["ci".to_string(), "cuda".to_string()])
        );
        let c = companion_in(&e, "ci", &crate::env::Registry::default());
        assert_eq!(c.name, "p.ci");
        assert_eq!(c.path, e.art().join(COMPANIONS_DIR).join("ci"));
        assert_eq!(c.manifest, e.manifest);
        assert_eq!(c.companion_of.as_ref().map(|o| o.name.as_str()), Some("p"));
        // no cross-environment tasks: nothing needed
        let e = env_with(&d, "[workspace]\nname = \"t\"\n[tasks]\nx = \"echo\"\n");
        assert!(required_envs(&e).is_empty());
    }

    #[test]
    fn plan_keeps_distinct_args_and_detects_cross_env_cycles() {
        let d = crate::test_support::TempDir::new("plan-edge");
        let e = env_with(
            &d,
            "[workspace]\nname = \"p\"\n\
             [tasks]\n\
             step = \"echo\"\n\
             both = { depends-on = [{ task = \"step\", args = [\"a\"] }, { task = \"step\", args = [\"b\"] }, { task = \"step\", args = [\"a\"] }] }\n\
             x1 = { cmd = \"echo\", depends-on = [{ task = \"x2\", environment = \"other\" }] }\n\
             self_loop = { cmd = \"echo\", depends-on = [\"self_loop\"] }\n\
             [feature.other.tasks]\n\
             x2 = { cmd = \"echo\", depends-on = [{ task = \"x1\", environment = \"default\" }] }\n\
             [environments]\n\
             other = { features = [\"other\"], no-default-feature = true }\n",
        );
        let steps = plan(&e, "default", "both", &[]).unwrap();
        let step_args: Vec<&[String]> = steps
            .iter()
            .filter(|n| n.task == "step")
            .map(|n| n.args.as_slice())
            .collect();
        // distinct args both run; duplicate ("a") runs once
        assert_eq!(
            step_args,
            vec![&["a".to_string()][..], &["b".to_string()][..]]
        );
        assert!(plan(&e, "default", "x1", &[]).is_err());
        assert!(plan(&e, "default", "self_loop", &[]).is_err());
    }

    #[test]
    fn companion_reuses_registered_env_and_removes_unused() {
        let d = crate::test_support::TempDir::new("comp-reuse");
        let e = env_with(&d, MANIFEST);
        let mut reg = crate::env::Registry::default();
        let shared_ci_dir = d.join("my-ci");
        fs::create_dir_all(&shared_ci_dir).unwrap();
        reg.envs.insert(
            "my-ci".into(),
            Record {
                path: shared_ci_dir.clone(),
                manifest: e.manifest.clone(),
                kind: Kind::Pixi,
                pixi_env: "ci".into(),
                created: None,
            },
        );
        // reuses the separately registered Pixi env for the same manifest & pixi_env
        let reused = companion_in(&e, "ci", &reg);
        assert_eq!(reused.name, "my-ci");
        assert_eq!(reused.path, shared_ci_dir);
        assert!(reused.companion_of.is_none());

        // existing() and remove_unused()
        let ci_dir = e.art().join(COMPANIONS_DIR).join("ci");
        let stale_dir = e.art().join(COMPANIONS_DIR).join("obsolete");
        fs::create_dir_all(&ci_dir).unwrap();
        fs::create_dir_all(&stale_dir).unwrap();
        fs::write(stale_dir.join("marker"), "x").unwrap();
        let names: Vec<String> = existing(&e).into_iter().map(|c| c.pixi_env).collect();
        assert_eq!(names, ["ci", "obsolete"]);
        remove_unused(&e);
        assert!(ci_dir.is_dir());
        assert!(!stale_dir.exists());
    }
}
