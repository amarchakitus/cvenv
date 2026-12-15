<img src="docs/assets/cvenv-logo.svg" alt="" width="120" align="right">

# cvenv

Pixi and conda environments packed into a single file, for HPC clusters with file-count (inode)
quotas and shared filesystems such as Lustre, GPFS or NFS.

A conda or pixi environment is 10,000–200,000 files. On a cluster, that is how you hit "Disk quota
exceeded" on your inode quota, and why Python starts slowly: every import looks up thousands of
files on the shared filesystem's metadata servers. cvenv keeps each env a normal pixi workspace
(`pixi.toml` + `pixi.lock`) and installs it into one image file instead. Commands run from the
image with your environment variables, working directory and GPUs passed through. Images are
built either with [Apptainer](https://apptainer.org) or, where Apptainer is unavailable, as
SquashFS images mounted without root ([backends](docs/backends.md)). No root or admin is needed.

For example, an env with numpy and scipy, measured on a Lustre cluster:

| | Plain pixi env | cvenv |
|---|---|---|
| Files on the shared filesystem | 9,662 | 36 |
| Metadata lookups per `import numpy, scipy.linalg` | 2,540 | fewer than 240 |

How it compares with conda-pack, plain Apptainer and others: [comparison](docs/comparison.md).

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/amarchakitus/cvenv/main/installation.sh | bash
```

or from a checkout: `git clone https://github.com/amarchakitus/cvenv && cd cvenv && ./installation.sh`.

Requires Linux with Apptainer, or with FUSE for the squashfuse backend. The installer detects
what's available, asks where envs should be stored (plus, with a job scheduler such as Slurm or PBS, the
arguments for batch build jobs and whether builds run as batch jobs by default, and whether to set
up your shell), and installs pixi into your home directory if it is missing, and
squashfuse on Debian/Ubuntu (elsewhere, without Apptainer: `pixi global install squashfuse`).
The shell setup (`cvenv activate`) is for bash and zsh; `cvenv run` and the shims work from
any shell.

For a non-interactive install:

```bash
./installation.sh --yes --store /project/me/envs --batch-args "-A myacct -p mypart" --modify-rc
```

`--batch-args` takes your job scheduler's arguments: sbatch's on Slurm, qsub's on PBS (e.g.
`-A myacct -q myqueue`).

Update with `cvenv self-update`. Re-running the installer also works and refreshes pixi and
squashfuse; your settings are kept either way. Both list the breaking changes since the version
you had, if any, with a link to the changelog. See `./installation.sh --help` for all options.

Release binaries (after v0.5.0) carry signed build provenance. To check that a binary
downloaded from the releases page was built by this repository's CI:

```bash
gh attestation verify cvenv-x86_64-unknown-linux-gnu --repo amarchakitus/cvenv
```

## Quick start

New to cvenv? Start with the [tutorial](docs/getting-started.md).

```bash
cvenv init myenv python=3.12 numpy        # creates <store>/myenv/pixi.toml
cvenv activate myenv
cvenv add scipy "pandas>=2"               # edits pixi.toml only
cvenv add --pypi wandb
cvenv rebuild                             # builds the image
python script.py                          # runs from the image
cvenv deactivate
```

For a GPU env, declare the CUDA version: `cvenv init gpuenv --cuda 12.0 python=3.12 pytorch-gpu`.

For a project, run `cvenv init .` in its directory (like `uv init .`). This creates `pixi.toml`
and a git repository there (`--vcs none` to skip), names the env after the directory (`--name`
to change), and keeps its images in `<store>/NAME`, away from the project.

## Commands

| Command | Description |
|---|---|
| `cvenv init NAME [PKG…]` | Creates an env in `<store>/NAME` (`--path DIR`, `--cuda VER`, `-c CHANNEL`) |
| `cvenv init DIR [PKG…]` | Creates (or adopts) `pixi.toml` in a project directory such as `.`, plus a git repo; images go to `<store>/NAME` |
| `cvenv init NAME --import FILE` | Creates an env from `environment.yml` or `requirements.txt` |
| `cvenv init NAME --manifest PATH` | Registers an existing `pixi.toml` or `pyproject.toml` |
| `cvenv wrap NAME IMAGE` | Uses an existing container: `.sif`, `docker://…`, `oras://…` |
| `cvenv wrap-install NAME DIR` | Packs an existing installation, such as a conda env, into one file |
| `cvenv activate [NAME]`, `cvenv deactivate` | Puts the env's commands on `PATH`, or removes them |
| `cvenv add …`, `cvenv remove …` | Changes dependencies (pixi syntax); takes effect on rebuild |
| `cvenv rebuild` | Builds the image (`--batch`, `--incremental`, `--update`, `--backend`, `--companions`; `--cancel` stops a batch build) |
| `cvenv run CMD…` | Runs a command, a pixi task or a quoted command line (`"a && b"`) in the env |
| `cvenv shell` | Starts an interactive shell in the env |
| `cvenv envs` | Lists envs and their status (`--json` for scripts) |
| `cvenv info`, `cvenv list [PATTERN]` | Shows env details (`--json` for scripts), or installed packages |
| `cvenv log [-f]` | Shows the env's latest build log, local or batch (`-f` follows it) |
| `cvenv task …` | Manages pixi tasks |
| `cvenv move NAME DEST` | Moves an env to another directory |
| `cvenv share NAME`, `cvenv register PATH` | Shares an env with your group after checking they can use it (`--check` only checks, `--private` undoes it), or adds a shared one |
| `cvenv unregister NAME [--delete]` | Forgets an env, optionally deleting its files |
| `cvenv unmount [--env NAME] [--lazy]` | Unmounts an env's image on this node, if nothing uses it (squashfuse) |
| `cvenv config [get\|set\|unset KEY [VALUE]]` | Shows or changes settings |
| `cvenv cache dir\|size\|prune\|clean` | Shows, prunes or empties the package cache of builds |
| `cvenv self-update` | Updates cvenv to the latest release (`--check`, `--version VER`, `--verify-attestation`) |

