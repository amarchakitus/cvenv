mod common;

use common::{CmdResult, SeedEnv, TestCtx};
use std::fs::{self, File};
use std::os::unix::io::AsRawFd;

#[test]
fn envs_and_info_json_across_statuses() {
    let ctx = TestCtx::new("status-json");
    // empty registry -> `[]`
    assert_eq!(ctx.run(&["envs", "--json"]).json(), serde_json::json!([]));

    // 1. not-built env
    ctx.seed_env(SeedEnv::pixi("unbuilt"));

    // 2. manifest-missing env
    let mut missing = SeedEnv::pixi("gone");
    missing.omit_manifest = true;
    ctx.seed_env(missing);

    // 3. stale built env (fingerprint mismatch)
    let mut stale = SeedEnv::pixi("stale");
    stale.built = true;
    stale.deps_hash = Some("outdated-hash");
    ctx.seed_env(stale);

    // 4. wrapped built env (never stale, reports source & exec_paths)
    let mut wrapped = SeedEnv::pixi("container");
    wrapped.kind = "wrap";
    wrapped.built = true;
    wrapped.source = Some("docker://ubuntu:24.04");
    ctx.seed_env(wrapped);

    // 5. building env (held .build.lock)
    let bdir = ctx.seed_env(SeedEnv::pixi("inprog"));
    let lock = File::create(bdir.join(".cvenv/.build.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let envs = ctx.run(&["envs", "--json"]).json();
    let by_name: std::collections::BTreeMap<String, serde_json::Value> = envs
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["name"].as_str().unwrap().to_string(), e.clone()))
        .collect();
    assert_eq!(by_name["unbuilt"]["status"], "not-built");
    assert!(by_name["unbuilt"]["backend"].is_null());
    assert_eq!(by_name["gone"]["status"], "manifest-missing");
    assert_eq!(by_name["stale"]["status"], "stale");
    assert_eq!(by_name["container"]["status"], "ok");
    assert_eq!(by_name["container"]["kind"], "wrap");
    assert_eq!(by_name["inprog"]["status"], "building");

    let info = ctx.run(&["info", "--env", "container", "--json"]).json();
    assert_eq!(info["built"], true);
    assert_eq!(info["up_to_date"], true);
    assert_eq!(info["source"], "docker://ubuntu:24.04");
    assert_eq!(info["building"], false);
    assert!(info["job"].is_null());
    assert_eq!(info["commands"], 3);

    // active marker `*` appears when CVENV_ACTIVE matches
    let out = ctx
        .cvenv()
        .env("CVENV_ACTIVE", "container")
        .args(["envs"])
        .output()
        .unwrap();
    let r = CmdResult::new("envs active", out);
    r.assert_ok();
    assert!(r.stdout.contains("* container"), "{}", r.stdout);
    drop(lock);
}

#[test]
fn list_filters_pixi_packages_and_wrapped_commands() {
    let ctx = TestCtx::new("work-list");

    // unbuilt pixi env fails with rebuild hint
    ctx.seed_env(SeedEnv::pixi("unbuilt"));
    let fail = ctx.run(&["list", "--env", "unbuilt"]);
    fail.assert_fail();
    assert!(fail.stderr.contains("hint:"), "{}", fail.stderr);

    // built pixi env with packages.txt: preserves header and OR-filters patterns
    let mut spec = SeedEnv::pixi("ml");
    spec.built = true;
    spec.packages_txt = Some(
        "Package       Version  Build\n\
         python        3.12.7   h0\n\
         six           1.16.0   pyh6\n\
         iniconfig     2.0.0    pypi\n",
    );
    ctx.seed_env(spec);
    let filtered = ctx.run(&["list", "--env", "ml", "six", "iniconfig"]);
    filtered.assert_ok();
    assert!(filtered.stdout.contains("Package"));
    assert!(filtered.stdout.contains("six"));
    assert!(filtered.stdout.contains("iniconfig"));
    assert!(!filtered.stdout.contains("python"));

    // wrapped env lists its exec_paths
    let mut w = SeedEnv::pixi("w");
    w.kind = "wrap";
    w.built = true;
    w.bins = &["python", "torchrun"];
    ctx.seed_env(w);
    let wlist = ctx.run(&["list", "--env", "w", "torch"]);
    wlist.assert_ok();
    assert!(
        wlist.stdout.contains("/opt/env/bin/torchrun"),
        "{}",
        wlist.stdout
    );
    assert!(!wlist.stdout.contains("python"));
}

