#![allow(dead_code)]
//! Shared harness for isolated CLI integration tests driving the real `cvenv` binary.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

pub const CVENV_BIN: &str = env!("CARGO_BIN_EXE_cvenv");

pub struct TestCtx {
    pub root: PathBuf,
    pub config: PathBuf,
    pub store: PathBuf,
    pub tmp: PathBuf,
    pub home: PathBuf,
    pub work: PathBuf,
    pub fake_bin: PathBuf,
    pub gitconfig: PathBuf,
}

impl TestCtx {
    pub fn new(label: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "cvenv-itest-{}-{}-{}",
            label,
            std::process::id(),
            n
        ));
        remove_tree(&root);
        let config = root.join("config");
        let store = root.join("store");
        let tmp = root.join("tmp");
        let home = root.join("home");
        let work = root.join("work");
        let fake_bin = root.join("fake-bin");
        let gitconfig = root.join("gitconfig");
        for d in [&config, &store, &tmp, &home, &work, &fake_bin] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(&gitconfig, "[init]\n\tdefaultBranch = main\n").unwrap();
        Self {
            root,
            config,
            store,
            tmp,
            home,
            work,
            fake_bin,
            gitconfig,
        }
    }

    /// Build a `Command` for `cvenv` (or a shim path) completely isolated from the host user's
    /// cvenv/pixi/conda/apptainer/slurm/git settings.
    pub fn cmd_bin(&self, bin: impl AsRef<Path>) -> Command {
        let mut c = Command::new(bin.as_ref());
        // strip host env variables that could leak into cvenv
        for (k, _) in std::env::vars_os() {
            let s = k.to_string_lossy();
            if s.starts_with("CVENV_")
                || s.starts_with("PIXI_")
                || s.starts_with("CONDA_")
                || s.starts_with("APPTAINER")
                || s.starts_with("SINGULARITY")
                || matches!(
                    s.as_ref(),
                    "VIRTUAL_ENV"
                        | "XDG_CONFIG_HOME"
                        | "SLURM_JOB_ID"
                        | "PBS_JOBID"
                        | "NO_COLOR"
                        | "CLICOLOR_FORCE"
                )
            {
                c.env_remove(&k);
            }
        }
        // Keep PATH minimal so tests never depend on host-installed pixi/apptainer/squashfuse.
        c.env("CVENV_CONFIG_DIR", &self.config)
            .env("CVENV_STORE", &self.store)
            .env("CVENV_BUILD_TMPDIR", &self.tmp)
            .env("CVENV_NO_PROMPT", "1")
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.gitconfig)
            .env("GIT_AUTHOR_NAME", "cvenv test")
            .env("GIT_AUTHOR_EMAIL", "test@cvenv.invalid")
            .env("GIT_COMMITTER_NAME", "cvenv test")
            .env("GIT_COMMITTER_EMAIL", "test@cvenv.invalid")
            .env("PATH", format!("{}:/usr/bin:/bin", self.fake_bin.display()))
            .current_dir(&self.work)
            .stdin(Stdio::null());
        c
    }

    pub fn cvenv(&self) -> Command {
        self.cmd_bin(CVENV_BIN)
    }

    pub fn run(&self, args: &[&str]) -> CmdResult {
        let out = self.cvenv().args(args).output().unwrap();
        CmdResult::new(args.join(" "), out)
    }

    /// Write an executable stub script in `fake_bin` via a short-lived `/bin/sh` child so the
    /// test process never holds a writable FD (preventing Linux ETXTBSY races across threads).
    pub fn fake_tool(&self, name: &str, body: &str) -> PathBuf {
        let p = self.fake_bin.join(name);
        write_executable(&p, body);
        p
    }

    /// Install a minimal offline fake `pixi` supporting `init`, `add`, `remove`, `task`, and
    /// `--version`, recording invocations in `log` if requested.
    pub fn install_fake_pixi(&self) -> PathBuf {
        self.fake_tool(
            "pixi",
            r##"#!/usr/bin/env bash
set -eu
cmd="${1:-}"
shift || true
case "$cmd" in
  --version)
    echo "pixi 0.84.2"
    exit 0
    ;;
  init)
    dir=""
    import=""
    channels=()
    platforms=()
    while [ $# -gt 0 ]; do
      case "$1" in
        -c|--channel) channels+=("$2"); shift 2 ;;
        -p|--platform) platforms+=("$2"); shift 2 ;;
        --import) import="$2"; shift 2 ;;
        --format) shift 2 ;;
        -*) shift ;;
        *) dir="$1"; shift ;;
      esac
    done
    [ -n "$dir" ] || dir="."
    mkdir -p "$dir"
    [ ${#channels[@]} -gt 0 ] || channels=("conda-forge")
    [ ${#platforms[@]} -gt 0 ] || platforms=("linux-64")
    ch_toml="$(printf '"%s", ' "${channels[@]}")"
    ch_toml="[${ch_toml%, }]"
    pl_toml="$(printf '"%s", ' "${platforms[@]}")"
    pl_toml="[${pl_toml%, }]"
    {
      echo "[workspace]"
      echo "name = \"$(basename "$dir")\""
      echo "channels = $ch_toml"
      echo "platforms = $pl_toml"
      echo ""
      echo "[tasks]"
      echo ""
      echo "[dependencies]"
      if [ -n "$import" ]; then
        echo "# imported from $import"
        echo "python = \"3.12.*\""
      fi
    } > "$dir/pixi.toml"
    exit 0
    ;;
  add)
    manifest=""
    pypi=0
    pkgs=()
    while [ $# -gt 0 ]; do
      case "$1" in
        --manifest-path) manifest="$2"; shift 2 ;;
        --pypi) pypi=1; shift ;;
        --frozen|--no-lockfile-update) shift ;;
        -*) shift ;;
        *) pkgs+=("$1"); shift ;;
      esac
    done
    [ -n "$manifest" ] || manifest="pixi.toml"
    for p in "${pkgs[@]}"; do
      if [ "$p" = "BAD_SPEC" ]; then
        echo "error: invalid package spec BAD_SPEC" >&2
        exit 1
      fi
    done
    section="[dependencies]"
    [ "$pypi" = 1 ] && section="[pypi-dependencies]"
    if ! grep -qF "$section" "$manifest"; then
      printf '\n%s\n' "$section" >> "$manifest"
    fi
    for p in "${pkgs[@]}"; do
      name="${p%%[=<>!~ ]*}"
      ver="${p#"$name"}"
      [ -n "$ver" ] || ver="*"
      printf '%s = "%s"\n' "$name" "$ver" >> "$manifest"
    done
    exit 0
    ;;
  remove|task)
    printf 'fake-pixi:%s:%s\n' "$cmd" "$*"
    exit 0
    ;;
  *)
    echo "fake-pixi: unhandled subcommand $cmd $*" >&2
    exit 2
    ;;
