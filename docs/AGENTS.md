# cvenv — guide for AI agents

`cvenv` runs **pixi environments packed into single-file images** (and can also wrap
existing containers and existing installations). It exists because the
filesystem has a strict **file-count quota**: a normal conda/pixi/venv env (10k–200k files) must
not be created on it. Each cvenv env is a plain pixi workspace (`pixi.toml` + `pixi.lock`); the
installed environment lives in one image file under `<env>/.cvenv/`. Two backends (`cvenv envs`
BACKEND column, `cvenv info`):

- **apptainer** (`image.sif`): commands run inside a container with the host env vars, cwd,
  `$HOME`, `/tmp`, site paths (e.g. `/project`, `/scratch`) and GPUs passed through.
- **squashfuse** (`image-<build>.sqfs`): the image is mounted (no root) at
  `<mount-root>/<env-id>/<build>/` (default mount root `<store>/.cvenv-mnt/`) on first use on a
  node; commands run directly on the host from there.

You use both the same way (`cvenv run`, shims, `activate`).

Print this guide any time: `cvenv agent-guide`.

## Rules (read first)

1. **Never create Python/conda envs on the shared filesystem** — no `python -m venv`, `conda create`,
   `pixi install`, `pip install --user`, `uv venv`. Use a cvenv env instead.
2. **Never `pip install` into a cvenv env.** The image is read-only. Add dependencies to the
   manifest and rebuild: `cvenv add [--pypi] PKG --env NAME && cvenv rebuild --env NAME`.
3. **Always pass `--env NAME`.** Your shell commands usually run in fresh non-interactive shells:
   `cvenv activate` does not persist between them, and the `cvenv` shell function from `~/.bashrc`
   is not loaded. Use `cvenv run --env NAME CMD...` or the shim path `<env-path>/.cvenv/bin/CMD`.
4. **Do not build heavy envs on a login node** (PyTorch/CUDA, TensorFlow, large geo stacks). Use
   `cvenv rebuild --env NAME --batch --wait`. Small envs (a few packages) are fine locally.
5. **Rebuild after every manifest change** (`add`, `remove`, hand edits to `pixi.toml`). Until then
   the image still contains the old packages and cvenv prints a staleness warning.
6. Batch dependency changes: several `cvenv add` calls, then **one** rebuild.
7. Don't edit or delete files under `<env>/.cvenv/` by hand (except reading logs).
8. **Ask the user before** `cvenv wrap-install ... --replace`, `cvenv share` (also `--private`), `cvenv unregister --delete`,
   `cvenv self-update`, or deleting any `*.cvenv-orig-*` backup: these change or remove the user's
   files, permissions or tools.

## Decide what to do

| Situation | Do this |
|---|---|
| Need to run Python/a tool for this project | `cvenv envs` → pick env → `cvenv run --env NAME python script.py` |
| No suitable env exists | `cvenv init NAME python=3.12 pkg1 pkg2` → `cvenv rebuild --env NAME [--batch --wait]` |
| `ModuleNotFoundError` / missing tool | `cvenv add --env NAME pkg` (conda-forge name) or `cvenv add --env NAME --pypi pkg` → rebuild |
| Env status `stale` | `cvenv rebuild --env NAME` (manifest/lock changed since build) |
| Env status `not built` | `cvenv rebuild --env NAME` |
| Env status `moved` | moved since the build and it has pixi tasks or editable/path deps: rebuild (`cvenv move` rebuilds envs with tasks itself); other moved envs show `ok` |
| Status `queued (job N)` / `building (job N)` | a batch build is in progress; wait, follow it with `cvenv log --env NAME -f`, or cancel it with `cvenv rebuild --env NAME --cancel` |
| Need a GPU | run inside a GPU Slurm or PBS allocation; `--nv` is added automatically when `/dev/nvidia*` exists |
| Project already has a `pixi.toml`/`pyproject.toml` | `cvenv init /path/to/project` (env named after the directory) or `cvenv init NAME --manifest /path/to/project`; image goes to `<store>/NAME/.cvenv/` |
| New env for the current project | `cvenv init . python=3.12 pkg1` (pixi.toml here, image in `<store>/<dir name>`); creates a git repo unless already inside one; `--vcs none` to skip |
| Project has an `environment.yml` / `requirements.txt` | `cvenv init NAME --import environment.yml` (or `--import requirements.txt --python 3.12`) → rebuild |
| Need a prebuilt container (NGC, vendor image, `.sif`) | `cvenv wrap NAME docker://nvcr.io/nvidia/pytorch:24.10-py3` (or a `.sif` path, `--link` to not copy) |
| An existing big env/software tree eats the file quota | (ask first) `cvenv wrap-install NAME /path/to/env --replace` → verify → user deletes `/path/to/env.cvenv-orig-*` |
| Someone shared an env directory | `cvenv run --env /path/to/env CMD` (no setup) or `cvenv register /path/to/env` once |
| Small dependency change to a big env | `cvenv rebuild --env NAME --incremental` (reuses the current image; auto falls back to a full build) |
| Apptainer missing or broken on this cluster | builds use squashfuse automatically when Apptainer isn't installed; otherwise `cvenv rebuild --env NAME --backend squashfuse` (ask before changing the global `backend` setting) |