#[test]
fn add_remove_task_forward_to_pixi_and_refuse_wrapped_envs() {
    let ctx = TestCtx::new("work-pixi-ops");
    ctx.install_fake_pixi();
    let dir = ctx.seed_env(SeedEnv::pixi("ml"));

    // add updates manifest via fake pixi
    ctx.run(&["add", "--env", "ml", "six"]).assert_ok();
    ctx.run(&["add", "--env", "ml", "--pypi", "iniconfig"])
        .assert_ok();
    let m = fs::read_to_string(dir.join("pixi.toml")).unwrap();
    assert!(m.contains("six ="), "{m}");
    assert!(m.contains("[pypi-dependencies]"), "{m}");
    assert!(m.contains("iniconfig ="), "{m}");

    // remove and task forward --manifest-path (and `task` with no args defaults to `list`)
    let rm = ctx.run(&["rm", "--env", "ml", "six"]);
    rm.assert_ok();
    assert!(
        rm.stdout.contains("fake-pixi:remove:--manifest-path"),
        "{}",
        rm.stdout
    );

    let t = ctx.run(&["task", "--env", "ml"]);
    t.assert_ok();
    assert!(
        t.stdout.contains("fake-pixi:task:list --manifest-path"),
        "{}",
        t.stdout
    );

    // wrapped env refuses add/remove/task
    let mut w = SeedEnv::pixi("w");
    w.kind = "wrap";
    ctx.seed_env(w);
    for args in [
        &["add", "--env", "w", "six"][..],
        &["remove", "--env", "w", "six"],
        &["task", "--env", "w", "list"],
    ] {
        ctx.run(args).assert_fail();
    }
}

#[test]
fn run_exec_shell_and_rebuild_preflight_guards() {
    let ctx = TestCtx::new("work-preflight");
    ctx.install_fake_pixi();
    ctx.fake_tool("apptainer", "#!/bin/sh\nexit 0\n");
    let dir = ctx.seed_env(SeedEnv::pixi("unbuilt"));

    // run/exec/shell refuse unbuilt env with hint
    let r = ctx.run(&["run", "--env", "unbuilt", "python"]);
    r.assert_fail();
    assert!(r.stderr.contains("not been built"), "{}", r.stderr);

    let s = ctx.run(&["shell", "--env", "unbuilt"]);
    s.assert_fail();
    assert!(s.stderr.contains("not been built"), "{}", s.stderr);

    // run with no command prints usage error
    ctx.run(&["run", "--env", "unbuilt"]).assert_fail();

    // workspace .pixi/config.toml detached-environments is refused before building
    fs::create_dir_all(dir.join(".pixi")).unwrap();
    fs::write(
        dir.join(".pixi/config.toml"),
        "detached-environments = \"/nonexistent\"\n",
    )
    .unwrap();
    let reb = ctx.run(&["rebuild", "--env", "unbuilt"]);
    reb.assert_fail();
    assert!(
        reb.stderr.contains("detached-environments"),
        "{}",
        reb.stderr
    );
    assert!(reb.stderr.contains("hint:"), "{}", reb.stderr);
    fs::remove_file(dir.join(".pixi/config.toml")).unwrap();

    // pre-0.6.4 image (task_cache = false) refuses running a cached pixi task with a rebuild hint
    let mut old = SeedEnv::pixi("oldimg");
    old.built = true;
    old.task_cache = false;
    old.manifest_body = Some(
        "[workspace]\nname = \"old\"\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\
         [tasks]\nprep = \"echo prep\"\n\
         hello = { cmd = \"echo hi\", depends-on = [\"prep\"] }\n",
    );
    ctx.seed_env(old);
    let old_run = ctx.run(&["run", "--env", "oldimg", "hello"]);
    old_run.assert_fail();
    assert!(old_run.stderr.contains("task cache"), "{}", old_run.stderr);
    assert!(old_run.stderr.contains("hint:"), "{}", old_run.stderr);
}

