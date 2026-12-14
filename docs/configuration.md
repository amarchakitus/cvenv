# Configuration

## Settings

Show all settings and where each value comes from with `cvenv config` (`cvenv config --help`
describes each key). Change them with `cvenv config set KEY VALUE` (stored in
`~/.config/cvenv/config.json`). The same directory
holds `registry.json` (your envs) and `runtimes.json`, where cvenv remembers whether a
`singularity` binary is Apptainer or SingularityCE; it is safe to delete.

| Key | Meaning |
|---|---|
| `store` | Directory in which new envs are created |
| `backend` | `auto` (default), `apptainer` or `squashfuse` |
| `compression` | How new images are compressed: `auto` (default), `zstd`, `lz4` or `gzip` (see [Image compression](#image-compression)) |
| `rebuild-mode` | Where `cvenv rebuild` builds by default: `local`, or `batch` (as a batch job of the cluster's job scheduler, Slurm or PBS, found by its `sbatch` or `qsub`) |
| `slurm-args` | sbatch arguments for batch builds on Slurm, e.g. `-A myacct -p mypart` (shell words: `--comment="my build"` works). They come after cvenv's own `--cpus-per-task=8 --mem=32G --time=02:00:00`, so they can override those |
| `pbs-args` | qsub arguments for batch builds on PBS, e.g. `-A myacct -q myqueue` (shell words). They come after cvenv's own `-l select=1:ncpus=8:mem=32gb -l walltime=02:00:00`, so a later `-l select=...` or `-l walltime=...` replaces those. The job is submitted with `-V` (your environment, as Slurm does) and `-S /bin/bash`, and held until its log path is set to `build-<jobid>.log`; `--wait` asks `qstat` every 15 seconds until the job has finished, and takes the build's result from the end of that log |
| `build-tmpdir` | Node-local scratch directory for builds (default `/tmp`) |
| `pixi-cache` | Persistent package cache for builds, which you manage (default: one in `build-tmpdir`, see [Package cache](#package-cache)) |
| `cache-retention` | Days before packages no build has used leave the default package cache (default 30; 0: never) |
| `base-image` | Default base image for Apptainer builds (default: a pinned `ghcr.io/prefix-dev/pixi` image, updated with cvenv releases) |
| `build-apptainer-args` | Extra `apptainer build` arguments, as shell words (e.g. `--fakeroot` where unprivileged user namespaces are disabled) |
| `apptainer`, `squashfuse`, `pixi` | Tool paths (set by the installer) |
| `apptainer-conf` | The `apptainer.conf` to read site bind paths from (default: found next to `apptainer`, then in `/etc`) |
| `repo` | GitHub repo that `cvenv self-update` installs releases from (default `amarchakitus/cvenv`) |
| `mount-timeout` | Seconds before unused squashfuse mounts go away (default 600) |
| `mount-mode` | squashfuse mounts: `auto` (private where possible, else shared), `private`, or shared only: `systemd` (through a systemd user unit) or `direct` (see [backends](backends.md#mounting)) |
| `mount-root` | Where squashfuse images are mounted (default `<store>/.cvenv-mnt`, so it follows `store`; envs already built keep their mount points). Users you share envs with must be able to enter it |
| `shared-install` | A directory others can read, where `cvenv share` keeps a copy of cvenv for shared envs' shims (see [Sharing](#sharing)) |
| `mount-retention` | Days an old build's mount point is kept before removal (default 14) |

The scheduler arguments are kept per scheduler, so one config works on clusters with different
schedulers. Setting them (also in the installer) checks whether the scheduler would accept a build
job with them, and warns if not: Slurm with `sbatch --test-only`, which submits nothing, and PBS,
which has no dry run, with a held test job that is deleted at once. `--no-check` (installer:
`--no-batch-check`) skips that.

Every key can also be set for a single command with an environment variable:
`CVENV_` followed by the key in upper case with `-` replaced by `_` (for example `CVENV_STORE`).

## Image compression

Each time an image is mounted, commands decompress whatever they read from it for the first time:
about a gigabyte of libraries for `import torch`. zstd decompresses several times faster than gzip
(mksquashfs's default) at about the same size, so with `compression = auto` new images use zstd
wherever whatever opens them can read it, and gzip elsewhere. cvenv finds out by packing a tiny
zstd image and mounting it the way the env's images will be mounted: with your squashfuse, or
for Apptainer with the squashfuse it ships (or through the kernel, when Apptainer is installed
setuid). `cvenv config` shows what `auto` picks on the current node.

- SingularityCE always compresses with gzip and can't read zstd: its images stay gzip.
- An Apptainer `--mksquashfs-args` in `build-apptainer-args` takes precedence.
- `auto` checks the node that builds the image; a batch build also checks the node that
  submits it, and builds gzip if that one can't read zstd. On a cluster whose nodes differ more
  (an older kernel or squashfuse on some), or for images other sites with older tools must
  open, set `compression = gzip`. A squashfuse that can't read an image says so when mounting.
- `cvenv info` shows an image's compression. Images built before keep theirs until their next
  rebuild; changing `compression` doesn't make envs stale.

## Package cache

Builds keep the conda packages, repodata and PyPI downloads they fetch in a package cache, so the
next build on the same node doesn't download them again. By default it is
`<build-tmpdir>/cvenv-$USER/pixi-cache`, on node-local scratch (never your quota'd filesystem);
`pixi-cache` points builds at a cache of your own instead.

Each build marks the packages it installed as used. After `cvenv rebuild`, packages and repodata
of the default cache that no build has used for `cache-retention` days (30 by default) are
removed; a `pixi-cache` you set is only pruned when you ask.

| Command | Description |
|---|---|
| `cvenv cache dir` | Prints the cache's directory |
| `cvenv cache size` | Prints how much space it takes |
| `cvenv cache prune [--days N]` | Removes packages and repodata unused for `N` days (default `cache-retention`) |
| `cvenv cache clean` | Removes everything from the cache |

As with uv's cache, builds hold a shared lock on the cache while they use it, and `prune` and
`clean` wait (up to 5 minutes) until no build on the node does; `--force` doesn't wait, at the
risk of failing a running build. The pruning after a build skips a cache another build is using.
On a filesystem without file locks (some NFS setups, for a `pixi-cache` there) cvenv can't tell
whether a build uses the cache: nothing is pruned after builds, and `prune` and `clean` need
`--force`. With `cache-retention` 0, `prune` needs `--days`. `cvenv rebuild --no-cache` uses a
temporary cache instead and leaves this one alone.

## Per-env options

Pixi envs take options in their manifest under `[tool.cvenv]`; wrapped envs use
`<env>/cvenv.toml` with the same keys at the top level.

```toml
[tool.cvenv]
gpu = "auto"                  # auto | true | false | rocm         (apptainer)
binds = ["/data", "/in:/mnt:ro"]                                  # (apptainer)
env = { OMP_NUM_THREADS = "8" }
unset-env = ["LD_LIBRARY_PATH"] # host variables removed before every command
base-image = "docker://..."   # requires a rebuild                 (apptainer)
post-commands = ["..."]       # requires a rebuild                 (apptainer)
apptainer-args = []                                               # (apptainer)
build-apptainer-args = []     # e.g. ["--fakeroot"], for builds    (apptainer)
shim-exclude = []             # commands not to expose
shim-include = []
host-valid-paths = true
isolate-user-site = true      # PYTHONNOUSERSITE=1
```

## Environment variables

| Variable | Effect |
|---|---|
| `CVENV_GPU` | Override `gpu` for one command |
| `CVENV_BINDS` | Extra bind mounts, comma-separated (apptainer) |
| `CVENV_APPTAINER_ARGS` | Extra arguments for `apptainer` (shell words) |
| `CVENV_BUILD_APPTAINER_ARGS` | Extra arguments for `apptainer build` (the `build-apptainer-args` setting) |
| `CVENV_ALLOW_PIP` | Let `pip install` run in an env (normally refused) |
| `CVENV_NO_STALE_WARNING` | Don't warn about envs whose manifest changed since the build |
| `CVENV_NO_PROMPT` | Don't prefix the shell prompt on `cvenv activate` |
| `CVENV_DEBUG` | Print the container command or the squashfuse mount and exec |
| `CVENV_CONFIG_DIR` | Use another configuration directory |
| `NO_COLOR` | No colors in help and messages (they are only colored on a terminal anyway) |
| `CLICOLOR_FORCE` | Colors even when the output isn't a terminal (e.g. `CLICOLOR_FORCE=1 cvenv --help \| less -R`) |
| `CVENV_RELEASES_URL` | Download `cvenv self-update` releases from this URL instead of GitHub (e.g. a mirror) |

## Sharing

A step-by-step guide for lab groups is in [sharing](sharing.md); this section has the details.

`cvenv share NAME [--group GRP] [--world]` makes an env readable (and, for squashfuse, mountable)
by your group or by everyone; with `--group`, new files inherit the group. Those you share with
can read and run the env but not change it: group (and, with `--world`, other) write permission
is removed, also from files a umask of 0002 leaves group-writable. `--writable` leaves write
permissions as they are. The setting is kept in `<env>/.cvenv/env.json` and re-applied after
every rebuild, so new files get the same permissions. `cvenv share NAME --private` undoes it. A
project directory outside the env stays readable, and its write permissions are never changed;
cvenv prints the command to close it.

For others to run a shared env, they must be able to reach the env directory, the cvenv binary
its shims run (yours), and on squashfuse its mount point under your `mount-root` and the
squashfuse cvenv mounts with. `cvenv share` checks all of them first, as a member of the group
who isn't you (by each directory's group and POSIX ACL, not only its permission bits), and
changes nothing if they couldn't use the env: it lists every problem with its fix.
`cvenv share NAME --check` runs the same checks and only reports them (`ok`, `blocked`, or
`limited`). The checks only know the group you share with, not the other groups its members
are in: if those let them in after all, `--force` shares anyway.

- **Your cvenv out of their reach** (e.g. in your home): set `shared-install` to a directory they
  can read (`cvenv config set shared-install /project/lab/cvenv`). If it's unset, `cvenv share`
  sets it to `<store>/.cvenv-install` itself when they can reach the store. cvenv keeps a copy
  of itself in `DIR/<user>/` (and of the squashfuse that installation.sh installed), readable by
  everyone, points the shared envs' shims and activate script at it, and `cvenv self-update`
  updates it. Several people can use the same directory. If cvenv can't update the copy
  (permissions, quota), it warns, and the shims keep the copy they have.
- **The mount point out of their reach:** it can't move after a build (packages record its path).
  `cvenv share NAME --rebuild` rebuilds the env first, so that it is mounted under the current
  `mount-root`; if they can't reach that either, `cvenv config set mount-root DIR` (a directory
  they can enter) first.
- **The manifest out of their reach** (a project in your home): they can still run the env's
  commands, as its `[tool.cvenv]` settings are kept in `<env>/.cvenv/env.json` (updated by
  builds, `cvenv share` and your commands), but not its pixi tasks, and not rebuild it.
  `cvenv share` warns about this without stopping.
- **Members kept out by an ACL entry of their own** (`setfacl -m u:bob:-` on a directory on the
  way, or on one of the files): the kernel goes by such an entry before the group's, so those
  members can't use the env although the group can. `cvenv share` names them and gives the
  `setfacl` that lets them in, without stopping (such an entry may be deliberate). Only on
  filesystems with POSIX ACLs.

With private mounts (see [backends](backends.md#mounting)) the mount point only has to be
enterable for them; it stays writable for them only for nodes where they get shared mounts.
Read-only sharing also takes group write away from the env's `<env-id>` folder under the mount
root, so nobody else can delete or replace its mount points (the mount root itself keeps its
permissions: others may keep their mount points there too).

Only the env's owner can rebuild, move, delete or share it, even if others can write to it: a
build points the env's commands at the builder's own cvenv and, on squashfuse, mounts it under
the builder's mount root. Others can use it (`cvenv register PATH`, `--env PATH`, the shims) and
plain `cvenv unregister` it.

## Updating cvenv

`cvenv self-update` checks the downloaded binary against the release's SHA256 checksum. With
`--verify-attestation` it also verifies the signed build provenance (`gh attestation verify`)
before running or installing it; this needs the GitHub CLI, logged in (`gh auth login`).
