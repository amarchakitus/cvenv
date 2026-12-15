# Changelog

All notable changes to cvenv are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- A comparison with other approaches, such as conda-pack and plain Apptainer images:
  [docs/comparison.md](docs/comparison.md).
- A documentation website: https://amarchakitus.github.io/cvenv/, with a command-line reference
  generated from cvenv's own help.

### Changed

- `cvenv help` describes the `-n, --env` option of every command.

## [0.11.2] - 2026-12-14

### Added

- `cvenv log [-f]` shows (or follows) an env's latest build log, local or batch; for a queued
  batch build, `-f` waits for it to start.
- `cvenv rebuild --cancel` cancels the env's queued or running batch build (`scancel` or `qdel`).
- A guide to sharing envs within a lab group, with common issues: [docs/sharing.md](docs/sharing.md).

### Changed

- Batch builds keep an env's newest 5 build logs and remove older ones, which would otherwise
  pile up (one file per build).

## [0.11.1] - 2026-12-14

### Added

- `cvenv self-update` and the installer list the breaking changes since the version you had (the
  changelog entries marked `Breaking:`), with a link to the changelog. Updates from 0.11.0 or
  earlier show them only through the installer.

## [0.11.0] - 2026-12-14

### Added

- Batch builds work on PBS clusters as well as Slurm: `cvenv rebuild --batch` (`--batch-args`,
  `--wait`) submits the build to whichever job scheduler the cluster has, with a `pbs-args`
  setting next to `slurm-args` and the job's log in `<env>/.cvenv/build-<jobid>.log`. In PBS
  jobs, cvenv builds locally and keeps mounts alive past the job as it does under Slurm.
- `cvenv config set slurm-args` / `pbs-args` and the installer check the scheduler arguments, with
  cvenv's default resource request, and warn if a build job would be rejected (Slurm:
  `sbatch --test-only`; PBS: a held test job, deleted at once); the installer asks again when
  they are rejected. `--no-check` (installer: `--no-batch-check`) skips the check.
- With a job scheduler, the installer asks whether builds run as batch jobs by default.

### Changed

- Breaking: `cvenv rebuild --slurm` and `--slurm-args` are now `--batch` and `--batch-args`,
  `rebuild-mode = slurm` is now `rebuild-mode = batch` (the old value fails with a hint, and
  re-running the installer converts it), and the installer's `--slurm-args` is now
  `--batch-args`.

### Fixed

- A Slurm build of an env whose backend differs from the `backend` setting checked which image
  compression the submitting node can read for the env's old backend instead of the one the job
  builds with.

## [0.10.0] - 2026-12-12

### Added

- `cvenv unmount [--env NAME] [--lazy]` (alias `umount`) releases an env's squashfuse images on
  this node, private or shared, if nothing uses them.
- `cvenv share NAME --check` reports whether those an env is shared with could use it (also
  members of the group a POSIX ACL entry of their own keeps out), `cvenv share NAME --rebuild`
  moves an env whose mount point they can't reach under the current `mount-root` first, and
  `--force` shares despite the problems found.
- `compression` setting (`auto`, `zstd`, `lz4`, `gzip`) for new images; `cvenv info` shows an
  image's compression.

### Changed

- `cvenv --help` now lists command summaries from the individual help pages, including the
  `self update` alias and companion images handled by `unmount`.
- Commands that update `config.json`, `registry.json` or `env.json` now stop on damaged files
  and suggest how to recover them. Companion lookup also reports registry errors.
- If another process registers an env during `init`, `wrap` or `wrap-install`, the error now
  identifies the directory where files were left.
- "is mounted by another user on this node" names the user.
- `cvenv share` releases an idle shared mount of yours before changing its mount point (it used
  to warn and leave it closed to others).
- `cvenv share` checks that those it shares with can reach everything an env needs before
  changing anything, and stops with each problem's fix instead of warning afterwards; where they
  can't run your cvenv and `shared-install` is unset, it sets it to `<store>/.cvenv-install`.
- Envs shared from a directory others can't read keep their `[tool.cvenv]` settings for them
  (`unset-env`, `env`, ...), which they used to lose.
- Read-only sharing takes group write away from the env's `<env-id>` folder under the mount
  root, and re-sharing no longer changes the group of files already in it (slow on Lustre).
