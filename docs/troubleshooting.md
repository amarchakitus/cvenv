# Troubleshooting

## First checks

```bash
cvenv info --env NAME                   # status, backend, staleness reasons
cvenv list --env NAME PKG               # installed version and the index/channel it came from
cvenv run --env NAME env | sort         # environment variables as seen inside the env
CVENV_DEBUG=1 cvenv run --env NAME CMD  # the exact container/mount command
cvenv log --env NAME                    # latest build log, local or batch (-f follows it); the files are
                                        # <env>/.cvenv/build.log and build-<jobid>.log (newest 5 kept)
```

Errors are often followed by a `cvenv: hint:` line with the fix. Use `cvenv --help` for a
command overview and `cvenv help COMMAND` for the full options.

## Damaged configuration, registry or environment descriptor

If cvenv reports invalid JSON or expects a JSON object, make a copy of the named file before
editing it. Repair it or restore a known good backup, then retry the command. Deleting a file
can lose settings, registrations or the identity and sharing details in `.cvenv/env.json`.
A shim can still find a shared env from its descriptor, but checking companion images needs
the personal registry to determine which envs run the tasks.

## Another process registered the env during creation

If `init`, `wrap` or `wrap-install` loses a registration race, files may remain in the directory
shown in the hint. Check `cvenv envs` and inspect the directory. Keep it if a registered env
uses it. Otherwise remove only the files created by the failed command, taking care to
preserve any existing project files.

## Where the fixes go

Fixes below edit the env's **manifest**: the file shown as `manifest` by `cvenv info --env NAME`.

| Manifest | cvenv settings | pixi settings (`dependencies`, `pypi-options`, ...) |
|---|---|---|
| `pixi.toml` | `[tool.cvenv]` | top level, e.g. `[pypi-options]` |
| `pyproject.toml` | `[tool.cvenv]` | under `tool.pixi`, e.g. `[tool.pixi.pypi-options]` |
| `<env>/cvenv.toml` (wrapped envs) | top level, no `[tool.cvenv]` header | n/a |

Changes to `[tool.cvenv]` `env`, `unset-env`, `binds`, `gpu` and `apptainer-args` apply on the next command.
Package changes, `base-image` and `post-commands` need `cvenv rebuild --env NAME`.

## Host settings leaking into the env

**Symptom:** a tool fails with a path that doesn't exist, often under `/software`, a module tree or
a conda install, e.g. `No such file or directory: '/software/.../x86_64-conda-linux-gnu-cc'`.

**Cause:** host environment variables pass through. Ones set by `module load` or a conda base env
in `~/.bashrc` (`CC`, `CXX`, `CFLAGS`, `LD_LIBRARY_PATH`, `CUDA_HOME`, `PYTHONPATH`, ...) point at
host software that the env can't use or can't see.

**Fix:** override the variable in the env's manifest (see [Where the fixes go](#where-the-fixes-go)),
e.g. in `pixi.toml`:

```toml
[tool.cvenv]
env = { CC = "gcc", CUDA_HOME = "" }
unset-env = ["LD_LIBRARY_PATH"]   # removed, not set to ""
```

No rebuild is needed. `unset-env` suits variables like `LD_LIBRARY_PATH`, where a host value
breaks the env's CUDA or other libraries. It takes out the host's value only: with Apptainer,
the entries Apptainer adds (the GPU driver libraries of `--nv`/`--rocm`) and the image's own
stay. For a single command instead: `env -u VAR cvenv run --env NAME ...`.

## A tool the env needs at runtime is missing

**Symptom:** JIT compilation, torch.compile, Triton, C/C++ extensions or build steps fail with
`cc: not found`, `git: not found`, missing `nvcc` or missing headers.

**Cause:** the image only contains what the manifest lists. The host's compilers and tools aren't
in the env (apptainer), and the host's versions may not match it anyway.

**Fix:** add the tool from conda-forge and rebuild, e.g. `gcc`, `gxx`, `make`, `git`,
`cuda-nvcc`. Point the build variable at it if the host sets one (see above).

## `ModuleNotFoundError` for a dependency of an installed package

**Cause:** an optional dependency isn't installed, e.g. one that a package extra should provide, or
an import that is only made on some code paths.

**Fix:** add the missing package directly (`cvenv add --env NAME --pypi PKG`, or the conda-forge
name), batch the additions, then `cvenv rebuild --env NAME --incremental`.

## Your own code isn't importable

**Cause:** the project's source tree isn't installed in the image.

