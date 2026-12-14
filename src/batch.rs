//! Builds as batch jobs: `cvenv rebuild --batch` submits `cvenv rebuild --local` to the
//! cluster's job scheduler (Slurm or PBS) and records the job id in
//! `<env>/.cvenv/<scheduler>-job`, which marks the env as building until the scheduler reports
//! the job finished (flock is not reliable across nodes on parallel
//! filesystems, so jobs are tracked by id). The job logs to `<env>/.cvenv/build-<jobid>.log`.

use crate::build::{BuildOpts, RebuildOpts};
use crate::config;
use crate::diagnostics::{info, warn};
use crate::env::Env;
use crate::util::{q, qp, split_shell_words, which};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheduler {
    Slurm,
    Pbs,
}

const SCHEDULERS: [Scheduler; 2] = [Scheduler::Slurm, Scheduler::Pbs];

/// What a scheduler's commands and settings are called, and how it is asked for a build job.
struct Spec {
    /// names the job file (`<key>-job`)
    key: &'static str,
    submit: &'static str,
    /// reports a job's state
    status: &'static str,
    /// cancels a job
    cancel: &'static str,
    /// the setting with the user's submit arguments
    args_key: &'static str,
    /// the job's id, inside the job
    job_var: &'static str,
    /// the job script line that names the job
    name_directive: &'static str,
    /// the resources a build job asks for before the user's arguments, which can override them
    /// (later options win)
    default_args: &'static [&'static str],
}

const SLURM: Spec = Spec {
    key: "slurm",
    submit: "sbatch",
    status: "squeue",
    cancel: "scancel",
    args_key: "slurm-args",
    job_var: "SLURM_JOB_ID",
    name_directive: "#SBATCH --job-name",
    // (installation.sh repeats them for its check of slurm-args)
    default_args: &["--cpus-per-task=8", "--mem=32G", "--time=02:00:00"],
};

const PBS: Spec = Spec {
    key: "pbs",
    submit: "qsub",
    status: "qstat",
    cancel: "qdel",
    args_key: "pbs-args",
    job_var: "PBS_JOBID",
    name_directive: "#PBS -N",
    // (installation.sh repeats them for its check of pbs-args)
    default_args: &["-l", "select=1:ncpus=8:mem=32gb", "-l", "walltime=02:00:00"],
};

impl Scheduler {
    fn spec(self) -> &'static Spec {
        match self {
            Self::Slurm => &SLURM,
            Self::Pbs => &PBS,
        }
    }

    /// One of its commands. For PBS the one next to qsub: a site's wrapper earlier in PATH may
    /// lag behind the server (NCAR's caching qstat doesn't know a job just submitted).
    fn tool(self, name: &str) -> PathBuf {
        let beside_qsub = || {
            which(PBS.submit)
                .and_then(|s| Some(s.parent()?.join(name)))
                .filter(|p| crate::util::is_executable(p))
        };
        match self {
            Self::Pbs => beside_qsub().unwrap_or_else(|| name.into()),
            Self::Slurm => name.into(),
        }
    }

    /// Where the id of a submitted build job is kept.
    fn job_file(self, env: &Env) -> PathBuf {
        env.art().join(format!("{}-job", self.spec().key))
    }

    /// The state of `job`; None if the status command can't run.
    fn query(self, job: &str) -> Option<JobState> {
        let mut c = Command::new(self.tool(self.spec().status));
        let classify = match self {
            Self::Slurm => {
                c.args(["-h", "-j", job, "-o", "%T"]);
                classify_squeue
            }
            Self::Pbs => {
                c.args(["-f", job]);
                classify_qstat
            }
        };
        let out = c.stdin(Stdio::null()).output().ok()?;
        Some(classify(
            out.status.success(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
        ))
    }
}

/// The batch job this process runs in (an empty id counts as none).
pub(crate) fn current_job() -> Option<String> {
    SCHEDULERS.iter().find_map(|s| {
        std::env::var(s.spec().job_var)
            .ok()
            .filter(|v| !v.is_empty())
    })
}