- squashfuse images are mounted privately for each user where the node allows unprivileged user
  namespaces, so several users can use a shared env on one node at once; all of a user's
  processes on the node still share one mount (`mount-mode = systemd` or `direct`: shared mounts
  as before). No rebuild needed.
- New images are compressed with zstd wherever they can be read (else gzip, as before), so the
  first command after a mount loads big packages faster (`import torch`: 8.9 s to 5.4 s).

## [0.9.4] - 2026-12-10

### Added

- `cvenv cache dir|size|prune|clean` shows, prunes or empties the package cache of builds; like
  uv's cache, `prune` and `clean` wait for builds using it to finish (`--force` doesn't).
- After `cvenv rebuild`, the default package cache drops packages no build has used for
  `cache-retention` days (default 30).
- `cvenv rebuild --companions` also rebuilds the images of the other pixi environments the env's
  tasks use, even if they are up to date.
- A build warns when the scratch directory (`build-tmpdir`) has less than 5 GB free, and a build
  that runs out of disk space or quota, or a scratch directory that can't be created, says where
  to look.

### Changed

- `cvenv rebuild --no-cache` implies `--companions`, so it takes longer for envs whose tasks use
  other pixi environments.

## [0.9.3] - 2026-12-10

### Changed

- An env (or the image of a pixi environment its tasks use) is no longer stale, and `cvenv rebuild`
  no longer rebuilds it, when only other pixi environments' dependencies changed (for images
  built from this release on).

## [0.9.2] - 2026-12-10

### Changed

- `cvenv config` prints an aligned, colored table that shows the tool paths it finds, what `auto`
  means on the current node, and paths in your home as `~`.

## [0.9.1] - 2026-12-10

### Fixed

- Shims no longer treat a trailing-dot command named `pip3.` as `pip`.
- Help text styling no longer panics on words ending in multi-byte UTF-8 characters.

## [0.9.0] - 2026-12-10

### Added

- `unset-env = ["LD_LIBRARY_PATH"]` under `[tool.cvenv]` removes host variables before every
  command and shim call of an env, so job scripts no longer need `unset LD_LIBRARY_PATH`. No
  rebuild needed.
- `shared-install` setting: `cvenv share` keeps a copy of cvenv (and of installation.sh's
  squashfuse) in `DIR/<user>/`, a directory others can read, and points shared envs' shims at
  it, so colleagues can run envs shared from a private home; `cvenv self-update` keeps it
  current. `cvenv share` also warns when they can't run squashfuse or reach the mount root.

### Changed

- `cvenv share` shares envs read-only: those you share with can read and run the env but not
  change it, even when your umask leaves new files group-writable, and this is re-applied after
  every rebuild. `--writable` keeps the old behavior. Envs shared before keep theirs until you
  run `cvenv share` again.

### Fixed

- `cvenv move` to another filesystem failed where ACLs aren't supported (some Lustre mounts):
  the copy no longer preserves ACLs, and a shared env's sharing is re-applied after the move.
  A mount inside the env directory now stops the move, before anything is deleted.
- A moved or copied env warned "env was moved since it was built" on every command, even
  without pixi tasks or editable/path dependencies, the only things a move breaks. It now
  warns only when it has them.
- `cvenv config --help` didn't list the actions (`list`, `get`, `set`, `unset`) or the keys;
  it now shows both, with examples.
- Changing `store` silently moved the squashfuse mount root (`<store>/.cvenv-mnt` unless
  `mount-root` is set); `cvenv config set store` now says so.

## [0.8.1] - 2026-12-09

### Fixed

- 0.8.0 was tagged but never published as a release (a CI change skipped the release job on
  tags). 0.8.1 is 0.8.0 with that fixed: install or `cvenv self-update` to 0.8.1.

## [0.8.0] - 2026-12-09 [NOT RELEASED]

### Changed

- `cvenv --help` is laid out like uv's: the commands grouped with one line each, then the
  options, backends and variables; `cvenv help COMMAND` shows the details. On a terminal, help
  and messages are colored as in uv (headers, commands, flags, placeholders and `code` in
  messages stand out); `NO_COLOR` turns that off.
- Inside an env's directory (such as a project made with `cvenv init .`), commands use that env
  even when another one is active, and say so; `--env NAME` still picks any env. `cvenv add` and
  `cvenv remove` name the env and manifest they changed.

### Fixed

- `cvenv add --pypi --help` (help after another option) needed an env. Errors for an unknown
  or unbuilt env give the fix as a hint, with `cvenv init NAME` when no env exists yet.
