//! `cvenv init`: creating or adopting a pixi workspace (`--import`, `--cuda`).

use crate::env::{find_manifest, Env, Kind, Record};
use crate::runtime::find_pixi;
use crate::util::{expand, info, is_under, now_iso, remove_tree, warn, warn_hint};
use crate::{config, env, runtime, util};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

#[derive(clap::Args)]
pub(crate) struct InitOpts {
    /// Env name, or a project directory (`.`, `~/proj`, `path/to/dir`): the manifest
    /// goes there, the images to <store>/NAME
    name: String,
    /// Env name for a project directory (default: the directory's name)
    #[arg(long = "name", value_name = "NAME")]
    env_name: Option<String>,
    /// Env directory holding the images (default: <store>/NAME)
    #[arg(long)]
    path: Option<String>,
    /// Create a git repository: default for new manifests outside the store
    #[arg(long, value_parser = ["git", "none"])]
    vcs: Option<String>,
    /// Register an existing pixi.toml/pyproject.toml (or its directory)
    #[arg(long)]
    manifest: Option<String>,
    /// pixi environment to build (default: "default")
    #[arg(long)]
    pixi_env: Option<String>,
    /// Channel for a new manifest (repeatable; default conda-forge)
    #[arg(short, long)]
    channel: Vec<String>,
    /// Platform for a new manifest (repeatable; default: this machine's, e.g. linux-64)
    #[arg(short, long)]
    platform: Vec<String>,
    /// Add `[system-requirements] cuda = VER` (needed to resolve GPU builds)
    #[arg(long)]
    cuda: Option<String>,
    /// Create the manifest from a conda environment.yml or a pip requirements.txt
    #[arg(long = "import", value_name = "FILE")]
    import: Option<String>,
    /// Python version for --import requirements.txt (default 3.12)
    #[arg(long)]
    python: Option<String>,
    /// Packages to add to a new manifest
    packages: Vec<String>,
}