Prefer conda-forge packages (`cvenv add numpy`); use `--pypi` only for packages not on conda-forge.
GPU builds of PyTorch etc. need a CUDA system requirement in the manifest: create the env with
`cvenv init NAME --cuda 12.0 ...` (adds `[system-requirements] cuda = "12.0"`).

## Recipes

```bash
# discover
cvenv envs [--json]                          # NAME, STATUS, SIZE, PATH (stdout)
cvenv info --env NAME [--json]               # paths, build time, GPU flags, staleness reasons
cvenv list --env NAME numpy                  # installed packages (substring filter), from build time

# create + build
cvenv init NAME python=3.12 numpy pandas     # writes <store>/NAME/pixi.toml only; no build
cvenv init NAME --path /some/dir python=3.12 # custom location
cvenv init . python=3.12                     # project dir: pixi.toml (+ git repo) here, image in <store>/<dir name>
cvenv rebuild --env NAME                     # local build (~1 min for small envs)
cvenv rebuild --env NAME --batch --wait      # build as a batch job (Slurm or PBS), block until done (exit code = job result)
cvenv log --env NAME [-f]                    # the latest build log, local or batch (-f follows it)
cvenv rebuild --env NAME --cancel            # cancel a queued or running batch build
cvenv rebuild --env NAME --incremental       # only install what changed (combinable with --batch)
cvenv init NAME --import environment.yml     # or requirements.txt [--python 3.12]

# other env kinds
cvenv wrap NAME docker://python:3.12-slim    # existing container; settings in <env>/cvenv.toml
cvenv wrap-install NAME /path/to/conda-env   # squash an existing install; --replace leaves a stub
cvenv run --env /path/to/env python x.py     # any env by directory (also shared ones)

# change dependencies (manifest only), then rebuild
cvenv add --env NAME "scipy>=1.11" xarray
cvenv add --env NAME --pypi some-pypi-only-pkg
cvenv remove --env NAME xarray
cvenv rebuild --env NAME

# run
cvenv run --env NAME python train.py --lr 1e-3     # command inside the env; exit code propagates
cvenv run --env NAME bash -c 'python a.py && python b.py'   # several commands, one container start
cvenv run --env NAME mytask                         # pixi task defined in pixi.toml
cvenv run --env NAME "python a.py && python b.py"   # quoted command line: pixi's task shell
cvenv exec --env NAME CMD...                        # like run, never treats CMD as a task
/path/to/env/.cvenv/bin/python script.py            # shim: same as `cvenv run --env NAME python`

# batch job (non-interactive shell: eval the activation, or use run/shims)
#   #SBATCH ...                      # (PBS: #PBS ...)
#   eval "$(cvenv activate NAME)"    # puts shims on PATH for the rest of the script
#   srun python train.py             # (PBS: mpiexec python train.py)
```

For scripts, use `--json` instead of parsing tables: `cvenv info --env NAME --json` (`building` and
`job` while a build runs; field `path`
for shim use, `up_to_date`, `issues`), `cvenv envs --json` (one object per env; `status` is
`ok`, `stale`, `moved`, `not-built`, `manifest-missing`, `building` or `queued`).

## Behaviour you can rely on

- **Exit codes:** `run`/`exec`/shims return the command's exit code. cvenv's own errors exit `1`
  (stderr, `cvenv: error:`, often followed by a `cvenv: hint:` line with the fix). `cvenv activate`
  run directly in a terminal exits `2`.
