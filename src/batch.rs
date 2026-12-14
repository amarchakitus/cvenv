//! Builds as Slurm jobs: `cvenv rebuild --slurm` submits `cvenv rebuild --local` and records
//! the job id in `<env>/.cvenv/slurm-job`, which marks the env as building until Slurm reports
//! the job finished.

use crate::build::{build_apptainer_args, check_workspace_pixi_config, require_owner, RebuildOpts};
use crate::diagnostics::{info, warn};
use crate::env::Env;
use crate::util::{q, qp, split_shell_words};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

/// Slurm job states after which the job no longer runs (`squeue -o %T`).
const SLURM_TERMINAL: &[&str] = &[
    "COMPLETED",
    "FAILED",
    "CANCELLED",
    "TIMEOUT",
    "OUT_OF_MEMORY",
    "NODE_FAIL",
    "PREEMPTED",
    "BOOT_FAIL",
    "DEADLINE",
    "REVOKED",
];

#[derive(Debug, PartialEq, Eq)]
enum SlurmJob {
    /// queued, running or otherwise not finished (state as squeue prints it)
    Active(String),
    /// finished, or purged from squeue: forget the job id
    Done,
    /// squeue failed for another reason (e.g. the controller is unreachable): assume active
    Unknown,
}

/// Classify `squeue -h -j JOB -o %T` output.
fn classify_squeue(success: bool, stdout: &str, stderr: &str) -> SlurmJob {
    if !success {
        return if stderr.contains("Invalid job id") {
            SlurmJob::Done
        } else {
            SlurmJob::Unknown
        };
    }
    let state = stdout.lines().next().unwrap_or("").trim();
    // "CANCELLED by 1234"
    let word = state.split_whitespace().next().unwrap_or("");
    if word.is_empty() || SLURM_TERMINAL.contains(&word) {
        SlurmJob::Done
    } else {
        SlurmJob::Active(state.to_string())
    }
}