Commands act on the env given by `--env NAME` (or `--env /path/to/env`), otherwise on the env
whose directory you are in, otherwise on the active env. Every command and option is in the
[command line reference](docs/cli.md); `cvenv agent-guide` prints a usage guide for AI coding
agents.

## Common tasks

**Build large envs on a compute node**

```bash
cvenv config set slurm-args "-A myacct -p mypart"   # once; on PBS: pbs-args "-A myacct -q myqueue"
cvenv rebuild --batch --wait                        # as a batch job of the cluster's scheduler
cvenv log -f                                        # follow its log (in another shell, or without --wait)
cvenv rebuild --cancel                              # if you change your mind
cvenv config set rebuild-mode batch                 # optional: always build as a batch job
```

**Rebuild faster after a small change**

```bash
cvenv rebuild --incremental
```

**Use an env in a batch job**

```bash
#!/bin/bash
#SBATCH --gres=gpu:1
eval "$(cvenv activate myenv)"
srun python train.py
```

With PBS, `#PBS` directives instead (`#PBS -l select=1:ngpus=1`) and `mpiexec` instead of `srun`.
Alternatively, call a command directly through its shim: `<env>/.cvenv/bin/python train.py`.

**Use an existing container**

```bash
cvenv wrap ngc docker://nvcr.io/nvidia/pytorch:24.10-py3
cvenv run --env ngc python train.py
```

**Shrink an existing conda env**

```bash
cvenv wrap-install oldenv /project/me/envs/oldenv --replace
cvenv run --env oldenv python -c "import numpy"   # check that it works
rm -rf /project/me/envs/oldenv.cvenv-orig-*      # then delete the original files
```

The original path (`/project/me/envs/oldenv/bin/python`) keeps working. To try the env first,
leave out `--replace` and add it in a second run. That run refuses if packages were installed or
removed in the meantime (it checks the package metadata and bin directories, not every file):
re-squash with `cvenv rebuild --env oldenv` first.

**Share an env with your group**

```bash
cvenv share myenv --check             # could your group use it? (changes nothing)
cvenv share myenv                     # as the owner: read-only for them, re-applied after rebuilds
cvenv register /project/me/envs/myenv # as a group member, once
cvenv share myenv --private           # undo
```

See [sharing](docs/sharing.md) for a walk-through for lab groups, with common issues.

## Good to know

- Don't `pip install` into an env; use `cvenv add --pypi PKG` and `cvenv rebuild`. cvenv warns
  when an env's manifest has changed since its last build.
- With the squashfuse backend, each user's mounts are private to them where the node allows it
  (unprivileged user namespaces), so several users can use a shared env on one node at once.
  Elsewhere mounts belong to one user on one node. See [backends](docs/backends.md#mounting).
- pixi tasks work as with `pixi run`, including dependencies on tasks of other pixi
  environments: an image holds one pixi environment, so `cvenv rebuild` also builds one for
  each other environment the tasks use (in `<env>/.cvenv/companions/`). Dependency changes
  in other environments of the manifest don't make it stale; `cvenv rebuild --companions`
  (or `--no-cache`) rebuilds them all. Moving an env with tasks
  rebuilds it, because pixi finds installed envs by the manifest's path.
- Settings, per-env options and environment variables are documented in
  [configuration](docs/configuration.md).

## Development

```bash
./installation.sh --from-source   # build bin/cvenv with pixi and install it
pixi run build                    # rebuild bin/cvenv
pixi run test
```

Pushing a `v*` tag publishes static x86_64 and aarch64 binaries through
`.github/workflows/ci.yml`; the tag must match the version in `Cargo.toml`.

See [CONTRIBUTING.md](https://github.com/amarchakitus/cvenv/blob/main/CONTRIBUTING.md) for contributing and [CHANGELOG.md](https://github.com/amarchakitus/cvenv/blob/main/CHANGELOG.md) for release notes.

## License

Licensed under the [Apache License, Version 2.0](https://github.com/amarchakitus/cvenv/blob/main/LICENSE).
