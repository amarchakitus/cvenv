---
title: "Backends: Apptainer, SingularityCE, and squashfuse"
description: How cvenv builds and mounts single-file environments using Apptainer, SingularityCE, or rootless FUSE SquashFS (squashfuse) with private mount namespaces.
---

# Backends

`cvenv` compiles each environment into a single image file using one of two execution backends:

| | `apptainer` | `squashfuse` |
|---|---|---|
| Image file | `.cvenv/image.sif` | `.cvenv/image-<build>.sqfs` |
| Requirements | Apptainer or SingularityCE | FUSE + `squashfuse` (no root or user namespaces required) |
| Execution model | Containerized (OS from base image) | Native on host (host OS and all host paths) |
| Host tools (`sbatch`, `module`, …) | Unavailable inside container | Available |
| Startup latency | ~0.5 s per command | ~20 ms once mounted (< 1 s initial mount) |
| GPUs | Automatic `--nv` / `--rocm` | Host drivers used directly |
| `cvenv wrap` (OCI / `.sif`) | Supported | Not supported |

By default (`backend = auto`), `cvenv` selects Apptainer when installed and `squashfuse` otherwise. Override per build with `cvenv rebuild --backend apptainer|squashfuse` or globally with `cvenv config set backend ...`. Environments retain their backend across subsequent rebuilds unless overridden.

## Apptainer

Commands run inside the container with host environment variables, working directory, and GPUs passed through. Visible host paths include `$HOME`, `/tmp`, the current working directory, the manifest directory, and site defaults from `apptainer.conf` (e.g. `/project`, `/scratch`). Expose additional paths via `CVENV_BINDS=/a,/b` or `[tool.cvenv] binds = [...]`.

SingularityCE uses the same code path, but unprivileged builds require `--fakeroot` (`cvenv config set build-apptainer-args --fakeroot`) and a configured `/etc/subuid` range.

## squashfuse

### Building

During a build, `pixi` installs packages through the environment's future mount path, temporarily symlinked to node-local scratch (`build-tmpdir`). Embedded package prefixes therefore reference the final mount point, while the files are written only to local scratch and squashed into a single image—never touching the shared filesystem.

### Mounting

Shims and `cvenv run` mount images on demand, once per user and node.

**Private mounts (`mount-mode = auto`, default where supported)**

Each user's images are mounted inside a private user/mount namespace on the node, shared across all of that user's `cvenv` commands (so multi-rank jobs read one cached mount). Other users cannot see these mounts, allowing multiple users to run the same shared environment concurrently on one node while requiring only traverse (`+x`) access to the mount point. Later host mounts (e.g. automounts) remain visible.

A lightweight `cvenv __mount-ns` holder manages the namespace, unmounts images idle for `mount-timeout` seconds (default `600`; `0` disables), and exits when unused. Where a user `systemd` instance runs in the same mount namespace, the holder launches via `systemd-run --user` to outlive individual jobs; otherwise each Slurm job step, PBS job, or nested container gets its own holder.

Private mounts require unprivileged user namespaces and FUSE 3 `squashfuse`; otherwise `cvenv` falls back to shared mounts (`CVENV_DEBUG=1` explains why). Inside a private namespace:

- On nodes mounting `/proc` with `hidepid`, `ps`/`top` only display processes inside the namespace.
- Setuid tools (`sudo`) do not work; files owned by other users appear as `nobody`, and non-primary groups appear as `nogroup`. Operations that change group ownership (`chgrp`, `rsync -a`, `cp -p`) or `cvenv share` must run outside a `cvenv` command (rebuilds inside a private namespace skip re-applying sharing and warn).
- Direct paths into the mount point are valid only within processes launched by `cvenv`. Always reference shims (`<env>/.cvenv/bin/python`) in job scripts and Jupyter kernel specs.

Use `mount-mode = systemd` or `direct` to force shared mounts. Run `cvenv unmount --env NAME` to release an unused mount (`--lazy` detaches even while open; running processes keep open descriptors but cannot open new files).

**Shared mounts**

Visible to all processes on the node, but owned by the mounting user. Idle mounts expire after `mount-timeout` seconds (never while files are open), and stale mounts from killed jobs are cleaned up automatically. Where a user `systemd` instance is available, `cvenv` mounts via `systemd-run --user` so mounts survive Slurm/PBS job teardown; `mount-mode = direct` mounts inside the job instead. `wrap-install` environments always use shared mounts so external tools reading the original path can access them.

### Rebuilds and running jobs

Rebuilds create a new image with a new mount point and immediately remove the old image file. Running processes keep executing against the open file descriptor held by `squashfuse`, while new commands use the updated image. Processes that launch subcommands via raw mount-point paths (rather than shims) will fail once the old mount expires.

### Mount points

Mount points reside outside the environment directory under `mount-root` (default `<store>/.cvenv-mnt/<env-id>/<build>/`):

- `cvenv move` never disturbs active mounts, and moved environments continue working without rebuilding (except environments with pixi tasks, which `cvenv move` rebuilds automatically).
- Retired mount directories from rebuilds or `cvenv unregister --delete` are retained for `mount-retention` days (default `14`) to protect jobs on other nodes, then pruned once empty and unmounted.

Never delete or rename directories under `mount-root` manually—removing a path mounted on another node leaves a stale mount only root can clear.

### Limitations

- **Single-owner shared mounts:** When private mounts are unavailable, FUSE mounts belong exclusively to the mounting user; a second user on the same node receives `"mounted by another user"` until the mount expires, the owner runs `cvenv unmount`, or root clears a dead mount.
- **Replaced `wrap-install` stubs:** Mounting over a non-empty stub requires FUSE 3 (`fusermount3`) or FUSE 2 `squashfuse` (`-o nonempty`); otherwise `wrap-install --replace` aborts and restores the original tree.
- **Older `squashfuse`:** Builds lacking `-o timeout=` never auto-unmount idle images (reported by `cvenv info`).
- **Node-local mount paths:** `sys.executable` resolves inside the mount point, which only exists on nodes that mounted it. Use the shim (`<env>/.cvenv/bin/python`) when spawning processes across nodes.
- **No manual `cp -r`:** Copying an environment directory duplicates its mount identity. Recreate from the manifest with `cvenv init NAME --manifest /path/to/pixi.toml`.
