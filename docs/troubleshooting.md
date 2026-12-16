---
title: Troubleshooting HPC Environment Issues
description: "Fix cvenv and HPC issues: CUDA mismatches, leaking host env vars, Apptainer bind paths, Slurm/PBS build failures, and squashfuse mounts."
---

# Troubleshooting

## First checks

```bash
cvenv info --env NAME                   # status, backend, staleness reasons
cvenv list --env NAME PKG               # installed version and channel/index
cvenv run --env NAME env | sort         # environment variables inside the env
CVENV_DEBUG=1 cvenv run --env NAME CMD  # exact Apptainer or squashfuse invocation
cvenv log --env NAME                    # latest local or batch build log (-f to follow; newest 5 kept)
```

Most errors include a `cvenv: hint:` line with the direct fix. Use `cvenv --help` or `cvenv help COMMAND` for option details.

## Damaged configuration, registry, or environment descriptor

If `cvenv` reports invalid JSON, back up the reported file before editing, repair it or restore a known-good copy, and retry. Avoid deleting `config.json`, `registry.json`, or `.cvenv/env.json`, which store settings, registrations, and sharing metadata. Shims can still resolve a shared environment via its descriptor, though companion-image checks require a valid personal registry.

## Registration race during creation

If `init`, `wrap`, or `wrap-install` loses a concurrent registration race, leftover files may remain in the hinted directory. Check `cvenv envs` first; keep the directory if a registered environment owns it, otherwise remove only files created by the failed command while preserving existing project files.

## Where the fixes go

Manifest fixes below apply to the file reported as `manifest` by `cvenv info --env NAME`:

| Manifest | cvenv settings | pixi settings (`dependencies`, `pypi-options`, …) |
|---|---|---|
| `pixi.toml` | `[tool.cvenv]` | Top level (e.g. `[pypi-options]`) |
| `pyproject.toml` | `[tool.cvenv]` | Under `tool.pixi` (e.g. `[tool.pixi.pypi-options]`) |
| `<env>/cvenv.toml` (wrapped) | Top level (no header) | N/A |

Runtime options (`env`, `unset-env`, `binds`, `gpu`, `apptainer-args`) take effect immediately. Package changes, `base-image`, and `post-commands` require `cvenv rebuild --env NAME`.

## Host settings leaking into the env

**Symptom:** Tools fail referencing non-existent host paths under `/software`, module trees, or a conda base install (e.g. `No such file or directory: '/software/.../x86_64-conda-linux-gnu-cc'`).

**Cause:** Host environment variables from `module load` or `~/.bashrc` (`CC`, `CXX`, `CFLAGS`, `LD_LIBRARY_PATH`, `CUDA_HOME`, `PYTHONPATH`) pass through into the environment.

