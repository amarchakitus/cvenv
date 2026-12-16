---
title: Getting Started
description: Create, build, activate, and migrate conda or pixi environments into single-file HPC images on Slurm and PBS clusters in 10 minutes.
---

# Getting started

This 10-minute tutorial assumes familiarity with conda environments. It covers creating, building, using, migrating, and reproducing single-file environments across HPC clusters.

## Why cvenv

A modest conda environment (Python, NumPy, pandas, SciPy) contains ~14,000 files, which consumes cluster inode quotas and degrades shared filesystem performance.

`cvenv` defines your packages in a plain-text [pixi](https://pixi.sh) manifest (`pixi.toml` + `pixi.lock`) and compiles the environment into **a single read-only image file**. Commands execute transparently with your files, environment variables, and GPUs available.

| | conda | cvenv |
|---|---|---|
| Package definition | Installed tree (manual `environment.yml` export) | `pixi.toml` + exact lock file `pixi.lock` |
| Files on disk | ~14,000 files | 1 image file (+ small metadata/shims) |
| Updating packages | Mutates installed tree in place | Edits manifest; `cvenv rebuild` builds a new image |

Packages come from `conda-forge` by default, with full PyPI support. The examples below assume shell integration is configured (see [Install](https://github.com/amarchakitus/cvenv#install)).

## 1. Create an environment

Inside a project directory:

```bash
cd ~/projects/analysis
cvenv init . python=3.12 numpy
```

This creates `pixi.toml` (and a git repository if none exists) in the project directory and registers an environment named `analysis`. The built image is stored under your `cvenv` store (`~/.cvenv/envs/analysis` by default), keeping large artifacts out of the repository.

For a standalone environment (similar to `conda create -n`):

```bash
cvenv init myenv python=3.12 numpy
```

## 2. Add packages

```bash
cvenv add "pandas>=2" scipy      # conda-forge packages
cvenv add --pypi tqdm            # PyPI packages
```

`cvenv add` uses conda version syntax and only updates the manifest:

```toml
[dependencies]
python = "3.12.*"
numpy = "*"
pandas = ">=2"
scipy = "*"

[pypi-dependencies]
tqdm = "*"
```

Commit `pixi.toml` (and `pixi.lock` once built) with your code so others can reproduce the exact environment.

## 3. Build the image

```bash
cvenv rebuild
```

```text
cvenv: built 'analysis' in 11s: ~/.cvenv/envs/analysis/.cvenv/image-….sqfs (135.5M, 25 commands shimmed)
```

For large environments, offload the build to a compute node instead of the login node:

```bash
cvenv rebuild --batch --wait     # builds via Slurm or PBS
```

## 4. Use the environment

Activate interactively like conda:

```bash
cvenv activate analysis
python -c "import numpy, pandas, scipy"
which python        # ~/.cvenv/envs/analysis/.cvenv/bin/python
cvenv deactivate
```

Run a single command without activating:

```bash
cvenv run --env analysis python train.py
```

Or invoke a command's fixed-path shim directly (ideal for batch scripts, Jupyter kernels, and IDEs):

```bash
~/.cvenv/envs/analysis/.cvenv/bin/python train.py
```

In a Slurm batch script (use `eval` since non-interactive jobs may not load `~/.bashrc`; on PBS, use `#PBS` directives and `mpiexec`):

```bash
#!/bin/bash
#SBATCH --gres=gpu:1
eval "$(cvenv activate analysis)"
srun python train.py
```

GPUs are passed through automatically. For CUDA packages, declare the CUDA version at initialization: `cvenv init gpuenv --cuda 12.0 python=3.12 pytorch-gpu`.

## 5. Update packages

Modify dependencies at any time, then rebuild:

```bash
cvenv add matplotlib-base
cvenv rebuild
```

The existing image continues working until rebuilt, and `cvenv` flags the environment as `stale`:

```text
$ cvenv envs
  NAME      KIND          BACKEND     STATUS     SIZE  PATH
* analysis  pixi          squashfuse  stale    135.5M  ~/.cvenv/envs/analysis
```

Do not run `pip install` or `conda install` inside an environment—the image is read-only. Always use `cvenv add` / `cvenv add --pypi` followed by `cvenv rebuild`.

## 6. Migrate existing conda environments

**From `environment.yml` or `requirements.txt`:** Converts channels, conda dependencies, and `pip:` entries into `pixi.toml`:

```bash
cvenv init legacy --import environment.yml
cvenv rebuild
```

For pip requirements files, pass `--import requirements.txt --python 3.12`.

**Pack an installed conda environment in place:** `wrap-install` squashes an existing directory without re-solving dependencies and preserves its original path:

```bash
cvenv wrap-install oldenv ~/miniconda3/envs/oldenv --replace
~/miniconda3/envs/oldenv/bin/python -c "import numpy"   # original path still works
rm -rf ~/miniconda3/envs/oldenv.cvenv-orig-*            # remove backup once verified
```

In testing, a Python + NumPy conda environment shrank from 9,957 files to 3 files at its original path plus a 97 MB image, requiring no changes to existing scripts or kernels.

## Conda to cvenv quick reference

| conda | cvenv |
|---|---|
| `conda create -n NAME python=3.12 numpy` | `cvenv init NAME python=3.12 numpy` then `cvenv rebuild` |
| `conda env create -f environment.yml` | `cvenv init NAME --import environment.yml` then `cvenv rebuild` |
| `conda activate NAME` / `conda deactivate` | `cvenv activate NAME` / `cvenv deactivate` |
| `conda install PKG` | `cvenv add PKG` then `cvenv rebuild` |
| `pip install PKG` | `cvenv add --pypi PKG` then `cvenv rebuild` |
| `conda remove PKG` | `cvenv remove PKG` then `cvenv rebuild` |
| `conda env list` | `cvenv envs` |
| `conda list [PATTERN]` | `cvenv list [PATTERN]` |
| `conda run -n NAME CMD` | `cvenv run --env NAME CMD` |
| `conda env remove -n NAME` | `cvenv unregister NAME --delete` |

## Moving to another cluster

Transfer `pixi.toml` and `pixi.lock`, not the image file. Images are cluster-specific and quick to rebuild, while the lock file guarantees identical package versions.

**1. Install `cvenv` once on the target cluster:**

```bash
curl -fsSL https://raw.githubusercontent.com/amarchakitus/cvenv/main/installation.sh | bash
```

**2. Register and rebuild each project:**

```bash
git clone git@github.com:me/analysis.git && cd analysis
cvenv init .                 # adopts existing pixi.toml without re-solving
cvenv rebuild                # or: cvenv rebuild --batch --wait
```

**3. Verify cluster-specific settings:**

| Setting | Why it matters | Command / check |
|---|---|---|
| Store path | Place multi-GB images on non-purged project storage | `cvenv config set store /project/me/envs` |
| Scheduler args | Accounts and partitions/queues vary by cluster | Slurm: `cvenv config set slurm-args "-A acct -p part"`<br>PBS: `cvenv config set pbs-args "-A acct -q queue"` |
| Default build mode | Offload heavy builds from login nodes | `cvenv config set rebuild-mode batch` |
| Build scratch | Needs fast node-local storage (if `/tmp` is small or `noexec`) | `cvenv config set build-tmpdir /local/scratch` |
| CPU architecture | ARM clusters (e.g. Grace Hopper) require `linux-aarch64` in the manifest | `pixi workspace platform add linux-aarch64` |
| GPU / CUDA | Target GPU driver must support `[system-requirements] cuda` | `nvidia-smi` on a GPU node |
| Bind paths (Apptainer) | Only `$HOME`, `/tmp`, cwd, and site binds are mounted by default | `binds = ["/data"]` under `[tool.cvenv]` or `CVENV_BINDS` |

Run `cvenv config` to inspect active settings and their sources; see [Configuration](configuration.md) for details.

## Next steps

- [README](https://github.com/amarchakitus/cvenv#readme): command summary, container wrapping (`cvenv wrap`), and common workflows.
- [Sharing with your lab](sharing.md): share read-only environments across a Linux group.
- [Configuration](configuration.md): scheduler defaults, image compression, caching, and `[tool.cvenv]` options.
- [Backends](backends.md): Apptainer, SingularityCE, and `squashfuse` internals.
