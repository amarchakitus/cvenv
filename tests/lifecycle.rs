mod common;

use common::{CVENV_BIN, CmdResult, SeedEnv, TestCtx, mode_of};
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

#[test]
fn register_and_unregister_workflows_and_safety_guards() {
    let ctx = TestCtx::new("lifecycle-reg");
    // Unregistered env on disk
    let mut spec = SeedEnv::pixi("shared-ml");
    spec.register = false;
    let dir = ctx.seed_env(spec);

    // register with default name
    ctx.run(&["register", dir.to_str().unwrap()]).assert_ok();
    // collision refused with --name hint
    let dup = ctx.run(&["register", dir.to_str().unwrap()]);
    dup.assert_fail();
    assert!(dup.stderr.contains("--name"), "{}", dup.stderr);
    // invalid --name refused
    ctx.run(&["register", dir.to_str().unwrap(), "--name", "-bad"])
        .assert_fail();
    // register under alias succeeds
    ctx.run(&["register", dir.to_str().unwrap(), "--name", "ml-alias"])
        .assert_ok();

    // unregister without --delete keeps files
    ctx.run(&["unregister", "ml-alias"]).assert_ok();
    assert!(dir.is_dir());

    // unregister --delete without --yes on non-TTY is refused
    let no_yes = ctx.run(&["unregister", "shared-ml", "--delete"]);
    no_yes.assert_fail();
    assert!(no_yes.stderr.contains("--yes"), "{}", no_yes.stderr);
    assert!(dir.is_dir());

    // unregister --delete --yes removes store env completely
    ctx.run(&["unregister", "shared-ml", "--delete", "--yes"])
        .assert_ok();
    assert!(!dir.exists());

    // external project manifest is preserved on unregister --delete --yes
    let proj = ctx.work.join("myproj");
    fs::create_dir_all(&proj).unwrap();
    let manifest = proj.join("pixi.toml");
    let mut pspec = SeedEnv::pixi("myproj");
    pspec.manifest = Some(&manifest);
    let pdir = ctx.seed_env(pspec);
    ctx.run(&["unregister", "myproj", "--delete", "--yes"])
        .assert_ok();
    assert!(!pdir.exists());
    assert!(manifest.is_file());
}

#[test]
fn unregister_by_real_path_deletes_symlink_and_target() {
    let ctx = TestCtx::new("lifecycle-symlink-del");
    let real = ctx.work.join("linked-real");
    let link = ctx.work.join("linked");
    fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let mut spec = SeedEnv::pixi("linked");
    spec.path = Some(&link);
    ctx.seed_env(spec);

    // select by the real path: both target dir and dangling link are removed
    ctx.run(&["unregister", real.to_str().unwrap(), "--delete", "--yes"])
        .assert_ok();
    assert!(!real.exists());
    assert!(fs::symlink_metadata(&link).is_err());
}

#[test]
fn move_updates_registry_shims_and_handles_edge_cases() {
    let ctx = TestCtx::new("lifecycle-move");
    let orig = ctx.seed_env(SeedEnv::pixi("bypath"));
    let dst = ctx.work.join("bypath-moved");

    // refuse moving into itself
    let into_self = ctx.run(&["move", "bypath", orig.join("sub").to_str().unwrap()]);
    into_self.assert_fail();
    assert!(
        into_self.stderr.contains("into itself"),
        "{}",
        into_self.stderr
    );

    // move by path
    ctx.run(&["move", orig.to_str().unwrap(), dst.to_str().unwrap()])
        .assert_ok();
    assert!(!orig.exists());
    assert!(dst.join("pixi.toml").is_file());
    assert!(dst.join(".cvenv/activate").is_file());
    let info = ctx.run(&["info", "--env", "bypath", "--json"]).json();
    assert_eq!(info["path"], dst.to_str().unwrap());
    assert_eq!(info["manifest"], dst.join("pixi.toml").to_str().unwrap());

    // move into an existing directory appends basename
    let parent = ctx.work.join("container-dir");
    fs::create_dir_all(&parent).unwrap();
    ctx.run(&["move", "bypath", parent.to_str().unwrap()])
        .assert_ok();
    let final_dir = parent.join("bypath-moved");
    assert!(final_dir.is_dir());

    // refuse existing destination
    let occupied = ctx.work.join("occupied");
    fs::write(&occupied, "x").unwrap();
    ctx.run(&["move", "bypath", occupied.to_str().unwrap()])
        .assert_fail();

    // project env with external manifest keeps manifest path unchanged on move
    let proj = ctx.work.join("ext-proj");
    fs::create_dir_all(&proj).unwrap();
    let manifest = proj.join("pixi.toml");
    let mut espec = SeedEnv::pixi("ext");
    espec.manifest = Some(&manifest);
    ctx.seed_env(espec);
    let ext_dst = ctx.work.join("ext-store-moved");
    ctx.run(&["move", "ext", ext_dst.to_str().unwrap()])
        .assert_ok();
    let einfo = ctx.run(&["info", "--env", "ext", "--json"]).json();
    assert_eq!(einfo["path"], ext_dst.to_str().unwrap());
    assert_eq!(einfo["manifest"], manifest.to_str().unwrap());
}

