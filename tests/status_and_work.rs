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
            // (output after the id must not kill it: cvenv reads only the first line)
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '987654;cluster1'\nsleep 0.2\necho done\n",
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
        "--batch",
        "--batch-args",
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
fn rebuild_batch_wait_on_slurm_forgets_the_finished_job() {
    let ctx = TestCtx::new("slurm-wait");
    let env_dir = ctx.seed_env(SeedEnv::pixi("swait"));
    ctx.fake_tool("sbatch", "#!/bin/sh\necho 31337\n");
    let r = ctx.run(&["rebuild", "--env", "swait", "--batch", "--wait"]);
    r.assert_ok();
    assert!(
        r.stderr.contains("build job 31337 finished"),
        "{}",
        r.stderr
    );
    assert!(!env_dir.join(".cvenv/slurm-job").exists());
}

/// Set a file's modification time to `secs` after the epoch.
fn set_mtime(p: &std::path::Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn batch_builds_keep_the_newest_logs() {
    let ctx = TestCtx::new("job-logs");
    let env_dir = ctx.seed_env(SeedEnv::pixi("logs"));
    let art = env_dir.join(".cvenv");
    for i in 1..=6u64 {
        let log = art.join(format!("build-{i}.log"));
        fs::write(&log, format!("job {i}\n")).unwrap();
        set_mtime(&log, 1_000_000 + i);
    }
    ctx.fake_tool("sbatch", "#!/bin/sh\necho 7\n");
    ctx.run(&["rebuild", "--env", "logs", "--batch"])
        .assert_ok();
    // with the new job's log, five: the four newest old ones stay
    let mut left: Vec<String> = fs::read_dir(&art)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("build-") && n.ends_with(".log"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["build-3.log", "build-4.log", "build-5.log", "build-6.log"]
    );
}

#[test]
fn log_shows_the_latest_build_log() {
    let ctx = TestCtx::new("log-cmd");
    let env_dir = ctx.seed_env(SeedEnv::pixi("lg"));
    let art = env_dir.join(".cvenv");
    let r = ctx.run(&["log", "--env", "lg"]);
    r.assert_fail();
    assert!(
        r.stderr.contains("env 'lg' has no build log yet"),
        "{}",
        r.stderr
    );
    assert!(r.stderr.contains("hint: build it with"), "{}", r.stderr);

    fs::write(art.join("build.log"), "built here\n").unwrap();
    set_mtime(&art.join("build.log"), 2_000_000);
    let r = ctx.run(&["log", "--env", "lg"]);
    r.assert_ok();
    assert_eq!(r.stdout, "built here\n");

    // a newer batch build's log wins
    fs::write(art.join("build-9.log"), "built in job 9\n").unwrap();
    set_mtime(&art.join("build-9.log"), 3_000_000);
    assert_eq!(ctx.run(&["log", "--env", "lg"]).stdout, "built in job 9\n");

    // on a tie, the batch log (its job wrote build.log too)
    set_mtime(&art.join("build.log"), 3_000_000);
    assert_eq!(ctx.run(&["log", "--env", "lg"]).stdout, "built in job 9\n");

    // a running job's own log, even when build.log is newer
    fs::write(art.join("slurm-job"), "9\n").unwrap();
    ctx.fake_tool("squeue", "#!/bin/sh\necho RUNNING\n");
    set_mtime(&art.join("build.log"), 4_000_000);
    assert_eq!(ctx.run(&["log", "--env", "lg"]).stdout, "built in job 9\n");

    // a queued job has no log yet
    fs::write(art.join("slurm-job"), "10\n").unwrap();
    ctx.fake_tool("squeue", "#!/bin/sh\necho PENDING\n");
    let r = ctx.run(&["log", "--env", "lg"]);
    r.assert_ok();
    assert!(
        r.stderr
            .contains("build job 10 hasn't started (PENDING); its log will be"),
        "{}",
        r.stderr
    );
    assert!(r.stdout.is_empty());
}

#[test]
fn log_follow_waits_for_a_queued_job() {
    let ctx = TestCtx::new("log-follow");
    let env_dir = ctx.seed_env(SeedEnv::pixi("lf"));
    let art = env_dir.join(".cvenv");
    fs::write(art.join("slurm-job"), "11\n").unwrap();
    ctx.fake_tool("squeue", "#!/bin/sh\necho PENDING\n");
    let mut child = ctx
        .cvenv()
        .args(["log", "--env", "lf", "-f"])
        .env("PATH", format!("{}:/usr/bin:/bin", ctx.fake_bin.display()))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // the job starts a moment later
    std::thread::sleep(std::time::Duration::from_millis(500));
    fs::write(art.join("build-11.log"), "job 11 started\n").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        stderr.contains("waiting for build job 11 to start"),
        "{stderr}"
    );
    assert!(stdout.contains("job 11 started"), "{stdout} / {stderr}");
}