/// The job scheduler installed here, and its submit command (Slurm first: some Slurm clusters
/// have a qsub wrapper).
fn scheduler() -> Option<(Scheduler, PathBuf)> {
    SCHEDULERS
        .into_iter()
        .find_map(|s| Some((s, which(s.spec().submit)?)))
}

/// Whether batch builds can be submitted from here.
pub(crate) fn scheduler_installed() -> bool {
    scheduler().is_some()
}

/// The log of build job `job` in the env's artifact directory.
fn log_name(job: &str) -> String {
    format!("build-{}.log", job)
}

/// How many batch build logs an env keeps: every batch build adds one.
const JOB_LOGS_KEPT: usize = 5;

/// The log of the env's build job `job` (there once the job has started).
pub(crate) fn job_log(env: &Env, job: &str) -> PathBuf {
    env.art().join(log_name(job))
}

/// Wait until the env's build job `job` has started its log (true), or has left the scheduler
/// without one (false). The log is looked for every second, the scheduler asked every
/// `JOB_POLL`.
pub(crate) fn wait_for_job_log(env: &Env, job: &str) -> bool {
    let log = job_log(env, job);
    let mut asked = std::time::Instant::now();
    loop {
        if log.exists() {
            return true;
        }
        if asked.elapsed() >= JOB_POLL {
            if build_job(env).is_none_or(|j| j.id != job) {
                return log.exists();
            }
            asked = std::time::Instant::now();
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// The env's batch build logs, newest first.
pub(crate) fn job_logs(env: &Env) -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir(env.art()) else {
        return vec![];
    };
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = dir
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("build-") && n.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    logs.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    logs.into_iter().map(|(_, p)| p).collect()
}

/// How a PBS job script ends its log: with this and cvenv's exit status. Waiting reads it
/// there, as PBS servers need not keep finished jobs (`qstat -x`).
const EXIT_MARKER: &str = "cvenv: build job exit status";

/// How often cvenv asks the scheduler about a job it waits for (`--wait` on PBS, `cvenv log -f`).
const JOB_POLL: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, PartialEq, Eq)]
enum JobState {
    /// queued, running or otherwise not finished: its state, and whether it waits to start
    Active { state: String, queued: bool },
    /// finished, or forgotten by the scheduler: forget the job id
    Done,
    /// the query failed for another reason (e.g. the server is unreachable): assume active
    Unknown,
}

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

/// Classify `squeue -h -j JOB -o %T` output.
fn classify_squeue(success: bool, stdout: &str, stderr: &str) -> JobState {
    if !success {
        return if stderr.contains("Invalid job id") {
            JobState::Done
        } else {
            JobState::Unknown
        };
    }
    let state = stdout.lines().next().unwrap_or("").trim();
    // "CANCELLED by 1234"
    let word = state.split_whitespace().next().unwrap_or("");
    if word.is_empty() || SLURM_TERMINAL.contains(&word) {
        JobState::Done
    } else {
        JobState::Active {
            state: state.to_string(),
            queued: word == "PENDING",
        }
    }
}

/// Classify `qstat -f JOB` output. Without `-x`, qstat refuses finished jobs.
fn classify_qstat(success: bool, stdout: &str, stderr: &str) -> JobState {
    if !success {
        return if stderr.contains("Job has finished") || stderr.contains("Unknown Job Id") {
            JobState::Done
        } else {
            JobState::Unknown
        };
    }
    let Some(code) = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("job_state = "))
        .map(str::trim)
    else {
        // nothing, like an empty squeue: the job is gone; anything else (a site wrapper's
        // table, a banner) doesn't say
        return if stdout.trim().is_empty() {
            JobState::Done
        } else {
            JobState::Unknown
        };
    };
    let (state, queued) = match code {
        // (C: completed, in Torque)
        "F" | "X" | "C" => return JobState::Done,
        "Q" => ("QUEUED", true),
        "H" => ("HELD", true),
        "W" => ("WAITING", true),
        "T" => ("TRANSIT", true),
        "R" => ("RUNNING", false),
        "E" => ("EXITING", false),
        "S" | "U" => ("SUSPENDED", false),
        "B" => ("BEGUN", false),
        "M" => ("MOVED", false),
        other => (other, false),
    };
    JobState::Active {
        state: state.to_string(),
        queued,
    }
}