**Fix:** set `PYTHONPATH=/path/to/project/src` in the job script, or in the manifest under
`[tool.cvenv] env`.
An editable path dependency also works, but records the path at build time: rebuild after moving
the project.

## File not found inside the env (apptainer)

**Cause:** only `$HOME`, `/tmp`, the cwd, the manifest directory and the site's bind paths are
visible.

**Fix:** `CVENV_BINDS=/data,/other cvenv run ...` for one command, or `binds = ["/data"]` under
`[tool.cvenv]` in the manifest.
squashfuse envs see all host paths.

## GPU not usable or wrong CUDA build

**Symptom:** `torch.cuda.is_available()` is `False`, `CUDA driver version is insufficient`,
`no kernel image is available`, or a build of PyTorch, JAX, etc. for the wrong CUDA.

**Cause:** the package was built for a newer CUDA than the node's driver supports, or the
CPU-only build was installed.

**Fix:**
- Check what the GPU nodes support: `nvidia-smi` on a GPU node ("CUDA Version" is the maximum).
  Login and build nodes can have different drivers, or no GPU at all.
- Create the env with `--cuda` at or below that version (`[system-requirements] cuda`).
- Pin a build for that CUDA: conda-forge `cuda-version = "12.6.*"`, or PyPI wheels from the
  matching index (e.g. `https://download.pytorch.org/whl/cu126`).
- Verify with `cvenv list --env NAME cuda_runtime`: its version is the CUDA the wheels were built for.
- Run GPU checks inside a GPU allocation.

## PyPI packages come from the wrong index or don't resolve

**Symptom:** a package installs from PyPI instead of its pinned `index`, or resolving fails with
`only <old version> is available` for a common package.

**Cause:**
- `[pypi-options.dependency-overrides]` replace the requirement without its per-package `index`.
- By default each package comes from the first index that has it. Mirrors such as the PyTorch index
  carry old copies of common packages.

**Fix:** in the manifest (`[tool.pixi.pypi-options]` in a `pyproject.toml`), then rebuild:

```toml
[pypi-options]
extra-index-urls = ["https://download.pytorch.org/whl/cu126"]
index-strategy = "unsafe-best-match"      # best version across indexes; only with trusted indexes

[pypi-options.dependency-overrides]
torch = "==2.14.1+cu126"                  # local version tag pins the variant
```

Check the source column of `cvenv list --env NAME PKG` after the rebuild.

## Version conflicts with upstream pins

**Symptom:** the solver refuses a version you need, e.g. `requires torch<2.12`.

**Fix:** force it with `[pypi-options.dependency-overrides]` in the manifest (PyPI), then
rebuild. On the conda side, relax or remove your own pins first. Overrides bypass the upstream
authors' tested range; test before long runs.

## `cvenv init` picked up the wrong manifest

**Symptom:** after `cvenv init .`, the env uses an existing manifest instead of a new
`pixi.toml`.

**Cause:** an existing `pixi.toml`, or a `pyproject.toml` with a `[tool.pixi]` table, is adopted
as the manifest. (A plain `pyproject.toml` without `[tool.pixi]` is not: cvenv creates
`pixi.toml` next to it.)

**Fix:** write a separate `pixi.toml` and register it explicitly:

```bash
cvenv unregister NAME                     # forget the env; deletes nothing without --delete
cvenv init NAME --manifest /path/to/project/pixi.toml
```

## "belongs to another user; only its owner can rebuild it"

**Cause:** only the owner of an env (of its `.cvenv/` directory) can rebuild, move, delete or
share it, even if others can write to it: a build points the env's commands at the builder's
own cvenv and, on squashfuse, mounts it under the builder's mount root, which would break it for
everyone else.

**Fix:** ask the owner, or make your own copy: `cvenv init NAME --manifest /path/to/pixi.toml`.

## Build fails or is killed