#[test]
fn move_and_unregister_refuse_env_with_active_build_lock() {
    let ctx = TestCtx::new("lifecycle-lock");
    let dir = ctx.seed_env(SeedEnv::pixi("locked"));
    let lock_path = dir.join(".cvenv/.build.lock");
    let lock_file = File::create(&lock_path).unwrap();
    // acquire an exclusive flock in this process; child `cvenv` sees it as busy
    use std::os::unix::io::AsRawFd;
    assert_eq!(
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );

    let mv = ctx.run(&["move", "locked", ctx.work.join("dst").to_str().unwrap()]);
    mv.assert_fail();
    assert!(mv.stderr.contains("being built"), "{}", mv.stderr);

    let unreg = ctx.run(&["unregister", "locked", "--delete", "--yes"]);
    unreg.assert_fail();
    assert!(unreg.stderr.contains("being built"), "{}", unreg.stderr);
    drop(lock_file);
}

#[test]
fn share_group_world_private_and_strict_umask_in_subprocess() {
    let ctx = TestCtx::new("lifecycle-share");
    let mut spec = SeedEnv::pixi("team");
    spec.built = true;
    spec.backend = "squashfuse";
    let dir = ctx.seed_env(spec);

    // close permissions initially and verify `share --world` opens env dir & mount point
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let shared = ctx.run(&["share", "team", "--world"]);
    shared.assert_ok();
    assert_ne!(
        mode_of(&dir) & 0o005,
        0,
        "env dir should be world-readable/enterable"
    );
    assert_eq!(
        mode_of(&dir) & 0o022,
        0,
        "read-only share drops group/other write"
    );
    let env_json = fs::read_to_string(dir.join(".cvenv/env.json")).unwrap();
    assert!(env_json.contains("\"share\""), "{env_json}");

    // `share --private` strips group/other bits on env dir and sets share: null
    ctx.run(&["share", "team", "--private"]).assert_ok();
    assert_eq!(mode_of(&dir) & 0o077, 0);
    let env_json = fs::read_to_string(dir.join(".cvenv/env.json")).unwrap();
    assert!(env_json.contains("\"share\": null"), "{env_json}");

    // verify strict umask 0077 in an isolated child shell still opens shared-install and its subdirs
    let shared_inst = ctx.work.join("shared-inst");
    let out = ctx
        .cmd_bin("/bin/sh")
        .args([
            "-c",
            "umask 077; \"$1\" config set shared-install \"$2\" && \"$1\" share team --world",
            "sh",
            CVENV_BIN,
            shared_inst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    CmdResult::new("umask 077 share", out).assert_ok();
    assert_eq!(mode_of(&shared_inst) & 0o555, 0o555);
    let user_dir = fs::read_dir(&shared_inst)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .expect("expected <shared-install>/<user> directory");
    assert_eq!(mode_of(&user_dir), 0o755);
    assert_eq!(mode_of(&user_dir.join("bin")), 0o755);
    assert_eq!(mode_of(&user_dir.join("bin/cvenv")), 0o755);
}

#[test]
fn activate_and_deactivate_guard_file_stdout_and_work_in_bash() {
    let ctx = TestCtx::new("lifecycle-act");
    let mut spec = SeedEnv::pixi("ml");
    spec.built = true;
    let dir = ctx.seed_env(spec);

    // redirecting stdout to a regular file must fail with exit code 2 and a hint
    let sink = ctx.work.join("out.sh");
    let out = ctx
        .cvenv()
        .args(["activate", "ml"])
        .stdout(Stdio::from(File::create(&sink).unwrap()))
        .output()
        .unwrap();
    let r = CmdResult::new("activate > file", out);
    r.assert_code(2);
    assert!(r.stderr.contains("hint:"), "{}", r.stderr);

    let out = ctx
        .cvenv()
        .args(["deactivate"])
        .stdout(Stdio::from(File::create(&sink).unwrap()))
        .output()
        .unwrap();
    let r = CmdResult::new("deactivate > file", out);
    r.assert_code(2);
    assert!(r.stderr.contains("hint:"), "{}", r.stderr);

    // deactivate when inactive prints notice
    let deact = ctx.run(&["deactivate"]);
    deact.assert_ok();
    assert!(
        deact.stderr.contains("no cvenv env is active"),
        "{}",
        deact.stderr
    );

    // piped `eval "$(cvenv activate ml)"` in real bash sets PATH & CVENV_ACTIVE, and deactivate restores it
    let script = format!(
        "orig=\"$PATH\"\n\
         eval \"$(\"{bin}\" activate ml)\"\n\
         echo \"active=$CVENV_ACTIVE shim=$CVENV_SHIM_DIR which=$(command -v python)\"\n\
         eval \"$(\"{bin}\" deactivate)\"\n\
         [ \"$PATH\" = \"$orig\" ] && [ -z \"${{CVENV_ACTIVE-}}\" ] && echo \"restored=ok\"\n",
        bin = CVENV_BIN
    );
    let out = ctx
        .cmd_bin("bash")
        .args(["--noprofile", "--norc", "-c", &script])
        .output()
        .unwrap();
    let r = CmdResult::new("bash activate+deactivate", out);
    r.assert_ok();
    assert!(r.stdout.contains("active=ml"), "{}", r.stdout);
    assert!(
        r.stdout.contains(&format!(
            "which={}",
            dir.join(".cvenv/bin/python").display()
        )),
        "{}",
        r.stdout
    );
    assert!(r.stdout.contains("restored=ok"), "{}", r.stdout);
}

#[test]
fn broken_registry_blocks_creation_before_workspace_changes() {
    let ctx = TestCtx::new("invalid-registry");
    ctx.install_fake_pixi();
    let path = ctx.config.join("registry.json");
    for bad in ["[]", r#"{"envs":{"#, r#"{"envs":false}"#] {
        fs::write(&path, bad).unwrap();
        let result = ctx.run(&["init", "newenv"]);
        result.assert_fail();
        assert!(
            result.stderr.contains(path.to_str().unwrap()),
            "{}",
            result.stderr
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        assert!(!ctx.store.join("newenv").exists());
    }
}

#[test]
fn malformed_descriptor_blocks_creation_before_writing_files() {
    let ctx = TestCtx::new("invalid-init");
    ctx.install_fake_pixi();
    let dir = ctx.store.join("bad");
    fs::create_dir_all(dir.join(".cvenv")).unwrap();
    fs::write(dir.join(".cvenv/env.json"), "{").unwrap();
    let result = ctx.run(&["init", "bad"]);
    result.assert_fail();
    assert!(result.stderr.contains("env.json"), "{}", result.stderr);
    assert!(!ctx.config.join("registry.json").exists());
    assert!(!dir.join("pixi.toml").exists());
}

#[test]
fn malformed_descriptor_blocks_move() {
    let ctx = TestCtx::new("invalid-existing");
    let mut spec = SeedEnv::pixi("bad");
    spec.built = true;
    let dir = ctx.seed_env(spec);
    let registry = ctx.config.join("registry.json");
    let before = fs::read(&registry).unwrap();
    fs::write(dir.join(".cvenv/env.json"), "{").unwrap();
    let dest = ctx.work.join("moved");
    let result = ctx.run(&["move", "bad", dest.to_str().unwrap()]);
    result.assert_fail();
    assert!(result.stderr.contains("env.json"), "{}", result.stderr);
    assert!(dir.is_dir());
    assert!(!dest.exists());
    assert_eq!(fs::read(&registry).unwrap(), before);
}

#[test]
fn malformed_descriptor_blocks_image_refresh() {
    let ctx = TestCtx::new("invalid-refresh");
    for kind in ["pixi", "wrap", "wrap-install"] {
        let mut spec = SeedEnv::pixi(kind);
        spec.kind = kind;
        spec.built = true;
        let art = ctx.seed_env(spec).join(".cvenv");
        let metadata = fs::read(art.join("image.json")).unwrap();
        fs::write(art.join("env.json"), "{").unwrap();
        let result = ctx.run(&["rebuild", "-n", kind, "--local"]);
        result.assert_fail();
        assert!(
            result.stderr.contains("env.json"),
            "{kind}: {}",
            result.stderr
        );
        assert_eq!(fs::read(art.join("image.json")).unwrap(), metadata);
        assert_eq!(fs::read(art.join("image.sif")).unwrap(), b"fake-sif-data");
    }
}

#[test]
fn malformed_registry_allows_descriptor_based_shims_only() {
    let ctx = TestCtx::new("invalid-shim-registry");
    let mut spec = SeedEnv::pixi("shared");
    spec.register = false;
    spec.built = true;
    spec.bins = &["pip"];
    let dir = ctx.seed_env(spec);
    let registry = ctx.config.join("registry.json");
    fs::write(&registry, "{").unwrap();
    let output = ctx
        .cmd_bin(dir.join(".cvenv/bin/pip"))
        .args(["install", "numpy"])
        .output()
        .unwrap();
    let result = CmdResult::new("shared pip shim", output);
    result.assert_fail();
    assert!(
        result.stderr.contains("cvenv add --pypi numpy"),
        "{}",
        result.stderr
    );
    ctx.run(&["register", dir.to_str().unwrap()]).assert_fail();
    assert_eq!(fs::read(&registry).unwrap(), b"{");
}

#[test]
fn sharing_rejects_damaged_descriptors_before_changing_any_permissions() {
    for option in ["--world", "--private"] {
        for damage_companion in [false, true] {
            let ctx = TestCtx::new("sharing-preflight");
            let primary = ctx.seed_env(SeedEnv::pixi("team"));
            let companions = primary.join(".cvenv/companions");
            let first = companions.join("first");
            let last = companions.join("last");
            for path in [&first, &last] {
                let mut spec = SeedEnv::pixi("companion");
                spec.path = Some(path);
                spec.register = false;
                ctx.seed_env(spec);
            }
            let damaged = if damage_companion { &last } else { &primary };
            fs::write(damaged.join(".cvenv/env.json"), "{").unwrap();
            let mode = if option == "--private" { 0o755 } else { 0o700 };
            let dirs = [&primary, &first, &last];
            for dir in dirs {
                fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            }
            let snapshot =
                || dirs.map(|dir| (mode_of(dir), fs::read(dir.join(".cvenv/env.json")).unwrap()));
            let before = snapshot();
            let result = ctx.run(&["share", "team", option]);
            result.assert_fail();
            assert!(result.stderr.contains("env.json"), "{}", result.stderr);
            assert_eq!(
                snapshot(),
                before,
                "{option}, damaged {}",
                damaged.display()
            );
        }
    }
}

#[test]
fn companion_lookup_does_not_treat_a_damaged_registry_as_empty() {
    let ctx = TestCtx::new("invalid-companion-registry");
    let mut spec = SeedEnv::pixi("shared");
    spec.register = false;
    spec.built = true;
    spec.manifest_body = Some(
        r#"[workspace]
name = "shared"
[tasks]
build = { depends-on = [{ task = "lint", environment = "ci" }] }
[feature.ci.tasks]
lint = "echo lint"
[environments]
ci = ["ci"]
"#,
    );
    let dir = ctx.seed_env(spec);
    let registry = ctx.config.join("registry.json");
    fs::write(&registry, "{").unwrap();
    let output = ctx.cmd_bin(dir.join(".cvenv/bin/python")).output().unwrap();
    let result = CmdResult::new("shim with companion", output);
    result.assert_fail();
    assert!(result.stderr.contains("registry.json"), "{}", result.stderr);
    assert!(
        result
            .stderr
            .contains("cvenv: hint: repair or restore the file")
    );
    assert_eq!(fs::read(&registry).unwrap(), b"{");
}