pub(crate) fn cmd_init(opts: InitOpts) -> Result<()> {
    let InitOpts {
        name: name_arg,
        env_name,
        path,
        vcs,
        manifest,
        pixi_env,
        channel: channels,
        platform: platforms,
        cuda,
        import,
        python,
        packages,
    } = opts;
    // `cvenv init .`: a project directory instead of a name (like `uv init .`)
    let project = looks_like_path(&name_arg).then(|| expand(&name_arg));
    let name = match (&project, env_name) {
        (Some(_), _) if manifest.is_some() => {
            bail!("--manifest can't be combined with a project directory (it is the manifest)")
        }
        (Some(_), Some(n)) => n,
        (Some(dir), None) => env::name_from_dir(dir).ok_or_else(|| {
            anyhow::anyhow!(
                "can't derive an env name from {}; pass --name",
                dir.display()
            )
        })?,
        (None, Some(_)) => {
            bail!("--name is only for `cvenv init DIR`; the env name is the first argument")
        }
        (None, None) => name_arg,
    };
    let name = name.as_str();
    if vcs.as_deref() == Some("git") && util::which("git").is_none() {
        bail!("--vcs git: git not found on PATH");
    }
    let path = env::new_env_dir(name, path)?;

    // where the manifest is looked for / created: the project dir, else the env dir
    let ws = project.clone().unwrap_or_else(|| path.clone());

    let import = import.map(|f| expand(&f));
    if let Some(f) = &import {
        if !f.is_file() {
            bail!("--import: {} not found", f.display());
        }
        if manifest.is_some() {
            bail!("--import and --manifest can't be combined");
        }
        if ws.is_dir() && find_manifest(&ws).is_some() {
            bail!(
                "{} already has a manifest; --import needs a new directory",
                ws.display()
            );
        }
    }
    let import_kind = import.as_ref().map(|f| {
        let n = f
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        if n.ends_with(".yml") || n.ends_with(".yaml") {
            "conda"
        } else {
            "pip"
        }
    });
    // created_ws: `init` created the workspace directory itself
    let (manifest, created, created_ws) = if let Some(m) = manifest {
        let given = expand(&m);
        let Some(mf) = find_manifest(&given) else {
            // a directory with a plain pyproject.toml: say what is missing
            if given.join("pyproject.toml").is_file() {
                crate::bail_hint!(
                    "add one (`pixi init --format pyproject`), or create a separate pixi.toml",
                    "{} has no [tool.pixi] table",
                    given.join("pyproject.toml").display()
                );
            }
            bail!("no pixi.toml/pyproject.toml found at {}", m);
        };
        if mf.file_name().is_some_and(|n| n == "pyproject.toml") && !env::pyproject_has_pixi(&mf) {
            warn_hint(
                &format!("{} has no [tool.pixi] table", mf.display()),
                "add one (`pixi init --format pyproject`), or create a separate pixi.toml",
            );
        }
        fs::create_dir_all(&path)?;
        (mf, false, false)
    } else if let Some(mf) = if ws.is_dir() {
        find_manifest(&ws)
    } else {
        None
    } {
        info(&format!("using existing manifest {}", mf.display()));
        (mf, false, false)
    } else {
        let pixi = find_pixi()?;
        let existed = ws.is_dir();
        if ws.join("pyproject.toml").is_file() {
            info("pyproject.toml has no [tool.pixi]; creating pixi.toml next to it");
        }
        fs::create_dir_all(&ws)?;
        let mut cmd = host_pixi_cmd(&pixi);
        cmd.arg("init").arg(&ws);
        if import_kind == Some("conda") {
            // pixi converts environment.yml (channels, conda deps and the pip: section)
            cmd.arg("--import").arg(import.as_ref().unwrap());
        } else {
            cmd.args(["--format", "pixi"]);
        }
        let channels = if channels.is_empty() && import_kind != Some("conda") {
            vec!["conda-forge".to_string()]
        } else {
            channels
        };
        let platforms = if platforms.is_empty() {
            vec![host_platform().to_string()]
        } else {
            platforms
        };
        for c in &channels {
            cmd.args(["-c", c]);
        }
        for p in &platforms {
            cmd.args(["-p", p]);
        }
        if !cmd.status()?.success() {
            if !existed {
                let _ = fs::remove_dir(&ws); // only removes it if still empty
            }
            bail!("`pixi init` failed");
        }
        let mf = ws.join("pixi.toml");
        if let Some(c) = &cuda {
            let s = fs::read_to_string(&mf)?;
            match with_cuda_requirement(&s, c) {
                Some(new) => fs::write(&mf, new)?,
                None => warn(&format!(
                    "{} already sets [system-requirements] cuda; --cuda {} was not applied",
                    mf.display(),
                    c
                )),
            }
        }
        (mf, true, !existed)
    };
    if cuda.is_some() && !created {
        warn("--cuda only applies to new manifests; add [system-requirements] cuda by hand");
    }

    // like `uv init`: a git repo for new projects, never nested in an existing one
    let want_git = match vcs.as_deref() {
        Some("git") => true,
        Some(_) => false,
        None => created && !is_under(&ws, &config::store_dir()) && util::which("git").is_some(),
    };
    let mut git_inited = false;
    if want_git && !inside_git_repo(&ws) {
        match Command::new("git").args(["init", "-q"]).arg(&ws).status() {
            Ok(st) if st.success() => {
                git_inited = true;
                info(&format!("initialized a git repository in {}", ws.display()))
            }
            _ => warn("`git init` failed; continuing without a repository"),
        }
    }
    // `.cvenv/` ignores itself in git (see ensure_art_dir)
    let art_existed = path.join(env::ART_DIR).exists();
    env::ensure_art_dir(&path)?;

    let rec = Record {
        path: path.clone(),
        manifest: manifest.clone(),
        kind: Kind::Pixi,
        pixi_env: pixi_env.clone().unwrap_or_else(|| "default".into()),
        created: Some(now_iso()),
    };
    let env = Env::new(name, &rec);
    if let Some(pe) = &pixi_env {
        if pe != "default"
            && env
                .pixi_table()
                .get("environments")
                .and_then(|e| e.get(pe))
                .is_none()
        {
            warn(&format!(
                "pixi environment '{}' is not defined in {} (yet)",
                pe,
                manifest.display()
            ));
        }
    }
    // before registering: a failed import leaves nothing registered (and no manifest that
    // would make a second `cvenv init` refuse)
    if import_kind == Some("pip") {
        if let Err(e) = import_requirements(
            &manifest,
            import.as_ref().unwrap(),
            python.as_deref().unwrap_or("3.12"),
        ) {
            // only what this `init` created: never files that were in the directory before
            if created {
                let _ = fs::remove_file(&manifest);
                let _ = fs::remove_file(manifest.with_file_name("pixi.lock"));
            }
            if git_inited {
                remove_tree(&ws.join(".git"));
            }
            if created_ws {
                // `pixi init` also wrote these into the new directory
                remove_tree(&ws.join(".pixi"));
                let _ = fs::remove_file(ws.join(".gitattributes"));
                let _ = fs::remove_file(ws.join(".gitignore"));
                remove_tree(&ws.join(".cvenv"));
                let _ = fs::remove_dir(&ws); // only if nothing else is left
            }
            if path != ws && !art_existed {
                remove_tree(&path.join(env::ART_DIR));
                let _ = fs::remove_dir(&path); // only if nothing else is left
            }
            return Err(e.context("importing the requirements failed; nothing was registered"));
        }
    } else if python.is_some() {
        warn("--python only applies to --import requirements.txt; use `cvenv add python=X.Y`");
    }
    env::register(name, rec, env::Registration::Create)?;
    runtime::write_shim_link(&env)?;
    runtime::write_activate_script(&env)?;
    env.write_env_file()?;
    if created && !packages.is_empty() {
        let ok = host_pixi_cmd(&find_pixi()?)
            .arg("add")
            .arg("--manifest-path")
            .arg(&manifest)
            .arg("--frozen")
            .args(&packages)
            .status()?
            .success();
        if !ok {
            warn(&format!(
                "adding packages failed; edit {} by hand",
                manifest.display()
            ));
        }
    } else if !packages.is_empty() {
        warn("packages are only added to newly created manifests; use `cvenv add`");
    }
    if let Some(f) = &import {
        info(&format!(
            "imported {} into {}",
            f.display(),
            manifest.display()
        ));
    }
    info(&format!("created env '{}' in {}", name, path.display()));
    // status, so stderr; a new manifest without packages needs some first
    let empty = created && packages.is_empty() && import.is_none();
    eprint!(
        "{}",
        next_steps(name, empty, std::env::var_os("CVENV_SHELL_HOOK").is_some())
    );
    Ok(())
}