/// A submitted build job that is still queued or running.
pub(crate) struct BuildJob {
    pub(crate) id: String,
    /// as the scheduler names it ("PENDING", "RUNNING", ...)
    pub(crate) state: String,
    pub(crate) queued: bool,
    sched: Scheduler,
}

/// The env's build job, if one is still queued or running. Forgets a job (removes its job
/// file) once the scheduler reports it finished or gone.
pub(crate) fn build_job(env: &Env) -> Option<BuildJob> {
    SCHEDULERS.into_iter().find_map(|s| {
        let job_file = s.job_file(env);
        let id = fs::read_to_string(&job_file).ok()?.trim().to_string();
        if id.is_empty() {
            return None;
        }
        let (state, queued) = match s.query(&id)? {
            JobState::Active { state, queued } => (state, queued),
            JobState::Unknown => (format!("UNKNOWN ({} failed)", s.spec().status), false),
            JobState::Done => {
                let _ = fs::remove_file(&job_file); // best effort (shared envs: not ours to remove)
                return None;
            }
        };
        Some(BuildJob {
            id,
            state,
            queued,
            sched: s,
        })
    })
}

/// Warn if the job scheduler would reject a build job with `value` as the setting `key`
/// (`slurm-args` or `pbs-args`; other keys aren't checked). Silent without that scheduler.
pub(crate) fn check_args(key: &str, value: &str) {
    // only the scheduler a build would use: on a Slurm cluster with a qsub wrapper, pbs-args
    // (for another cluster sharing the config) mustn't go to the wrapper
    let Some((sched, submit)) = scheduler() else {
        return;
    };
    let spec = sched.spec();
    if spec.args_key != key {
        return;
    }
    // (how, an override for the hint, arguments before and after the user's)
    let (how, example, pre, post): (_, _, &[&str], &[&str]) = match sched {
        // submits nothing
        Scheduler::Slurm => (
            "sbatch --test-only",
            "--mem=16G",
            &["--test-only"],
            &["--wrap=true"],
        ),
        // PBS has no dry run: a held job never runs, and is deleted once accepted
        Scheduler::Pbs => (
            "qsub",
            "-l walltime=04:00:00",
            &["-h", "-N", "cvenv-check"],
            &["--", "/bin/true"],
        ),
    };
    let mut c = Command::new(submit);
    c.args(pre)
        .args(spec.default_args)
        .args(split_shell_words(value))
        .args(post);
    let Some(out) = crate::util::output_within(&mut c, std::time::Duration::from_secs(30)) else {
        let msg = format!(
            "{} did not answer within 30s: {} were not checked",
            how, key
        );
        match sched {
            Scheduler::Slurm => warn(&msg),
            Scheduler::Pbs => crate::diagnostics::warn_hint(&msg, LEFT_TEST_JOB_HINT),
        }
        return;
    };
    let msg = tool_message(&out.stderr, spec.submit);
    if !out.status.success() {
        crate::diagnostics::warn_hint(
            &format!(
                "{} rejects a build job with these {}: {}",
                how,
                key,
                if msg.is_empty() {
                    format!("{} {}", spec.submit, out.status)
                } else {
                    msg
                }
            ),
            &format!(
                "cvenv asks for {} first and {} can override that (e.g. {}); \
                 change them with `cvenv config set {} ARGS`",
                spec.default_args.join(" "),
                key,
                example,
                key
            ),
        );
        return;
    }
    let detail = match sched {
        Scheduler::Slurm => msg,
        Scheduler::Pbs => delete_test_job(&String::from_utf8_lossy(&out.stdout)),
    };
    if detail.is_empty() {
        info(&format!("{} accepts {}", how, key));
    } else {
        info(&format!("{} accepts {} ({})", how, key, detail));
    }
}

