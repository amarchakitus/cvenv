# Sharing envs with your lab

One person builds an env, everyone in the Linux group runs the same image: same packages, same
versions, no copies to keep in sync. This guide walks through setting that up on an HPC cluster.

## 1. Pick a place your group can reach (owner, once)

Your home directory usually isn't readable by others, so keep your envs in the lab's project
space:

```bash
cvenv config set store /project/mylab/cvenv/$USER
```

Everything sharing needs follows the store by default: the images, their squashfuse mount points
(`mount-root`), and the copy of cvenv that shared envs run (`shared-install`, set up by
`cvenv share`).

## 2. Create and share an env (owner)

```bash
cvenv init labenv python=3.12 numpy xarray
cvenv rebuild --env labenv
cvenv share labenv --check    # could your group use it? changes nothing
cvenv share labenv            # read-only for your group
```

`cvenv share` checks everything a group member needs (directories, mount point, the cvenv binary)
and changes nothing if something is missing. Each problem comes with the command that fixes it:

```
ok       the cvenv binary its commands run: /project/mylab/cvenv/alice/.cvenv-install/alice/bin/cvenv
blocked  the image's mount point: /home/alice/.cvenv/envs/.cvenv-mnt/...
cvenv: hint: ... or mount it where they can: `cvenv share labenv --rebuild`
```

- Sharing is kept after rebuilds. Only you can rebuild, move or delete the env.
- If your files belong to your personal group (`id -gn` shows your default group), add
  `--group mylab` to hand them to the lab's group first.
- `cvenv share labenv --private` undoes it.

## 3. Use it (group members)

With cvenv installed, register the env once, then use it by name:

```bash
cvenv register /project/mylab/cvenv/alice/labenv
cvenv run --env labenv python analysis.py
cvenv activate labenv
```

No cvenv install is needed to use the env: its own files run the owner's copy of cvenv, which
`cvenv share` keeps readable for the group. These also suit batch scripts:

```bash
source /project/mylab/cvenv/alice/labenv/.cvenv/activate     # like a venv
/project/mylab/cvenv/alice/labenv/.cvenv/bin/python analysis.py
```

## 4. Reproduce it exactly

The shared image only changes when its owner rebuilds it. To get your own copy (to change it, or
on another cluster), copy the env's `pixi.toml` and `pixi.lock` into your project and build from
them:

```bash
cp /project/mylab/cvenv/alice/labenv/pixi.{toml,lock} ~/myproject/
cd ~/myproject && cvenv init . && cvenv rebuild
```

The lock file pins every package, so you get exactly the same versions. Commit both files with
your code, and anyone can recreate the env later.

## Common issues

| Problem | Fix |
|---|---|
| `cvenv share` says `blocked` | Run the command in the `hint:` line below it, then `cvenv share NAME` again. |
| `your group can't enter ...` | The env or its mount point is in a directory they can't open (often your home). Set the store as in step 1, move the env there with `cvenv move NAME /project/mylab/cvenv/$USER/`, then `cvenv share NAME --rebuild`. |
| Blocked on `the image's mount point` | The env was built while mounted somewhere private. `cvenv share NAME --rebuild` rebuilds it under the current `mount-root`. |
| Blocked on `the cvenv binary its commands run` | `cvenv config set shared-install /project/mylab/cvenv`, then share again. |
| Members get `Permission denied` or `No such file or directory` | The owner runs `cvenv share NAME --check` and fixes what it lists. |
| The check says blocked, but members get in through another group | `cvenv share NAME --force` shares anyway. |
| One person is left out (an ACL entry of their own) | `cvenv share` prints the `setfacl` command that lets them in. |
| "belongs to another user; only its owner can rebuild it" | Ask the owner to rebuild, or make your own copy (step 4). |
| "is mounted by USER on this node" | Private mounts don't work on this node. Use another node, or ask USER to run `cvenv unmount --env PATH` there. |
| Members can run the env's commands but not its pixi tasks | The manifest is somewhere they can't read (a project in your home). Keep the project in group space too. |

More background: [configuration](configuration.md#sharing) and
[troubleshooting](troubleshooting.md#colleagues-cant-run-a-shared-env).
