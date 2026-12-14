mod common;

use common::{CmdResult, TestCtx, CVENV_BIN};

#[test]
fn top_level_help_version_and_agent_guide() {
    let ctx = TestCtx::new("dispatch-top");
    for args in [
        &[][..],
        &["-h"],
        &["--help"],
        &["help"],
        &["help", "help"],
        &["help", "-h"],
    ] {
        let r = ctx.run(args);
        r.assert_ok();
        assert!(r.stdout.contains("Usage: cvenv <COMMAND>"), "{:?}", args);
    }
    for args in [&["-V"][..], &["--version"], &["version"]] {
        let r = ctx.run(args);
        r.assert_ok();
        assert_eq!(
            r.stdout.trim(),
            format!("cvenv {}", env!("CARGO_PKG_VERSION"))
        );
    }
    let guide = ctx.run(&["agent-guide"]);
    guide.assert_ok();
    assert!(guide.stdout.contains("cvenv"));
}

#[test]
fn help_subcommand_aliases_and_pass_through_help_need_no_env() {
    let ctx = TestCtx::new("dispatch-help");
    // help <cmd> rewrites to <cmd> --help, including `help self` -> `self-update --help`
    let self_help = ctx.run(&["help", "self"]);
    self_help.assert_ok();
    assert!(self_help.stdout.contains("--verify-attestation"));

    let shell_help = ctx.run(&["help", "shell"]);
    shell_help.assert_ok();
    assert!(shell_help.stdout.contains("Usage: cvenv shell"));

    // pass-through commands print help cleanly without any active or registered env
    for (args, needle) in [
        (&["run", "--help"][..], "Usage: cvenv run"),
        (&["exec", "--help"], "Usage: cvenv exec"),
        (&["shell", "--help"], "Usage: cvenv shell"),
        (&["add", "--help"], "Usage: cvenv add"),
        (&["remove", "--help"], "Usage: cvenv remove"),
        (&["rm", "--help"], "Usage: cvenv remove"),
        (&["list", "--help"], "Usage: cvenv list"),
    ] {
        let r = ctx.run(args);
        r.assert_ok();
        assert!(r.stdout.contains(needle), "{:?}: {}", args, r.stdout);
    }

    // aliases resolve cleanly
    ctx.run(&["build", "--help"]).assert_ok();
    ctx.run(&["mv", "--help"]).assert_ok();
    ctx.run(&["self", "update", "--help"]).assert_ok();
    ctx.run(&["config", "show"]).assert_ok();
}

#[test]
fn cli_flag_conflicts_and_value_validation() {
    let ctx = TestCtx::new("dispatch-conflicts");
    for (args, needle) in [
        (
            &["share", "demo", "--private", "--world"][..],
            "cannot be used with",
        ),
        (
            &["share", "demo", "--private", "--group", "g"],
            "cannot be used with",
        ),
        (
            &["share", "demo", "--private", "--writable"],
            "cannot be used with",
        ),
        (&["rebuild", "--batch", "--local"], "cannot be used with"),
        (&["rebuild", "--backend", "podman"], "invalid value"),
        (
            &["wrap-install", "demo", "/tmp", "--backend", "podman"],
            "invalid value",
        ),
        (&["init", "demo", "--vcs", "hg"], "invalid value"),
        (&["no-such-command"], "unrecognized subcommand"),
    ] {
        let r = ctx.run(args);
        assert_eq!(
            r.code, 2,
            "expected clap parse error (exit 2) for {:?}, got {}\nstderr: {}",
            args, r.code, r.stderr
        );
        assert!(
            r.stderr.contains(needle),
            "expected {:?} in stderr for {:?}, got:\n{}",
            needle,
            args,
            r.stderr
        );
    }
}

#[test]
fn shell_init_validates_shell_and_skips_eval_on_help() {
    let ctx = TestCtx::new("shell-init");
    for args in [
        &["shell-init"][..],
        &["shell-init", "bash"],
        &["shell-init", "zsh"],
        &["shell-init", "/usr/bin/zsh"],
    ] {
        let r = ctx.run(args);
        r.assert_ok();
        assert!(r.stdout.contains("cvenv()"));
    }

    let bad = ctx.run(&["shell-init", "fish"]);
    bad.assert_fail();
    assert!(bad.stderr.contains("supports bash and zsh, not fish"));
    assert!(bad.stderr.contains("hint:"));

    // Real bash executing `eval "$(cvenv shell-init)"` must not eval help text
    let out = ctx
        .cmd_bin("bash")
        .args([
            "--noprofile",
            "--norc",
            "-c",
            "eval \"$(\"$1\" shell-init)\"; cvenv activate --help && cvenv deactivate -h",
            "sh",
            CVENV_BIN,
        ])
        .output()
        .unwrap();
    let r = CmdResult::new("bash shell-init help", out);
    r.assert_ok();
    assert!(r.stdout.contains("Usage: cvenv activate"), "{}", r.stdout);
}

#[test]
fn unset_env_helper_strips_host_entries_and_carriers() {
    let ctx = TestCtx::new("unset-env-bin");
    // Host entry removed from colon-separated LD_LIBRARY_PATH, container entry kept;
    // plain host variable unset; carrier variables removed from child env.
    let out = ctx
        .cvenv()
        .args([
            "__unset-env",
            "LD_LIBRARY_PATH",
            "HOST_ONLY",
            "CLEANENV_VAR",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s|%s|%s|%s' \"${LD_LIBRARY_PATH-UNSET}\" \"${HOST_ONLY-UNSET}\" \"${CLEANENV_VAR-UNSET}\" \"${CVENV_UNSET_HOST_LD_LIBRARY_PATH-GONE}\"",
        ])
        .env("LD_LIBRARY_PATH", "/host/lib:/.singularity.d/libs")
        .env("CVENV_UNSET_HOST_LD_LIBRARY_PATH", "/host/lib")
        .env("HOST_ONLY", "from-host")
        .env("CVENV_UNSET_HOST_HOST_ONLY", "from-host")
        // CLEANENV_VAR has no carrier (as under apptainer --cleanenv): stays untouched
        .env("CLEANENV_VAR", "from-image")
        .output()
        .unwrap();
    let r = CmdResult::new("__unset-env", out);
    r.assert_ok();
    assert_eq!(r.stdout, "/.singularity.d/libs|UNSET|from-image|GONE");

    // Missing `--` or missing command fails cleanly
    ctx.run(&["__unset-env", "FOO"]).assert_fail();
    ctx.run(&["__unset-env", "FOO", "--"]).assert_fail();
}

#[test]
fn breaking_changes_since_a_version_come_from_the_built_in_changelog() {
    let ctx = TestCtx::new("dispatch-breaking");
    let r = ctx.run(&["__breaking-changes", "0.10.0"]);
    r.assert_ok();
    assert!(
        r.stderr.contains("breaking change") && r.stderr.contains(" since 0.10.0:"),
        "{}",
        r.stderr
    );
    assert!(
        r.stderr.contains("  - 0.11.0: `cvenv rebuild --slurm`"),
        "{}",
        r.stderr
    );
    assert!(
        r.stderr
            .contains("cvenv: hint: what to change: https://github.com/"),
        "{}",
        r.stderr
    );
    assert!(r.stdout.is_empty());
    // nothing since this version
    let r = ctx.run(&["__breaking-changes", env!("CARGO_PKG_VERSION")]);
    r.assert_ok();
    assert!(r.stderr.is_empty(), "{}", r.stderr);
}
