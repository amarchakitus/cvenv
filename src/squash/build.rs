//! Stage Pixi environments, package their contents and publish SquashFS images.

use super::{
    drop_pixi_envs_link_under, gc_mount_root, mount_root, pixi_home_for, remove_artifacts,
    retire_mount, state, unmount, MountState, PRIVATE_MOUNT_MODE,
};
use crate::build::{build_tmp_root, run_logged};
use crate::env::{compute_fingerprint, cuda_requirement, stat_sig, Backend, Env, Kind, Meta};
use crate::runtime::{find_pixi, pixi_version, write_shims, HOST_ENV_DROP};
use crate::util::{home, human_size, info, lock_file, now_iso, remove_tree, warn, warn_hint};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// PATH while capturing the pixi activation; stripped from the captured PATH.
const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Activation variables that describe the capturing process, not the env.
const ACTIVATION_SKIP: &[&str] = &[
    "PATH",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "HOME",
    "USER",
    "PS1",
    "PIXI_IN_SHELL",
    "CONDA_OVERRIDE_CUDA",
    "PIXI_HOME",
    "PIXI_CACHE_DIR",
    "RATTLER_CACHE_DIR",
    "UV_CACHE_DIR",
    "PIXI_NO_PROGRESS",
    "TMPDIR",
];
/// Split `pixi shell-hook --json` variables into (variables to set, PATH entries to prepend).
fn split_activation(
    vars: &serde_json::Map<String, serde_json::Value>,
    base_path: &str,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut set = BTreeMap::new();
    let mut prepend = vec![];
    let base: Vec<&str> = base_path.split(':').collect();
    for (k, v) in vars {
        let v = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Null => continue, // unset, not the string "null"
            other => other.to_string(),
        };
        if k == "PATH" {
            prepend = v
                .split(':')
                .filter(|p| !p.is_empty() && !base.contains(p))
                .map(String::from)
                .collect();
        } else if !ACTIVATION_SKIP.contains(&k.as_str()) {
            set.insert(k.clone(), v);
        }
    }
    (set, prepend)
}

/// Whether this mksquashfs knows `-quiet` (squashfs-tools 4.3 exits with "invalid option").
fn mksquashfs_has_quiet(mk: &Path) -> bool {
    Command::new(mk)
        .arg("-help")
        .stdin(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains("-quiet")
                || String::from_utf8_lossy(&o.stderr).contains("-quiet")
        })
        .unwrap_or(false)
}

/// Whether `version` (image.json `cvenv_version`) is older than 0.6.0, which started recording
/// sharing. Unknown or missing counts as older.
fn built_before_0_6(version: &str) -> bool {
    let mut it = version.split('.').map(|p| p.parse::<u64>().ok());
    match (it.next().flatten(), it.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) < (0, 6),
        _ => true,
    }
}

/// Whether `version` is 0.6.0 or 0.6.1, which kept unrecorded envs' mount point bits.
fn built_by_0_6_0_or_1(version: &str) -> bool {
    matches!(
        version.split('.').take(3).collect::<Vec<_>>()[..],
        ["0", "6", "0" | "1"]
    )
}

/// pixi must record the mount point, not the scratch directory behind the build symlink.
fn check_no_stage_leak(prefix: &Path, stage: &Path) -> Result<()> {
    let needle = stage.display().to_string();
    let mut files: Vec<PathBuf> = fs::read_dir(prefix.join("bin"))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    files.truncate(300);
    files.push(prefix.join("conda-meta").join("history"));
    let mut buf = vec![0u8; 4096];
    for f in files {
        if !fs::symlink_metadata(&f)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        if let Ok(mut fh) = fs::File::open(&f) {
            let n = fh.read(&mut buf).unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n]).contains(&needle) {
                crate::bail_hint!(
                    "this pixi version resolves the build symlink; use another one (`cvenv config set pixi PATH`)",
                    "{} refers to the build directory {}, not the mount point",
                    f.display(),
                    needle
                );
            }
        }
    }
    Ok(())
}

const STAGE_DIR: &str = "root";

