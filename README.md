<img src="docs/assets/cvenv-logo.svg" alt="cvenv logo" width="120" align="right">

# cvenv

Single-file conda and pixi environments for HPC clusters with inode quotas and shared filesystems (Lustre, GPFS, NFS)—no root required.

<!-- badges:start -->
[![CI](https://github.com/amarchakitus/cvenv/actions/workflows/ci.yml/badge.svg)](https://github.com/amarchakitus/cvenv/actions/workflows/ci.yml)
[![Docs](https://img.shields.io/badge/docs-amarchakitus.github.io-indigo)](https://amarchakitus.github.io/cvenv/)
[![Release](https://img.shields.io/github/v/release/amarchakitus/cvenv)](https://github.com/amarchakitus/cvenv/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](https://github.com/amarchakitus/cvenv/blob/main/LICENSE)
<!-- badges:end -->

A standard conda or pixi environment contains 10,000–200,000 files. On HPC clusters, this rapidly exhausts file-count (inode) quotas and slows Python startup as every import queries shared filesystem metadata servers.

`cvenv` manages each environment as a standard [pixi](https://pixi.sh) workspace (`pixi.toml` + `pixi.lock`) and compiles it into a single read-only image file—either an [Apptainer](https://apptainer.org) (`.sif`) container or a rootless SquashFS image mounted via `squashfuse` ([backends](docs/backends.md)). Commands execute with your working directory, environment variables, and GPUs passed through transparently.

Measured on a Lustre cluster for a `numpy` + `scipy` environment:

| Metric | Plain pixi environment | cvenv |
|---|---|---|
| Files on shared filesystem | 9,662 | 36 |
| Metadata lookups per `import numpy, scipy.linalg` | 2,540 | < 240 |

See [How cvenv compares](docs/comparison.md) for trade-offs against `conda-pack`, manual Apptainer/SquashFS images, and site container runtimes.

## Key features

- **Single-file environments:** Eliminates inode sprawl and metadata bottlenecks using Apptainer, SingularityCE, or rootless `squashfuse` with zstd compression.
- **Reproducible by default:** Environments are defined by `pixi.toml` and `pixi.lock` (conda-forge and PyPI), with automatic staleness detection and atomic rebuilds.
- **Cluster-native builds:** Offload large builds to Slurm or PBS compute nodes (`--batch`), accelerate updates with `--incremental`, and reuse a node-local package cache.
- **Drop-in execution:** Run via `cvenv activate`, `cvenv run`, or fixed-path shims (`<env>/.cvenv/bin/python`) suitable for batch scripts, Jupyter kernels, and IDEs, with automatic CUDA/ROCm passthrough.
- **Lab sharing & migration:** Share read-only environments across Linux groups (`cvenv share`), import `environment.yml`/`requirements.txt`, wrap OCI/SIF images (`cvenv wrap`), or pack existing conda trees in place (`cvenv wrap-install`).

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/amarchakitus/cvenv/main/installation.sh | bash
```

Or from a local checkout: `git clone https://github.com/amarchakitus/cvenv && cd cvenv && ./installation.sh`.

**Requirements:** Linux (`x86_64` or `aarch64`) with Apptainer/SingularityCE, or FUSE for the `squashfuse` backend. The installer detects available backends and schedulers (Slurm/PBS), configures your store directory and shell integration (bash/zsh; `cvenv run` and shims work in any shell), and installs `pixi` (plus `squashfuse` on Debian/Ubuntu; elsewhere without Apptainer, run `pixi global install squashfuse`).

For unattended installation:

```bash
./installation.sh --yes --store /project/me/envs --batch-args "-A myacct -p mypart" --modify-rc
```

`--batch-args` accepts native scheduler flags (`sbatch` on Slurm, `qsub` on PBS such as `-A myacct -q myqueue`). Run `./installation.sh --help` for all options.

**Updating & verification:** Update in place with `cvenv self-update` (or re-run `installation.sh` to also refresh `pixi` and `squashfuse`); both preserve your settings and report any breaking changes. Release binaries (after v0.5.0) include signed SLSA build provenance:

```bash
gh attestation verify cvenv-x86_64-unknown-linux-gnu --repo amarchakitus/cvenv
```

## Quick start

New to `cvenv`? Follow the 10-minute [Getting Started tutorial](docs/getting-started.md).

```bash
cvenv init myenv python=3.12 numpy        # create <store>/myenv/pixi.toml
cvenv activate myenv
cvenv add scipy "pandas>=2"               # update pixi.toml
cvenv add --pypi wandb
cvenv rebuild                             # build the single-file image
python script.py                          # execute from the image
cvenv deactivate
```

- **GPU environments:** Declare the target CUDA version at creation: `cvenv init gpuenv --cuda 12.0 python=3.12 pytorch-gpu`.
- **Project environments:** Run `cvenv init .` inside a project directory to create `pixi.toml` (and a git repo unless `--vcs none`), name the environment after the directory (`--name` overrides), and keep image files out of the repo under `<store>/NAME`.

## Commands

| Command | Purpose |
|---|---|
| `cvenv init NAME [PKG…]` | Create an environment in `<store>/NAME` (`--path`, `--cuda`, `-c`) |
| `cvenv init DIR [PKG…]` | Initialize or adopt `pixi.toml` in a project directory (e.g. `.`); store images in `<store>/NAME` |
| `cvenv init NAME --import FILE` | Import dependencies from `environment.yml` or `requirements.txt` |
| `cvenv init NAME --manifest PATH` | Register an existing `pixi.toml` or `pyproject.toml` |
| `cvenv wrap NAME IMAGE` | Wrap an existing container (`.sif`, `docker://…`, `oras://…`) |
| `cvenv wrap-install NAME DIR` | Pack an existing directory (e.g. conda env) into a single image |
| `cvenv activate [NAME]` / `deactivate` | Add or remove the environment's shims on `PATH` |
| `cvenv add …` / `remove …` | Edit manifest dependencies (pixi syntax); apply with `rebuild` |
| `cvenv rebuild` | Build the image (`--batch`, `--incremental`, `--update`, `--backend`, `--companions`, `--cancel`) |
| `cvenv run CMD…` | Run a command, pixi task, or quoted command string in the environment |
| `cvenv shell` | Start an interactive shell inside the environment |
| `cvenv envs` | List registered environments and build status (`--json`) |
| `cvenv info` / `list [PATTERN]` | Show environment metadata (`--json`) or installed packages |
| `cvenv log [-f]` | View or follow (`-f`) the latest local or batch build log |
| `cvenv task …` | Manage pixi tasks |
| `cvenv move NAME DEST` | Relocate an environment directory |
| `cvenv share NAME` / `register PATH` | Share an environment read-only with your group (`--check`, `--private`) or register a shared one |
| `cvenv unregister NAME [--delete]` | Remove an environment from the registry, optionally deleting its files |
| `cvenv unmount [--env NAME] [--lazy]` | Unmount a `squashfuse` image on the current node |
| `cvenv config [get\|set\|unset KEY [VAL]]` | Inspect or modify settings |
| `cvenv cache dir\|size\|prune\|clean` | Manage the node-local build package cache |
| `cvenv self-update` | Update `cvenv` (`--check`, `--version`, `--verify-attestation`) |

Commands target `--env NAME|PATH`, then the current directory's environment, then the active environment. See the [CLI reference](docs/cli.md) for all flags, or run `cvenv agent-guide` for the AI coding agent guide.

## Common workflows

**Build large environments on a compute node**

```bash
cvenv config set slurm-args "-A myacct -p mypart"   # PBS: pbs-args "-A myacct -q myqueue"
cvenv rebuild --batch --wait                        # submit and wait for completion
cvenv log -f                                        # stream the build log
cvenv rebuild --cancel                              # cancel a queued or running build
cvenv config set rebuild-mode batch                 # optional: default to batch builds
```

**Fast incremental rebuilds**

```bash
cvenv rebuild --incremental
```

**Use in Slurm or PBS batch jobs**

```bash
#!/bin/bash
#SBATCH --gres=gpu:1
eval "$(cvenv activate myenv)"
srun python train.py
```

For PBS, use `#PBS` directives (e.g. `#PBS -l select=1:ngpus=1`) and `mpiexec`. You can also invoke shims directly without activating: `<env>/.cvenv/bin/python train.py`.

**Wrap an existing container image**

```bash
cvenv wrap ngc docker://nvcr.io/nvidia/pytorch:24.10-py3
cvenv run --env ngc python train.py
```

**Pack an existing conda environment in place**

```bash
cvenv wrap-install oldenv /project/me/envs/oldenv --replace
cvenv run --env oldenv python -c "import numpy"     # verify the packed image
rm -rf /project/me/envs/oldenv.cvenv-orig-*         # remove backup once verified
```

Existing paths (`/project/me/envs/oldenv/bin/python`) continue working transparently. Omit `--replace` to test first, then re-run with `--replace` (re-squash via `cvenv rebuild` first if packages changed in between).

**Share an environment with your group**

```bash
cvenv share myenv --check             # verify group accessibility (dry run)
cvenv share myenv                     # grant read-only access (re-applied on rebuild)
cvenv register /project/me/envs/myenv # run once by group members
cvenv share myenv --private           # revoke group access
```

See [Sharing with your lab](docs/sharing.md) for a full group setup guide.

## Operational notes

- **Read-only images:** Do not run `pip install` inside an environment; add dependencies with `cvenv add --pypi PKG` and run `cvenv rebuild`. `cvenv` warns whenever the manifest diverges from the built image.
- **Concurrent `squashfuse` mounts:** Where unprivileged user namespaces are enabled, mounts are private per user, allowing multiple users to share an environment on the same node simultaneously; otherwise mounts are node-shared per user. See [Backends: Mounting](docs/backends.md#mounting).
- **Multi-environment pixi tasks:** Tasks referencing other pixi environments automatically build companion images under `<env>/.cvenv/companions/`. Run `cvenv rebuild --companions` (or `--no-cache`) to force rebuilding all companions; `cvenv move` rebuilds task-bearing environments automatically.
- **Configuration:** Global settings, `[tool.cvenv]` manifest options, compression, and environment variables are documented in [Configuration](docs/configuration.md).

## Documentation

- [Getting started](docs/getting-started.md) — 10-minute tutorial and conda-to-cvenv cheat sheet
- [How cvenv compares](docs/comparison.md) — Comparison with conda, `conda-pack`, Apptainer, and SquashFS
- [Backends](docs/backends.md) — Apptainer, SingularityCE, and `squashfuse` architecture and limits
- [Sharing with your lab](docs/sharing.md) — Group permissions, ACLs, and reproducible lock files
- [Configuration](docs/configuration.md) — Settings, batch schedulers, compression, caching, and env vars
- [Command line reference](docs/cli.md) — Complete flag reference for every subcommand
- [Troubleshooting](docs/troubleshooting.md) — Solutions for CUDA, leaking env vars, binds, and mounts
- [Guide for AI agents](docs/AGENTS.md) — Compact operational guide (`cvenv agent-guide`)

## Development

```bash
./installation.sh --from-source   # build bin/cvenv via pixi and install
pixi run build                    # compile static release binary (bin/cvenv)
pixi run test                     # run unit and CLI integration tests
```

Pushing a `v*` tag matching `Cargo.toml` builds and publishes static `x86_64` and `aarch64` binaries via `.github/workflows/ci.yml`. See [CONTRIBUTING.md](https://github.com/amarchakitus/cvenv/blob/main/CONTRIBUTING.md) and [CHANGELOG.md](https://github.com/amarchakitus/cvenv/blob/main/CHANGELOG.md).

## License

Licensed under the [Apache License, Version 2.0](https://github.com/amarchakitus/cvenv/blob/main/LICENSE).