- `cvenv activate NAME` without `eval` in a batch script printed shell code into the job log and
  reported success, activating nothing; it is refused there as in a terminal, with the `eval`
  form. `cvenv deactivate` says how to set up the shell hook.
- `cvenv init` always suggested `cvenv add python numpy`, also after packages were given or a
  manifest adopted. Its next steps now fit the env, use `eval "$(cvenv activate NAME)"` where
  the shell hook isn't set up, and go to stderr (as do those of `cvenv wrap`).
- installation.sh added the shell setup to ~/.bashrc for tcsh, csh or fish users, whose shell
  never reads it; it now leaves the rc alone and shows how to put cvenv on PATH, and
  `cvenv shell-init fish` is refused instead of printing bash code.
- Without Apptainer, where squashfuse can't be fetched (anything but Debian/Ubuntu), the
  installer and the "no backend" errors now point to `pixi global install squashfuse` or
  `module load apptainer`, instead of to the installer.
- `cvenv config get KEY` printed an empty line for an unset key; in a terminal it shows the
  default (scripts still get an empty line), and `cvenv config` lists the defaults.

## [0.7.0] - 2026-12-09

### Added

- `cvenv run "a && b"`: a single quoted command line runs in pixi's task shell, as with
  `pixi run` (pixi envs; `cvenv exec` still runs its arguments as they are).
- pixi tasks across pixi environments: a task may depend on a task of another environment
  (`depends-on = [{ task = "x", environment = "other" }]`), and `cvenv run TASK` runs a task
  of another environment in its `default-environment`. An image holds one pixi environment,
  so `cvenv rebuild` also builds an image for each other environment the tasks use, in
  `<env>/.cvenv/companions/` (and removes it once no task does); they move, share and delete
  with the env, and `cvenv info` lists them. A separately registered env for that manifest
  and environment is used instead.

### Changed

- `cvenv move` rebuilds an env that has pixi tasks (as `cvenv rebuild` would, so in a Slurm
  job under `rebuild-mode = slurm`): pixi finds an installed env by its manifest's path, so
  after a move no task could run. `cvenv run TASK` on an env moved without a rebuild says so
  instead of failing in pixi ("failed to create the .pixi directory").

### Fixed

- `cvenv run NAME` treated tasks of `[target.*]` tables for other platforms (e.g. an
  `osx-arm64`-only task on Linux) as tasks; only the targets that apply here count now.