struct StagedEnv {
    prefix: PathBuf,
    bins: Vec<String>,
    activation: BTreeMap<String, String>,
    path_prepend: Vec<String>,
    packages: Vec<u8>,
}

fn capture_activation(
    env: &Env,
    pixi: &Path,
    home_dir: &Path,
    cache: &Path,
    work: &Path,
    cuda: Option<&str>,
    log: &mut fs::File,
) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let manifest = env.manifest.display().to_string();
    let mut hook = Command::new(pixi);
    hook.args([
        "shell-hook",
        "--json",
        "--frozen",
        "--manifest-path",
        &manifest,
        "-e",
        &env.pixi_env,
    ])
    .current_dir(env.manifest_dir())
    .env_clear()
    .env("HOME", home())
    .env("USER", crate::util::username())
    .env("PATH", BASE_PATH)
    .env("PIXI_HOME", home_dir)
    .env("PIXI_CACHE_DIR", cache)
    .env("TMPDIR", work)
    .stdin(Stdio::null());
    if let Some(cu) = cuda {
        hook.env("CONDA_OVERRIDE_CUDA", cu);
    }
    let out = hook.output().context("running `pixi shell-hook`")?;
    log.write_all(&out.stderr)?;
    if !out.status.success() {
        bail!(
            "capturing the pixi activation failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parsing `pixi shell-hook --json` output")?;
    let vars = v
        .get("environment_variables")
        .and_then(|x| x.as_object())
        .ok_or_else(|| anyhow!("unexpected `pixi shell-hook --json` output"))?;
    let (activation, path_prepend) = split_activation(vars, BASE_PATH);
    writeln!(
        log,
        "# activation: {} variables, PATH += {}",
        activation.len(),
        path_prepend.join(":")
    )?;

    Ok((activation, path_prepend))
}