#[test]
fn rebuild_cancel_cancels_the_build_job() {
    let ctx = TestCtx::new("cancel");
    let env_dir = ctx.seed_env(SeedEnv::pixi("cx"));
    let calls = ctx.work.join("scancel.txt");
    let r = ctx.run(&["rebuild", "--env", "cx", "--cancel"]);
    r.assert_fail();
    assert!(
        r.stderr
            .contains("env 'cx' has no queued or running build job"),
        "{}",
        r.stderr
    );

    fs::write(env_dir.join(".cvenv/slurm-job"), "55\n").unwrap();
    ctx.fake_tool("squeue", "#!/bin/sh\necho RUNNING\n");
    ctx.fake_tool(
        "scancel",
        &format!("#!/bin/sh\necho \"$@\" > '{}'\n", calls.display()),
    );
    let r = ctx.run(&["rebuild", "--env", "cx", "--cancel"]);
    r.assert_ok();
    assert!(r.stderr.contains("cancelled build job 55"), "{}", r.stderr);
    assert_eq!(fs::read_to_string(&calls).unwrap(), "55\n");
    assert!(!env_dir.join(".cvenv/slurm-job").exists());

    // build options make no sense with it
    let r = ctx.run(&["rebuild", "--env", "cx", "--cancel", "--update"]);
    r.assert_fail();
    assert!(r.stderr.contains("cannot be used with"), "{}", r.stderr);
}

#[test]
fn rebuild_pbs_submits_held_job_points_it_at_its_log_and_releases_it() {
    let ctx = TestCtx::new("work-pbs");
    let env_dir = ctx.seed_env(SeedEnv::pixi("pbsenv"));
    let log = ctx.work.join("pbs-calls.txt");
    for tool in ["qsub", "qalter", "qrls", "qdel"] {
        ctx.fake_tool(
            tool,
            &format!(
                "#!/bin/sh\necho {tool} \"$@\" >> '{}'\n{}",
                log.display(),
                if tool == "qsub" {
                    // (a site's submit filter may print notices before the id)
                    "echo 'Job charged to account acct'\necho 4242.server\n"
                } else {
                    ""
                }
            ),
        );
    }
    ctx.fake_tool(
        "qstat",
        "#!/bin/sh\necho 'Job Id: 4242.server'\necho '    job_state = Q'\n",
    );
    ctx.run(&[
        "config",
        "set",
        "--no-check",
        "pbs-args",
        "-A acct -q develop",
    ])
    .assert_ok();

    let r = ctx.run(&[
        "rebuild",
        "--env",
        "pbsenv",
        "--batch",
        "--batch-args",
        "-l walltime=00:30:00",
    ]);
    r.assert_ok();
    let art = env_dir.join(".cvenv");
    let build_log = art.join("build-4242.server.log");
    assert!(
        r.stderr.contains(&format!("log: {}", build_log.display())),
        "{}",
        r.stderr
    );

    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 3, "{calls}");
    // held, defaults < pbs-args < --batch-args, then the script
    assert!(
        lines[0].starts_with("qsub -h -V -S /bin/bash -j oe -k oed -o /dev/null "),
        "{calls}"
    );
    assert!(
        lines[0].contains("-l walltime=02:00:00 -A acct -q develop -l walltime=00:30:00 "),
        "{calls}"
    );
    assert!(lines[0].ends_with("build-job.sh"), "{calls}");
    assert_eq!(
        lines[1],
        format!("qalter -o {} 4242.server", build_log.display())
    );
    assert_eq!(lines[2], "qrls 4242.server");
    let script = fs::read_to_string(art.join("build-job.sh")).unwrap();
    assert!(script.contains("#PBS -N cvenv-build-pbsenv\n"), "{script}");
    // the script ends its log with cvenv's exit status, which --wait reads
    assert!(
        script
            .contains("\nstatus=$?\necho \"cvenv: build job exit status $status\"\nexit $status\n"),
        "{script}"
    );

    assert!(
        fs::read_to_string(art.join("pbs-job"))
            .unwrap()
            .contains("4242.server")
    );
    let info = ctx.run(&["info", "--env", "pbsenv", "--json"]).json();
    assert_eq!(info["building"], true);
    assert_eq!(info["job"], "4242.server");
    let envs = ctx.run(&["envs", "--json"]).json();
    assert_eq!(envs[0]["status"], "queued", "{envs}");
    let text = ctx.run(&["info", "--env", "pbsenv"]).stdout;
    assert!(text.contains("queued (job 4242.server)"), "{text}");

    // a second submission is refused while the job is queued
    let again = ctx.run(&["rebuild", "--env", "pbsenv", "--batch"]);
    again.assert_fail();
    assert!(
        again
            .stderr
            .contains("already being built by job 4242.server (QUEUED)"),
        "{}",
        again.stderr
    );

    // once qstat reports it finished, the job is forgotten; a job that can't be pointed at
    // its log is deleted
    ctx.fake_tool(
        "qstat",
        "#!/bin/sh\necho \"qstat: $2 Job has finished, use -x or -H\" >&2\nexit 35\n",
    );
    ctx.fake_tool(
        "qalter",
        "#!/bin/sh\necho 'qalter: illegal -o' >&2\nexit 2\n",
    );
    fs::remove_file(&log).unwrap();
    let r = ctx.run(&["rebuild", "--env", "pbsenv", "--batch"]);
    r.assert_fail();
    assert!(
        r.stderr.contains("qalter failed for job 4242.server"),
        "{}",
        r.stderr
    );
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.ends_with("qdel 4242.server\n"), "{calls}");
    // the job is recorded only once released
    assert!(!art.join("pbs-job").exists());

    // if it can't be deleted either, the user is told how
    ctx.fake_tool(
        "qdel",
        "#!/bin/sh\necho 'qdel: cannot connect to server' >&2\nexit 1\n",
    );
    let r = ctx.run(&["rebuild", "--env", "pbsenv", "--batch"]);
    r.assert_fail();
    assert!(r.stderr.contains("still queued, on hold"), "{}", r.stderr);
    assert!(
        r.stderr.contains("hint: delete it with `qdel 4242.server`"),
        "{}",
        r.stderr
    );
}