- **Streams:** data/listings (`envs`, `info`, `list`, `config`) → stdout; status, warnings
  (`cvenv: warning:`) and build logs → stderr. `cvenv activate`/`deactivate` print shell code on
  stdout meant for `eval`.
- **Inside the container:** `python`, `pip`, etc. resolve to the env. `sys.executable` is
  `<env>/.cvenv/bin/python`, valid on the host too (it is the shim there), so tools that re-launch
  the interpreter elsewhere (dask-jobqueue, ipykernel install, multiprocessing spawn) work. Console
  scripts (`jupyter`, …) still record the image-internal path; prefer `python -m MODULE` when that
  matters. Host env vars (incl. `SLURM_*`, `PBS_*`,
  `CUDA_VISIBLE_DEVICES`, `OMP_NUM_THREADS`) pass through; `PYTHONHOME`, `VIRTUAL_ENV` and host
  `CONDA_*` are dropped; `PYTHONNOUSERSITE=1` (no `~/.local` packages).
- **Visible paths:** `$HOME`, `/tmp`, the cwd, the env's manifest dir and the site bind paths
  (typically `/project`, `/scratch`). Others need `CVENV_BINDS=/data,/other:/mnt` or
  `binds = [...]` under `[tool.cvenv]` in the manifest.
- **multiprocessing / threads / `/dev/shm` / DataLoader workers:** work normally inside one
  command. Each *command start* costs ~0.4–0.6 s (container launch) — avoid host-side loops that
  start `python` thousands of times; loop inside Python or `cvenv run --env NAME bash script.sh`.
- **Host-only tools are not available inside the container** (e.g. `sbatch`, `squeue`, `qsub`, `module`).
  Call them from the host shell, not from Python running in the env. (squashfuse envs run on the
  host, so these do work there.)
- **squashfuse envs:** command start ~20 ms once mounted. All host paths are visible (no binds).
  `sys.executable` is the real interpreter under the mount point. Mounts are usually private to
  the user's cvenv commands on the node, so that path only works for processes those commands
  start; to start a process any other way (another node, a job script, a Jupyter kernel spec)
  use the shim path `<env>/.cvenv/bin/python` (it mounts first). Inside a private mount, `ps`
  may show only the command's own processes. Mounts go away by themselves when unused. Never
  delete or rename anything under the mount root (`<store>/.cvenv-mnt/`) by hand: cvenv removes
  old mount points itself, after a retention period.
