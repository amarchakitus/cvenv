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
| `rebuild-mode` | Where `cvenv rebuild` builds by default: `local` or `slurm` |
| `slurm-args` | sbatch arguments for Slurm builds, e.g. `-A myacct -p mypart` (shell words: `--comment="my build"` works) |
| `build-tmpdir` | Node-local scratch directory for builds (default `/tmp`) |
| `pixi-cache` | Persistent package cache for builds |
| `base-image` | Default base image for Apptainer builds (default: a pinned `ghcr.io/prefix-dev/pixi` image, updated with cvenv releases) |
| `build-apptainer-args` | Extra `apptainer build` arguments, as shell words (e.g. `--fakeroot` where unprivileged user namespaces are disabled) |
| `apptainer`, `squashfuse`, `pixi` | Tool paths (set by the installer) |
| `apptainer-conf` | The `apptainer.conf` to read site bind paths from (default: found next to `apptainer`, then in `/etc`) |
| `repo` | GitHub repo that `cvenv self-update` installs releases from (default `amarchakitus/cvenv`) |
| `mount-timeout` | Seconds before an unused squashfuse mount is unmounted (default 600) |
| `mount-mode` | squashfuse mounts: `auto` (systemd user unit when available), `systemd` or `direct` |
| `mount-root` | Where squashfuse images are mounted (default `<store>/.cvenv-mnt`, so it follows `store`; envs already built keep their mount points). Users you share envs with must be able to enter it |
| `shared-install` | A directory others can read, where `cvenv share` keeps a copy of cvenv for shared envs' shims (see [Sharing](#sharing)) |
| `mount-retention` | Days an old build's mount point is kept before removal (default 14) |

Every key can also be set for a single command with an environment variable:
`CVENV_` followed by the key in upper case with `-` replaced by `_` (for example `CVENV_STORE`).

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

`cvenv share NAME [--group GRP] [--world]` makes an env readable (and, for squashfuse, mountable)
by your group or by everyone; with `--group`, new files inherit the group. Those you share with
can read and run the env but not change it: group (and, with `--world`, other) write permission
is removed, also from files a umask of 0002 leaves group-writable. `--writable` leaves write
permissions as they are. The setting is kept in `<env>/.cvenv/env.json` and re-applied after
every rebuild, so new files get the same permissions. `cvenv share NAME --private` undoes it. A
project directory outside the env stays readable, and its write permissions are never changed;
cvenv prints the command to close it.

For others to run a shared env, they must be able to reach three things: the env directory, the
cvenv binary its shims run (yours) and, on squashfuse, its mount point under your `mount-root`
(and the squashfuse cvenv mounts with). If your cvenv sits in a home directory others can't
enter, set `shared-install` to a directory they can read (`cvenv config set shared-install
/project/lab/cvenv`): `cvenv share` then keeps a copy of cvenv in `DIR/<user>/` (and of the
squashfuse that installation.sh installed), readable by everyone, points the shared envs' shims
and activate script at it, and `cvenv self-update` updates it. Several people can use the same
directory. If cvenv can't update the copy (permissions, quota), it warns, and the shims keep the
copy they have; with no copy yet, they run your own cvenv. The mount point can't move after a build (packages record its
path): with `mount-root` in such a home, set it to a directory others can enter and rebuild.
`cvenv share` warns about anything they can't reach.

Only the env's owner can rebuild, move, delete or share it, even if others can write to it: a
build points the env's commands at the builder's own cvenv and, on squashfuse, mounts it under
the builder's mount root. Others can use it (`cvenv register PATH`, `--env PATH`, the shims) and
plain `cvenv unregister` it.

## Updating cvenv

`cvenv self-update` checks the downloaded binary against the release's SHA256 checksum. With
`--verify-attestation` it also verifies the signed build provenance (`gh attestation verify`)
before running or installing it; this needs the GitHub CLI, logged in (`gh auth login`).
