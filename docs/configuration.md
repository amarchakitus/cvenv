---
title: Configuration, Compression, and Caching
description: Configure cvenv settings, Slurm and PBS batch builds, zstd/gzip compression, package caching, [tool.cvenv] options, and environment variables.
---

# Configuration

## Settings

Inspect active settings and their sources with `cvenv config` (`cvenv config --help` lists all keys). Persist changes with `cvenv config set KEY VALUE`, stored in `~/.config/cvenv/config.json`. The same directory stores `registry.json` (registered environments) and `runtimes.json` (cached Apptainer vs. SingularityCE detection; safe to delete).

| Key | Description |
|---|---|
| `store` | Default directory for newly created environments |
| `backend` | Image backend: `auto` (default), `apptainer`, or `squashfuse` |
| `compression` | Image compression: `auto` (default), `zstd`, `lz4`, or `gzip` ([Image compression](#image-compression)) |
| `rebuild-mode` | Default build target: `local` or `batch` (Slurm `sbatch` or PBS `qsub`) |
| `slurm-args` | Extra `sbatch` arguments as shell words (e.g. `-A myacct -p mypart`), appended after cvenv's defaults (`--cpus-per-task=8 --mem=32G --time=02:00:00`) so they override them |
| `pbs-args` | Extra `qsub` arguments as shell words (e.g. `-A myacct -q myqueue`), appended after cvenv's defaults (`-l select=1:ncpus=8:mem=32gb -l walltime=02:00:00`). Jobs submit with `-V -S /bin/bash` and log to `build-<jobid>.log`; `--wait` polls `qstat` every 15 s |
| `build-tmpdir` | Node-local scratch directory for builds (default `/tmp`) |
| `pixi-cache` | Custom persistent package cache directory (default: inside `build-tmpdir`; [Package cache](#package-cache)) |
| `cache-retention` | Days before unused packages expire from the default cache (default `30`; `0` disables) |
| `base-image` | Default Apptainer base image (pinned `ghcr.io/prefix-dev/pixi`, updated per release) |
| `build-apptainer-args` | Extra `apptainer build` flags as shell words (e.g. `--fakeroot`) |
| `apptainer`, `squashfuse`, `pixi` | Executable paths (populated by `installation.sh`) |
| `apptainer-conf` | `apptainer.conf` path for site bind paths (default: next to `apptainer`, then `/etc`) |
| `repo` | GitHub repository for `cvenv self-update` (default `amarchakitus/cvenv`) |
| `mount-timeout` | Idle seconds before `squashfuse` auto-unmounts (default `600`) |
| `mount-mode` | `squashfuse` mount mode: `auto` (private where supported, else shared), `private`, `systemd`, or `direct` ([Backends](backends.md#mounting)) |
| `mount-root` | Base directory for `squashfuse` mount points (default `<store>/.cvenv-mnt`). Must be enterable by users of shared environments |
| `shared-install` | Group-readable directory where `cvenv share` keeps a copy of `cvenv` for shims ([Sharing](#sharing)) |
| `mount-retention` | Days retired mount points are kept before cleanup (default `14`) |

Scheduler arguments are stored per scheduler, allowing one config across Slurm and PBS clusters. Setting `slurm-args` or `pbs-args` validates them immediately (`sbatch --test-only` on Slurm; a held-and-deleted dry-run job on PBS). Pass `--no-check` (or `--no-batch-check` in the installer) to skip validation.

Any setting can be overridden per command via `CVENV_<UPPER_KEY>` (replacing `-` with `_`, e.g. `CVENV_STORE`).

## Image compression

When an image is mounted, libraries are decompressed on first read (roughly 1 GB for `import torch`). Because `zstd` decompresses several times faster than `gzip` at comparable size, `compression = auto` uses `zstd` wherever the target runtime can read it and falls back to `gzip` otherwise. `cvenv` verifies support by mounting a tiny probe image with your `squashfuse` or Apptainer runtime; `cvenv config` displays what `auto` resolves to on the current node.

- SingularityCE only supports `gzip` and remains `gzip`.
- `--mksquashfs-args` inside `build-apptainer-args` overrides `compression`.
- Batch builds check both the submission and build nodes, falling back to `gzip` if either lacks `zstd`. On heterogeneous clusters with older kernels/`squashfuse` on some nodes, set `compression = gzip`.
- `cvenv info` reports each image's compression. Changing `compression` affects future builds without marking existing environments stale.

## Package cache

Builds cache downloaded conda packages, repodata, and PyPI wheels in `<build-tmpdir>/cvenv-$USER/pixi-cache` (node-local scratch, off quota'd storage) unless overridden by `pixi-cache`.

After each `cvenv rebuild`, the default cache prunes entries unused for `cache-retention` days (default `30`); a custom `pixi-cache` is only pruned on demand:

| Command | Action |
|---|---|
| `cvenv cache dir` | Print the cache directory |
| `cvenv cache size` | Print total cache disk usage |
| `cvenv cache prune [--days N]` | Remove entries unused for `N` days (default: `cache-retention`) |
| `cvenv cache clean` | Empty the entire cache |

Builds hold a shared lock on the cache; `prune` and `clean` wait up to 5 minutes for active builds unless `--force` is passed (which risks interrupting running builds). Post-build pruning skips locked caches and filesystems without file locking (where manual `prune`/`clean` require `--force`). If `cache-retention` is `0`, `prune` requires `--days`. Use `cvenv rebuild --no-cache` to build with an isolated temporary cache.

## Per-env options

Configure per-environment options under `[tool.cvenv]` in `pixi.toml` / `pyproject.toml`, or at the top level of `<env>/cvenv.toml` for wrapped environments:

```toml
[tool.cvenv]
gpu = "auto"                    # auto | true | false | rocm         (apptainer)
binds = ["/data", "/in:/mnt:ro"]                                    # (apptainer)
env = { OMP_NUM_THREADS = "8" }
unset-env = ["LD_LIBRARY_PATH"] # host variables stripped before each command
base-image = "docker://..."     # requires rebuild                   (apptainer)
post-commands = ["..."]         # requires rebuild                   (apptainer)
apptainer-args = []                                                 # (apptainer)
build-apptainer-args = []       # e.g. ["--fakeroot"]                (apptainer)
shim-exclude = []               # commands to omit from .cvenv/bin
shim-include = []
host-valid-paths = true
isolate-user-site = true        # sets PYTHONNOUSERSITE=1
```

## Environment variables

| Variable | Effect |
|---|---|
| `CVENV_GPU` | Override `gpu` for one command |
| `CVENV_BINDS` | Extra comma-separated bind mounts (`apptainer`) |
| `CVENV_APPTAINER_ARGS` | Extra `apptainer` runtime arguments (shell words) |
| `CVENV_BUILD_APPTAINER_ARGS` | Extra `apptainer build` arguments (`build-apptainer-args`) |
| `CVENV_ALLOW_PIP` | Allow `pip install` inside an environment (blocked by default) |
| `CVENV_NO_STALE_WARNING` | Suppress warnings when the manifest has changed since the last build |
| `CVENV_NO_PROMPT` | Do not modify the shell prompt on `cvenv activate` |
| `CVENV_DEBUG` | Print the exact Apptainer or `squashfuse` command executed |
| `CVENV_CONFIG_DIR` | Override the configuration directory (`~/.config/cvenv`) |
| `NO_COLOR` | Disable colored output |
| `CLICOLOR_FORCE` | Force colored output when not attached to a terminal |
| `CVENV_RELEASES_URL` | Alternate release download URL for `cvenv self-update` (e.g. internal mirror) |

## Sharing

For a step-by-step lab walkthrough, see [Sharing with your lab](sharing.md).

`cvenv share NAME [--group GRP] [--world]` makes an environment readable (and mountable on `squashfuse`) by your group or everyone. With `--group`, new files inherit the specified group. Group/other write bits are stripped by default (even under umask `0002`); pass `--writable` to keep them. Sharing state is persisted in `<env>/.cvenv/env.json` and re-applied automatically on rebuild. `cvenv share NAME --private` revokes access (external project directories remain readable with write bits untouched; `cvenv` prints the command to close them).

Before changing permissions, `cvenv share` simulates access by a non-owner group member (evaluating directory ownership, mode bits, and POSIX ACLs) and aborts if anything is blocked, listing each fix. Use `--check` for a dry run (`ok`, `blocked`, or `limited`), or `--force` when members gain access through a secondary group.

- **Unreachable `cvenv` binary:** Set `shared-install` to a group-readable directory (`cvenv config set shared-install /project/lab/cvenv`). If unset, `cvenv share` automatically uses `<store>/.cvenv-install` when reachable. Each user's copy of `cvenv` (and installer-managed `squashfuse`) lives under `DIR/<user>/`, pointed to by shared shims and refreshed by `cvenv self-update`.
- **Unreachable mount point:** Mount paths are embedded at build time. Run `cvenv share NAME --rebuild` to rebuild under the current `mount-root` (set `mount-root` to an enterable directory first if needed).
- **Unreachable manifest:** Members can still run shims and commands (cached `[tool.cvenv]` settings live in `.cvenv/env.json`), but cannot run pixi tasks. `cvenv share` warns without blocking.
- **Blocking POSIX ACLs:** User-specific deny entries (e.g. `u:bob:-`) override group permissions. On ACL-enabled filesystems, `cvenv share` flags affected users and prints the `setfacl` command to grant access.

With [private mounts](backends.md#mounting), group members only need traverse (`+x`) access to the mount point; group write is kept only for nodes requiring shared mounts, while group write is stripped from `<mount-root>/<env-id>` so others cannot delete mount points.

Only the environment's owner can rebuild, move, delete, or share it—even if others have write access—because builds bind shims and mount points to the builder's paths. Others can use the environment (`cvenv register PATH`, `--env PATH`, shims) and `cvenv unregister` it.

## Updating cvenv

`cvenv self-update` verifies the downloaded binary's SHA256 checksum. Pass `--verify-attestation` to also validate signed SLSA build provenance via `gh attestation verify` (requires an authenticated GitHub CLI).