**Fix:** Override or unset them in the manifest ([Where the fixes go](#where-the-fixes-go)):

```toml
[tool.cvenv]
env = { CC = "gcc", CUDA_HOME = "" }
unset-env = ["LD_LIBRARY_PATH"]   # strips host value without setting ""
```

No rebuild is required. `unset-env` removes only the host value while preserving Apptainer's `--nv`/`--rocm` driver libraries and image-internal paths. For a one-off override: `env -u VAR cvenv run --env NAME ...`.

## Missing runtime build tool or compiler

**Symptom:** JIT compilation, `torch.compile`, Triton, or C/C++ extensions fail with `cc: not found`, `git: not found`, missing `nvcc`, or missing headers.

**Cause:** Apptainer images contain only packages declared in the manifest; host compilers are excluded (and often ABI-incompatible).

**Fix:** Add the required conda-forge packages (e.g. `gcc`, `gxx`, `make`, `git`, `cuda-nvcc`) and rebuild. Override conflicting host variables as shown above.

## `ModuleNotFoundError` for an optional dependency

**Cause:** An optional extra or conditional runtime dependency is not listed in the manifest.

**Fix:** Batch-add the missing packages (`cvenv add --env NAME --pypi PKG` or the conda-forge package), then run `cvenv rebuild --env NAME --incremental`.

## Project source code is not importable

**Cause:** Your local source tree is not installed in the image.

**Fix:** Set `PYTHONPATH=/path/to/project/src` in your job script or `[tool.cvenv] env`. Editable path dependencies also work, but bake in the build-time path—rebuild if you move the project.

## File not found inside the env (apptainer)

**Cause:** Apptainer exposes only `$HOME`, `/tmp`, cwd, the manifest directory, and site default binds. (`squashfuse` sees all host paths.)

**Fix:** Pass `CVENV_BINDS=/data,/other cvenv run ...` for a single command, or persist `binds = ["/data"]` under `[tool.cvenv]`.

## GPU unavailable or wrong CUDA build

**Symptom:** `torch.cuda.is_available()` returns `False`, `CUDA driver version is insufficient`, `no kernel image is available`, or a CPU-only / wrong-CUDA build was installed.

**Cause:** Package CUDA version exceeds the compute node's driver, or CPU wheels were resolved.

**Fix:**

- Check maximum supported CUDA via `nvidia-smi` on a **GPU node** (login/build nodes often differ).
- Set `--cuda` at or below that version (`[system-requirements] cuda`).
- Pin matching builds: conda-forge `cuda-version = "12.6.*"`, or wheels from the matching PyTorch index (e.g. `https://download.pytorch.org/whl/cu126`).
- Verify with `cvenv list --env NAME cuda_runtime` and run GPU checks inside a GPU allocation.

## PyPI packages resolve from the wrong index

**Symptom:** A package installs from public PyPI instead of its pinned index, or resolution fails with `only <old version> is available`.

**Cause:** `[pypi-options.dependency-overrides]` drop per-package `index` pins, and default index priority pulls packages from the first matching mirror (such as PyTorch's index, which hosts older copies of common dependencies).

**Fix:** Configure `[pypi-options]` (or `[tool.pixi.pypi-options]` in `pyproject.toml`), rebuild, and verify the source column in `cvenv list --env NAME PKG`:

```toml
[pypi-options]
extra-index-urls = ["https://download.pytorch.org/whl/cu126"]
index-strategy = "unsafe-best-match"      # only with trusted indexes

[pypi-options.dependency-overrides]
torch = "==2.14.1+cu126"                  # local version tag pins the variant
```

## Version conflicts with upstream pins

**Symptom:** The solver rejects a required version (e.g. `requires torch<2.12`).

**Fix:** Override PyPI constraints via `[pypi-options.dependency-overrides]` and rebuild, or relax your own conda pins. Validate thoroughly before long runs since overrides bypass upstream version bounds.

## `cvenv init` adopted the wrong manifest

**Symptom:** `cvenv init .` uses an existing manifest instead of creating a new `pixi.toml`.

**Cause:** `cvenv init .` automatically adopts an existing `pixi.toml` or a `pyproject.toml` containing `[tool.pixi]` (plain `pyproject.toml` files without `[tool.pixi]` are ignored).

**Fix:** Create a dedicated `pixi.toml` and register it explicitly:

```bash
cvenv unregister NAME                     # keeps files unless --delete is passed
cvenv init NAME --manifest /path/to/project/pixi.toml
```

## "belongs to another user; only its owner can rebuild it"

**Cause:** Rebuilding rewrites shims and `squashfuse` mount points to the builder's paths, which would break the environment for everyone else.

**Fix:** Ask the owner to rebuild, or create your own copy: `cvenv init NAME --manifest /path/to/pixi.toml`.

## Build fails or is killed

| Symptom | Fix |
|---|---|
| Solver error | Inspect the end of `cvenv log --env NAME`; fix package names or relax version pins |
| Network errors | Build node lacks internet; target a partition/queue with network access (`slurm-args`, `pbs-args`) |
| Killed / OOM / slow on login node | Build on a compute node: `cvenv rebuild --env NAME --batch --wait` |
| `sbatch` / `qsub` account or queue errors | Check `cvenv config get slurm-args` (or `pbs-args`) and update with `cvenv config set ...` or `--batch-args` |
| PBS walltime or memory limit exceeded | Increase resources: `--batch-args "-l walltime=04:00:00 -l select=1:ncpus=8:mem=64gb"` |
| `invalid 'rebuild-mode' setting 'slurm'` | Update to `batch`: `cvenv config set rebuild-mode batch` |
| Manifest edit not reflected | `cvenv info` shows `stale`; run `cvenv rebuild` |
| `No space left on device` in `build-tmpdir` | Run `cvenv cache prune` (or `clean`), or point `build-tmpdir` at larger node-local scratch |
| `Disk quota exceeded` | Free space or move the environment with `cvenv move` |
| Cannot create scratch directory | Node lacks writable `/tmp`; set `build-tmpdir` to another **node-local** directory (not shared storage) |

Failed builds always leave the previous working image intact.

## Caches fill `$HOME` or fail with `Permission denied`

**Cause:** Runtime libraries (Triton, TorchInductor, Hugging Face, Numba, Matplotlib) default to writing caches under `$HOME`.

**Fix:** Redirect `XDG_CACHE_HOME`, `TRITON_CACHE_DIR`, `TORCHINDUCTOR_CACHE_DIR`, `HF_HOME`, `NUMBA_CACHE_DIR`, and `MPLCONFIGDIR` to scratch or project storage via `[tool.cvenv] env` or your job script.

## Colleagues can't run a shared env

**Symptom:** Group members hit `Permission denied`, `No such file or directory`, or mount failures via shims or `cvenv activate`.

**Cause:** Shims invoke the owner's `cvenv` binary and mount under the owner's `mount-root`; if either sits in a private `$HOME`, group members cannot enter it.

**Fix:** As owner, run `cvenv config set shared-install DIR` (group-readable) and re-run `cvenv share NAME`. If the mount point is also private, set `mount-root` to an enterable directory and run `cvenv share NAME --rebuild`. Colleagues with their own `cvenv` can also invoke `cvenv run --env PATH CMD` (which still requires access to the mount point).

## "is mounted by USER on this node"

**Cause:** Private mounts are unavailable on this node ([Backends](backends.md#mounting)), and shared FUSE mounts belong to the mounting user.

**Fix:** Use another node, wait for `mount-timeout` to expire, or ask `USER` to run `cvenv unmount --env PATH` once idle. See [Backends: Limitations](backends.md#limitations).

## "FUSE on this node can't mount over ... (a wrap-install stub)"

**Cause:** `squashfuse` was compiled against FUSE 3, but the node provides only FUSE 2's `fusermount`, which rejects non-empty mount points.

**Fix:** Install FUSE 3 (`fusermount3`) or point `cvenv config set squashfuse PATH` at a FUSE 2 build (cvenv passes `-o nonempty`). Until resolved, run `wrap-install` without `--replace`.

## Apptainer builds fail without user namespaces

**Cause:** Unprivileged user namespaces are disabled, or the cluster runs SingularityCE (`"--remote, --fakeroot, or the proot command are required"`).

**Fix:** Enable fakeroot globally (`cvenv config set build-apptainer-args --fakeroot`) or per environment (`build-apptainer-args = ["--fakeroot"]` under `[tool.cvenv]`).

## Leftover processes after Ctrl-C or a dropped session

**Cause:** Containerized child processes can outlive `cvenv run` and reparent to PID 1.

**Fix:** Locate and stop them with `ps -u $USER -o pid,ppid,etime,args | grep CMD` and `kill PID`. Run long jobs via Slurm (`scancel`) or PBS (`qdel`) rather than on login nodes.