/// How to activate env `name` in this shell: `cvenv activate` needs the shell hook.
pub(crate) fn activate_cmd(name: &str, hooked: bool) -> String {
    if hooked {
        format!("cvenv activate {}", name)
    } else {
        format!("eval \"$(cvenv activate {})\"", name)
    }
}

/// What to do after `cvenv init NAME`: add packages (only to a new, empty manifest), build,
/// activate (`eval` without the shell hook).
fn next_steps(name: &str, empty: bool, hooked: bool) -> String {
    let activate = activate_cmd(name, hooked);
    let mut steps = vec![];
    if empty {
        steps.push((
            format!("cvenv add --env {} python numpy", name),
            "add packages to the manifest",
        ));
    }
    steps.push((format!("cvenv rebuild --env {}", name), "build the image"));
    steps.push((activate, "put its commands on PATH"));
    let w = steps.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    let mut out = String::from("Next steps:\n");
    for (c, what) in steps {
        out.push_str(&format!("  {:<w$}   # {}\n", c, what, w = w));
    }
    out
}

/// The conda platform of this machine (new manifests default to it; an aarch64 cluster
/// can't install a manifest that only lists linux-64).
pub(crate) fn host_platform() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "linux-aarch64",
        _ => "linux-64",
    }
}

/// `cvenv init` argument that is a directory rather than an env name.
pub(crate) fn looks_like_path(s: &str) -> bool {
    s == "." || s == ".." || s.starts_with('~') || s.contains('/')
}

pub(crate) fn inside_git_repo(dir: &Path) -> bool {
    Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Host pixi, without host variables that point at other installations (CONDA_PREFIX, ...).
fn host_pixi_cmd(pixi: &Path) -> Command {
    let mut c = Command::new(pixi);
    for k in crate::runtime::HOST_ENV_DROP {
        c.env_remove(k);
    }
    c
}

/// `manifest` (pixi.toml text) with `cuda = "<ver>"` in `[system-requirements]`, added to an
/// existing table (e.g. from `pixi init --import`) or as a new one. None: cuda is already set.
/// Edits the text, so the file's layout and comments stay.
pub(crate) fn with_cuda_requirement(manifest: &str, ver: &str) -> Option<String> {
    let value = toml::Value::String(ver.to_string()).to_string();
    let lines: Vec<&str> = manifest.lines().collect();
    let header = |l: &str| l.trim().starts_with('[');
    let Some(start) = lines
        .iter()
        .position(|l| l.split('#').next().unwrap_or("").trim() == "[system-requirements]")
    else {
        let mut s = manifest.to_string();
        if !s.ends_with('\n') && !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&format!("\n[system-requirements]\ncuda = {}\n", value));
        return Some(s);
    };
    let end = lines[start + 1..]
        .iter()
        .position(|l| header(l))
        .map(|i| start + 1 + i)
        .unwrap_or(lines.len());
    let has_cuda = lines[start + 1..end].iter().any(|l| {
        let t = l.trim_start();
        t.strip_prefix("cuda")
            .is_some_and(|r| r.trim_start().starts_with('='))
    });
    if has_cuda {
        return None;
    }
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    out.insert(start + 1, format!("cuda = {}", value));
    let mut s = out.join("\n");
    s.push('\n');
    Some(s)
}

