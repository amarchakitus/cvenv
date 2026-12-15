<!-- Generated from cvenv's help by src/cli_reference.rs: update it with
     `CVENV_UPDATE_CLI_DOCS=1 pixi run test cli_reference`, not by hand. -->
# Command line

Every command and its options, as `cvenv help COMMAND` prints them. Commands act on the env
given by `-n, --env NAME|PATH`, otherwise on the env of the current directory, otherwise on
the active env.

## Getting started

### cvenv init

```text
Create an env (`cvenv init NAME PKG...`), or adopt a project (`cvenv init .`)

Usage: cvenv init [OPTIONS] <NAME> [PACKAGES]...

Arguments:
  <NAME>
          Env name, or a project directory (`.`, `~/proj`, `path/to/dir`): the
          manifest goes there, the images to <store>/NAME

  [PACKAGES]...
          Packages to add to a new manifest

Options:
      --name <NAME>
          Env name for a project directory (default: the directory's name)

      --path <PATH>
          Env directory holding the images (default: <store>/NAME)

      --vcs <VCS>
          Create a git repository: default for new manifests outside the store
          
          [possible values: git, none]

      --manifest <MANIFEST>
          Register an existing pixi.toml/pyproject.toml (or its directory)

      --pixi-env <PIXI_ENV>
          pixi environment to build (default: "default")

  -c, --channel <CHANNEL>
          Channel for a new manifest (repeatable; default conda-forge)

  -p, --platform <PLATFORM>
          Platform for a new manifest (repeatable; default: this machine's, e.g.
          linux-64)

      --cuda <CUDA>
          Add `[system-requirements] cuda = VER` (needed to resolve GPU builds)

      --import <FILE>
          Create the manifest from a conda environment.yml or a pip
          requirements.txt

      --python <PYTHON>
          Python version for --import requirements.txt (default 3.12)

  -h, --help
          Print help
```

### cvenv rebuild

```text
Build the env's image from its manifest (here, or as a batch job)

Usage: cvenv rebuild [OPTIONS]

Options:
  -n, --env <ENV>
          The env (default: this directory's env, else the active one)

      --update
          Re-solve dependencies (`pixi update`) before installing

      --no-cache
          Use a fresh, temporary package cache (implies --companions)

      --companions
          Also rebuild the images of the other pixi environments the env's tasks
          use, even if they are up to date

      --incremental
          Start from the current image and only install what changed (falls back
          to a full build when that's not possible)

      --backend <BACKEND>
          apptainer or squashfuse (default: the `backend` setting, else the
          env's current backend, else auto-detection)

      --batch
          Build in a batch job of the cluster's job scheduler, Slurm or PBS
          (default when `rebuild-mode = batch`)

      --local
          Build right here, even if `rebuild-mode = batch`

      --batch-args <ARGS>
          Extra job scheduler arguments (added after the `slurm-args` or
          `pbs-args` setting)

      --wait
          With --batch: wait for the job to finish

      --cancel
          Cancel the env's queued or running batch build instead

  -h, --help
          Print help
```

### cvenv run

```text
Run a command, pixi task or quoted command line in the env

Usage: cvenv run [OPTIONS] [--] COMMAND [ARGS]...

Arguments:
  COMMAND              A program, a pixi task, or one quoted command line ("a && b"),
                       which pixi's task shell runs
  [ARGS]...            Its arguments

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)

Examples:
  cvenv run python train.py --lr 1e-3
  cvenv run test
  cvenv run "python a.py && python b.py"
```

### cvenv activate

```text
Put the env's commands on PATH in this shell

Usage: cvenv activate [NAME]

Arguments:
  [NAME]
          

Options:
  -h, --help
          Print help
```

## Working with an env

### cvenv add

```text
Add dependencies to the env's manifest (`pixi add --frozen`); `cvenv rebuild` applies it

Usage: cvenv add [OPTIONS] SPEC...

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)
  --pypi               PyPI packages instead of conda packages
  --feature FEATURE    The pixi feature to change
  ...                  Other `pixi add` options: `pixi add --help`

Examples:
  cvenv add numpy 'scipy>=1.11'
  cvenv add --pypi requests
  cvenv add --feature cuda pytorch-gpu
```

### cvenv remove

```text
Remove dependencies from the env's manifest (`pixi remove --frozen`); `cvenv rebuild` applies it

Usage: cvenv remove [OPTIONS] SPEC...

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)
  --pypi               PyPI packages instead of conda packages
  --feature FEATURE    The pixi feature to change
  ...                  Other `pixi remove` options: `pixi remove --help`

Examples:
  cvenv remove numpy 'scipy>=1.11'
  cvenv remove --pypi requests
  cvenv remove --feature cuda pytorch-gpu
```

### cvenv task

Manage pixi tasks

### cvenv exec

```text
Run a command in the env, never as a pixi task

Usage: cvenv exec [OPTIONS] [--] COMMAND [ARGS]...

Arguments:
  COMMAND              A program in the env
  [ARGS]...            Its arguments

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)

Examples:
  cvenv exec python train.py --lr 1e-3
```

### cvenv shell