/// How to find and delete a held test job that cvenv couldn't (`check_args`).
const LEFT_TEST_JOB_HINT: &str =
    "if `qstat -u $USER` lists a held `cvenv-check` job, delete it with `qdel ID`";

/// Delete the held test job that qsub reported in `stdout`: how that went, for the message.
fn delete_test_job(stdout: &str) -> String {
    let Some(job) = pbs_job_id(stdout) else {
        crate::diagnostics::warn_hint(
            &format!(
                "qsub printed no job id for its held test job: {}",
                stdout.trim()
            ),
            LEFT_TEST_JOB_HINT,
        );
        return String::new();
    };
    if pbs_command("qdel", &[job], job).is_err() {
        crate::diagnostics::warn_hint(
            &format!("qsub's held test job {} could not be deleted", job),
            &format!("delete it with `qdel {}`", job),
        );
        return format!("held test job {}", job);
    }
    format!("held test job {}, deleted again", job)
}

/// A submit command's messages on one line, without its `<tool>: [error: ]` prefixes.
fn tool_message(stderr: &[u8], tool: &str) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(|l| l.trim())
        .map(|l| {
            l.strip_prefix(tool)
                .and_then(|r| r.strip_prefix(':'))
                .unwrap_or(l)
                .trim_start()
        })
        .map(|l| l.strip_prefix("error:").unwrap_or(l).trim_start())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Submit `cvenv rebuild --local` for `env` as a batch job.
pub(crate) fn submit(env: &Env, o: &RebuildOpts) -> Result<()> {
    let Some((sched, tool)) = scheduler() else {
        crate::bail_hint!(
            "build here with `cvenv rebuild --local` (or `cvenv config set rebuild-mode local`)",
            "no job scheduler found: batch builds need Slurm (sbatch) or PBS (qsub)"
        );
    };
    check_can_submit(env)?;
    env.ensure_art()?;
    let script = env.art().join("build-job.sh");
    let body = job_script(sched, env, &o.build, &compression_export(env, &o.build));
    crate::util::write_atomic(&script, body.as_bytes(), Some(0o755))?;
    let args = submit_args(sched, env, o.batch_args.as_deref(), o.wait, &script);
    info(&format!(
        "submitting build of '{}': {} {}",
        env.name,
        sched.spec().submit,
        args.join(" ")
    ));
    match sched {
        Scheduler::Slurm => run_sbatch(env, &tool, &args, o.wait),
        Scheduler::Pbs => run_qsub(env, &tool, &args, o.wait),
    }
}

/// Fail now, not in the job: another build of the env, someone else's env, a workspace config
/// that breaks builds.
fn check_can_submit(env: &Env) -> Result<()> {
    if let Some(j) = build_job(env) {
        bail!(
            "env '{}' is already being built by job {} ({})",
            env.name,
            j.id,
            j.state
        );
    }
    if crate::build::build_lock_held(env) {
        bail!("env '{}' is already being built", env.name);
    }
    crate::build::require_owner(env)?;
    if env.is_pixi() {
        crate::build::check_workspace_pixi_config(env)?;
    }
    Ok(())
}

/// `export CVENV_COMPRESSION=gzip` for the job script when `compression` is `auto` and this
/// node can't read zstd images: the job only checks that its own node can read the image.
fn compression_export(env: &Env, build: &BuildOpts) -> String {
    let backend = crate::runtime::planned_backend(env, build.backend);
    match crate::compression::for_batch_job(backend, &crate::build::build_apptainer_args(env)) {
        Some((c, why)) => {
            info(&format!("{}: the job builds a {} image", why, c.name()));
            format!("export CVENV_COMPRESSION={}\n", c.name())
        }
        None => String::new(),
    }
}

