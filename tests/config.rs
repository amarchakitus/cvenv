mod common;

use common::{CmdResult, TestCtx};

#[test]
fn config_set_get_unset_list_and_path_expansion() {
    let ctx = TestCtx::new("config-crud");

    // default list shows every setting and marks `store` from env
    let list = ctx.run(&["config"]);
    list.assert_ok();
    assert!(
        list.stdout
            .lines()
            .any(|l| l.starts_with("store ") && l.contains(" env CVENV_STORE "))
    );
    assert!(list.stdout.contains("backend"));

    // unset key prints an empty line on non-TTY
    let unset_get = ctx.run(&["config", "get", "backend"]);
    unset_get.assert_ok();
    assert_eq!(unset_get.stdout, "\n");

    // set and get a value (including hyphen-leading slurm-args)
    ctx.run(&["config", "set", "backend", "squashfuse"])
        .assert_ok();
    assert_eq!(
        ctx.run(&["config", "get", "backend"])
            .assert_ok()
            .stdout
            .trim(),
        "squashfuse"
    );
    ctx.run(&["config", "set", "slurm-args", "-p gpu --mem=32G"])
        .assert_ok();
    assert_eq!(
        ctx.run(&["config", "get", "slurm-args"])
            .assert_ok()
            .stdout
            .trim(),
        "-p gpu --mem=32G"
    );

    // PATH_KEYS expand `~`
    ctx.run(&["config", "set", "mount-root", "~/my-mnt"])
        .assert_ok();
    assert_eq!(
        ctx.run(&["config", "get", "mount-root"])
            .assert_ok()
            .stdout
            .trim(),
        ctx.home.join("my-mnt").display().to_string()
    );

    // unset removes it from config.json
    ctx.run(&["config", "unset", "backend"]).assert_ok();
    assert_eq!(
        ctx.run(&["config", "get", "backend"]).assert_ok().stdout,
        "\n"
    );
}

#[test]
fn config_env_var_precedence_and_empty_fallthrough() {
    let ctx = TestCtx::new("config-prec");
    ctx.run(&["config", "set", "backend", "squashfuse"])
        .assert_ok();

    let out = ctx
        .cvenv()
        .args(["config", "get", "backend"])
        .env("CVENV_BACKEND", "apptainer")
        .output()
        .unwrap();
    let r = CmdResult::new("config get backend with env", out);
    r.assert_ok();
    assert_eq!(r.stdout.trim(), "apptainer");

    // empty env var falls through to config.json
    let out = ctx
        .cvenv()
        .args(["config", "get", "backend"])
        .env("CVENV_BACKEND", "")
        .output()
        .unwrap();
    let r = CmdResult::new("config get backend with empty env", out);
    r.assert_ok();
    assert_eq!(r.stdout.trim(), "squashfuse");
}

#[test]
fn config_refuses_unknown_keys_and_invalid_values() {
    let ctx = TestCtx::new("config-bad");

    let unknown = ctx.run(&["config", "get", "no-such-key"]);
    unknown.assert_fail();
    assert!(unknown.stderr.contains("unknown key 'no-such-key'"));
    assert!(unknown.stderr.contains("hint:"));

    for (k, v, needle) in [
        ("backend", "bogus", "invalid backend"),
        ("rebuild-mode", "slurm", "invalid rebuild-mode"),
        ("mount-mode", "fuse", "invalid mount-mode"),
        ("mount-timeout", "-5", "invalid mount-timeout"),
        ("mount-retention", "nope", "invalid mount-retention"),
        ("store", "   ", "store can't be empty"),
    ] {
        let r = ctx.run(&["config", "set", k, v]);
        r.assert_fail();
        assert!(r.stderr.contains(needle), "{k}={v}: {}", r.stderr);
    }
}