/// Requirement specs from a pip requirements file (follows -r includes).
pub(crate) fn parse_requirements(file: &Path, out: &mut Vec<String>, depth: usize) -> Result<()> {
    if depth > 10 {
        bail!(
            "requirements includes nested too deeply at {}",
            file.display()
        );
    }
    let text = fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let base = file.parent().unwrap_or(Path::new("."));
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    for raw in joined.lines() {
        // strip comments (pip: '#' preceded by whitespace or at line start)
        let comment = raw
            .char_indices()
            .find(|&(i, c)| c == '#' && raw[..i].ends_with([' ', '\t']))
            .map(|(i, _)| i);
        let line = match comment {
            Some(i) => &raw[..i],
            None if raw.trim_start().starts_with('#') => "",
            None => raw,
        };
        // drop per-requirement options: --hash=VALUE and --hash VALUE
        let mut words = vec![];
        let mut it = line.split_whitespace();
        while let Some(w) = it.next() {
            if w == "--hash" {
                it.next();
            } else if !w.starts_with("--hash=") {
                words.push(w);
            }
        }
        let line = words.join(" ");
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // -r FILE, -rFILE, --requirement FILE, --requirement=FILE
        let include = line
            .strip_prefix("--requirement ")
            .or_else(|| line.strip_prefix("--requirement="))
            .or_else(|| line.strip_prefix("-r").filter(|r| !r.starts_with('-')))
            .map(str::trim)
            .filter(|f| !f.is_empty());
        if let Some(inc) = include {
            parse_requirements(&base.join(inc.trim()), out, depth + 1)?;
        } else if line.starts_with('-') {
            warn_hint(
                &format!("skipping unsupported requirements option `{}`", line),
                "put index URLs in [pypi-options]; add local packages with \
                 `cvenv add --pypi NAME --path DIR --editable`",
            );
        } else {
            out.push(line.to_string());
        }
    }
    Ok(())
}