esac
"##,
        )
    }

    /// Seed a registered env on disk with realistic manifest, registry entry, `.cvenv/env.json`,
    /// optional built image + `image.json` + `packages.txt` + shims.
    pub fn seed_env(&self, spec: SeedEnv<'_>) -> PathBuf {
        let env_dir = spec
            .path
            .map(PathBuf::from)
            .unwrap_or_else(|| self.store.join(spec.name));
        let art = env_dir.join(".cvenv");
        let shims = art.join("bin");
        fs::create_dir_all(&shims).unwrap();
        fs::write(art.join(".gitignore"), "*\n").unwrap();

        let manifest = spec
            .manifest
            .map(PathBuf::from)
            .unwrap_or_else(|| env_dir.join("pixi.toml"));
        if let Some(parent) = manifest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if !spec.omit_manifest {
            let body = spec.manifest_body.unwrap_or(
                "[workspace]\nname = \"demo\"\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\"]\n\n[dependencies]\npython = \"3.12.*\"\n",
            );
            fs::write(&manifest, body).unwrap();
        }
        let manifest_field = if manifest.starts_with(&env_dir) {
            manifest
                .strip_prefix(&env_dir)
                .unwrap()
                .display()
                .to_string()
        } else {
            manifest.display().to_string()
        };
        let env_json = json!({
            "name": spec.name,
            "kind": spec.kind,
            "manifest": manifest_field,
            "pixi_env": spec.pixi_env,
        });
        fs::write(
            art.join("env.json"),
            serde_json::to_string_pretty(&env_json).unwrap(),
        )
        .unwrap();

        // shims: `.cvenv-shim -> cvenv` + command symlinks
        let shim_link = shims.join(".cvenv-shim");
        let _ = fs::remove_file(&shim_link);
        std::os::unix::fs::symlink(CVENV_BIN, &shim_link).unwrap();
        for b in spec.bins {
            let s = shims.join(b);
            let _ = fs::remove_file(&s);
            std::os::unix::fs::symlink(".cvenv-shim", &s).unwrap();
        }

        if spec.built {
            let (image_file, squash_image, mount_dir) = if spec.backend == "squashfuse" {
                let sq_name = "image-b1.sqfs";
                fs::write(art.join(sq_name), b"fake-sqfs-data").unwrap();
                let mnt = self.store.join(".cvenv-mnt/id1/b1");
                fs::create_dir_all(&mnt).unwrap();
                (sq_name, Some(sq_name), Some(mnt))
            } else {
                fs::write(art.join("image.sif"), b"fake-sif-data").unwrap();
                ("image.sif", None, None)
            };
            let _ = image_file;
            let mut exec_paths = serde_json::Map::new();
            for b in spec.bins {
                exec_paths.insert((*b).into(), Value::String(format!("/opt/env/bin/{b}")));
            }
            let meta = json!({
                "cvenv_version": "0.9.0",
                "backend": spec.backend,
                "kind": spec.kind,
                "pixi_env": spec.pixi_env,
                "manifest": spec.built_manifest.unwrap_or(&manifest),
                "built_at": "2026-12-10T00:00:00+0000",
                "build_seconds": 1.2,
                "base_image": "docker://ghcr.io/prefix-dev/pixi:0.84.2-noble",
                "prefix": "/opt/cvenv/envs/default",
                "bins": spec.bins,
                "exec_paths": exec_paths,
                "fingerprint": { "deps": spec.deps_hash.unwrap_or("matching-hash"), "lock": null },
                "stat": { "manifest": null, "lock": null },
                "task_cache": spec.task_cache,
                "squash_image": squash_image,
                "mount_dir": mount_dir,
                "install_path": spec.install_path,
                "replaced": spec.replaced,
                "conda": spec.conda,
                "source": spec.source,
                "linked": false,
            });
            fs::write(
                art.join("image.json"),
                serde_json::to_string_pretty(&meta).unwrap(),
            )
            .unwrap();
            if let Some(pkgs) = spec.packages_txt {
                fs::write(art.join("packages.txt"), pkgs).unwrap();
            }
        }

        if spec.register {
            let reg_path = self.config.join("registry.json");
            let mut reg: Value = fs::read_to_string(&reg_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_else(|| json!({ "envs": {} }));
            reg["envs"][spec.name] = json!({
                "path": env_dir,
                "manifest": manifest,
                "kind": spec.kind,
                "pixi_env": spec.pixi_env,
                "created": "2026-12-10T00:00:00+0000",
            });
            fs::write(&reg_path, serde_json::to_string_pretty(&reg).unwrap()).unwrap();
        }
        env_dir
    }
}