/// The job script, which builds the env with `build` (after `export`, shell lines).
fn job_script(sched: Scheduler, env: &Env, build: &BuildOpts, export: &str) -> String {
    let spec = sched.spec();
    let mut cmd = format!(
        "{} rebuild --local --env {}",
        qp(&config::exe_path()),
        q(&env.name)
    );
    for a in build.to_args() {
        cmd.push(' ');
        cmd.push_str(&q(&a));
    }
    let run = match sched {
        Scheduler::Slurm => format!("exec {}\n", cmd),
        Scheduler::Pbs => format!(
            "{}\nstatus=$?\necho \"{} $status\"\nexit $status\n",
            cmd, EXIT_MARKER
        ),
    };
    format!(
        "#!/bin/bash\n\
         {directive} cvenv-build-{name}\n\
         # generated by `cvenv rebuild --batch`\n\
         echo \"cvenv: building '{name}' on $(hostname) (job ${var})\"\n\
         {export}{run}",
        directive = spec.name_directive,
        name = env.name,
        var = spec.job_var,
    )
}

/// The submit command's arguments: how the job reports, cvenv's default resources < the args
/// setting < `extra`, then `script`.
fn submit_args(
    sched: Scheduler,
    env: &Env,
    extra: Option<&str>,
    wait: bool,
    script: &Path,
) -> Vec<String> {
    let spec = sched.spec();
    let mut args: Vec<String> = match sched {
        Scheduler::Slurm => vec![
            "--parsable".into(),
            // sbatch expands %j, %u, ... in --output: escape any '%' in the path itself
            format!(
                "--output={}/{}",
                env.art().display().to_string().replace('%', "%%"),
                log_name("%j")
            ),
        ],
        // qsub can't put the job id into -o: the job is submitted held, and its output path
        // set once the id is known (release_pbs_job). -V exports this environment, as Slurm
        // does; -S runs the script with bash, not the user's login shell; -k oed writes the
        // log in place, so it can be followed while the job runs.
        Scheduler::Pbs => [
            "-h",
            "-V",
            "-S",
            "/bin/bash",
            "-j",
            "oe",
            "-k",
            "oed",
            "-o",
            "/dev/null",
        ]
        .map(String::from)
        .to_vec(),
    };
    args.extend(spec.default_args.iter().map(|a| a.to_string()));
    if let Some(a) = config::value(spec.args_key) {
        args.extend(split_shell_words(&a));
    }
    if let Some(a) = extra {
        args.extend(split_shell_words(a));
    }
    // (PBS jobs are waited for by polling: a qsub that blocks keeps the held job's id to
    // itself if its output is buffered)
    if wait && sched == Scheduler::Slurm {
        args.push("--wait".into());
    }
    args.push(script.to_string_lossy().into_owned());
    args
}

/// Record the submitted build job `job` (marking the env as building) and say where it logs.
fn record_job(sched: Scheduler, env: &Env, job: &str, wait: bool) {
    let _ = fs::write(sched.job_file(env), format!("{}\n", job));
    let log = job_log(env, job);
    // the older logs are all of finished jobs (one build of an env at a time)
    for old in job_logs(env)
        .into_iter()
        .filter(|p| *p != log)
        .skip(JOB_LOGS_KEPT - 1)
    {
        let _ = fs::remove_file(old);
    }
    info(&format!("job {} submitted; log: {}", job, log.display()));
    if wait {
        info("waiting for the job to finish (Ctrl-C stops waiting; the job keeps running)");
    } else {
        info(&format!(
            "follow it with `cvenv log --env {} -f` (`cvenv envs` shows 'building' meanwhile)",
            q(&env.name)
        ));
    }
}

/// `cvenv rebuild --cancel`: cancel the env's queued or running build job.
pub(crate) fn cancel(env: &Env) -> Result<()> {
    crate::build::require_owner(env)?;
    let Some(job) = build_job(env) else {
        bail!("env '{}' has no queued or running build job", env.name);
    };
    let tool = job.sched.spec().cancel;
    let status = Command::new(job.sched.tool(tool))
        .arg(&job.id)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("running {}", tool))?;
    if !status.success() {
        bail!("{} failed for job {} ({})", tool, job.id, status);
    }
    let _ = fs::remove_file(job.sched.job_file(env));
    info(&format!("cancelled build job {}", job.id));
    Ok(())
}