- pixi tasks with dependencies, `inputs` or `outputs` ran, then failed ("Function not
  implemented" or "Read-only file system"): pixi writes its task cache next to the env, in the
  read-only image. Images now leave room for it, and `cvenv run` gives pixi the project's
  `.pixi/task-cache-v0` (or, if that isn't writable, node-local scratch). Such tasks need a
  rebuild of images built by earlier versions; `cvenv run` says so.

## [0.6.3] - 2026-12-07

### Fixed

- squashfuse mounts failed with "fusermount3: mount failed: Permission denied" when the mount
  root is on NFS with root squashing: 0.6.2 made private mount points 0700, and fusermount3
  mounts as root, which NFS treats as another user. Private mount points are 0711 now (also
  after `cvenv share --private`), and a mount point that is not enterable (and its parent
  `<mount-root>/<env-id>`, which unmounting needs) is fixed before mounting, so envs built by
  0.6.2 work without a rebuild. The mount root itself is not changed.

## [0.6.2] - 2026-12-04

### Fixed

- SingularityCE builds failed (`%setup` used a variable SingularityCE doesn't set, and an
  env reached through a symlink couldn't be bound); CI now tests SingularityCE too.
- Apptainer builds cached base images in `$HOME/.apptainer/cache`; the cache is on node-local
  scratch now, and only the runtime's own variable prefix is set.
- `cvenv move PATH` and `cvenv unregister PATH --delete` left the registry inconsistent when
  given a path instead of a name.
- A symlinked `$HOME` or store made envs look "moved" and blocked `--incremental`.
- Users who registered a shared env could rebuild, move or delete it, or rewrite its shims on
  `activate`; only the owner can now. Files shown as owned by `nobody` (NFSv4) count as owned
  if writable.
- `cvenv share --private` skipped mounted squashfuse mount points, and the next rebuild
  reopened them; new mount points are private unless shared. Envs shared by cvenv <= 0.5.x
  (no recorded sharing) stay shared, with a warning to record it with `cvenv share`.
- `cvenv move` and `cvenv unregister --delete` of an env registered through a link to its
  directory moved or deleted only the link.
- `detached-environments` in `~/.pixi/config.toml` broke pixi tasks in Apptainer envs; a
  project's own `.pixi/config.toml` setting it is refused at build time.
- Rebuilds could break commands running at the same time (shims recreated, `image.json`
  overwritten from a stale read).
- `systemd-run --user` failed in Slurm jobs with a login node's `DBUS_SESSION_BUS_ADDRESS`.
- `cvenv wrap` and `--base-image` with relative paths broke `cvenv rebuild` from elsewhere;
  `wrap-install --replace` ignored conflicting flags; nested `--bin-dir` broke the stub.
- After `cvenv move`, the shell hook could switch an active shared env to an own env of the
  same name.
- `cvenv init .` adopted a plain `pyproject.toml` (without `[tool.pixi]`), and `init
  --manifest DIR` with one said no manifest was found; requirements files with `--hash VALUE`
  or `-rFILE`, and `--python "~=3.12"`, were misread.
- `cvenv run NAME` treated tasks of other pixi environments as tasks; `cvenv task add NAME CMD`
  showed pixi's help when CMD had a `-h` option.
- The `pip install` guard suggested option values (`--no-binary :all:`) as packages.
- `cvenv run --help` (and exec, shell, list, task) needed an env; `cvenv help COMMAND` showed
  the general help.
- `cvenv config set` accepted values cvenv then misread; `self-update --version` accepted
  non-versions.
- `installation.sh` added backslashes to `slurm-args` on each run, and downloaded every
  alternative of an OR-dependency of squashfuse.

### Added

- A failed build that needs `--fakeroot` (SingularityCE, or no user namespaces) says how to
  set it.
- `cvenv info --json` has `building` and `job`; `cvenv info` shows a running or queued build.

## [0.6.1] - 2026-12-03

### Added

- `cvenv envs --json` and `cvenv info --json` print machine-readable output (stable field
  names, sizes in bytes) for scripts.

### Changed

- Error messages are shorter: what went wrong on the `error:` line, the fix on a separate
  `hint:` line.

## [0.6.0] - 2026-12-03

### Added

- `cvenv share NAME --private` undoes `cvenv share`. Sharing is now recorded in the env and
  re-applied after every rebuild, so a rebuilt env (also under `umask 0077`) stays usable for the
  group. With `--group`, directories get the setgid bit, so new files keep the group.
- `build-apptainer-args` (setting, `CVENV_BUILD_APPTAINER_ARGS`) and `[tool.cvenv]
  build-apptainer-args` pass flags such as `--fakeroot` to `apptainer build`, for clusters
  without unprivileged user namespaces.
- `cvenv self-update --verify-attestation` checks the release's signed build provenance with
  `gh attestation verify` before the new binary runs.
- `cvenv wrap-install NAME DIR --replace` works after a first `wrap-install` without
  `--replace`, as its advice says. It refuses when the tree changed since it was squashed. On
  squashfuse the image is tried at the original path right after replacing, and the original
  tree is restored if that fails.
- CI runs the end-to-end tests with Apptainer on aarch64 too.

### Changed

- Apptainer builds start from a pinned base image (`ghcr.io/prefix-dev/pixi:0.84.2-noble`)
  instead of the tag of the host's pixi version, so upgrading pixi no longer breaks builds or
  forces full rebuilds. The `base-image` setting still overrides it. **The next `--incremental`
  build of each Apptainer env is a full build** (the base image and, now also, the pixi
  workspace name are part of what decides whether an incremental build is possible).
- `slurm-args`, `--slurm-args` and `CVENV_APPTAINER_ARGS` are split like shell words, so quoted
  values (`--comment="my build"`) work.
- `PIP_USER=0` is always set for env commands (unless `CVENV_ALLOW_PIP` is set); a host
  `PIP_USER=1` let `python -m pip install` write to `~/.local`.

### Fixed

- Rebuilding a squashfuse env with `--backend apptainer` deleted the image it had just built.
- A squashfuse build or cleanup on one node could remove the build link of a build running on
  another node.
- `cvenv rebuild` of a wrap-install env whose tree was moved away (leaving an empty directory)
  replaced its image with an empty one. It now refuses, as it does for replaced trees, also
  while the image is mounted there.
- Apptainer builds failed for projects with a space in their path.
- The Apptainer env script no longer overwrites the image's `PATH` (e.g. `/usr/local/cuda/bin`
  of CUDA base images) and keeps multi-line variables from activation scripts intact. A renamed
  pixi workspace no longer leaves an incremental image wired to the old environment.
- `cvenv run TASK` on Apptainer tried to install into the read-only image (and needed network)
  when the env was out of date.
- `cvenv activate --help` (with the shell integration) executed the help text.
- `cvenv wrap` with several `--bin-dir` found no executables.
- `cvenv share` of squashfuse envs: `--group` didn't apply to the mount point, which also lacked
  read and enter permission under a strict umask.
- `cvenv share` failed for Apptainer envs (`chgrp`/`chmod` followed the links in
  `.cvenv/inner-bin`, which point into the image) and changed the group and mode of the cvenv
  binary through the shims.
- With the image mounted, cvenv didn't see that a wrap-install tree had been replaced: `move`
  left the stub pointing to the old location, `rebuild` re-squashed the image, and `share` and
  `wrap-install` treated the stub as the original. `cvenv move` now releases the mount first and
  refuses while it is in use.
- Finished, failed or cancelled Slurm builds kept the env shown as "building" and blocked a new
  `rebuild --slurm`; a temporary `squeue` failure no longer lets a second build start.
  `rebuild --slurm` works for envs with spaces in their path.
- SingularityCE didn't get the env's command directories on `PATH`.
- `cvenv shell` of an Apptainer wrap-install conda env skipped its `activate.d` scripts, and
  `cvenv shell ARGS` failed on Apptainer.
- Running a command of another env while one is active could fall through to the active env's
  commands.
- Nested cvenv commands (a script in `cvenv shell` calling shims that call shims) failed with
  "keeps resolving back to a cvenv shim".
- A squashfuse installed under `/usr/local` (e.g. `--prefix /usr/local/cvenv`) couldn't load its
  bundled libraries.
- Two users mounting the same shared squashfuse env on one node at once could stack their mounts.
  cvenv also warns when squashfuse can't unmount idle images (no `-o timeout=`).
- squashfuse builds failed with squashfs-tools 4.3 (e.g. EL8), which has no `-quiet`.
- `wrap-install --replace` envs work with a squashfuse built for FUSE 2 (e.g. EPEL's on EL8):
  cvenv passes `-o nonempty` to mount the image over the stub, which FUSE 2 otherwise refuses.
  Where neither works (a FUSE 3 squashfuse with only FUSE 2's `fusermount`), `--replace`
  restores the original tree and says what the node is missing, instead of leaving a stub whose
  commands fail.
- `out=$(cvenv run ...)` could hang until the image's idle timeout (10 minutes) when the shell had
  extra file descriptors open: a squashfuse started directly by cvenv kept them open.
- `cvenv move` and `cvenv unregister --delete` of an env selected by path acted on the files before
  noticing it isn't in the registry; both now also refuse while a build runs.
- `cvenv init`: `--manifest` accepts `~` and `$VAR`; `--cuda` with `--import environment.yml` no
  longer writes a second `[system-requirements]` table; a failed `--import requirements.txt`
  registers nothing and leaves no manifest behind; requirements files with CRLF line endings or
  tab-separated comments are read correctly, and the import runs one `pixi add` instead of one per
  package.
- `cvenv envs` failed entirely if one image had vanished; `cvenv info` showed only part of the size
  of Apptainer wrap-install envs; the active env was marked by name only.
- `pip` messages of wrapped envs pointed to `cvenv add --pypi`, which only works for pixi envs.
- `cvenv self-update`: pre-release versions are compared correctly, and the latest release is
  found with `wget` for a custom `CVENV_RELEASES_URL`; no more predictable file in `/tmp`.
- `installation.sh`: a re-run no longer overwrites `build-tmpdir` with an older value; an
  incomplete cvenv block in `~/.bashrc` is left alone instead of truncating the file; every value
  option accepts `--option=VALUE` and `--version 0.6.0` means `v0.6.0`; fetching squashfuse
  resolves transitive dependencies and shows download errors.

## [0.5.1] - 2026-11-25

### Added

- Release binaries carry signed build provenance. Verify a downloaded binary with
  `gh attestation verify cvenv-x86_64-unknown-linux-gnu --repo amarchakitus/cvenv`.
- End-to-end tests (`pixi run e2e`) of the main workflows: init, add, rebuild, run, staleness,
  reproducing an env from a clone, `--import` and `wrap-install --replace`. CI runs them on
  every change with the release binary, on both the squashfuse and Apptainer backends.

### Changed

- The installer refuses to install a downloaded binary (release, `--version` or `--url`) without
  a matching `.sha256`, as `cvenv self-update` already did. To install an unverified file
  deliberately, download it yourself and use `--binary FILE`.
- Building from source requires Rust 1.88 or newer. The previously declared 1.87 never worked
  with the current dependencies; CI now checks the minimum version.

### Fixed

- `cvenv init` creates manifests for the machine it runs on. It always wrote `linux-64`, so on
  aarch64 clusters (e.g. Grace Hopper) new envs couldn't be installed. `--platform` still
  overrides.
- Apptainer builds no longer print "destination is already in the mount point list" for each
  bind.
- Apptainer no longer warns "Data image ... is not writable" on every command of a
  `wrap-install` env.
- `cvenv unregister --delete` of a `wrap-install` env releases its squashfuse mount on the
  original path right away (unless it is in use), and only warns about a stub left there, with
  the exact command to restore the original or a note that it was already deleted.

## [0.5.0] - 2026-11-25

### Added

- `cvenv init DIR` sets up a project directory, like `uv init .`. An argument that looks like a
  path (`.`, `..`, `~/proj`, anything containing `/`) creates `pixi.toml` there, or adopts an
  existing manifest. The env is named after the directory (`--name` to override) and its images
  go to `<store>/NAME` (or `--path DIR`), away from the project. Plain names behave as before.
- New project manifests outside the store get a git repository, unless the directory is already
  inside one or git is not installed. No initial commit is made; `--vcs git|none` overrides.

### Changed

- `.cvenv/` now contains its own `.gitignore` (with `*`), created by `init`, `wrap` and builds.
  cvenv no longer appends `.cvenv/` to the project's `.gitignore`. Existing envs get the file on
  their next build.
- Release binaries are now tested on both x86_64 and aarch64 before publishing, and a release
  fails if its tag doesn't match the version the binary reports.

### Fixed

- The release check that binaries are statically linked could never fail; it now rejects a
  dynamically linked binary.

## [0.4.2] - 2026-11-24

### Changed

- cvenv is now licensed under the Apache License, Version 2.0.

## [0.4.1] - 2026-11-24

### Fixed

- `cvenv self-update --force` on the installed version printed `updating cvenv 0.4.0 -> 0.4.0`;
  it now prints `reinstalling cvenv 0.4.0`. Installing an older release warns
  `downgrading cvenv A -> B` instead of `installing B over A`.

## [0.4.0] - 2026-11-24

### Added

- `cvenv self-update` installs the latest release if it is newer than the running version
  (`cvenv self update` is an alias). `--check` only reports whether an update is available,
  `--version VER` installs a specific release (including downgrades), and `--force` reinstalls
  the same version or replaces a binary built from a checkout.
- The downloaded binary is verified against its published sha256 checksum, run, and checked for
  the expected version before it atomically replaces the current one. On failure the installed
  binary is left untouched. Shims follow the new binary automatically.
- `self-update` refuses, with a hint, when the binary was built from a git checkout (unless
  `--force`) or its directory is not writable.
- `repo` setting for the GitHub repository releases come from (recorded by `installation.sh`),
  and `CVENV_RELEASES_URL` to download releases from a mirror.

Releases before 0.4.0 don't have `self-update`; update from them once by re-running the
installer.

## [0.3.0] - 2026-11-24

### Added

- squashfuse backend for clusters without a usable Apptainer: envs are built as a SquashFS image
  that is mounted with squashfuse (no root, no user namespaces) and commands run directly on the
  host. See [docs/backends.md](docs/backends.md).
- `backend` setting (`auto`, `apptainer` or `squashfuse`) and `--backend` on `rebuild` and
  `wrap-install`. `auto` (the default) uses Apptainer when it is installed and squashfuse
  otherwise. An env keeps its backend across rebuilds; existing envs stay on Apptainer.
- squashfuse mounts are created on demand by the shims, repaired when stale, and unmounted after
  `mount-timeout` seconds of inactivity (default 600). They live under `mount-root` (default
  `<store>/.cvenv-mnt`), so `cvenv move` needs no rebuild; old builds' mount points are removed
  after `mount-retention` days (default 14).
- Under Slurm, mounts go through `systemd-run --user` when the user's systemd instance is
  running, so a job ending doesn't break other jobs on the node that share the mount
  (`mount-mode = auto|systemd|direct`).
- `wrap-install` supports the squashfuse backend. `cvenv wrap` still requires Apptainer.
- `cvenv envs` shows a BACKEND column, and `cvenv info` shows the mount point and its state.
- The installer detects squashfuse and, when no backend is available, installs it into the home
  directory without root.

### Changed

- The installer asks three questions (env store, sbatch arguments on Slurm clusters, shell rc
  setup) followed by a single confirmation. Install prefix, binary source, tool paths, backend,
  build scratch and rebuild mode are chosen automatically and remain available as flags (listed
  under "Advanced" in `--help`).
- The installer installs missing pixi and squashfuse without asking, falls back to building from
  source when the release download fails inside a checkout, and keeps an existing cvenv block in
  the shell rc up to date with `--yes`.
- `--yes` replaces `--headless` in the installer; `--headless` is still accepted.
- Backend details, settings, per-env options and environment variables moved from the README to
  [docs/backends.md](docs/backends.md) and [docs/configuration.md](docs/configuration.md).

## [0.2.0] - 2026-11-19

First release.

### Added

- Pixi environments installed into a single Apptainer image, with commands run from the image and
  the host environment, working directory and GPUs (`--nv`/`--rocm`, auto-detected) passed
  through.
- Commands: `init`, `activate`/`deactivate`, `add`/`remove`, `rebuild`, `run`, `shell`, `envs`,
  `info`, `list`, `task`, `move`, `unregister` and `config`. pixi's own flags are passed through
  by `add`, `remove`, `task`, `run`, `shell` and `list`.
- Builds on node-local scratch with an atomic swap of the new image, and `cvenv rebuild --slurm`
  to build as a batch job.
- `cvenv rebuild --incremental` reuses the current image so only changed packages are installed,
  falling back to a full build when needed.
- `cvenv init --import` for `environment.yml` and `requirements.txt`, and `--manifest` to register
  an existing `pixi.toml` or `pyproject.toml`.
- `cvenv wrap` to use an existing container (`.sif`, `docker://`, `oras://`), and
  `cvenv wrap-install` to pack an existing installation such as a conda env into one file, with
  `--replace` keeping its original paths working.
- `cvenv share` and `cvenv register` to share envs with a group.
- Envs can be selected by path (`--env /path/to/env`) without a registry entry.
- Host-valid interpreter paths: `<env>/.cvenv/bin/python` works both inside the image and on the
  host, so tools that re-launch `sys.executable` (multiprocessing spawn, dask-jobqueue, ipykernel)
  work.
- Warnings when an env's manifest changed since its last build, and a guard against
  `pip install` into an env.
- `cvenv agent-guide`, a usage guide for AI coding agents built into the binary.
- Interactive installer, `installation.sh`, with a non-interactive mode.
- Static x86_64 and aarch64 Linux binaries attached to each GitHub release, with sha256
  checksums.

[Unreleased]: https://github.com/amarchakitus/cvenv/compare/v0.11.2...HEAD
[0.11.2]: https://github.com/amarchakitus/cvenv/compare/v0.11.1...v0.11.2
[0.11.1]: https://github.com/amarchakitus/cvenv/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/amarchakitus/cvenv/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/amarchakitus/cvenv/compare/v0.9.4...v0.10.0
[0.9.4]: https://github.com/amarchakitus/cvenv/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/amarchakitus/cvenv/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/amarchakitus/cvenv/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/amarchakitus/cvenv/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/amarchakitus/cvenv/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/amarchakitus/cvenv/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/amarchakitus/cvenv/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/amarchakitus/cvenv/compare/v0.6.3...v0.7.0
[0.6.3]: https://github.com/amarchakitus/cvenv/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/amarchakitus/cvenv/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/amarchakitus/cvenv/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/amarchakitus/cvenv/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/amarchakitus/cvenv/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/amarchakitus/cvenv/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/amarchakitus/cvenv/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/amarchakitus/cvenv/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/amarchakitus/cvenv/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/amarchakitus/cvenv/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/amarchakitus/cvenv/releases/tag/v0.2.0
