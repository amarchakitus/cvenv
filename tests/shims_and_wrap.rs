mod common;

use common::{write_executable, CmdResult, SeedEnv, TestCtx, CVENV_BIN};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn shim_dispatch_unregistered_and_pip_install_guards() {
    let ctx = TestCtx::new("shims-guards");

    // 1. Unregistered shim directory fails clearly (and shim argv0 beats subcommand name `init`)
    let orphan = ctx.work.join("orphan/.cvenv/bin");
    fs::create_dir_all(&orphan).unwrap();
    std::os::unix::fs::symlink(CVENV_BIN, orphan.join(".cvenv-shim")).unwrap();
    std::os::unix::fs::symlink(".cvenv-shim", orphan.join("init")).unwrap();
    let out = ctx.cmd_bin(orphan.join("init")).output().unwrap();
    let r = CmdResult::new("orphan init shim", out);
    r.assert_fail();
    assert!(r.stderr.contains("not registered"), "{}", r.stderr);

    // 2. Pixi env pip install guards (packages, -r, -e .)
    let mut p = SeedEnv::pixi("ml");
    p.built = true;
    p.bins = &["python", "pip", "pip3", "pip3.12", "pip3."];
    let pdir = ctx.seed_env(p);

    let pip_pkg = CmdResult::new(
        "pip install numpy",
        ctx.cmd_bin(pdir.join(".cvenv/bin/pip"))
            .args(["install", "numpy", "scipy>=1"])
            .output()
            .unwrap(),
    );
    pip_pkg.assert_fail();
    assert!(
        pip_pkg.stderr.contains("cvenv add --pypi numpy"),
        "{}",
        pip_pkg.stderr
    );
    assert!(
        pip_pkg.stderr.contains("CVENV_ALLOW_PIP=1"),
        "{}",
        pip_pkg.stderr
    );

    let pip_req = CmdResult::new(
        "pip3.12 install -r req.txt",
        ctx.cmd_bin(pdir.join(".cvenv/bin/pip3.12"))
            .args(["install", "-r", "req.txt"])
            .output()
            .unwrap(),
    );
    pip_req.assert_fail();
    assert!(pip_req.stderr.contains("read-only"), "{}", pip_req.stderr);

    // Regression: `pip3.` must NOT trigger the pip install guard (falls through to runtime/backend)
    let dot_pip = CmdResult::new(
        "pip3. install foo",
        ctx.cmd_bin(pdir.join(".cvenv/bin/pip3."))
            .args(["install", "foo"])
            .env("CVENV_APPTAINER", "/bin/true")
            .output()
            .unwrap(),
    );
    assert!(
        !dot_pip.stderr.contains("CVENV_ALLOW_PIP"),
        "{}",
        dot_pip.stderr
    );

    // 3. `pip install --help` and `CVENV_ALLOW_PIP=1` bypass the guard
    let bypass = CmdResult::new(
        "pip install --help",
        ctx.cmd_bin(pdir.join(".cvenv/bin/pip"))
            .args(["install", "--help"])
            .env("CVENV_APPTAINER", "/bin/true")
            .output()
            .unwrap(),
    );
    assert!(
        !bypass.stderr.contains("cvenv add --pypi"),
        "{}",
        bypass.stderr
    );

    // 4. Unbuilt env shim fails with rebuild hint
    let udir = ctx.seed_env(SeedEnv::pixi("unbuilt"));
    let u = CmdResult::new(
        "unbuilt python shim",
        ctx.cmd_bin(udir.join(".cvenv/bin/python"))
            .output()
            .unwrap(),
    );
    u.assert_fail();
    assert!(u.stderr.contains("not been built"), "{}", u.stderr);

    // 5. Missing `pip` in meta.bins gives pixi-specific hint
    let mut nopip = SeedEnv::pixi("nopip");
    nopip.built = true;
    nopip.bins = &["python"];
    let npdir = ctx.seed_env(nopip);
    std::os::unix::fs::symlink(".cvenv-shim", npdir.join(".cvenv/bin/pip")).unwrap();
    let np = CmdResult::new(
        "missing pip",
        ctx.cmd_bin(npdir.join(".cvenv/bin/pip"))
            .args(["--version"])
            .output()
            .unwrap(),
    );
    np.assert_fail();
    assert!(np.stderr.contains("has no pip"), "{}", np.stderr);
    assert!(np.stderr.contains("hint:"), "{}", np.stderr);

    // 6. Wrap & WrapInstall pip install give kind-appropriate messages
    let mut w = SeedEnv::pixi("wrapped");
    w.kind = "wrap";
    w.built = true;
    let wdir = ctx.seed_env(w);
    let wr = CmdResult::new(
        "wrap pip install",
        ctx.cmd_bin(wdir.join(".cvenv/bin/pip"))
            .args(["install", "foo"])
            .output()
            .unwrap(),
    );
    wr.assert_fail();
    assert!(wr.stderr.contains("read-only"), "{}", wr.stderr);
}