```text
Start an interactive bash in the env

Usage: cvenv shell [OPTIONS] [ARGS]...

Arguments:
  [ARGS]...            Arguments for bash

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)
```

### cvenv list

```text
List the packages in the env's image (for wrapped envs: the commands they expose)

Usage: cvenv list [OPTIONS] [PATTERN]...

Arguments:
  [PATTERN]...         Only entries containing one of these

Options:
  -n, --env NAME|PATH  The env (default: this directory's env, else the active one)
```

### cvenv deactivate

```text
Undo `cvenv activate`

Usage: cvenv deactivate

Options:
  -h, --help
          Print help
```

## Managing envs

### cvenv envs

```text
List your envs and their status

Usage: cvenv envs [OPTIONS]

Options:
      --json
          Print JSON (sizes in bytes) instead of a table

  -h, --help
          Print help
```

### cvenv info

```text
Show details about an env

Usage: cvenv info [OPTIONS]

Options:
  -n, --env <ENV>
          The env (default: this directory's env, else the active one)

      --json
          Print JSON (sizes in bytes) instead of text

  -h, --help
          Print help
```

### cvenv log

```text
Show the env's latest build log (`-f` follows it)

Usage: cvenv log [OPTIONS]

Options:
  -n, --env <ENV>
          The env (default: this directory's env, else the active one)

  -f, --follow
          Keep showing what is added to it (Ctrl-C stops)

  -h, --help
          Print help
```

### cvenv wrap

```text
Use an existing container image (local .sif, docker://, oras://, ...)

Usage: cvenv wrap [OPTIONS] <NAME> <IMAGE>

Arguments:
  <NAME>
          

  <IMAGE>
          Image file or reference (docker://nvcr.io/nvidia/pytorch:24.10-py3,
          ./my.sif, ...)

Options:
      --path <PATH>
          Env directory (default: <store>/NAME)

      --link
          Symlink a local .sif instead of copying it

      --bin-dir <BIN_DIR>
          Container directory whose executables are exposed (repeatable;
          default: the container's PATH, interpreters/launchers only from
          /usr/bin and /bin)

      --command <COMMAND>
          Extra command to expose (repeatable)

  -h, --help
          Print help
```

### cvenv wrap-install

```text
Pack an existing installation (e.g. a conda env) into one file

Usage: cvenv wrap-install [OPTIONS] <NAME> <DIR>

Arguments:
  <NAME>
          

  <DIR>
          The installation directory (e.g. an existing conda env)

Options:
      --path <PATH>
          Env directory (default: <store>/NAME)

      --base-image <BASE_IMAGE>
          Container providing the OS around the installation (default: the pixi
          image; use e.g. docker://rockylinux:8 for software built against the
          host OS)

      --bin-dir <BIN_DIR>
          Directory inside DIR whose executables are exposed (repeatable;
          default: bin)

      --replace
          Move the original tree aside and leave a stub at DIR, so you can
          delete the original files (old absolute paths keep working through
          cvenv)

      --backend <BACKEND>
          apptainer or squashfuse (default: the `backend` setting /
          auto-detection)

  -h, --help
          Print help
```

### cvenv move

```text
Move an env to another directory

Usage: cvenv move <NAME> <DEST>

Arguments:
  <NAME>
          

  <DEST>
          

Options:
  -h, --help
          Print help
```

### cvenv share

```text
Make an env usable by your group (or everyone)

Usage: cvenv share [OPTIONS] <ENV>

Arguments:
  <ENV>
          

Options:
      --world
          Also make it readable by everyone (o+rX)

      --group <GROUP>
          Change the group of the env's files first (chgrp -R)

      --writable
          Leave write permissions as they are (by default the group, and with
          --world everyone else, can read and run the env but not change it)

      --private
          Undo sharing: make the env private again and stop re-applying it after
          rebuilds

      --check
          Only check whether they could use the env (changes nothing)

      --rebuild
          Rebuild the env first if they can't reach its mount point (it moves
          under the current mount-root)

      --force
          Share even if the checks say they couldn't use the env (they only know
          the group, not the other groups its members are in)

  -h, --help
          Print help
```

### cvenv register

```text
Register an existing env directory (e.g. one shared by a colleague)

Usage: cvenv register [OPTIONS] <PATH>

Arguments:
  <PATH>
          

Options:
      --name <NAME>
          Name to register it under (default: its own name)

  -h, --help
          Print help
```

### cvenv unregister

```text
Forget an env, optionally deleting its files

Usage: cvenv unregister [OPTIONS] <NAME>

Arguments:
  <NAME>
          

Options:
      --delete
          Also delete the image (and the env directory if cvenv owns the
          manifest)

  -y, --yes
          

  -h, --help
          Print help
```

### cvenv unmount

```text
Unmount an env's image and its companions on this node (alias: umount)

Usage: cvenv unmount [OPTIONS]

Options:
  -n, --env <ENV>
          The env (default: this directory's env, else the active one)

      --lazy
          Unmount even if in use: programs using it keep the files they have
          open but can't open others there (e.g. import a module); new commands
          mount it again

  -h, --help
          Print help
```