#[test]
fn rebuild_pbs_wait_polls_qstat_and_reports_how_the_build_ended() {
    let ctx = TestCtx::new("pbs-wait");
    let env_dir = ctx.seed_env(SeedEnv::pixi("waitenv"));
    let build_log = env_dir.join(".cvenv/build-77.server.log");
    ctx.fake_tool("qsub", "#!/bin/sh\necho 77.server\n");
    ctx.fake_tool("qalter", "#!/bin/sh\n");
    ctx.fake_tool("qrls", "#!/bin/sh\n");
    // the job has finished by the first poll
    ctx.fake_tool(
        "qstat",
        "#!/bin/sh\necho \"qstat: $2 Job has finished, use -x or -H\" >&2\nexit 35\n",
    );
    let wait = || ctx.run(&["rebuild", "--env", "waitenv", "--batch", "--wait"]);

    fs::write(
        &build_log,
        "cvenv: building\ncvenv: build job exit status 0\n",
    )
    .unwrap();
    let r = wait();
    r.assert_ok();
    assert!(
        r.stderr.contains("build job 77.server finished"),
        "{}",
        r.stderr
    );
    // the finished job is forgotten at once
    assert!(!env_dir.join(".cvenv/pbs-job").exists());

    fs::write(
        &build_log,
        "cvenv: error: solve failed\ncvenv: build job exit status 1\n",
    )
    .unwrap();
    let r = wait();
    r.assert_fail();
    assert!(
        r.stderr
            .contains("build job 77.server failed (exit status 1)"),
        "{}",
        r.stderr
    );

    fs::write(
        &build_log,
        "cvenv: building\n=>> PBS: job killed: walltime 7230 exceeded limit 7200\n",
    )
    .unwrap();
    let r = wait();
    r.assert_fail();
    assert!(
        r.stderr.contains("ended before the build did"),
        "{}",
        r.stderr
    );
}

#[test]
fn rebuild_mode_batch_builds_locally_inside_a_job() {
    let ctx = TestCtx::new("batch-in-job");
    ctx.seed_env(SeedEnv::pixi("injob"));
    ctx.fake_tool("qsub", "#!/bin/sh\necho qsub must not run >&2\nexit 1\n");
    ctx.run(&["config", "set", "rebuild-mode", "batch"])
        .assert_ok();
    let out = ctx
        .cvenv()
        .args(["rebuild", "--env", "injob"])
        .env("PBS_JOBID", "7.server")
        .output()
        .unwrap();
    let r = CmdResult::new("rebuild", out);
    assert!(!r.stderr.contains("qsub must not run"), "{}", r.stderr);
}

#[test]
fn batch_builds_need_a_scheduler_and_a_valid_rebuild_mode() {
    let ctx = TestCtx::new("batch-errors");
    ctx.seed_env(SeedEnv::pixi("plain"));
    let r = ctx.run(&["rebuild", "--env", "plain", "--batch"]);
    r.assert_fail();
    assert!(r.stderr.contains("no job scheduler found"), "{}", r.stderr);
    assert!(r.stderr.contains("hint:"), "{}", r.stderr);

    // a value older releases wrote (`slurm`) names the replacement
    std::fs::write(
        ctx.config.join("config.json"),
        r#"{"rebuild-mode": "slurm"}"#,
    )
    .unwrap();
    let r = ctx.run(&["rebuild", "--env", "plain"]);
    r.assert_fail();
    assert!(
        r.stderr.contains("invalid `rebuild-mode` setting 'slurm'"),
        "{}",
        r.stderr
    );
    assert!(
        r.stderr.contains("cvenv config set rebuild-mode batch"),
        "{}",
        r.stderr
    );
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
    assert!(
        run(&ctx.work, &["activate"])
            .assert_fail()
            .stderr
            .contains("no env selected")
    );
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
    assert!(
        build("fail")
            .assert_fail()
            .stderr
            .contains("mksquashfs failed")
    );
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