#[test]
fn wrap_install_safety_guards_refusals_and_after_delete() {
    let ctx = TestCtx::new("wrap-install-guards");

    // fake mksquashfs + unsquashfs + squashfuse_ll so we can exercise wrap-install CLI guards
    // without requiring FUSE or squashfs-tools on the runner
    ctx.fake_tool(
        "mksquashfs",
        "#!/bin/sh\nout=\"$2\"\nprintf 'fake-sqfs' > \"$out\"\nexit 0\n",
    );
    ctx.fake_tool("unsquashfs", "#!/bin/sh\necho 'bin/hello'\nexit 0\n");
    ctx.fake_tool("squashfuse_ll", "#!/bin/sh\nexit 0\n");

    // 1. Refuse wrapping `/` or `$HOME`
    ctx.run(&["wrap-install", "badroot", "/", "--backend", "squashfuse"])
        .assert_fail();
    ctx.run(&[
        "wrap-install",
        "badhome",
        ctx.home.to_str().unwrap(),
        "--backend",
        "squashfuse",
    ])
    .assert_fail();

    // 2. Wrap a tiny local installation directory
    let tree = ctx.work.join("tiny-tree");
    fs::create_dir_all(tree.join("bin")).unwrap();
    write_executable(&tree.join("bin/hello"), "#!/bin/sh\necho hi\n");

    let first = ctx.run(&[
        "wrap-install",
        "tiny",
        tree.to_str().unwrap(),
        "--backend",
        "squashfuse",
    ]);
    first.assert_ok();
    assert!(first.stdout.contains("--replace"), "{}", first.stdout);

    // 3. Refuse --replace with mismatched --bin-dir before touching the original tree
    let bad_flag = ctx.run(&[
        "wrap-install",
        "tiny",
        tree.to_str().unwrap(),
        "--bin-dir",
        "lib",
        "--replace",
    ]);
    bad_flag.assert_fail();
    assert!(bad_flag.stderr.contains("--bin-dir"), "{}", bad_flag.stderr);
    assert!(tree.join("bin/hello").is_file());

    // 4. Refuse --replace when tree was modified after squashing (set future mtime without sleeping)
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    let added = tree.join("bin/newtool");
    fs::write(&added, "#!/bin/sh\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&added)
        .unwrap()
        .set_modified(future)
        .unwrap();
    // also bump bin/ mtime into the future (newest_change inspects bin/)
    let _ = Command::new("touch")
        .args(["-d", "+10 seconds", tree.join("bin").to_str().unwrap()])
        .status();
    let changed = ctx.run(&["wrap-install", "tiny", tree.to_str().unwrap(), "--replace"]);
    changed.assert_fail();
    assert!(
        changed.stderr.contains("changed after it was squashed"),
        "{}",
        changed.stderr
    );
    fs::remove_file(&added).unwrap();

    // 5. Moving the tree away and leaving an empty dir: rebuild refuses without touching install.sqfs
    let sq = ctx.store.join("tiny/.cvenv/install.sqfs");
    let before = fs::read(&sq).unwrap();
    fs::rename(&tree, ctx.work.join("tiny-tree.away")).unwrap();
    fs::create_dir_all(&tree).unwrap();
    let empty_reb = ctx.run(&["rebuild", "--env", "tiny"]);
    empty_reb.assert_fail();
    assert!(
        empty_reb.stderr.contains("nothing to"),
        "{}",
        empty_reb.stderr
    );
    assert_eq!(fs::read(&sq).unwrap(), before);

    // 6. Unregister --delete on a replaced stub whose backup is gone says so clearly
    fs::write(tree.join(".cvenv-wrapped"), "stub\n").unwrap();
    let unreg = ctx.run(&["unregister", "tiny", "--delete", "--yes"]);
    unreg.assert_ok();
    assert!(
        unreg.stderr.contains("original files were already deleted"),
        "{}",
        unreg.stderr
    );
}

#[test]
fn self_update_cli_checks_and_atomic_upgrade_via_file_url() {
    let ctx = TestCtx::new("self-update-cli");

    // invalid version tag refused before network
    let bad = ctx.run(&["self-update", "--version", "bogus", "--check"]);
    bad.assert_fail();
    assert!(
        bad.stderr.contains("not a release version"),
        "{}",
        bad.stderr
    );

    // copy the real cvenv binary into a standalone temp dir (not a git checkout)
    let standalone = ctx.work.join("install/bin/cvenv");
    fs::create_dir_all(standalone.parent().unwrap()).unwrap();
    fs::copy(CVENV_BIN, &standalone).unwrap();
    fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755)).unwrap();

    // publish a fake v99.0.0 release matching host triple
    let triple = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    let rel_dir = ctx.work.join("releases/download/v99.0.0");
    fs::create_dir_all(&rel_dir).unwrap();
    let bin_path = rel_dir.join(format!("cvenv-{triple}"));
    write_executable(&bin_path, "#!/bin/sh\necho 'cvenv 99.0.0'\n");
    let sha = Command::new("sha256sum").arg(&bin_path).output().unwrap();
    assert!(sha.status.success());
    let hex = String::from_utf8(sha.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    fs::write(
        rel_dir.join(format!("cvenv-{triple}.sha256")),
        format!("{hex}  cvenv-{triple}\n"),
    )
    .unwrap();
    let base_url = format!("file://{}", ctx.work.join("releases").display());

    // --check reports newer version available without replacing binary
    let chk = CmdResult::new(
        "self-update --check",
        ctx.cmd_bin(&standalone)
            .env("CVENV_RELEASES_URL", &base_url)
            .args(["self-update", "--version", "v99.0.0", "--check"])
            .output()
            .unwrap(),
    );
    chk.assert_ok();
    assert!(chk.stdout.contains("99.0.0 is available"), "{}", chk.stdout);

    // inside a git checkout, self-update refuses without --force
    let checkout_bin = ctx.work.join("repo/bin/cvenv");
    fs::create_dir_all(ctx.work.join("repo/bin")).unwrap();
    fs::create_dir_all(ctx.work.join("repo/.git")).unwrap();
    fs::write(
        ctx.work.join("repo/Cargo.toml"),
        "[package]\nname=\"cvenv\"\n",
    )
    .unwrap();
    fs::copy(CVENV_BIN, &checkout_bin).unwrap();
    fs::set_permissions(&checkout_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let refused = CmdResult::new(
        "self-update in checkout",
        ctx.cmd_bin(&checkout_bin)
            .env("CVENV_RELEASES_URL", &base_url)
            .args(["self-update", "--version", "v99.0.0"])
            .output()
            .unwrap(),
    );
    refused.assert_fail();
    assert!(refused.stderr.contains("--force"), "{}", refused.stderr);

    // standalone install upgrades atomically (skip if curl absent)
    if Command::new("curl").arg("--version").output().is_ok() {
        let up = CmdResult::new(
            "self-update v99.0.0",
            ctx.cmd_bin(&standalone)
                .env("CVENV_RELEASES_URL", &base_url)
                .args(["self-update", "--version", "v99.0.0"])
                .output()
                .unwrap(),
        );
        up.assert_ok();
        let ver = Command::new(&standalone).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "cvenv 99.0.0");
    }
}