#[test]
fn config_changing_store_reports_mount_root_follow_only_when_unset() {
    let ctx = TestCtx::new("config-store-mnt");
    let new_store = ctx.root.join("other-store");

    // unset CVENV_STORE so config.json controls `store` and `mount-root`
    let out = ctx
        .cvenv()
        .env_remove("CVENV_STORE")
        .args(["config", "set", "store", new_store.to_str().unwrap()])
        .output()
        .unwrap();
    let r = CmdResult::new("config set store", out);
    r.assert_ok();
    assert!(
        r.stderr.contains("the mount root follows store"),
        "{}",
        r.stderr
    );

    // once mount-root is explicitly set, changing store no longer prints that notice
    let fixed_mnt = ctx.root.join("fixed-mnt");
    ctx.run(&["config", "set", "mount-root", fixed_mnt.to_str().unwrap()])
        .assert_ok();
    let third_store = ctx.root.join("third-store");
    let out = ctx
        .cvenv()
        .env_remove("CVENV_STORE")
        .args(["config", "set", "store", third_store.to_str().unwrap()])
        .output()
        .unwrap();
    let r = CmdResult::new("config set store with fixed mount-root", out);
    r.assert_ok();
    assert!(
        !r.stderr.contains("the mount root follows store"),
        "{}",
        r.stderr
    );
}

#[test]
fn config_writes_preserve_invalid_files() {
    let ctx = TestCtx::new("invalid-config");
    let path = ctx.config.join("config.json");
    for bad in [r#"{"store":"/keep","#, "[]"] {
        std::fs::write(&path, bad).unwrap();
        for args in [
            vec!["config", "set", "backend", "auto"],
            vec!["config", "unset", "backend"],
        ] {
            let result = ctx.run(&args);
            result.assert_fail();
            assert!(
                result.stderr.contains(path.to_str().unwrap()),
                "{}",
                result.stderr
            );
            assert!(
                result
                    .stderr
                    .lines()
                    .any(|line| line == "cvenv: hint: repair or restore the file")
            );
            assert!(
                !result
                    .stderr
                    .lines()
                    .any(|line| line.starts_with("cvenv: error:") && line.contains("repair"))
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }
}

#[test]
fn list_resolves_defaults_from_the_same_snapshot_as_configured_values() {
    let ctx = TestCtx::new("config-snapshot");
    let path = ctx.config.join("config.json");
    std::fs::write(&path, r#"{"store":"/initial-store"}"#).unwrap();
    // Compression discovery runs between the store row and the derived mount root.
    ctx.fake_tool(
        "apptainer",
        r#"#!/bin/sh
echo '{"store":"/changed-store"}' > "$CVENV_CONFIG_DIR/config.json"
"#,
    );
    let output = ctx
        .cvenv()
        .env_remove("CVENV_STORE")
        .args(["config", "list"])
        .output()
        .unwrap();
    let list = CmdResult::new("config list", output);
    list.assert_ok();
    assert!(
        std::fs::read_to_string(path)
            .unwrap()
            .contains("changed-store")
    );
    assert!(
        list.stdout.contains("/initial-store/.cvenv-mnt"),
        "{}",
        list.stdout
    );
    assert!(!list.stdout.contains("/changed-store"));
}

#[test]
fn set_pbs_args_checks_them_with_a_held_test_job() {
    let ctx = TestCtx::new("config-pbs-check");
    let log = ctx.work.join("pbs-calls.txt");
    // accepts unless the account is missing, like a site that requires one
    ctx.fake_tool(
        "qsub",
        &format!(
            r#"#!/bin/sh
echo qsub "$@" >> '{log}'
case " $* " in
    *" -A "*) echo 99.server ;;
    *) echo 'qsub: You must specify an account with the -A flag' >&2; exit 32 ;;
esac
"#,
            log = log.display()
        ),
    );
    ctx.fake_tool(
        "qdel",
        &format!("#!/bin/sh\necho qdel \"$@\" >> '{}'\n", log.display()),
    );

    let ok = ctx.run(&["config", "set", "pbs-args", "-A acct -q develop"]);
    ok.assert_ok();
    assert!(
        ok.stderr
            .contains("qsub accepts pbs-args (held test job 99.server, deleted again)"),
        "{}",
        ok.stderr
    );
    // held, cvenv's defaults first, then pbs-args; and deleted
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "qsub -h -N cvenv-check -l select=1:ncpus=8:mem=32gb -l walltime=02:00:00 -A acct -q develop -- /bin/true\n\
         qdel 99.server\n"
    );

    // a rejection warns with qsub's reason, and the value is still saved
    let bad = ctx.run(&["config", "set", "pbs-args", "-q develop"]);
    bad.assert_ok();
    assert!(
        bad.stderr.contains(
            "cvenv: warning: qsub rejects a build job with these pbs-args: \
             You must specify an account with the -A flag"
        ),
        "{}",
        bad.stderr
    );
    assert_eq!(
        ctx.run(&["config", "get", "pbs-args"]).stdout.trim(),
        "-q develop"
    );

    // a test job that can't be deleted says how
    ctx.fake_tool("qdel", "#!/bin/sh\nexit 1\n");
    let r = ctx.run(&["config", "set", "pbs-args", "-A acct"]);
    r.assert_ok();
    assert!(
        r.stderr.contains("hint: delete it with `qdel 99.server`"),
        "{}",
        r.stderr
    );

    // a test job whose id qsub didn't print can't be deleted: say how to find it
    ctx.fake_tool("qsub", "#!/bin/sh\necho 'job submitted'\n");
    let r = ctx.run(&["config", "set", "pbs-args", "-A acct"]);
    r.assert_ok();
    assert!(r.stderr.contains("qsub printed no job id"), "{}", r.stderr);
    assert!(r.stderr.contains("held `cvenv-check` job"), "{}", r.stderr);

    // on a Slurm cluster (whose qsub may be a wrapper), pbs-args is for another cluster: not checked
    std::fs::remove_file(&log).unwrap();
    ctx.fake_tool(
        "qsub",
        &format!("#!/bin/sh\necho qsub >> '{}'\n", log.display()),
    );
    ctx.fake_tool("sbatch", "#!/bin/sh\nexit 0\n");
    let r = ctx.run(&["config", "set", "pbs-args", "-A acct"]);
    r.assert_ok();
    assert!(!log.exists(), "{}", r.stderr);
}