/// Submit with sbatch and record the job; with `wait`, return once it has finished.
fn run_sbatch(env: &Env, sbatch: &Path, args: &[String], wait: bool) -> Result<()> {
    let mut child = Command::new(sbatch)
        .args(args)
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", sbatch.display()))?;
    // with --parsable the job id is the first line (`id[;cluster]`); read it before --wait
    // blocks. The pipe stays open until sbatch exits: closing it early would kill an sbatch
    // that prints more.
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first)?;
    let job = first.trim().split(';').next().unwrap_or("").to_string();
    if !job.is_empty() {
        record_job(Scheduler::Slurm, env, &job, wait);
    }
    let status = child.wait()?;
    // with --wait, an sbatch that exited (not killed) has seen the job finish
    if wait && !job.is_empty() && status.code().is_some() {
        let _ = fs::remove_file(Scheduler::Slurm.job_file(env));
    }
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

/// Submit with qsub (held), point the job at its log, release it and record it; with `wait`,
/// return once it has finished. The job is recorded only once released: a held job that
/// cvenv was interrupted before releasing must not mark the env as building.
fn run_qsub(env: &Env, qsub: &Path, args: &[String], wait: bool) -> Result<()> {
    let out = Command::new(qsub)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running {}", qsub.display()))?;
    if !out.status.success() {
        bail!("qsub failed ({})", out.status);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(job) = pbs_job_id(&stdout) else {
        crate::bail_hint!(
            "if it submitted a job anyway, delete it with `qdel ID`",
            "qsub printed no job id: {}",
            stdout.trim()
        );
    };
    release_pbs_job(job, &job_log(env, job))?;
    record_job(Scheduler::Pbs, env, job, wait);
    if wait {
        wait_for_pbs_job(env, job)?;
    }
    Ok(())
}

/// The job id in qsub's output: its last line that looks like one (`1234.server`), as a
/// site's qsub wrapper or submit filter may print notices too.
fn pbs_job_id(out: &str) -> Option<&str> {
    out.lines()
        .map(str::trim)
        .rev()
        .find(|l| l.starts_with(|c: char| c.is_ascii_digit()) && !l.contains(char::is_whitespace))
}

/// Wait until PBS job `job` has finished and fail unless its build succeeded (per the exit
/// status its script ends the log with: none if PBS killed it first).
fn wait_for_pbs_job(env: &Env, job: &str) -> Result<()> {
    loop {
        match Scheduler::Pbs.query(job) {
            Some(JobState::Done) => break,
            Some(_) => std::thread::sleep(JOB_POLL),
            None => bail!("can't run qstat to wait for job {}", job),
        }
    }
    let _ = fs::remove_file(Scheduler::Pbs.job_file(env));
    let log = job_log(env, job);
    let status = fs::read_to_string(&log).ok().and_then(|text| {
        text.lines()
            .rev()
            .find_map(|l| l.strip_prefix(EXIT_MARKER))
            .map(|s| s.trim().to_string())
    });
    match status.as_deref() {
        Some("0") => {
            info(&format!("build job {} finished", job));
            Ok(())
        }
        Some(s) => bail!("build job {} failed (exit status {}); see its log", job, s),
        None => bail!(
            "build job {} ended before the build did (killed by PBS?); see its log",
            job
        ),
    }
}

/// Run the PBS command `name` (about job `job`), failing with its message.
fn pbs_command(name: &str, args: &[&str], job: &str) -> Result<()> {
    let out = Command::new(Scheduler::Pbs.tool(name))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", name))?;
    if !out.status.success() {
        bail!(
            "{} failed for job {}: {}",
            name,
            job,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Point the held PBS job `job` at its log and release it; delete it if that fails (and say
/// how, if that fails too).
fn release_pbs_job(job: &str, log: &Path) -> Result<()> {
    let log = log.to_string_lossy();
    let Err(e) = pbs_command("qalter", &["-o", &log, job], job)
        .and_then(|_| pbs_command("qrls", &[job], job))
    else {
        return Ok(());
    };
    match pbs_command("qdel", &[job], job) {
        Ok(()) => Err(e),
        Err(_) => Err(crate::diagnostics::hinted(
            format!("{:#}; the job is still queued, on hold", e),
            format!("delete it with `qdel {}`", job),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_messages_on_one_line() {
        assert_eq!(
            tool_message(
                b"sbatch: error: invalid partition specified: x\n\
                  sbatch: error: Batch job submission failed: Invalid partition name specified\n",
                "sbatch"
            ),
            "invalid partition specified: x; Batch job submission failed: Invalid partition name specified"
        );
        assert_eq!(
            tool_message(b"sbatch: Job 7 to start at now\n", "sbatch"),
            "Job 7 to start at now"
        );
        assert_eq!(tool_message(b"\n", "sbatch"), "");
        assert_eq!(
            tool_message(
                b"qsub: You must specify an account with the -A flag, available accounts:\n\
                  Project, Status, Active\nACCT1, Normal, True\n",
                "qsub"
            ),
            "You must specify an account with the -A flag, available accounts:; \
             Project, Status, Active; ACCT1, Normal, True"
        );
    }

    #[test]
    fn installer_checks_args_with_the_same_defaults() {
        let sh = include_str!("../installation.sh");
        for (var, spec) in [("SLURM_DEFAULT_ARGS", &SLURM), ("PBS_DEFAULT_ARGS", &PBS)] {
            let line = format!("{}=({})", var, spec.default_args.join(" "));
            assert!(sh.contains(&line), "installation.sh must define {line}");
        }
    }

    fn active(state: &str, queued: bool) -> JobState {
        JobState::Active {
            state: state.into(),
            queued,
        }
    }

    #[test]
    fn squeue_states() {
        use JobState::*;
        assert_eq!(
            classify_squeue(true, "PENDING\n", ""),
            active("PENDING", true)
        );
        assert_eq!(
            classify_squeue(true, "REQUEUE_HOLD\n", ""),
            active("REQUEUE_HOLD", false)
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

    #[test]
    fn pbs_job_ids_among_notices() {
        assert_eq!(pbs_job_id("4242.server\n"), Some("4242.server"));
        assert_eq!(
            pbs_job_id("Job charged to account acct\n  4242.pbs01.example.org \n\n"),
            Some("4242.pbs01.example.org")
        );
        assert_eq!(pbs_job_id("17[].server\n"), Some("17[].server"));
        assert_eq!(pbs_job_id("qsub: submitted\n"), None);
        assert_eq!(pbs_job_id(""), None);
    }

    #[test]
    fn qstat_states() {
        use JobState::*;
        let full = |s: &str| {
            format!(
                "Job Id: 8526878.desched1\n    Job_Name = cvenv-build-x\n    job_state = {s}\n    queue = cpudev\n"
            )
        };
        assert_eq!(classify_qstat(true, &full("Q"), ""), active("QUEUED", true));
        assert_eq!(classify_qstat(true, &full("H"), ""), active("HELD", true));
        assert_eq!(
            classify_qstat(true, &full("R"), ""),
            active("RUNNING", false)
        );
        assert_eq!(classify_qstat(true, &full("F"), ""), Done);
        assert_eq!(classify_qstat(true, &full("C"), ""), Done);
        assert_eq!(classify_qstat(true, "", ""), Done);
        assert_eq!(classify_qstat(true, " \n", ""), Done);
        assert_eq!(
            classify_qstat(true, "Job id  Name  User\n4242.server  x  me  Q\n", ""),
            Unknown
        );
        assert_eq!(
            classify_qstat(
                false,
                "",
                "qstat: 8526878.desched1 Job has finished, use -x or -H to obtain historical job information"
            ),
            Done
        );
        assert_eq!(
            classify_qstat(false, "", "qstat: Unknown Job Id 1.desched1"),
            Done
        );
        assert_eq!(
            classify_qstat(
                false,
                "",
                "Connection refused\nqstat: cannot connect to server"
            ),
            Unknown
        );
    }
}
