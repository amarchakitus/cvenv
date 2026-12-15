# Contributing to cvenv

Bug reports, fixes and improvements are welcome. For larger changes, open an issue first so the
approach can be discussed before you spend time on it. Security issues are reported privately;
see [SECURITY.md](SECURITY.md).

By participating you agree to follow the [code of conduct](CODE_OF_CONDUCT.md).

## Development setup

cvenv is a Rust CLI. The toolchain comes from conda-forge through [pixi](https://pixi.sh), so
pixi is the only prerequisite.

```bash
git clone https://github.com/amarchakitus/cvenv && cd cvenv
pixi run build    # static binary in bin/cvenv
pixi run test     # unit and CLI integration tests (forwards extra args to cargo test)
pixi run lint     # rustfmt --check and clippy -D warnings
pixi run fmt      # apply rustfmt
```

End-to-end runtime smoke tests: `pixi run e2e`.

The documentation website is built from `docs/` (the README is its home page):
`bash scripts/docs.sh serve` previews it while you edit, and `bash scripts/docs.sh` builds it and
fails on broken links. Pushes to `main` publish it to GitHub Pages. Its command-line reference,
`docs/cli.md`, is generated from cvenv's help: a test fails when a help text changes without it,
and `CVENV_UPDATE_CLI_DOCS=1 pixi run test cli_reference` regenerates it.

`./installation.sh --from-source` builds `bin/cvenv` the same way and installs it, which is the
easiest way to try a change on a cluster. Cargo's registry and target directories are kept on
node-local scratch (`/tmp` by default, `CVENV_BUILD_TMPDIR` to change), so builds add no files to
quota'd filesystems.

CI runs lint, MSRV checks, unit + CLI integration tests, static release builds, and the
`scripts/e2e.sh` runtime smoke suite (both backends on x86_64 and aarch64, plus SingularityCE)
for pull requests that touch runtime code, plus shellcheck on `installation.sh` and `scripts/*.sh`.
All checks must pass before merging. Pull requests that only touch documentation (Markdown, `docs/`
except `docs/AGENTS.md`, which is built into the binary) run no jobs, apart from the docs workflow,
which builds the website; `installation.sh`-only and version-bump-only PRs run lint only
(`cargo clippy --locked` verifies `Cargo.toml` and `Cargo.lock` stay in sync); `tests/`-only PRs
and changes to `CHANGELOG.md`, which is built in too (release PRs included), skip `e2e`. Since `main` only takes up-to-date rebased pull requests, pushes to `main` only run
jobs needed to refresh caches (dependency updates or evicted caches).

## Pull requests

- Pull requests are merged by rebasing, without squashing, so every commit lands on `main` as
  is. Keep commits logical and self-contained (for example, a formatting-only change separate
  from a behavior change) and give each one a descriptive message.
- Describe what changed for users and how you tested it, including the backend (Apptainer or
  squashfuse) and the cluster setup where relevant.
- Document user-facing changes in the README or `docs/`, and add an entry under
  `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md). Call out behavior changes explicitly.

## Style

- **Messages:** one line, lowercase, no trailing period, saying what went wrong. Put the fix in
  a hint (`bail_hint!`, `util::hinted`, `warn_hint`), printed as a separate `cvenv: hint:` line.
  Leave background explanations to `docs/`.
- **Output for scripts:** listings go to stdout, status and warnings to stderr. Keep the field
  names of `--json` output stable; add fields rather than renaming them.
- **Changelog:** one line per change, describing the effect for users, not the implementation.
  Start the entry with `Breaking:` when users have to change something (a renamed or removed
  option or setting): `cvenv self-update` and the installer list those entries after an update.

## Releases

1. Open a pull request that bumps `version` in `Cargo.toml` and `Cargo.lock`, and moves the
   `Unreleased` entries in `CHANGELOG.md` to a new version section.
2. After it is merged, tag the merged commit and push the tag:

   ```bash
   git tag vX.Y.Z && git push origin vX.Y.Z
   ```

CI checks that the tag is a commit of `main` and matches the version the binary reports (the
tests ran on the pull request), then publishes static x86_64 and aarch64 binaries with sha256
checksums as a GitHub release, whose notes start with the version's changelog section.
`installation.sh` and `cvenv self-update` install from these releases.