/// Install through the mount symlink so embedded paths survive publication.
fn stage_pixi(
    env: &Env,
    pixi: &Path,
    work: &Path,
    cache: &Path,
    mnt: &Path,
    update: bool,
    log: &mut fs::File,
) -> Result<StagedEnv> {
    let stage = work.join(STAGE_DIR);
    let home_dir = pixi_home_for(&work.join("pixi-home"), mnt)?;
    let cuda = std::env::var("CONDA_OVERRIDE_CUDA")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| cuda_requirement(env));
    let manifest = env.manifest.display().to_string();
    let pixi_cmd = |args: &[&str]| -> Command {
        let mut c = Command::new(pixi);
        c.args(args)
            .current_dir(env.manifest_dir())
            .env("PIXI_HOME", &home_dir)
            .env("PIXI_CACHE_DIR", cache)
            .env("RATTLER_CACHE_DIR", cache)
            .env("UV_CACHE_DIR", cache.join("uv"))
            .env("PIXI_NO_PROGRESS", "true")
            .env("TMPDIR", work);
        for k in HOST_ENV_DROP {
            c.env_remove(k);
        }
        // host settings that would override PIXI_HOME's config (install location)
        c.env_remove("PIXI_CONFIG_FILE")
            .env_remove("PIXI_NO_CONFIG");
        if let Some(cu) = &cuda {
            // pixi checks [system-requirements] against the build machine, which usually has no GPU
            c.env("CONDA_OVERRIDE_CUDA", cu);
        }
        c
    };
    if update
        && !run_logged(
            &mut pixi_cmd(&["update", "--manifest-path", &manifest]),
            log,
        )?
        .success()
    {
        bail!("`pixi update` failed");
    }
    if !run_logged(
        &mut pixi_cmd(&["install", "--manifest-path", &manifest, "-e", &env.pixi_env]),
        log,
    )?
    .success()
    {
        bail!("`pixi install` failed");
    }
    let proj = fs::read_dir(mnt)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .find(|n| {
            mnt.join(n)
                .join("envs")
                .join(&env.pixi_env)
                .join("conda-meta")
                .is_dir()
        })
        .ok_or_else(|| anyhow!("pixi did not install the env under {}", mnt.display()))?;
    let prefix = mnt.join(proj).join("envs").join(&env.pixi_env);
    check_no_stage_leak(&prefix, &stage)?;

    let (activation, path_prepend) =
        capture_activation(env, pixi, &home_dir, cache, work, cuda.as_deref(), log)?;
    let mut bins: Vec<String> = fs::read_dir(prefix.join("bin"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    bins.sort();
    let pkgs = pixi_cmd(&[
        "list",
        "--frozen",
        "--manifest-path",
        &manifest,
        "-e",
        &env.pixi_env,
    ])
    .stdin(Stdio::null())
    .output()?;
    // pixi's task cache goes next to the env, which is read-only once squashed: a link to
    // the directory `cvenv run` opens on TASK_CACHE_FD
    let workspace_dir = prefix.parent().and_then(Path::parent).unwrap_or(mnt);
    let tc = workspace_dir.join(crate::runtime::TASK_CACHE_DIR);
    if fs::symlink_metadata(&tc).is_ok() {
        remove_tree(&tc);
        let _ = fs::remove_file(&tc);
    }
    std::os::unix::fs::symlink(
        format!("/proc/self/fd/{}", crate::runtime::TASK_CACHE_FD),
        &tc,
    )?;
    let src = stage.join(".cvenv-src");
    fs::create_dir_all(&src)?;
    fs::copy(
        &env.manifest,
        src.join(env.manifest.file_name().unwrap_or_default()),
    )?;
    if env.lock_path().is_file() {
        fs::copy(env.lock_path(), src.join("pixi.lock"))?;
    }
    fs::write(src.join("packages.txt"), &pkgs.stdout)?;

    Ok(StagedEnv {
        prefix,
        bins,
        activation,
        path_prepend,
        packages: pkgs.stdout,
    })
}

fn create_image(
    mksquashfs: &Path,
    stage: &Path,
    partial: &Path,
    log: &mut fs::File,
) -> Result<crate::compression::Compression> {
    let compression = crate::compression::for_squashfuse(mksquashfs);
    let mut mk = Command::new(mksquashfs);
    mk.arg(stage)
        .arg(partial)
        .args(["-noappend", "-no-progress", "-no-xattrs"])
        .args(compression.mksquashfs_args());
    if mksquashfs_has_quiet(mksquashfs) {
        mk.arg("-quiet"); // squashfs-tools >= 4.4; older ones (e.g. EL8's 4.3) reject it
    }
    if !run_logged(&mut mk, log)?.success() {
        bail!("mksquashfs failed");
    }
    Ok(compression)
}

/// Stage and package the workspace before switching the active image.
pub(crate) fn build(
    env: &Env,
    update: bool,
    fresh_cache: bool,
    keep_build_dir: bool,
    incremental: bool,
) -> Result<()> {
    let pixi = find_pixi()?;
    let mksquashfs = crate::wrap::find_mksquashfs()?;
    if let Err(e) = Backend::Squashfuse.require_tool() {
        warn(&format!(
            "{:#}. The image will be built, but can't be used until squashfuse is available",
            e
        ));
    }
    if !env.manifest.is_file() {
        bail!("manifest not found: {}", env.manifest.display());
    }
    crate::build::check_workspace_pixi_config(env)?;
    env.ensure_art()?;
    let _lock = lock_file(
        &env.art().join(".build.lock"),
        false,
        &format!("env '{}' (another build is running?)", env.name),
    )?;
    if incremental {
        info("--incremental has no effect with the squashfuse backend (builds reuse the package cache)");
    }
    // the squashfuse backend runs on the host OS: no base image, nothing to run commands in
    for key in ["post-commands", "base-image"] {
        if env.cfg().contains_key(key) {
            warn(&format!(
                "[tool.cvenv] {} is ignored by the squashfuse backend (it runs on the host OS)",
                key
            ));
        }
    }

    let tmp_root = build_tmp_root()?;
    let work = tmp_root.join(format!("build-{}-{}", env.name, std::process::id()));
    remove_tree(&work);
    let stage = work.join(STAGE_DIR);
    fs::create_dir_all(&stage)?;
    let (cache, _cache_lock) = crate::cache::prepare(&work, fresh_cache)?;

    let id = format!(
        "{}-{}",
        chrono::Local::now().format("%Y%m%d%H%M%S"),
        std::process::id()
    );
    let id_dir = mount_root().join(env.ensure_env_id()?);
    let mnt = id_dir.join(&id);
    if mnt.as_os_str().len() > 180 {
        crate::bail_hint!(
            "use a shorter mount root: `cvenv config set mount-root DIR`",
            "the mount path {} is too long ({} characters; conda packages allow about 200)",
            mnt.display(),
            mnt.as_os_str().len()
        );
    }
    fs::create_dir_all(&id_dir).with_context(|| format!("creating {}", id_dir.display()))?;
    let _ = fs::remove_file(&mnt);
    std::os::unix::fs::symlink(&stage, &mnt)
        .with_context(|| format!("creating {}", mnt.display()))?;
    let image_name = format!("image-{}.sqfs", id);
    let image = env.art().join(&image_name);
    let partial = PathBuf::from(format!("{}.partial", image.display()));
    let log_path = env.art().join("build.log");

    info(&format!(
        "building env '{}' (pixi env '{}', squashfuse backend)",
        env.name, env.pixi_env
    ));
    info(&format!("  manifest   : {}", env.manifest.display()));
    info(&format!("  build dir  : {}", work.display()));
    info(&format!("  image      : {}", image.display()));
    let t0 = Instant::now();

    let res = (|| -> Result<(Vec<u8>, Meta)> {
        let mut log = fs::File::create(&log_path)
            .with_context(|| format!("creating {}", log_path.display()))?;
        writeln!(
            log,
            "# {}\n# squashfuse build of '{}': installs into {} (staged in {})\n",
            now_iso(),
            env.name,
            mnt.display(),
            stage.display()
        )?;
        let StagedEnv {
            prefix,
            bins,
            activation,
            path_prepend,
            packages,
        } = stage_pixi(env, &pixi, &work, &cache, &mnt, update, &mut log)?;
        info(&format!(
            "squashing {} (single file for the whole env)",
            prefix.display()
        ));
        let compression = create_image(&mksquashfs, &stage, &partial, &mut log)?;
        fs::rename(&partial, &image)?;
        // the build symlink becomes the (empty) mount point: private unless shared below
        // (create_dir would leave it 0775 under umask 0002)
        fs::remove_file(&mnt)?;
        fs::create_dir(&mnt)?;
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mnt, fs::Permissions::from_mode(PRIVATE_MOUNT_MODE))?;
        }

        let fresh = Env::new(&env.name, &env.record()); // re-read the manifest: pixi may have touched it
        let image_size = fs::metadata(&image)?.len();
        Ok((
            packages,
            Meta {
                kind: Kind::Pixi,
                backend: Backend::Squashfuse,
                task_cache: true,
                name: env.name.clone(),
                pixi_env: env.pixi_env.clone(),
                manifest: env.manifest.clone(),
                built_at: now_iso(),
                build_seconds: (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                base_image: "none (runs on the host OS)".into(),
                pixi_version: pixi_version(&pixi),
                cvenv_version: env!("CARGO_PKG_VERSION").into(),
                image_size,
                fingerprint: compute_fingerprint(&fresh)?,
                stat: stat_sig(&fresh),
                exec_paths: bins
                    .iter()
                    .map(|b| (b.clone(), prefix.join("bin").join(b).display().to_string()))
                    .collect(),
                bins,
                prefix: Some(prefix.display().to_string()),
                squash_image: Some(image_name.clone()),
                mount_dir: Some(mnt.clone()),
                activation,
                path_prepend,
                compression: Some(compression.name().into()),
                ..Default::default()
            },
        ))
    })();

    let (packages, meta) = match res {
        Ok(m) => m,
        Err(e) => {
            match fs::symlink_metadata(&mnt) {
                Ok(m) if m.file_type().is_symlink() => {
                    let _ = fs::remove_file(&mnt);
                }
                // already turned into the (empty) mount point: nothing refers to it yet
                Ok(m) if m.is_dir() => {
                    let _ = fs::remove_dir(&mnt);
                }
                _ => {}
            }
            let _ = fs::remove_file(&partial);
            let _ = fs::remove_file(&image); // new id: nothing refers to it yet
            drop_pixi_envs_link_under(env, &id_dir);
            if !keep_build_dir {
                remove_tree(&work);
            }
            bail!(
                "build failed: {:#}\nThe previous image (if any) is untouched. Log: {}",
                e,
                log_path.display()
            );
        }
    };
    let previous = env
        .meta()
        .filter(|m| m.backend == Backend::Squashfuse && m.kind == Kind::Pixi);
    apply_build_sharing(env, previous.as_ref(), &mnt, &image);
    // switch: new processes use the new image from here on; running ones keep the old mount
    env.save_meta(&meta)?;
    // only now: a failed build leaves the previous build's package list
    fs::write(env.art().join("packages.txt"), &packages)?;
    env.write_env_file()?;
    let n = write_shims(env, &meta.bins)?;
    drop_pixi_envs_link_under(env, &id_dir);
    if let Some(old) = previous.as_ref().and_then(|m| m.mount_dir.as_ref()) {
        if *old != mnt {
            retire_mount(old);
        }
    }
    remove_artifacts(env, Some(&meta));
    gc_mount_root(&mount_root());
    crate::share::reapply(env);
    if !keep_build_dir {
        remove_tree(&work);
    }
    info(&format!(
        "built '{}' in {:.0}s: {} ({}, {} commands shimmed)",
        env.name,
        t0.elapsed().as_secs_f64(),
        env.image().display(),
        human_size(meta.image_size),
        n
    ));
    Ok(())
}

