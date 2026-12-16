---
title: Sharing HPC Environments Across a Lab Group
description: Share read-only, reproducible conda and pixi environment images across a Linux group on HPC clusters using cvenv share and pixi.lock.
---

# Sharing envs with your lab

One user builds and maintains the environment; everyone in the Linux group runs the exact same read-only image without duplicating files or syncing installs.

## 1. Store environments in shared project space (owner, once)

Home directories are typically private, so point your store at group-accessible project storage:

```bash
cvenv config set store /project/mylab/cvenv/$USER
```

By default, images, `squashfuse` mount points (`mount-root`), and the group-readable copy of `cvenv` (`shared-install`) all follow `store`.

## 2. Build and share the environment (owner)

```bash
cvenv init labenv python=3.12 numpy xarray
cvenv rebuild --env labenv
cvenv share labenv --check    # dry run: verify group accessibility
cvenv share labenv            # grant read-only access to your group
```

`cvenv share` verifies that group members can reach the environment directory, mount point, and `cvenv` binary before modifying permissions. Any blocker is reported with its exact fix:

```text
ok       the cvenv binary its commands run: /project/mylab/cvenv/alice/.cvenv-install/alice/bin/cvenv
blocked  the image's mount point: /home/alice/.cvenv/envs/.cvenv-mnt/...
cvenv: hint: ... or mount it where they can: `cvenv share labenv --rebuild`
```

- Sharing persists across rebuilds. Only the owner can rebuild, move, or delete the environment.
- If your files default to a personal group (`id -gn`), pass `--group mylab` to assign the lab group first.
- Revoke access at any time with `cvenv share labenv --private`.

## 3. Use the shared environment (group members)

If you have `cvenv` installed, register the environment once to use it by name:

```bash
cvenv register /project/mylab/cvenv/alice/labenv
cvenv run --env labenv python analysis.py
cvenv activate labenv
```

Group members without `cvenv` installed can still run the environment directly—its shims and activation script use the owner's group-readable copy of `cvenv`:

```bash
source /project/mylab/cvenv/alice/labenv/.cvenv/activate
/project/mylab/cvenv/alice/labenv/.cvenv/bin/python analysis.py
```

## 4. Reproduce or fork the environment

Shared images change only when the owner rebuilds them. To customize the environment or recreate it on another cluster, copy `pixi.toml` and `pixi.lock` into your project:

```bash
cp /project/mylab/cvenv/alice/labenv/pixi.{toml,lock} ~/myproject/
cd ~/myproject && cvenv init . && cvenv rebuild
```

Because `pixi.lock` pins every package version, your rebuild is bit-for-bit reproducible. Commit both files alongside your code.

## Common issues

| Problem | Fix |
|---|---|
| `cvenv share` reports `blocked` | Run the suggested `hint:` command, then re-run `cvenv share NAME`. |
| `your group can't enter ...` | Environment or mount point is under a private directory (often `$HOME`). Set `store` (step 1), move with `cvenv move NAME /project/mylab/cvenv/$USER/`, then run `cvenv share NAME --rebuild`. |
| Blocked on `the image's mount point` | Image was built under a private `mount-root`. Run `cvenv share NAME --rebuild`. |
| Blocked on `the cvenv binary its commands run` | Run `cvenv config set shared-install /project/mylab/cvenv`, then re-run `cvenv share NAME`. |
| Members get `Permission denied` or `No such file or directory` | Owner runs `cvenv share NAME --check` and resolves reported issues. |
| Check reports `blocked`, but members have access via another group | Override the check with `cvenv share NAME --force`. |
| Individual member blocked by a user-specific POSIX ACL | Apply the `setfacl` command printed by `cvenv share`. |
| `"belongs to another user; only its owner can rebuild it"` | Ask the owner to rebuild, or fork your own copy (step 4). |
| `"is mounted by USER on this node"` | Private mounts are unavailable on this node. Use another node or ask `USER` to run `cvenv unmount --env PATH`. |
| Commands work, but pixi tasks fail for members | The project manifest lives in a private directory. Keep the project in group-readable space. |

See [Configuration: Sharing](configuration.md#sharing) and [Troubleshooting](troubleshooting.md#colleagues-cant-run-a-shared-env) for details.
