# Backends

cvenv stores each env as one image file and supports two ways of building and running it.

|   | apptainer | squashfuse |
|---|---|---|
| Image | `.cvenv/image.sif` | `.cvenv/image-<build>.sqfs` |
| Requires | Apptainer (or Singularity) | FUSE and squashfuse; no root, no user namespaces |
| Commands run | in a container (OS from the base image) | on the host (host OS, all host paths) |
| Host commands (`sbatch`, `module`, …) | not available | available |
| Start-up cost | about 0.5 s per command | about 20 ms once mounted; mounting takes under 1 s |
| GPUs | `--nv` / `--rocm` added automatically | host drivers used directly |
| `cvenv wrap` (existing containers) | supported | not supported |

`backend = auto` (the default) uses Apptainer when it is installed and squashfuse otherwise.
Choose explicitly per build with `cvenv rebuild --backend apptainer|squashfuse`, or set a default
with `cvenv config set backend ...`. An env keeps its backend on later rebuilds unless told
otherwise.

## Apptainer

Commands run inside the container with your environment variables, working directory and GPUs
passed through. Visible paths are `$HOME`, `/tmp`, the current directory and the site's default
bind paths (for example `/project` and `/scratch`). Add more with `CVENV_BINDS=/a,/b` or
`binds = [...]` under `[tool.cvenv]`.

SingularityCE works the same way, but builds as a non-root user only with `--fakeroot`
(`cvenv config set build-apptainer-args --fakeroot`), which needs a subordinate ID range for
the user (`/etc/subuid`).

## squashfuse

### Building

pixi installs the env through its future mount point, which during the build is a symlink to
node-local scratch. Every path recorded in the env points at the mount point, while the files
themselves land in scratch; the tree is then squashed into a single image file. The env's files
never touch the shared filesystem.

### Mounting

The shims and `cvenv run` mount the image on demand, once per node and user.

**Private mounts** (`mount-mode = auto`, the default, where the node allows them): each user's
images are mounted in a private namespace of theirs on the node, which all their cvenv commands
there join. Nobody else sees those mounts, so several users can use the same shared env on one
node at once, and the mount point only has to be enterable for them. All of a user's processes
on the node share one mount of each image (the tasks of a multi-rank job read the same cached
libraries). Mounts made on the node later (automounted directories, ...) still appear in the
namespace. A small `cvenv __mount-ns` process holds the namespace: it unmounts an image once no
process there has used it for `mount-timeout` seconds (default 600; 0: never), and quits once
nothing uses the namespace. When your systemd user instance runs on the node (in the same mount
namespace as the job: not where Slurm gives each job its own `/tmp`) it is started through
`systemd-run --user`, so it outlives the batch job that started it; otherwise each PBS job or
Slurm job step gets its own. cvenv commands run in another user namespace (a container's, a sandbox's)
get one of their own, started from inside it.

Private mounts need unprivileged user namespaces and a squashfuse built for FUSE 3. Where they
don't work, cvenv uses shared mounts instead (`CVENV_DEBUG=1` says why). Inside a private
namespace:

- On clusters that hide other users' processes (`/proc` mounted with `hidepid`), commands only
  see the processes in their own namespace: `ps` or `top` in `cvenv shell` don't show the rest
  of your processes on the node.
- Programs that need root privileges (`sudo`, setuid programs) don't work, and files of other
  users show as owned by `nobody`. Your own files and group permissions work as usual, but a
  file can only be given your primary group there: `chgrp` (or `rsync -a`, `cp -p`) to another
  group fails, and every other group shows as `nogroup`. Run those outside cvenv commands, and
  `cvenv share` too: it refuses to run inside one (or in any user namespace that doesn't map
  all your groups), and a rebuild run inside one doesn't re-apply the env's sharing (it says
  so).
- A path into the mount point works only for processes started by a cvenv command (and their
  children): use the shim (`<env>/.cvenv/bin/python`) in a Jupyter kernel spec or a job script.

Set `mount-mode = systemd` or `direct` to use shared mounts only. `cvenv unmount --env NAME`
releases an env's image on this node, private or shared, if nothing uses it (`--lazy`: even if
something does; programs using it keep the files they have open, but can't open others there).

**Shared mounts** are visible to every process on the node, but belong to the user who made
them. A mount that has been unused for `mount-timeout` seconds unmounts itself; it never does so
while files are open. Stale mounts, such as those left by killed jobs, are detected and cleaned
up automatically. Under Slurm or PBS, all of a job's processes are killed when it ends, which would
break other jobs on the same node that share the mount. When your systemd user instance runs on
the node, cvenv therefore mounts through `systemd-run --user`, so the mount outlives the job;
`mount-mode = direct` mounts from the job itself instead. wrap-install envs always use shared
mounts: their image is mounted over the original tree, which programs outside cvenv may read.

### Rebuilds and running jobs

A rebuild writes a new image with a new mount point and deletes the old image file at once.
Commands already running from the old image keep working (squashfuse keeps the file open), and
every command started after the rebuild uses the new image. A program that runs something by
its full path in the old mount point (instead of through a shim) fails once that mount is gone.

### Mount points

Mount points live under `mount-root` (default `<store>/.cvenv-mnt/<env-id>/<build>/`), outside
the env directory. As a result:

- `cvenv move` never touches a mounted directory, and moved envs keep working without a rebuild
  (except pixi tasks: `cvenv move` rebuilds an env that has them).
- After a rebuild or `cvenv unregister --delete`, the old mount point is kept for
  `mount-retention` days (default 14), because jobs on other nodes may still use it. It is then
  removed if it is empty and not mounted on the node doing the cleanup.

Removing or renaming a directory that is mounted on another node leaves a dead mount entry on that
node that only root can clear, so never delete anything under the mount root by hand.

### Limitations

- With shared mounts (private ones unavailable), FUSE mounts belong to the user who made them:
  two users can't use the same shared env on one node at the same time (the second gets
  "mounted by another user"). A mount left by a killed squashfuse stays its owner's until they
  use the env on that node again, or root clears it.
- A replaced wrap-install tree is mounted over its stub, a non-empty directory. That needs FUSE 3
  (`fusermount3`), or a squashfuse built for FUSE 2 (cvenv passes `-o nonempty`). Otherwise
  `wrap-install --replace` refuses and restores the original tree.
- squashfuse without `-o timeout=` (older versions) never unmounts idle images; `cvenv info`
  shows this.
- `sys.executable` and other recorded paths point into the mount point, which exists only on
  nodes where the env is mounted. To start a process on another node, use the shim
  (`<env>/.cvenv/bin/python`), which mounts the image first.
- Don't copy env directories by hand (`cp -r`): the copy shares the original's mount area. Use
  `cvenv init NAME --manifest /path/to/pixi.toml` instead.
