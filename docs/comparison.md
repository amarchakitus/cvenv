# How cvenv compares

cvenv solves one problem: running conda and pixi environments on clusters with file-count (inode)
quotas and shared filesystems, without root. Other approaches, and how they relate:

| Approach | Files on the shared filesystem | Needs | Notes |
|---|---|---|---|
| conda or pixi env on the shared filesystem | 10,000–200,000 per env | nothing | Counts against inode quotas; every import looks up thousands of files on the metadata servers |
| Python venv + pip | thousands per env | nothing | The same problem, for Python packages only |
| conda-pack | one archive while stored, all files again once unpacked | nothing | Made for moving envs between machines; unpacking to node-local disk in each job works, at the cost of time per job |
| Your own Apptainer (Singularity) image | one | Apptainer | You write and maintain the definition file and keep it in step with your packages |
| A SquashFS image you mount with squashfuse | one | FUSE | conda packages record their install path, so the env must be installed at the path it is mounted at |
| Site container runtimes (Shifter, Sarus, podman-hpc, Charliecloud) | one image | the site installing them | Site-specific; you build container images elsewhere |
| Modules (Lmod) and Spack stacks | managed by admins | admins | Software your center provides; cvenv is for your own environments and works alongside them |

cvenv builds the Apptainer or SquashFS image for you, from a normal pixi workspace, and adds what
doing it by hand lacks:

- **Exact reproducibility:** the env is `pixi.toml` + `pixi.lock`; anyone can rebuild the same
  packages, and cvenv warns when the manifest has changed since the last build.
- **Commands at fixed paths:** shims such as `<env>/.cvenv/bin/python` work in batch scripts,
  Jupyter kernels and IDE settings, with GPUs passed through.
- **No root, and no Apptainer needed:** where Apptainer is missing, images are SquashFS mounted
  with squashfuse, privately per user where the node allows it.
- **Builds on compute nodes:** `cvenv rebuild --batch` builds as a Slurm or PBS job.
- **Sharing with your group:** `cvenv share` checks that colleagues can use an env before
  opening it to them ([sharing](sharing.md)).
- **Existing images and installations:** `cvenv wrap docker://…` uses container images, and
  `cvenv wrap-install` packs an existing conda env into one file.

## When not to use cvenv

- **A laptop or workstation with a local disk:** file counts cost nothing there; use pixi directly
  (with the same `pixi.toml`, so the env also builds with cvenv on the cluster).
- **Docker or Kubernetes deployments:** container images already ship one immutable env; install
  the pixi env in the image.
- **macOS and Windows:** cvenv needs Linux (FUSE or Apptainer).