#[test]
fn rebuild_slurm_submits_job_escapes_percent_and_records_job_id() {
    let ctx = TestCtx::new("work-slurm");
    // env directory containing '%' exercises sbatch --output escaping (`%` -> `%%`)
    let env_dir = ctx.work.join("env%50");
    let mut spec = SeedEnv::pixi("slurmenv");
    spec.path = Some(&env_dir);
    ctx.seed_env(spec);

    let args_file = ctx.work.join("sbatch-args.txt");
    ctx.fake_tool(
        "sbatch",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '987654;cluster1'\n",
            args_file.display()
        ),
    );
    ctx.fake_tool("squeue", "#!/bin/sh\necho 'PENDING'\n");
    ctx.run(&["config", "set", "slurm-args", "-p cpu --mem=8G"])
        .assert_ok();

    let r = ctx.run(&[
        "rebuild",
        "--env",
        "slurmenv",
        "--slurm",
        "--slurm-args",
        "--time=00:30:00",
        "--update",
    ]);
    r.assert_ok();

    let sbatch_args = fs::read_to_string(&args_file).unwrap();
    assert!(sbatch_args.contains("--parsable"), "{sbatch_args}");
    assert!(sbatch_args.contains("-p\ncpu\n--mem=8G"), "{sbatch_args}");
    assert!(sbatch_args.contains("--time=00:30:00"), "{sbatch_args}");
    // '%' in path is doubled for sbatch --output
    assert!(sbatch_args.contains("env%%50"), "{sbatch_args}");

    // slurm-job file records 987654 and `envs --json` reports `queued`
    let job_file = fs::read_to_string(env_dir.join(".cvenv/slurm-job")).unwrap();
    assert!(job_file.contains("987654"), "{job_file}");
    let info = ctx.run(&["info", "--env", "slurmenv", "--json"]).json();
    assert_eq!(info["building"], true);
    assert_eq!(info["job"], "987654");
}

#[test]
fn unbuilt_info_uses_quiet_backend_discovery() {
    let ctx = TestCtx::new("planned-backend");
    ctx.seed_env(SeedEnv::pixi("ml"));
    let mut wrapped = SeedEnv::pixi("wrapped");
    wrapped.kind = "wrap";
    ctx.seed_env(wrapped);
    let shows_sif = |name: &str, backend: &str| {
        let out = ctx
            .cvenv()
            .args(["info", "-n", name])
            .env("PATH", &ctx.fake_bin)
            .env("CVENV_BACKEND", backend)
            .env("CVENV_APPTAINER", "/missing")
            .output()
            .unwrap();
        let r = CmdResult::new("info", out);
        r.assert_ok();
        assert!(!r.stderr.contains("searching PATH"));
        r.stdout.contains("image.sif")
    };
    assert!(!shows_sif("ml", "auto"));
    assert!(shows_sif("wrapped", "auto"));
    assert!(shows_sif("ml", "apptainer"));
    ctx.fake_tool("singularity", "#!/bin/sh\nexit 0\n");
    assert!(shows_sif("ml", "auto"));
    assert!(!shows_sif("ml", "squashfuse"));
}

