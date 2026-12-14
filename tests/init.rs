mod common;

use common::{CmdResult, TestCtx};
use std::fs;
use std::process::Command;

#[test]
fn init_store_env_and_project_dir_layouts() {
    let ctx = TestCtx::new("init-layouts");
    ctx.install_fake_pixi();

    // 1. Named env in the store: manifest inside store, no .git, .cvenv/.gitignore has '*'
    ctx.run(&["init", "scratch", "python=3.12"]).assert_ok();
    assert!(ctx.store.join("scratch/pixi.toml").is_file());
    assert!(!ctx.store.join("scratch/.git").exists());
    assert!(
        fs::read_to_string(ctx.store.join("scratch/.cvenv/.gitignore"))
            .unwrap()
            .lines()
            .any(|l| l == "*")
    );
    let envs = ctx.run(&["envs", "--json"]).json();
    let arr = envs.as_array().unwrap();
    assert_eq!(arr[0]["name"], "scratch");
    assert_eq!(arr[0]["status"], "not-built");

    // 2. Project directory `.`: manifest in project, artifacts in store, git repo created
    let proj = ctx.work.join("analysis");
    fs::create_dir_all(&proj).unwrap();
    let out = ctx
        .cvenv()
        .current_dir(&proj)
        .args(["init", ".", "python=3.12"])
        .output()
        .unwrap();
    CmdResult::new("init .", out).assert_ok();
    assert!(proj.join("pixi.toml").is_file());
    assert!(proj.join(".git").is_dir());
    assert!(!proj.join(".cvenv").exists());
    assert!(ctx.store.join("analysis/.cvenv/env.json").is_file());

    // 3. Inside an existing git repo: no nested .git created
    let sub = proj.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let out = ctx
        .cvenv()
        .current_dir(&sub)
        .args(["init", ".", "--name", "nested"])
        .output()
        .unwrap();
    CmdResult::new("init . nested", out).assert_ok();
    assert!(sub.join("pixi.toml").is_file());
    assert!(!sub.join(".git").exists());

    // 4. --vcs none suppresses git init even in a fresh project directory
    let nogit = ctx.work.join("nogit");
    fs::create_dir_all(&nogit).unwrap();
    let out = ctx
        .cvenv()
        .current_dir(&nogit)
        .args(["init", ".", "--vcs", "none"])
        .output()
        .unwrap();
    CmdResult::new("init . --vcs none", out).assert_ok();
    assert!(!nogit.join(".git").exists());

    // 5. --path next to manifest creates .git and .cvenv/.gitignore keeps .cvenv out of git
    let tool = ctx.work.join("tool");
    ctx.run(&["init", "tool", "--path", tool.to_str().unwrap()])
        .assert_ok();
    assert!(tool.join(".git").is_dir());
    let git_st = Command::new("git")
        .args([
            "-C",
            tool.to_str().unwrap(),
            "status",
            "--porcelain",
            "--untracked-files=all",
        ])
        .output()
        .unwrap();
    let st = String::from_utf8_lossy(&git_st.stdout);
    assert!(!st.contains(".cvenv"), "git status leaked .cvenv:\n{st}");
    assert!(st.contains("pixi.toml"), "git status:\n{st}");
}

#[test]
fn init_plain_vs_pixi_pyproject_and_manifest_flag() {
    let ctx = TestCtx::new("init-pyproject");
    ctx.install_fake_pixi();

    // Plain PEP 621 pyproject.toml: left untouched, sibling pixi.toml created
    let pep = ctx.work.join("pep621");
    fs::create_dir_all(&pep).unwrap();
    let orig = "[project]\nname = \"pep621\"\nversion = \"0.1.0\"\n";
    fs::write(pep.join("pyproject.toml"), orig).unwrap();
    let out = ctx
        .cvenv()
        .current_dir(&pep)
        .args(["init", ".", "python=3.12"])
        .output()
        .unwrap();
    CmdResult::new("init plain pyproject", out).assert_ok();
    assert!(pep.join("pixi.toml").is_file());
    assert_eq!(
        fs::read_to_string(pep.join("pyproject.toml")).unwrap(),
        orig
    );

    // --manifest pointing at a directory with only a plain pyproject.toml is refused with a hint
    let plain_dir = ctx.work.join("plain-only");
    fs::create_dir_all(&plain_dir).unwrap();
    fs::write(plain_dir.join("pyproject.toml"), orig).unwrap();
    let bad = ctx.run(&["init", "fromdir", "--manifest", plain_dir.to_str().unwrap()]);
    bad.assert_fail();
    assert!(bad.stderr.contains("hint:"), "{}", bad.stderr);

    // --manifest pointing directly at pyproject.toml succeeds with a warning
    let direct = ctx.run(&[
        "init",
        "fromfile",
        "--manifest",
        plain_dir.join("pyproject.toml").to_str().unwrap(),
    ]);
    direct.assert_ok();
    assert!(direct.stderr.contains("[tool.pixi]"), "{}", direct.stderr);

    // Directory with [tool.pixi] pyproject.toml is adopted without creating pixi.toml
    let pixi_py = ctx.work.join("pixipy");
    fs::create_dir_all(&pixi_py).unwrap();
    fs::write(
        pixi_py.join("pyproject.toml"),
        "[project]\nname = \"pixipy\"\n[tool.pixi.workspace]\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n",
    )
    .unwrap();
    let out = ctx
        .cvenv()
        .current_dir(&pixi_py)
        .args(["init", "."])
        .output()
        .unwrap();
    CmdResult::new("init [tool.pixi] pyproject", out).assert_ok();
    assert!(!pixi_py.join("pixi.toml").exists());
}