| Symptom | Fix |
|---|---|
| Solver error | read the end of the build log; fix the package name or version spec, or relax pins |
| Network errors | the build node has no internet; build on a partition or queue that has it (`slurm-args`, `pbs-args`) |
| Killed / out of memory / very slow on a login node | `cvenv rebuild --env NAME --batch --wait` |
| `sbatch failed` / account errors | `cvenv config get slurm-args`; pass `--batch-args "-A ACCT -p PART"`, or `cvenv config set slurm-args "-A ACCT -p PART"`, which checks them |
| `qsub failed` / account or queue errors | `cvenv config get pbs-args`; pass `--batch-args "-A ACCT -q QUEUE"`, or `cvenv config set pbs-args "-A ACCT -q QUEUE"`, which checks them |
| PBS build log ends with `=>> PBS: job killed: walltime ... exceeded` (or a memory limit) | ask for more: `--batch-args "-l walltime=04:00:00"`, or `-l select=1:ncpus=8:mem=64gb` |
| `invalid \`rebuild-mode\` setting 'slurm'` | the value is `batch` now: `cvenv config set rebuild-mode batch` |
| Change not picked up | `cvenv info` shows `stale`: rebuild after every manifest edit |
| `No space left on device`, or "only ... free in /tmp/cvenv-USER" | builds unpack into `build-tmpdir` (default `/tmp`), which also holds the package cache: `cvenv cache prune` (or `clean`) frees space there, or `cvenv config set build-tmpdir DIR` builds in another node-local directory |
| `Disk quota exceeded` | you are over a quota where the env lives or in `build-tmpdir`: free space there, or `cvenv move` the env to a filesystem with room |
| "can't create the scratch directory" | the node has no writable `/tmp`: `cvenv config set build-tmpdir DIR` with a node-local directory (not shared storage: squashfuse mounts keep their locks there) |

A failed build leaves the previous image in place.

## Caches fill your home directory or aren't writable

**Symptom:** file-count quota errors, or `Permission denied` under `~/.cache`, `~/.triton` and
similar.

**Cause:** tools in the env write caches (Triton, torch inductor, Hugging Face, numba, matplotlib)
to their default locations in `$HOME`.

**Fix:** point them at project or scratch space, e.g. `XDG_CACHE_HOME`, `TRITON_CACHE_DIR`,
`TORCHINDUCTOR_CACHE_DIR`, `HF_HOME`, `NUMBA_CACHE_DIR`, `MPLCONFIGDIR`, under
`[tool.cvenv] env` in the manifest or in the job script.

## Colleagues can't run a shared env

**Symptom:** for others, the shims or `cvenv activate` fail with `Permission denied` or
`No such file or directory`, or the mount fails.

**Cause:** the shims run the owner's cvenv binary and mount at the owner's `mount-root`; in a home
directory others can't enter, neither is reachable. `cvenv share` warns about this.

**Fix:** as the owner, `cvenv config set shared-install DIR` (a directory they can read) and
`cvenv share NAME` again. If the mount point is in the private directory too, also
`cvenv config set mount-root DIR` (a directory they can enter) and `cvenv rebuild --env NAME`.
Others with their own cvenv can also use `cvenv run --env PATH CMD`, which runs their binary
(but mounts at the same mount point).

## "is mounted by USER on this node"

**Cause:** private mounts don't work on this node (see [backends](backends.md#mounting)), and
shared FUSE mounts belong to the user who made them: USER has this shared squashfuse env mounted
on this node. A mount left by their killed squashfuse stays theirs until they run a cvenv
command of the env on that node, or root clears it.

**Fix:** use another node, wait until the mount is idle and goes away, or ask USER to run
`cvenv unmount --env PATH` there once nothing of theirs uses it. See
[backends](backends.md#limitations).

## "FUSE on this node can't mount over ... (a wrap-install stub)"

**Cause:** the squashfuse is built for FUSE 3, but the node only has FUSE 2's `fusermount`, which
refuses non-empty mount points.

**Fix:** install FUSE 3 (`fusermount3`) on the nodes, or use a squashfuse built for FUSE 2
(`cvenv config set squashfuse PATH`; cvenv passes it `-o nonempty`). Until then, keep the
original tree (`wrap-install` without `--replace`).

## Apptainer builds fail without user namespaces

Also on SingularityCE, which builds as a non-root user only with `--fakeroot`
("--remote, --fakeroot, or the proot command are required").

**Fix:** `cvenv config set build-apptainer-args --fakeroot`, or per env
`build-apptainer-args = ["--fakeroot"]` under `[tool.cvenv]`.

## Leftover processes after Ctrl-C or a dropped session

**Symptom:** a command keeps running (e.g. still writing output) after you stopped it.

**Cause:** the process inside the container can outlive the `cvenv run` that started it, ending up
with parent PID 1.

**Fix:** `ps -u $USER -o pid,ppid,etime,args | grep CMD`, then `kill PID`. Run long tasks
(downloads, training) as batch jobs, not on login nodes: they are often faster there, and they
stop cleanly with `scancel` (Slurm) or `qdel` (PBS).