## Setup

### cvenv config

```text
Show or change settings

Usage: cvenv config [COMMAND]

Commands:
  list   Show every setting, its value and where it comes from (the default)
  get    Print the value of a setting
  set    Change a setting (saved in the config file)
  unset  Remove a setting from the config file (back to its default)

Options:
  -h, --help
          Print help

Keys:
  store                 default directory in which new envs are created
  backend               image backend for builds: auto | apptainer | squashfuse
  compression           compression of new images: auto (zstd where it can be
  read, else gzip) | zstd | lz4 | gzip
  apptainer             apptainer (or singularity) executable
  apptainer-conf        apptainer.conf (to detect site bind paths)
  squashfuse            squashfuse_ll (or squashfuse) executable
  mount-timeout         seconds an unused squashfuse mount stays (default 600)
  mount-mode            squashfuse mounts: auto (private where possible, else
  shared) | private | systemd | direct
  mount-root            where squashfuse images are mounted (default
  <store>/.cvenv-mnt)
  mount-retention       days before an old build's mount directory is removed
  (default 14)
  cache-retention       days before packages no build used leave the package
  cache (default 30, 0: never)
  pixi                  pixi executable (also copied into images)
  build-tmpdir          node-local scratch dir for builds (default /tmp)
  pixi-cache            persistent package cache for builds
  base-image            default base image for Apptainer builds (default: the
  pinned pixi image)
  build-apptainer-args  extra `apptainer build` arguments, e.g. --fakeroot
  (shell words)
  rebuild-mode          where `cvenv rebuild` builds: local | batch (as a batch
  job)
  slurm-args            sbatch arguments for batch builds on Slurm (`cvenv
  rebuild --batch`)
  pbs-args              qsub arguments for batch builds on PBS (`cvenv rebuild
  --batch`)
  shared-install        a directory others can read, for the cvenv copy that
  shared envs' shims run
  repo                  GitHub repo that `cvenv self-update` installs releases
  from

An environment variable CVENV_<KEY> (e.g. CVENV_STORE) takes precedence over the
config file.

Examples:
  cvenv config
  cvenv config get store
  cvenv config set slurm-args "-p general --mem=32G"
  cvenv config unset mount-root
```

#### cvenv config list

```text
Show every setting, its value and where it comes from (the default)

Usage: cvenv config list

Options:
  -h, --help
          Print help
```

#### cvenv config get

```text
Print the value of a setting

Usage: cvenv config get <KEY>

Arguments:
  <KEY>
          

Options:
  -h, --help
          Print help
```

#### cvenv config set

```text
Change a setting (saved in the config file)

Usage: cvenv config set [OPTIONS] <KEY> <VALUE>

Arguments:
  <KEY>
          

  <VALUE>
          

Options:
      --no-check
          Don't test slurm-args or pbs-args with the job scheduler

  -h, --help
          Print help
```

#### cvenv config unset

```text
Remove a setting from the config file (back to its default)

Usage: cvenv config unset <KEY>

Arguments:
  <KEY>
          

Options:
  -h, --help
          Print help
```

### cvenv cache

```text
Show, prune or clean the package cache of builds

Usage: cvenv cache <COMMAND>

Commands:
  dir    Print the package cache's directory
  size   Print how much space the package cache takes
  prune  Remove packages and repodata no build has used for a while
  clean  Remove everything from the package cache

Options:
  -h, --help
          Print help
```

#### cvenv cache dir

```text
Print the package cache's directory

Usage: cvenv cache dir

Options:
  -h, --help
          Print help
```

#### cvenv cache size

```text
Print how much space the package cache takes

Usage: cvenv cache size

Options:
  -h, --help
          Print help
```

#### cvenv cache prune

```text
Remove packages and repodata no build has used for a while

Usage: cvenv cache prune [OPTIONS]

Options:
      --days <DAYS>
          Remove what is unused for this many days (default: `cache-retention`,
          30)

      --force
          Don't wait for builds using the cache to finish (they may then fail)

  -h, --help
          Print help
```

#### cvenv cache clean

```text
Remove everything from the package cache

Usage: cvenv cache clean [OPTIONS]

Options:
      --force
          Don't wait for builds using the cache to finish (they may then fail)

  -h, --help
          Print help
```

### cvenv self-update

```text
Update cvenv to the latest release (also: `cvenv self update`)

Usage: cvenv self-update [OPTIONS]

Options:
      --check
          Only report whether an update is available

      --version <VER>
          Install this release instead of the latest (e.g. v0.3.0; also
          downgrades)

      --force
          Reinstall the same version, or replace a binary built from a checkout

      --verify-attestation
          Also verify the release's signed build provenance with `gh attestation
          verify` (needs the GitHub CLI, logged in)

  -h, --help
          Print help
```

### cvenv shell-init

```text
Print the shell integration for ~/.bashrc (bash, zsh)

Usage: cvenv shell-init [SHELL]

Arguments:
  [SHELL]
          

Options:
  -h, --help
          Print help
```

### cvenv agent-guide

Print the usage guide for AI coding agents

### cvenv help

Show the help of a command