#[test]
fn init_import_requirements_cuda_and_failure_rollback() {
    let ctx = TestCtx::new("init-import");
    ctx.install_fake_pixi();

    // requirements.txt with CRLF, comments, continuation, --hash
    let req = ctx.work.join("requirements.txt");
    fs::write(
        &req,
        "iniconfig==2.0.0\t# pinned\r\n# comment\r\nsix \\\r\n  --hash=sha256:0000\r\n",
    )
    .unwrap();
    ctx.run(&[
        "init",
        "reqs",
        "--import",
        req.to_str().unwrap(),
        "--python",
        "3.11",
    ])
    .assert_ok();
    let manifest = fs::read_to_string(ctx.store.join("reqs/pixi.toml")).unwrap();
    assert!(
        manifest.contains("python =") && manifest.contains("3.11"),
        "{manifest}"
    );
    assert!(manifest.contains("iniconfig = \"==2.0.0\""), "{manifest}");
    assert!(manifest.contains("six = \"*\""), "{manifest}");

    // Failed import rolls back completely: nothing registered and no manifest left behind
    let broken = ctx.work.join("broken.txt");
    fs::write(&broken, "-r does-not-exist.txt\n").unwrap();
    let fail = ctx.run(&["init", "broken", "--import", broken.to_str().unwrap()]);
    fail.assert_fail();
    assert!(
        fail.stderr.contains("does-not-exist.txt"),
        "{}",
        fail.stderr
    );
    assert!(!ctx.store.join("broken/pixi.toml").exists());
    let envs = ctx.run(&["envs", "--json"]).json();
    assert!(
        envs.as_array()
            .unwrap()
            .iter()
            .all(|e| e["name"] != "broken")
    );

    // --cuda adds [system-requirements] once, also when combined with --import environment.yml
    let env_yml = ctx.work.join("environment.yml");
    fs::write(&env_yml, "name: legacy\ndependencies:\n  - python=3.12\n").unwrap();
    ctx.run(&["init", "gpu", "--cuda", "12.0"]).assert_ok();
    let gpu_m = fs::read_to_string(ctx.store.join("gpu/pixi.toml")).unwrap();
    assert!(gpu_m.contains("cuda = \"12.0\""), "{gpu_m}");

    ctx.run(&[
        "init",
        "gpu2",
        "--import",
        env_yml.to_str().unwrap(),
        "--cuda",
        "12.0",
    ])
    .assert_ok();
    let gpu2_m = fs::read_to_string(ctx.store.join("gpu2/pixi.toml")).unwrap();
    assert_eq!(gpu2_m.matches("[system-requirements]").count(), 1);
    assert!(gpu2_m.contains("cuda = \"12.0\""));
}

#[test]
fn init_rejects_invalid_and_conflicting_arguments() {
    let ctx = TestCtx::new("init-errors");
    ctx.install_fake_pixi();

    ctx.run(&["init", "dup"]).assert_ok();
    // duplicate name
    ctx.run(&["init", "dup"]).assert_fail();
    // invalid env name
    ctx.run(&["init", "-bad"]).assert_fail();
    // named env + --name
    ctx.run(&["init", "foo", "--name", "bar"]).assert_fail();
    // project dir + --manifest
    ctx.run(&["init", ".", "--manifest", "pixi.toml"])
        .assert_fail();
    // missing --import file
    ctx.run(&["init", "x", "--import", "/no/such/req.txt"])
        .assert_fail();
    // --path already used by another env
    ctx.run(&[
        "init",
        "clash",
        "--path",
        ctx.store.join("dup").to_str().unwrap(),
    ])
    .assert_fail();
}
