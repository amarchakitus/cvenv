---
title: "Comparison: Conda, conda-pack, Apptainer, and SquashFS"
description: Compare cvenv against plain conda/pixi, Python venv, conda-pack, manual Apptainer/SquashFS images, container runtimes, and Lmod/Spack on HPC clusters.
---

# How cvenv compares

`cvenv` packages conda and pixi environments into single-file images for HPC clusters with inode quotas and shared filesystems—without requiring root privileges.

| Approach | Shared-filesystem files | Requirements | Trade-offs |
|---|---|---|---|
| Plain conda or pixi env | 10,000–200,000 per env | None | Exhausts inode quotas; Python imports generate thousands of metadata server lookups |
| Python `venv` + `pip` | Thousands per env | None | Same inode and metadata bottleneck; Python packages only |
| `conda-pack` | 1 archive stored; full tree unpacked | None | Built for transferring envs; unpacking to local scratch adds startup overhead to every job |
| Manual Apptainer / Singularity image | 1 | Apptainer | Requires authoring and maintaining definition files in sync with dependencies |
| Manual SquashFS + `squashfuse` | 1 | FUSE | Conda embeds install prefixes, so images must be built at their exact mount path |
| Site runtimes (Shifter, Sarus, podman-hpc, Charliecloud) | 1 | Admin-installed runtime | Site-specific; images must typically be built externally |
| Lmod modules & Spack stacks | Admin-managed | Admins | Best for center-wide software; `cvenv` complements them for user-managed environments |

`cvenv` automates image builds from standard pixi workspaces and adds essential HPC workflows:

- **Reproducibility:** Tracked via `pixi.toml` and `pixi.lock`, with automatic staleness detection when manifests change.
- **Fixed-path shims:** Executables such as `<env>/.cvenv/bin/python` work seamlessly in batch jobs, Jupyter kernels, and IDEs, with automatic GPU passthrough.
- **Rootless & flexible backends:** Uses Apptainer/SingularityCE where available, and falls back to `squashfuse` (with private per-user mount namespaces where supported).
- **Compute-node builds:** `cvenv rebuild --batch` submits builds directly to Slurm or PBS.
- **Verified group sharing:** `cvenv share` validates directory, mount-point, and binary accessibility before exposing read-only images ([Sharing](sharing.md)).
- **Existing assets:** `cvenv wrap docker://…` wraps OCI/SIF images; `cvenv wrap-install` packs existing conda trees into a single file.

## When not to use cvenv

- **Local laptops or workstations:** Local SSDs do not suffer from shared-filesystem inode quotas or metadata latency—use `pixi` directly with the same `pixi.toml` you build on the cluster.
- **Docker or Kubernetes deployments:** Container images are already immutable single artifacts; install the `pixi` environment directly in the image.
- **macOS and Windows:** `cvenv` targets Linux HPC environments (Apptainer or FUSE).