pub(crate) fn import_requirements(manifest: &Path, file: &Path, python: &str) -> Result<()> {
    let mut specs = vec![];
    parse_requirements(file, &mut specs, 0)?;
    let pixi = find_pixi()?;
    let has_python = fs::read_to_string(manifest)
        .map(|s| {
            s.lines().any(|l| {
                l.trim_start().starts_with("python ") || l.trim_start().starts_with("python=")
            })
        })
        .unwrap_or(false);
    if !has_python {
        let spec = if python.contains(['=', '<', '>', '*', '~', '!']) {
            format!(
                "python{}",
                if python.starts_with(['=', '<', '>', '~', '!']) {
                    python.to_string()
                } else {
                    format!("={}", python)
                }
            )
        } else {
            format!("python={}", python)
        };
        let ok = host_pixi_cmd(&pixi)
            .args(["add", "--frozen", "--manifest-path"])
            .arg(manifest)
            .arg(&spec)
            .status()?
            .success();
        if !ok {
            bail!("adding {} failed", spec);
        }
    }
    let add = |specs: &[String]| -> Result<std::process::Output> {
        Ok(host_pixi_cmd(&pixi)
            .args(["add", "--frozen", "--pypi", "--manifest-path"])
            .arg(manifest)
            .args(specs)
            .stdin(std::process::Stdio::null())
            .output()?)
    };
    let mut failed: Vec<(String, String)> = vec![];
    // one `pixi add` for everything; one per requirement only to find the ones that fail
    if !specs.is_empty() && !add(&specs)?.status.success() {
        for spec in &specs {
            let out = add(std::slice::from_ref(spec))?;
            if !out.status.success() {
                let why = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .map(str::trim)
                    .rfind(|l| !l.is_empty())
                    .unwrap_or("")
                    .to_string();
                failed.push((spec.clone(), why));
            }
        }
    }
    info(&format!(
        "imported {} of {} requirements as pypi-dependencies",
        specs.len() - failed.len(),
        specs.len()
    ));
    if !failed.is_empty() {
        warn(&format!(
            "not added (edit [pypi-dependencies] in {} by hand):",
            manifest.display()
        ));
        for (f, why) in failed {
            if why.is_empty() {
                eprintln!("        {}", f);
            } else {
                eprintln!("        {}  ({})", f, why);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn next_steps_fit_the_env() {
        let new = next_steps("e", true, true);
        assert!(new.contains("cvenv add --env e python numpy"), "{new}");
        assert!(new.contains("cvenv activate e "), "{new}");
        // packages given, imported or an adopted manifest: straight to the build
        let full = next_steps("e", false, false);
        assert!(!full.contains("cvenv add"), "{full}");
        let build = full.find("cvenv rebuild --env e").unwrap();
        let activate = full.find("eval \"$(cvenv activate e)\"").unwrap(); // no shell hook
        assert!(build < activate, "{full}");
    }

    #[test]
    fn init_project_dir() {
        for p in [".", "..", "~", "~/proj", "./x", "a/b", "/abs"] {
            assert!(looks_like_path(p), "{p}");
        }
        for n in ["myenv", "my.env", "py3-12"] {
            assert!(!looks_like_path(n), "{n}");
        }
        let n = |p: &str| env::name_from_dir(Path::new(p));
        assert_eq!(n("/home/me/myproj").as_deref(), Some("myproj"));
        assert_eq!(n("/x/My Project").as_deref(), Some("My-Project"));
        assert_eq!(n("/x/.hidden").as_deref(), Some("hidden"));
        assert_eq!(n("/x/___"), None);
        assert_eq!(n("/"), None);
    }

    #[test]
    fn cuda_requirement_edit() {
        let base = "[workspace]\nname = \"x\"\n\n[dependencies]\npython = \"*\"\n";
        let s = with_cuda_requirement(base, "12.0").unwrap();
        assert!(s.starts_with(base));
        assert!(s.ends_with("\n[system-requirements]\ncuda = \"12.0\"\n"));
        // pixi init --import may already have the table: add to it, no second header
        let imported = "[workspace]\n[system-requirements]\nlibc = \"2.28\"\n\n[dependencies]\n";
        let s = with_cuda_requirement(imported, "12.4").unwrap();
        assert_eq!(s.matches("[system-requirements]").count(), 1);
        assert!(s.contains("[system-requirements]\ncuda = \"12.4\"\nlibc = \"2.28\""));
        assert!(toml::from_str::<toml::Table>(&s).is_ok());
        // already set: left alone
        let set = "[system-requirements]\ncuda = \"11.8\"\n";
        assert_eq!(with_cuda_requirement(set, "12.0"), None);
        // `cuda` in another table doesn't count
        let other = "[system-requirements]\n[feature.gpu.system-requirements]\ncuda = \"12\"\n";
        assert!(with_cuda_requirement(other, "12.0")
            .unwrap()
            .contains("[system-requirements]\ncuda = \"12.0\""));
    }

    #[test]
    fn requirements_parsing() {
        let d = crate::test_support::TempDir::new("req");
        let f = d.join("requirements.txt");
        fs::write(d.join("inc.txt"), "tqdm\n").unwrap();
        fs::write(
            &f,
            "# top\r\nnumpy>=1.0\t# tab comment\r\nrequests \\\r\n  --hash=sha256:abc\r\nurl#frag\nsix --hash sha256:def\n-rinc.txt\n--requirements-foo bar\n--requirement=inc.txt\n",
        )
        .unwrap();
        let mut out = vec![];
        parse_requirements(&f, &mut out, 0).unwrap();
        assert_eq!(
            out,
            s(&["numpy>=1.0", "requests", "url#frag", "six", "tqdm", "tqdm"])
        );
    }

    #[test]
    fn requirements_parsing_errors_on_missing_include_and_cycles() {
        let d = crate::test_support::TempDir::new("req-err");
        let missing = d.join("bad.txt");
        fs::write(&missing, "-r does-not-exist.txt\n").unwrap();
        let mut out = vec![];
        assert!(parse_requirements(&missing, &mut out, 0).is_err());

        // self-include hits the recursion depth limit instead of looping forever
        let loop_f = d.join("loop.txt");
        fs::write(&loop_f, "-r loop.txt\n").unwrap();
        out.clear();
        let err = parse_requirements(&loop_f, &mut out, 0).unwrap_err();
        assert!(
            format!("{:#}", err).contains("nested too deeply"),
            "{:#}",
            err
        );
    }
}