/// State of a submitted Slurm build ("PENDING", "RUNNING", ...) if it is still queued/running.
/// Forgets the job (removes `.cvenv/slurm-job`) once Slurm reports it finished or gone.
pub(crate) fn slurm_build_state(env: &Env) -> Option<(String, String)> {
    let job_file = env.art().join("slurm-job");
    let job = fs::read_to_string(&job_file).ok()?.trim().to_string();
    if job.is_empty() {
        return None;
    }
    let out = Command::new(crate::util::which("squeue")?)
        .args(["-h", "-j", &job, "-o", "%T"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    match classify_squeue(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    ) {
        SlurmJob::Active(state) => Some((job, state)),
        SlurmJob::Unknown => Some((job, "UNKNOWN (squeue failed)".into())),
        SlurmJob::Done => {
            let _ = fs::remove_file(&job_file); // best effort (shared envs: not ours to remove)
            None
        }
    }
}

/// The resources a build job asks for before `slurm-args` and `--slurm-args`, which can
/// override them. `installation.sh` repeats them for its check of `slurm-args`.
const SLURM_DEFAULT_ARGS: &[&str] = &["--cpus-per-task=8", "--mem=32G", "--time=02:00:00"];

/// Warn if Slurm would reject a build job with `slurm_args` (`sbatch --test-only`, which
/// submits nothing). Silent without sbatch.
pub(crate) fn check_slurm_args(slurm_args: &str) {
    let Some(sbatch) = crate::util::which("sbatch") else {
        return;
    };
    let out = crate::util::output_within(
        Command::new(sbatch)
            .arg("--test-only")
            .args(SLURM_DEFAULT_ARGS)
            .args(split_shell_words(slurm_args))
            .arg("--wrap=true"),
        std::time::Duration::from_secs(30),
    );
    let Some(out) = out else {
        warn("sbatch --test-only did not answer within 30s: slurm-args were not checked");
        return;
    };
    let msg = sbatch_message(&out.stderr);
    if out.status.success() {
        let detail = if msg.is_empty() {
            String::new()
        } else {
            format!(" ({})", msg)
        };
        info(&format!("sbatch --test-only accepts slurm-args{}", detail));
    } else {
        crate::diagnostics::warn_hint(
            &format!(
                "sbatch --test-only rejects a build job with these slurm-args: {}",
                if msg.is_empty() {
                    format!("sbatch {}", out.status)
                } else {
                    msg
                }
            ),
            &format!(
                "cvenv asks for {} first and slurm-args can override that (e.g. --mem=16G); \
                 change them with `cvenv config set slurm-args ARGS`",
                SLURM_DEFAULT_ARGS.join(" ")
            ),
        );
    }
}

/// sbatch's messages on one line, without its `sbatch: [error: ]` prefixes.
fn sbatch_message(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(|l| l.trim())
        .map(|l| l.strip_prefix("sbatch:").unwrap_or(l).trim_start())
        .map(|l| l.strip_prefix("error:").unwrap_or(l).trim_start())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Submit `cvenv rebuild --local` for `env` as a Slurm batch job, with the options `o` that
/// apply to the build itself.
pub(crate) fn submit_slurm(env: &Env, o: &RebuildOpts) -> Result<()> {
    let wait = o.wait;
    let sbatch = crate::util::which("sbatch")
        .ok_or_else(|| anyhow::anyhow!("sbatch not found: Slurm builds need a Slurm cluster"))?;
    if let Some((job, state)) = slurm_build_state(env) {
        bail!(
            "env '{}' is already being built by Slurm job {} ({})",
            env.name,
            job,
            state
        );
    }
    if crate::build::is_building(env) {
        bail!("env '{}' is already being built", env.name);
    }
    require_owner(env)?;
    // fail now, not in the job
    if env.is_pixi() {
        check_workspace_pixi_config(env)?;
    }
    env.ensure_art()?;
    let exe = crate::config::exe_path();
    let mut cmd_line = format!("{} rebuild --local --env {}", qp(&exe), q(&env.name));
    for a in o.build.to_args() {
        cmd_line.push(' ');
        cmd_line.push_str(&q(&a));
    }
    // the job only checks that its own node reads the image: this one must too
    let backend = crate::runtime::planned_backend(env, o.build.backend);
    let compression = crate::compression::for_slurm_job(backend, &build_apptainer_args(env));
    let export = match compression {
        Some((c, why)) => {
            info(&format!("{}: the job builds a {} image", why, c.name()));
            format!("export CVENV_COMPRESSION={}\n", c.name())
        }
        None => String::new(),
    };
    let script = env.art().join("build-job.sh");
    // sbatch expands %j, %u, ... in --output: escape any '%' in the path itself
    let log = format!(
        "{}/build-%j.log",
        env.art().display().to_string().replace('%', "%%")
    );
    let body = format!(
        "#!/bin/bash\n\
         #SBATCH --job-name=cvenv-build-{name}\n\
         # generated by `cvenv rebuild --slurm`\n\
         echo \"cvenv: building '{name}' on $(hostname) (job $SLURM_JOB_ID)\"\n\
         {export}exec {cmd}\n",
        name = env.name,
        export = export,
        cmd = cmd_line
    );
    crate::util::write_atomic(&script, body.as_bytes(), Some(0o755))?;

    // defaults < `slurm-args` config < --slurm-args
    let mut args: Vec<String> = vec![
        "--parsable".into(),
        // an argument, not an #SBATCH line: no quoting issues with spaces in the path
        format!("--output={}", log),
    ];
    args.extend(SLURM_DEFAULT_ARGS.iter().map(|a| a.to_string()));
    if let Some(a) = crate::config::value("slurm-args") {
        args.extend(split_shell_words(&a));
    }
    if let Some(a) = o.slurm_args.as_deref() {
        args.extend(split_shell_words(a));
    }
    if wait {
        args.push("--wait".into());
    }
    args.push(script.to_string_lossy().to_string());

    info(&format!(
        "submitting build of '{}': sbatch {}",
        env.name,
        args.join(" ")
    ));
    let mut child = Command::new(&sbatch)
        .args(&args)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", sbatch.display()))?;
    // with --parsable the job id is the first line; print it before --wait blocks
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first)?;
    let job = first.trim().split(';').next().unwrap_or("").to_string();
    if !job.is_empty() {
        let _ = fs::write(env.art().join("slurm-job"), format!("{}\n", job));
        let logfile = env.art().join(format!("build-{}.log", job));
        info(&format!(
            "job {} submitted; log: {}",
            job,
            logfile.display()
        ));
        if wait {
            info("waiting for the job to finish (Ctrl-C stops waiting; the job keeps running)");
        } else {
            info(&format!(
                "follow it with: tail -f {}   (`cvenv envs` shows 'building' meanwhile)",
                logfile.display()
            ));
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!(
            "sbatch failed ({}){}",
            status,
            if job.is_empty() {
                ""
            } else {
                "; see the job log"
            }
        );
    }
    if wait {
        info(&format!("build job {} finished", job));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbatch_messages_on_one_line() {
        assert_eq!(
            sbatch_message(
                b"sbatch: error: invalid partition specified: x\n\
                  sbatch: error: Batch job submission failed: Invalid partition name specified\n"
            ),
            "invalid partition specified: x; Batch job submission failed: Invalid partition name specified"
        );
        assert_eq!(
            sbatch_message(b"sbatch: Job 7 to start at now\n"),
            "Job 7 to start at now"
        );
        assert_eq!(sbatch_message(b"\n"), "");
    }

    #[test]
    fn installer_checks_slurm_args_with_the_same_defaults() {
        let line = format!("SLURM_DEFAULT_ARGS=({})", SLURM_DEFAULT_ARGS.join(" "));
        assert!(
            include_str!("../installation.sh").contains(&line),
            "installation.sh must define {line}"
        );
    }

    #[test]
    fn squeue_states() {
        use SlurmJob::*;
        assert_eq!(
            classify_squeue(true, "PENDING\n", ""),
            Active("PENDING".into())
        );
        assert_eq!(
            classify_squeue(true, "REQUEUE_HOLD\n", ""),
            Active("REQUEUE_HOLD".into())
        );
        assert_eq!(classify_squeue(true, "COMPLETED\n", ""), Done);
        assert_eq!(classify_squeue(true, "CANCELLED by 123\n", ""), Done);
        assert_eq!(classify_squeue(true, "", ""), Done);
        assert_eq!(
            classify_squeue(false, "", "slurm_load_jobs error: Invalid job id specified"),
            Done
        );
        assert_eq!(
            classify_squeue(
                false,
                "",
                "slurm_load_jobs error: Unable to contact slurm controller"
            ),
            Unknown
        );
    }
}