/// Open a newly built squashfuse mount point and image according to the env's sharing
/// record, or preserve permissions from cvenv <= 0.6.1 (which recorded no sharing).
fn apply_build_sharing(env: &Env, previous: Option<&Meta>, mnt: &Path, image: &Path) {
    if env.share().is_some() && !crate::share::shareable_here() {
        // (said by the re-apply after the build)
    } else if let Some(spec) = env.share() {
        // and the image: mksquashfs wrote it under the umask
        let mount_point_ok = crate::share::open_mount_point(mnt, &spec, false);
        let image_ok = crate::share::open_file(image, &spec);
        if !mount_point_ok || !image_ok {
            warn(&format!(
                "could not open the new image or its mount point {} to the users the env is \
                 shared with",
                mnt.display()
            ));
        }
    } else if env.share_record().is_none() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // recorded by an earlier rebuild: applied as is (the old mount point may be busy)
        let recorded = env.legacy_share();
        let version = previous.map(|m| m.cvenv_version.as_str());
        // the mount point to check: one an earlier rebuild couldn't (in use), else the
        // previous one if cvenv <= 0.6.1 made it
        let probe = if recorded.is_some() {
            None
        } else {
            env.legacy_share_probe().or_else(|| {
                previous
                    .filter(|_| {
                        version.is_some_and(|v| built_before_0_6(v) || built_by_0_6_0_or_1(v))
                    })
                    .and_then(|m| m.mount_dir.clone())
            })
        };
        // a mounted directory shows the image's root, not its own mode: release it first
        let old = match probe {
            Some(d) => {
                if state(&d) != MountState::NotMounted {
                    unmount(&d, false);
                }
                if state(&d) == MountState::NotMounted {
                    // checked now (also if gone): nothing left to check later
                    let _ = env.set_legacy_share_probe(None);
                    fs::metadata(&d)
                        .ok()
                        .map(|md| (md.permissions().mode() & 0o077, md.gid()))
                } else {
                    // keep it for the next rebuild (this image is from 0.6.2: it wouldn't)
                    let _ = env.set_legacy_share_probe(Some(d.clone()));
                    warn_hint(
                        &format!(
                            "could not check whether env '{}' was shared by an older cvenv: \
                             {} is in use",
                            env.name,
                            d.display()
                        ),
                        &format!(
                            "the next rebuild checks again; if others use the env meanwhile, run \
                             `cvenv share {} [--group GRP] [--world]`",
                            env.name
                        ),
                    );
                    None
                }
            }
            None => None,
        };
        // sharing always made the mount point writable for others (fusermount needs it); the
        // default umask doesn't, so read-only bits (0755) are not a share, nor group write
        // for the user's own private group (umask 0002 with user private groups). Under
        // umask 0002 with a shared primary group it was group-writable in 0.6.1 too: kept,
        // with the warning.
        let found = old
            .filter(|&(bits, gid)| {
                bits & 0o002 != 0
                    || (bits & 0o020 != 0 && !crate::util::is_private_primary_group(gid))
            })
            .map(|(bits, gid)| crate::env::LegacyShare {
                mode: 0o700 | bits,
                gid: Some(gid),
            });
        if let Some(ls) = found {
            let _ = env.set_legacy_share(ls);
        }
        if let Some(ls) = recorded.or(found) {
            // the old share's group (`--group GRP`); where it can't be set, no group bits: they
            // would open it to our primary group instead
            let group_ok = |f: &Path| ls.gid.is_none_or(|g| crate::util::keep_group(f, g));
            let mode = PRIVATE_MOUNT_MODE | (ls.mode & 0o077);
            let without_group = |ok: bool| {
                if ok {
                    mode
                } else {
                    crate::util::group_as_other(mode)
                }
            };
            let mnt_mode = without_group(group_ok(mnt));
            let _ = fs::set_permissions(mnt, fs::Permissions::from_mode(mnt_mode));
            // the image readable for the same users (`share::reapply` doesn't run: no record)
            let img_mode = 0o600 | (without_group(group_ok(image)) & 0o044);
            let _ = fs::set_permissions(image, fs::Permissions::from_mode(img_mode));
            warn_hint(
                &format!(
                    "env '{}' has no recorded sharing; its mount point keeps the permissions \
                     it had with an older cvenv ({:o})",
                    env.name, mnt_mode
                ),
                &format!(
                    "record it: `cvenv share {n} [--group GRP] [--world]`, or `cvenv share {n} \
                     --private`",
                    n = env.name
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn sharing_was_recorded_from_0_6() {
        assert!(built_before_0_6("0.5.4"));
        assert!(built_before_0_6(""));
        assert!(!built_before_0_6("0.6.0"));
        assert!(!built_before_0_6("0.6.2"));
        assert!(!built_before_0_6("1.0.0"));
        assert!(built_by_0_6_0_or_1("0.6.0") && built_by_0_6_0_or_1("0.6.1"));
        assert!(!built_by_0_6_0_or_1("0.6.2") && !built_by_0_6_0_or_1("0.5.4"));
    }

    #[test]
    fn activation_split() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"PATH": "/e/bin:/e/sbin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                "CONDA_PREFIX": "/e", "PIXI_IN_SHELL": "1", "HOME": "/h", "CONDA_SHLVL": 1,
                "UNSET_ME": null}"#,
        )
        .unwrap();
        let (set, pre) = split_activation(v.as_object().unwrap(), BASE_PATH);
        assert_eq!(pre, vec!["/e/bin", "/e/sbin"]);
        assert_eq!(set.get("CONDA_PREFIX").map(String::as_str), Some("/e"));
        assert_eq!(set.get("CONDA_SHLVL").map(String::as_str), Some("1"));
        assert!(!set.contains_key("UNSET_ME")); // null: not the string "null"
        assert!(
            !set.contains_key("PIXI_IN_SHELL")
                && !set.contains_key("HOME")
                && !set.contains_key("PATH")
        );
    }

    #[test]
    fn legacy_share_policy_preserves_shares_and_ignores_private_envs() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new("legacy-share");
        let env_dir = d.join("env");
        fs::create_dir_all(env_dir.join(crate::env::ART_DIR)).unwrap();
        let make_env = || {
            Env::new(
                "demo",
                &crate::env::Record {
                    path: env_dir.clone(),
                    manifest: env_dir.join("pixi.toml"),
                    kind: Kind::Pixi,
                    pixi_env: "default".into(),
                    created: None,
                },
            )
        };
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let fresh_pair = |name: &str| {
            let mnt = d.join(format!("mnt-{name}"));
            let img = env_dir
                .join(crate::env::ART_DIR)
                .join(format!("image-{name}.sqfs"));
            fs::create_dir_all(&mnt).unwrap();
            fs::set_permissions(&mnt, fs::Permissions::from_mode(PRIVATE_MOUNT_MODE)).unwrap();
            fs::write(&img, "sqfs").unwrap();
            fs::set_permissions(&img, fs::Permissions::from_mode(0o600)).unwrap();
            (mnt, img)
        };

        // 1. world-shared by 0.5.4 (old mount 0777, no share record): keeps bits & records legacy_share
        let old_mnt = d.join("old-054");
        fs::create_dir_all(&old_mnt).unwrap();
        fs::set_permissions(&old_mnt, fs::Permissions::from_mode(0o777)).unwrap();
        let env = make_env();
        env.write_env_file().unwrap();
        let prev_054 = Meta {
            backend: Backend::Squashfuse,
            kind: Kind::Pixi,
            cvenv_version: "0.5.4".into(),
            mount_dir: Some(old_mnt.clone()),
            ..Default::default()
        };
        let (mnt1, img1) = fresh_pair("1");
        apply_build_sharing(&env, Some(&prev_054), &mnt1, &img1);
        assert_eq!(mode(&mnt1), 0o777);
        assert_eq!(mode(&img1), 0o644);
        assert!(env.share_record().is_none()); // never fabricates `share`
        assert!(env.legacy_share().is_some());

        // 2. recorded legacy_share re-applies without inspecting the old mount point
        fs::set_permissions(&mnt1, fs::Permissions::from_mode(0o700)).unwrap();
        let prev_new = Meta {
            backend: Backend::Squashfuse,
            kind: Kind::Pixi,
            cvenv_version: "0.9.0".into(),
            mount_dir: Some(mnt1.clone()),
            ..Default::default()
        };
        let (mnt2, img2) = fresh_pair("2");
        apply_build_sharing(&env, Some(&prev_new), &mnt2, &img2);
        assert_eq!(mode(&mnt2), 0o777);
        assert_eq!(mode(&img2), 0o644);

        // 3. env explicitly marked private (`share: null`): stays 0711 even if prev was 0.6.1
        env.set_share(None).unwrap();
        assert!(env.legacy_share().is_none());
        let prev_061 = Meta {
            cvenv_version: "0.6.1".into(),
            mount_dir: Some(old_mnt.clone()),
            ..prev_054.clone()
        };
        let (mnt3, img3) = fresh_pair("3");
        apply_build_sharing(&env, Some(&prev_061), &mnt3, &img3);
        assert_eq!(mode(&mnt3), PRIVATE_MOUNT_MODE);
        assert_eq!(mode(&img3), 0o600);

        // 4. never-shared 0.5.4 env under umask 0022 (old mount 0755): NOT treated as shared
        fs::remove_file(env.art().join(crate::env::ENV_FILE)).unwrap();
        env.write_env_file().unwrap();
        fs::set_permissions(&old_mnt, fs::Permissions::from_mode(0o755)).unwrap();
        let (mnt4, img4) = fresh_pair("4");
        apply_build_sharing(&env, Some(&prev_054), &mnt4, &img4);
        assert_eq!(mode(&mnt4), PRIVATE_MOUNT_MODE);
        assert_eq!(mode(&img4), 0o600);
        assert!(env.legacy_share().is_none());
    }

    #[test]
    fn check_no_stage_leak_catches_leaks_and_skips_symlinks() {
        let d = TempDir::new("stageleak");
        let stage = Path::new("/tmp/cvenv-stage-999");
        let prefix = d.join("prefix");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        fs::write(prefix.join("bin/ok"), "#!/mnt/env/bin/python\n").unwrap();
        // symlinks are skipped even if target contains stage path
        std::os::unix::fs::symlink(stage.join("bin/x"), prefix.join("bin/link")).unwrap();
        assert!(check_no_stage_leak(&prefix, stage).is_ok());

        fs::write(
            prefix.join("bin/bad"),
            format!("#!{}/bin/python\n", stage.display()),
        )
        .unwrap();
        let err = check_no_stage_leak(&prefix, stage).unwrap_err();
        assert!(err.downcast_ref::<crate::util::Hinted>().is_some());
    }
}