- **Env kinds** (`cvenv envs` KIND column): `pixi` (manifest-based; add/remove/rebuild), `wrap`
  (existing image; `rebuild` re-pulls it), `wrap-install` (squashed existing tree mounted at its
  original path; `add`/`remove` don't apply). `cvenv list --env NAME` shows packages (pixi) or
  exposed commands (wrapped).
- **Shared envs:** anyone who can read the env directory can use it (`--env PATH`, shims, `register`);
  only the owner can rebuild. `cvenv info` shows "(not in your registry)" for such envs.
- **pixi tasks** run as with `pixi run` (dependencies, args, inputs/outputs caching). A task may
  depend on tasks of other pixi environments (`depends-on = [{ task = "x", environment = "y" }]`)
  or name a `default-environment`: `cvenv rebuild` then also builds an image for each such
  environment (`<env>/.cvenv/companions/<pixi-env>/`; listed by `cvenv info`, moved, shared
  and deleted with the env). If one is missing or out of date the env shows `stale`;
  `cvenv rebuild` builds only those, `cvenv rebuild --companions` (or `--no-cache`) all of them.
- **Staleness check:** compares dependency-relevant manifest content + `pixi.lock` with the image,
  for the env's own pixi environment: dependencies added to or removed from other environments'
  features (outside its solve-group) don't make it stale. Editing tasks/description does not make an env stale. `CVENV_NO_STALE_WARNING=1` silences it.
- **Rebuilds are atomic:** running jobs keep using the old image; failed builds leave the old image intact.

## Files

```
<env>/pixi.toml            # edit via cvenv add/remove or by hand (plain pixi manifest)
<env>/pixi.lock            # written by builds; describes exactly what is in the image
<env>/.cvenv/image.sif     # the environment, apptainer backend (do not modify)
<env>/.cvenv/image-*.sqfs  # the environment, squashfuse backend
<store>/.cvenv-mnt/        # squashfuse mount points (empty directories; managed by cvenv)
<env>/.cvenv/bin/          # shims (python, ...): symlinks to the cvenv binary
<env>/.cvenv/build.log     # last local build log; build-<jobid>.log for batch builds (the newest 5 are kept); `cvenv log` shows the latest
<env>/.cvenv/packages.txt  # `pixi list` of the image
<env>/.cvenv/.gitignore    # `*`: .cvenv/ keeps itself out of git
~/.config/cvenv/config.json   # settings (cvenv config); registry.json: env name -> path
~/.config/cvenv/runtimes.json # cache: is a `singularity` binary Apptainer or SingularityCE
```

Optional per-env settings live in the manifest under `[tool.cvenv]`: `base-image`,
`post-commands` (both require rebuild), `gpu = "auto"|true|false|"rocm"`, `binds`,
`env = {K = "V"}`, `unset-env = ["LD_LIBRARY_PATH"]` (host variables to remove),
`apptainer-args`, `build-apptainer-args` (e.g. `["--fakeroot"]`), `shim-exclude`, `shim-include`,
`isolate-user-site` (`gpu`, `binds`, `apptainer-args`, `build-apptainer-args` only matter for the
apptainer backend).

## Settings

`cvenv config` lists them with their source. Relevant keys: `store` (where `init` creates envs),
`rebuild-mode` (`local`|`batch` default for `rebuild`), `slurm-args` (sbatch args for batch builds on Slurm,
e.g. account and partition), `pbs-args` (qsub args for batch builds on PBS, e.g. account and queue), `build-tmpdir` (node-local scratch for builds), `backend` (`auto`|`apptainer`|`squashfuse`),
`mount-timeout`, `mount-mode`, `mount-root`, `mount-retention` (squashfuse mounts),
`base-image`, `build-apptainer-args` (e.g. `--fakeroot`), `shared-install` (a directory others can
read, for the cvenv copy that shared envs' shims run), `cache-retention` (days before unused
packages leave the default package cache). Change with `cvenv config set KEY VALUE`. Ask the user
before changing global settings. `cvenv cache dir|size|prune|clean` manages the package cache of
builds (node-local, in `build-tmpdir`).

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `no env selected` | pass `--env NAME` |
| `unknown env 'X'` | `cvenv envs` for names; `cvenv init` to create; a shared env works by path: `--env /path` |
| `needs a pixi env; 'X' is a wrap env` | wrapped envs have no manifest; change the source image (`cvenv wrap`) instead |
| `only its owner can rebuild it` | only the env's owner can rebuild, move, delete or share it (even with write access); ask the owner, or make your own copy (`cvenv init NAME --manifest /path/to/env/pixi.toml`) |
| `sets \`detached-environments\`` | the project's `.pixi/config.toml` would install outside the image; move the setting to `~/.pixi/config.toml` |
| `incremental build not possible (...)` | informational; a full build runs instead |
| `has not been built yet` | `cvenv rebuild --env NAME` |
| build fails | read the log (`cvenv log --env NAME`); usual causes: bad package name/version spec, solver conflict, no network on the build node |
| `Virtual package '__cuda' does not match` | env needs `[system-requirements] cuda = "12.x"` (`cvenv init --cuda`) |
| `sbatch failed` / account errors | `cvenv config get slurm-args`; pass `--batch-args "-A ACCOUNT -p PARTITION"` |
| `qsub failed` / account or queue errors | `cvenv config get pbs-args`; pass `--batch-args "-A ACCOUNT -q QUEUE"` |
| `pip install` refused | expected; use `cvenv add --pypi PKG` + rebuild |
| file not found inside container | path not bound: `CVENV_BINDS=/that/path cvenv run --env NAME ...` |
| `apptainer not found` | `cvenv config set apptainer /path/to/apptainer` (or load the site module) |
| debug the container invocation | `CVENV_DEBUG=1 cvenv run --env NAME ...` prints the apptainer command (or the squashfuse mount + exec) |
| `squashfuse not found` | `cvenv config set squashfuse /path/to/squashfuse_ll`, or re-run installation.sh |
| `is mounted by another user on this node` | another user is using this shared squashfuse env on this node; use another node or wait |
| `changed after it was squashed` | the tree changed since `wrap-install`: `cvenv rebuild --env NAME`, then `--replace` |
| `nothing to re-squash` | the wrap-install tree was replaced or moved away; the env runs from its image |
| `Transport endpoint is not connected` | a stale squashfuse mount; cvenv repairs it on the next command. If a running process hit it, rerun it |