#[test]
fn directory_beats_active_but_activation_requires_a_project_or_selector() {
    let ctx = TestCtx::new("selection");
    ctx.seed_env(SeedEnv::pixi("active"));
    let here = ctx.seed_env(SeedEnv::pixi("here"));
    let run = |dir: &std::path::Path, args: &[&str]| {
        CmdResult::new(
            "selection",
            ctx.cvenv()
                .current_dir(dir)
                .env("CVENV_ACTIVE", "active")
                .args(args)
                .output()
                .unwrap(),
        )
    };
    assert_eq!(run(&here, &["info", "--json"]).json()["name"], "here");
    assert_eq!(run(&ctx.work, &["info", "--json"]).json()["name"], "active");
    assert_eq!(
        run(&ctx.work, &["info", "--json", "-n", here.to_str().unwrap()]).json()["name"],
        "here"
    );
    assert!(run(&ctx.work, &["activate"])
        .assert_fail()
        .stderr
        .contains("no env selected"));
}

#[test]
fn squash_rebuild_only_publishes_a_completed_image() {
    let ctx = TestCtx::new("squash-publish");
    let art = ctx.seed_env(SeedEnv::pixi("ml")).join(".cvenv");
    ctx.fake_tool(
        "pixi",
        r#"#!/bin/sh
set -eu
case "$1" in
  --version) echo "pixi 0.84.2" ;;
  install)
    root=$(cut -d '"' -f 2 "$PIXI_HOME/config.toml")
    mkdir -p "$root/demo/envs/default/conda-meta"
    echo "$PIXI_CACHE_DIR" > cache-path ;;
  shell-hook) echo '{"environment_variables":{"EXAMPLE":"yes"}}' ;;
  list) echo "$BUILD_LABEL" ;;
  *) exit 1 ;;
esac
"#,
    );
    ctx.fake_tool(
        "mksquashfs",
        r#"#!/bin/sh
[ "$1" = -help ] && exit 0
cat "$1/.cvenv-src/packages.txt" > "$2" || exit 1
[ "$BUILD_LABEL" != fail ]
"#,
    );
    let build = |label: &str| {
        let mut cmd = ctx.cvenv();
        cmd.args(["rebuild", "-n", "ml", "--backend", "squashfuse"])
            .env("CVENV_COMPRESSION", "gzip")
            .env("BUILD_LABEL", label);
        if label == "new" {
            cmd.env("CVENV_PIXI_CACHE", ctx.root.join("custom"));
        }
        CmdResult::new(label, cmd.output().unwrap())
    };
    build("old").assert_ok();
    let meta = || fs::read(art.join("image.json")).unwrap();
    let old = meta();
    let first: serde_json::Value = serde_json::from_slice(&old).unwrap();
    let image = art.join(first["squash_image"].as_str().unwrap());
    let mount = std::path::Path::new(first["mount_dir"].as_str().unwrap());
    let cache_path = || {
        fs::read_to_string(art.parent().unwrap().join("cache-path"))
            .unwrap()
            .trim()
            .to_owned()
    };
    assert!(std::path::Path::new(&cache_path()).starts_with(&ctx.tmp));
    assert!(build("fail")
        .assert_fail()
        .stderr
        .contains("mksquashfs failed"));
    assert_eq!(meta(), old);
    assert_eq!(fs::read_to_string(&image).unwrap(), "old\n");
    assert_eq!(
        fs::read_to_string(art.join("packages.txt")).unwrap(),
        "old\n"
    );
    build("new").assert_ok();
    assert_eq!(std::path::Path::new(&cache_path()), ctx.root.join("custom"));
    let new: serde_json::Value = serde_json::from_slice(&meta()).unwrap();
    assert_ne!(first["squash_image"], new["squash_image"]);
    assert!(mount.is_dir());
    assert!(!image.exists());
    assert_eq!(
        fs::read_to_string(art.join(new["squash_image"].as_str().unwrap())).unwrap(),
        "new\n"
    );
    assert_eq!(
        fs::read_to_string(art.join("packages.txt")).unwrap(),
        "new\n"
    );
}