#[test]
fn set_slurm_args_checks_them_with_sbatch_test_only() {
    let ctx = TestCtx::new("config-slurm-check");
    let log = ctx.work.join("sbatch-args.txt");
    // accepts unless asked for the "bad" partition, like a cluster without it
    ctx.fake_tool(
        "sbatch",
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
case " $* " in
    *" -p bad "*) echo 'sbatch: error: invalid partition specified: bad' >&2
                  echo 'sbatch: error: Batch job submission failed: Invalid partition name specified' >&2
                  exit 1 ;;
esac
echo 'sbatch: Job 42 to start at 2026-12-14T10:00:00 using 8 processors on nodes n1 in partition cpu' >&2
"#,
            log.display()
        ),
    );

    let ok = ctx.run(&["config", "set", "slurm-args", "-p cpu --comment='my build'"]);
    ok.assert_ok();
    assert!(
        ok.stderr
            .contains("sbatch --test-only accepts slurm-args (Job 42 to start at"),
        "{}",
        ok.stderr
    );
    // cvenv's defaults first, then the words of slurm-args (shell quoting), never a real job
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "--test-only\n--cpus-per-task=8\n--mem=32G\n--time=02:00:00\n-p\ncpu\n--comment=my build\n--wrap=true\n"
    );

    // a rejection warns, with sbatch's reasons on one line, and the value is still saved
    let bad = ctx.run(&["config", "set", "slurm-args", "-p bad"]);
    bad.assert_ok();
    assert!(
        bad.stderr.contains(
            "cvenv: warning: sbatch --test-only rejects a build job with these slurm-args: \
             invalid partition specified: bad; Batch job submission failed: Invalid partition \
             name specified"
        ),
        "{}",
        bad.stderr
    );
    assert!(
        bad.stderr
            .contains("cvenv: hint: cvenv asks for --cpus-per-task=8")
    );
    assert_eq!(
        ctx.run(&["config", "get", "slurm-args"]).stdout.trim(),
        "-p bad"
    );

    // --no-check, before or after the value, doesn't run sbatch
    std::fs::remove_file(&log).unwrap();
    for args in [
        ["config", "set", "slurm-args", "-p bad", "--no-check"],
        ["config", "set", "--no-check", "slurm-args", "-p bad"],
    ] {
        let r = ctx.run(&args);
        r.assert_ok();
        assert!(!r.stderr.contains("sbatch"), "{}", r.stderr);
        assert!(!log.exists());
    }
    // other keys never run it
    ctx.run(&["config", "set", "backend", "squashfuse"])
        .assert_ok();
    assert!(!log.exists());
}