impl Drop for TestCtx {
    fn drop(&mut self) {
        remove_tree(&self.root);
    }
}

pub struct SeedEnv<'a> {
    pub name: &'a str,
    pub path: Option<&'a Path>,
    pub manifest: Option<&'a Path>,
    pub manifest_body: Option<&'a str>,
    pub omit_manifest: bool,
    pub kind: &'a str,
    pub backend: &'a str,
    pub pixi_env: &'a str,
    pub built: bool,
    pub built_manifest: Option<&'a Path>,
    pub deps_hash: Option<&'a str>,
    pub bins: &'a [&'a str],
    pub packages_txt: Option<&'a str>,
    pub task_cache: bool,
    pub install_path: Option<&'a Path>,
    pub replaced: bool,
    pub conda: bool,
    pub source: Option<&'a str>,
    pub register: bool,
}

impl<'a> SeedEnv<'a> {
    pub fn pixi(name: &'a str) -> Self {
        Self {
            name,
            path: None,
            manifest: None,
            manifest_body: None,
            omit_manifest: false,
            kind: "pixi",
            backend: "apptainer",
            pixi_env: "default",
            built: false,
            built_manifest: None,
            deps_hash: None,
            bins: &["python", "pip", "pip3"],
            packages_txt: None,
            task_cache: true,
            install_path: None,
            replaced: false,
            conda: false,
            source: None,
            register: true,
        }
    }
}

pub struct CmdResult {
    pub label: String,
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdResult {
    pub fn new(label: impl Into<String>, out: Output) -> Self {
        Self {
            label: label.into(),
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    pub fn assert_ok(&self) -> &Self {
        assert_eq!(
            self.code, 0,
            "`cvenv {}` failed (exit {})\nstdout:\n{}\nstderr:\n{}",
            self.label, self.code, self.stdout, self.stderr
        );
        self
    }

    pub fn assert_fail(&self) -> &Self {
        assert_ne!(
            self.code, 0,
            "`cvenv {}` succeeded unexpectedly\nstdout:\n{}\nstderr:\n{}",
            self.label, self.stdout, self.stderr
        );
        self
    }

    pub fn assert_code(&self, want: i32) -> &Self {
        assert_eq!(
            self.code, want,
            "`cvenv {}` exited with {} (want {})\nstdout:\n{}\nstderr:\n{}",
            self.label, self.code, want, self.stdout, self.stderr
        );
        self
    }

    pub fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    pub fn json(&self) -> Value {
        self.assert_ok();
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "`cvenv {}` did not emit valid JSON ({e}):\n{}",
                self.label, self.stdout
            )
        })
    }
}

pub fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// Copy an executable via a short-lived child process so the parent test process never holds a
/// writable file descriptor to a binary it is about to execute (preventing ETXTBSY races).
pub fn copy_executable(src: &Path, dst: &Path) {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let status = Command::new("/bin/sh")
        .args(["-c", "cp \"$1\" \"$2\" && chmod 755 \"$2\"", "sh"])
        .arg(src)
        .arg(dst)
        .status()
        .unwrap();
    assert!(status.success());
}

pub fn mode_of(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn remove_tree(p: &Path) {
    if fs::symlink_metadata(p).is_err() {
        return;
    }
    if fs::remove_dir_all(p).is_ok() {
        return;
    }
    fn make_writable(d: &Path) {
        let Ok(m) = fs::symlink_metadata(d) else {
            return;
        };
        if m.file_type().is_dir() {
            let _ = fs::set_permissions(
                d,
                fs::Permissions::from_mode(m.permissions().mode() | 0o700),
            );
            if let Ok(rd) = fs::read_dir(d) {
                for e in rd.flatten() {
                    make_writable(&e.path());
                }
            }
        }
    }
    make_writable(p);
    let _ = fs::remove_dir_all(p);
}
