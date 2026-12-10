#!/usr/bin/env bash
# End-to-end test: drives a real cvenv binary through the getting-started workflow
# (init, add, rebuild, run/shims/activate, tasks (also across pixi environments), staleness,
# git, clone + rebuild, --import, --cuda, paths with spaces, share, wrap, wrap-install
# --replace (also later), move, backend switching where both backends exist, unregister).
# Run via `pixi run e2e [BINARY]`.
#
#   bash scripts/e2e.sh [CVENV_BINARY]     (default: $CVENV_E2E_BIN, else bin/cvenv)
#
# Everything happens in a fresh temporary directory: CVENV_CONFIG_DIR, CVENV_STORE, the
# build scratch and git's global config all point inside it, so your own settings and
# registry are never read or changed. Needs network access, pixi, git, and for the
# squashfuse backend squashfuse_ll + mksquashfs (for apptainer: apptainer).
#
# Environment:
#   CVENV_E2E_BACKEND  squashfuse (default) or apptainer
#   CVENV_E2E_KEEP=1   keep the temporary directory (printed at the end) for debugging
#   CVENV_PIXI, CVENV_SQUASHFUSE, CVENV_APPTAINER, CVENV_PIXI_CACHE,
#   CVENV_BUILD_APPTAINER_ARGS   passed to cvenv as usual
set -eEuo pipefail   # -E: the ERR trap below also fires in functions and subshells

REPO="$(cd -P "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${1:-${CVENV_E2E_BIN:-$REPO/bin/cvenv}}"
BACKEND="${CVENV_E2E_BACKEND:-squashfuse}"

# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------

CURRENT="setup"
step() {
    CURRENT="$*"
    printf '\n\033[1m==> %s\033[0m\n' "$*" >&2
}
fail() {
    printf '\n\033[1;31me2e: FAIL [%s]: %s\033[0m\n' "$CURRENT" "$*" >&2
    [ -z "${T:-}" ] || : >"$T/.failed"   # reported once, also from subshells
    exit 1
}
# a command that fails outside a check (set -e) still says where it happened
trap 'rc=$?; [ -e "${T:-/nonexistent}/.failed" ] && exit 1; fail "command failed (exit $rc): $BASH_COMMAND"' ERR

# Run cvenv, echoing the command (output goes to the caller); fail on a non-zero exit.
# stderr is also appended to $T/stderr.log, checked for known-bad warnings at the end.
cv() {
    printf '+ cvenv %s\n' "$*" >&2
    "$BIN" "$@" 2> >(tee -a "$T/stderr.log" >&2) || fail "\`cvenv $*\` exited with $?"
}
# Run cvenv and capture stdout into $OUT (stderr still shown and logged); fail on a non-zero exit.
cv_out() {
    printf '+ cvenv %s\n' "$*" >&2
    OUT="$("$BIN" "$@" 2> >(tee -a "$T/stderr.log" >&2))" || fail "\`cvenv $*\` exited with $?"
}
# Run cvenv and capture stdout and stderr together into $OUT; fail on a non-zero exit.
cv_all() {
    printf '+ cvenv %s\n' "$*" >&2
    OUT="$("$BIN" "$@" 2>&1)" || fail "\`cvenv $*\` exited with $?"
    printf '%s\n' "$OUT" | tee -a "$T/stderr.log" >&2
}

assert_file() { [ -f "$1" ] || fail "expected file $1"; }
assert_dir() { [ -d "$1" ] || fail "expected directory $1"; }
assert_missing() { [ ! -e "$1" ] && [ ! -L "$1" ] || fail "expected $1 not to exist"; }
# assert_contains HAYSTACK NEEDLE WHAT
assert_contains() {
    case "$1" in
        *"$2"*) ;;
        *) fail "$3: expected to find '$2' in:"$'\n'"$1" ;;
    esac
}
assert_eq() { [ "$1" = "$2" ] || fail "$3: expected '$2', got '$1'"; }
# expect_fail NEEDLE ARGS...: `cvenv ARGS` must fail, with NEEDLE in its output ($OUT)
expect_fail() {
    local needle="$1"
    shift
    printf '+ cvenv %s   (must fail)\n' "$*" >&2
    if OUT="$("$BIN" "$@" 2>&1)"; then
        fail "\`cvenv $*\` succeeded but should have failed:"$'\n'"$OUT"
    fi
    printf '%s\n' "$OUT" >&2
    assert_contains "$OUT" "$needle" "error of \`cvenv $*\`"
}
# mode_of PATH: octal permission bits
mode_of() { stat -c %a "$1"; }
# assert_group_bits PATH BITS...: e.g. assert_group_bits DIR r x
assert_group_bits() {
    local p="$1" m g
    shift
    m="$(mode_of "$p")"
    g="${m: -2:1}"
    for b in "$@"; do
        case "$b" in
            r) ((g & 4)) || fail "$p (mode $m) is not group-readable" ;;
            w) ((g & 2)) || fail "$p (mode $m) is not group-writable" ;;
            x) ((g & 1)) || fail "$p (mode $m) is not group-enterable" ;;
        esac
    done
}
assert_no_group_bits() {
    local m
    m="$(mode_of "$1")"
    [ "${m: -2:1}" = 0 ] || fail "$1 (mode $m) still has group permissions"
}

# The lines of a [section] in a TOML file (up to the next section header).
toml_section() {
    awk -v s="[$2]" '$0 == s {on = 1; next} /^\[/ {on = 0} on' "$1"
}

# Columns of `cvenv envs` for one env: KIND BACKEND STATUS (prints nothing if absent;
# STATUS is only the first word, e.g. "not" for "not built").
env_row() {
    "$BIN" envs | sed 's/^[ *] //' | awk -v n="$1" '$1 == n {print $2, $3, $4}'
}
# assert_status NAME STATUS [KIND]; built envs must use $BACKEND
assert_status() {
    local row kind backend status
    row="$(env_row "$1")"
    [ -n "$row" ] || fail "env '$1' is not listed by \`cvenv envs\`:"$'\n'"$("$BIN" envs)"
    read -r kind backend status <<<"$row"
    assert_eq "$status" "$2" "status of '$1' in \`cvenv envs\`"
    [ "$status" = not ] || assert_eq "$backend" "$BACKEND" "backend of '$1' in \`cvenv envs\`"
    [ -z "${3:-}" ] || assert_eq "$kind" "$3" "kind of '$1' in \`cvenv envs\`"
}
assert_registered() { [ -n "$(env_row "$1")" ] || fail "env '$1' is not registered"; }
assert_unregistered() { [ -z "$(env_row "$1")" ] || fail "env '$1' is still registered"; }

env_path() { "$BIN" info --env "$1" | sed -n 's/^path *: //p'; }

# Unmount every FUSE mount below $1 (squashfuse images mounted by the test).
unmount_below() {
    local fm mnt
    fm="$(command -v fusermount3 || command -v fusermount || true)"
    [ -n "$fm" ] && [ -r /proc/self/mountinfo ] || return 0
    # mountinfo field 5 is the mount point (octal-escaped); deepest first
    awk -v root="$1" '$5 == root || index($5, root "/") == 1 {print $5}' /proc/self/mountinfo | LC_ALL=C sort -r |
        while read -r mnt; do
            mnt="$(printf '%b' "$mnt")"
            "$fm" -u "$mnt" 2>/dev/null || "$fm" -uz "$mnt" 2>/dev/null || true
        done
}

# ---------------------------------------------------------------------------
# setup
# ---------------------------------------------------------------------------

[ -x "$BIN" ] || fail "cvenv binary not found or not executable: $BIN (run \`pixi run build\` or pass a path)"
BIN="$(cd -P "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
case "$BACKEND" in
    squashfuse | apptainer) ;;
    *) fail "CVENV_E2E_BACKEND must be squashfuse or apptainer, not '$BACKEND'" ;;
esac
command -v git >/dev/null || fail "git is required"
PIXI="${CVENV_PIXI:-$(command -v pixi || true)}"
[ -n "$PIXI" ] || PIXI="$HOME/.pixi/bin/pixi"
[ -x "$PIXI" ] || fail "pixi not found (put it on PATH or set CVENV_PIXI)"

T="$(mktemp -d "${TMPDIR:-/tmp}/cvenv-e2e.XXXXXX")"
T="$(cd -P "$T" && pwd)"
cleanup() {
    local rc=$?
    trap - ERR
    cd /
    unmount_below "$T"
    if [ "${CVENV_E2E_KEEP:-}" = 1 ]; then
        echo "e2e: kept $T" >&2
    else
        chmod -R u+w "$T" 2>/dev/null || true
        rm -rf "$T" || echo "e2e: could not remove $T completely" >&2
    fi
    exit "$rc"
}
trap cleanup EXIT

# isolate cvenv completely from the user's settings
for v in $(env | sed -n 's/^\(CVENV_[A-Z_]*\)=.*/\1/p'); do
    case "$v" in
        CVENV_PIXI | CVENV_SQUASHFUSE | CVENV_APPTAINER | CVENV_APPTAINER_CONF | CVENV_PIXI_CACHE \
            | CVENV_BUILD_APPTAINER_ARGS | CVENV_E2E_*) ;;
        *) unset "$v" ;;
    esac
done
export CVENV_CONFIG_DIR="$T/config"
STORE="$T/store"
export CVENV_STORE="$STORE"
export CVENV_BUILD_TMPDIR="$T/tmp"
export CVENV_BACKEND="$BACKEND"
export CVENV_PIXI="$PIXI"
export CVENV_NO_PROMPT=1
mkdir -p "$T/tmp" "$T/work"
# cvenv runs `git init`; the test commits. Don't depend on (or touch) the user's git config.
# Never `git config --global`: git < 2.32 (e.g. EL8's 2.27) ignores GIT_CONFIG_GLOBAL and would
# write ~/.gitconfig. The identity comes from the environment, which every git honours.
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL="$T/gitconfig"
printf '[init]\n\tdefaultBranch = main\n' >"$GIT_CONFIG_GLOBAL"
export GIT_AUTHOR_NAME="cvenv e2e" GIT_AUTHOR_EMAIL="e2e@cvenv.invalid"
export GIT_COMMITTER_NAME="cvenv e2e" GIT_COMMITTER_EMAIL="e2e@cvenv.invalid"
# `pixi run e2e` activates cvenv's own build env: don't let its pixi/conda variables leak into
# the pixi that cvenv runs (PIXI_HOME and the cache locations are fine to keep)
for v in $(env | sed -n 's/^\(\(PIXI\|CONDA\)_[A-Z_]*\)=.*/\1/p'); do
    case "$v" in
        PIXI_HOME | PIXI_CACHE_DIR) ;;
        *) unset "$v" ;;
    esac
done
unset VIRTUAL_ENV

echo "e2e: testing $BIN ($("$BIN" --version)), backend $BACKEND, in $T" >&2
START=$SECONDS

# ---------------------------------------------------------------------------
step "init: a project directory"
# ---------------------------------------------------------------------------
PROJ="$T/work/analysis"
mkdir -p "$PROJ"
cd "$PROJ"
cv init . python=3.12
assert_file "$PROJ/pixi.toml"
# new manifests target this machine (an aarch64 cluster can't install a linux-64-only manifest)
case "$(uname -m)" in
    aarch64) HOST_PLATFORM=linux-aarch64 ;;
    *) HOST_PLATFORM=linux-64 ;;
esac
assert_contains "$(grep '^platforms' "$PROJ/pixi.toml")" "$HOST_PLATFORM" "platforms in a new pixi.toml"
assert_dir "$PROJ/.git"
assert_registered analysis
assert_status analysis "not"   # "not built"
assert_contains "$(toml_section pixi.toml dependencies)" "python" "pixi.toml [dependencies]"
STORE_ENV="$STORE/analysis"
assert_eq "$(env_path analysis)" "$STORE_ENV" "env path of a project env"
assert_missing "$PROJ/.cvenv"

step "init: a plain pyproject.toml gets a pixi.toml next to it"
PYPROJ="$T/work/pep621"
mkdir -p "$PYPROJ"
printf '[project]\nname = "pep621"\nversion = "0.1.0"\n' >"$PYPROJ/pyproject.toml"
cp "$PYPROJ/pyproject.toml" "$T/pyproject.orig"
(cd "$PYPROJ" && cv init . python=3.12)
assert_file "$PYPROJ/pixi.toml"
cmp -s "$PYPROJ/pyproject.toml" "$T/pyproject.orig" || fail "cvenv init changed a plain pyproject.toml"
assert_contains "$(toml_section "$PYPROJ/pixi.toml" dependencies)" "python" "pixi.toml next to a plain pyproject.toml"
cv unregister pep621 --delete --yes

step "init: a named env in the store gets no git repo"
cd "$T/work"
cv init scratch python=3.12
assert_file "$STORE/scratch/pixi.toml"
assert_missing "$STORE/scratch/.git"
assert_registered scratch

step "init: inside an existing repo, no nested repo"
mkdir -p "$PROJ/sub"
cd "$PROJ/sub"
cv init . --name nested
assert_file "$PROJ/sub/pixi.toml"
assert_missing "$PROJ/sub/.git"
assert_registered nested
cv unregister nested --delete --yes
assert_unregistered nested
assert_file "$PROJ/sub/pixi.toml"   # the project's files are never deleted
rm -rf "$PROJ/sub"

# ---------------------------------------------------------------------------
step "add (conda + PyPI) and rebuild"
# ---------------------------------------------------------------------------
cd "$PROJ"
cv add six
cv add --pypi iniconfig
cv task add answer "python -c 'print(6 * 7)'"
assert_contains "$(toml_section pixi.toml dependencies)" "six" "pixi.toml [dependencies]"
assert_contains "$(toml_section pixi.toml pypi-dependencies)" "iniconfig" "pixi.toml [pypi-dependencies]"
cv rebuild
assert_status analysis ok pixi
assert_file "$PROJ/pixi.lock"

step "run, shims, activate"
cv_out run --env analysis python -c "import six, iniconfig, sys; print(sys.version_info[:2])"
assert_eq "$OUT" "(3, 12)" "python version via cvenv run"
SHIM="$STORE_ENV/.cvenv/bin/python"
[ -x "$SHIM" ] || fail "shim $SHIM is missing"
(cd / && "$SHIM" -c "import six, iniconfig") || fail "the shim $SHIM can't import the packages"
OUT="$(cd / && "$SHIM" -c 'import sys; print(sys.executable)')"
if [ "$BACKEND" = apptainer ]; then
    assert_eq "$OUT" "$SHIM" "sys.executable via the shim"   # the shim path, valid on the host
else
    case "$OUT" in   # the real interpreter under the mount point
        "$STORE/.cvenv-mnt/"*/bin/python) ;;
        *) fail "sys.executable via the shim: expected a path under $STORE/.cvenv-mnt, got $OUT" ;;
    esac
fi
"$BIN" run --env analysis python -c "import sys; sys.exit(7)" && rc=0 || rc=$?
assert_eq "$rc" 7 "exit code of \`cvenv run\`"
(
    eval "$("$BIN" activate analysis)"
    assert_eq "$(command -v python)" "$SHIM" "python on PATH after activate"
    python -c "import six, iniconfig" || fail "python after activate can't import the packages"
    assert_eq "${CVENV_ACTIVE:-}" analysis "CVENV_ACTIVE after activate"
)

step "unset-env: the host's values are taken out of the env's commands"
cd "$PROJ"
cp pixi.toml "$T/pixi.toml.before-unset-env"
# what the env's commands see of a host LD_LIBRARY_PATH: entries the backend adds itself
# (Apptainer's /.singularity.d/libs) must stay, the host's must go
show_env='import os; print(os.environ.get("LD_LIBRARY_PATH", "") + "|" + os.environ.get("CVENV_E2E_HOST", "unset"))'
HOST_LD=/e2e/host/lib
BASE="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" run --env analysis python -c "$show_env")" ||
    fail "cvenv run without unset-env failed"
assert_contains "$BASE" "|host" "CVENV_E2E_HOST without unset-env"
# the baseline's LD_LIBRARY_PATH without the host's entry
WANT="$(printf '%s' "${BASE%|*}" | tr ':' '\n' | { grep -vx -e "$HOST_LD" -e '' || true; } | paste -sd: -)|unset"
printf '\n[tool.cvenv]\nunset-env = ["LD_LIBRARY_PATH", "CVENV_E2E_HOST"]\n' >>pixi.toml
OUT="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" run --env analysis python -c "$show_env")" ||
    fail "cvenv run with unset-env failed"
assert_eq "$OUT" "$WANT" "LD_LIBRARY_PATH|CVENV_E2E_HOST via cvenv run with unset-env"
OUT="$(cd / && LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$SHIM" -c "$show_env")" ||
    fail "the shim with unset-env failed"
assert_eq "$OUT" "$WANT" "LD_LIBRARY_PATH|CVENV_E2E_HOST via the shim with unset-env"
# shellcheck disable=SC2016 # expanded by the shell in the env
OUT="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" shell --env analysis -c 'echo "${CVENV_E2E_HOST-unset}"')" ||
    fail "cvenv shell with unset-env failed"
assert_eq "$OUT" unset "CVENV_E2E_HOST in cvenv shell with unset-env"
# runtime-only: no rebuild needed, the env isn't stale
assert_status analysis ok pixi
cp "$T/pixi.toml.before-unset-env" pixi.toml

step "pixi task, shell-init, PATH isolation between envs"
cv_out run --env analysis answer
assert_eq "$OUT" 42 "pixi task via cvenv run"
# the shell hook must not eval help text
OUT="$(bash --noprofile --norc -c 'eval "$("$1" shell-init)"; cvenv activate --help && cvenv deactivate -h' sh "$BIN" 2>&1)" ||
    fail "\`cvenv activate --help\` through shell-init failed:"$'\n'"$OUT"
assert_contains "$OUT" "Usage" "cvenv activate --help through shell-init"
# another env's shims (active in this shell) must not stand in for this env's commands
FAKE="$T/other-env-shims"
mkdir -p "$FAKE"
ln -s "$BIN" "$FAKE/.cvenv-shim"
ln -s .cvenv-shim "$FAKE/cvenv-e2e-only-elsewhere"
OUT="$(CVENV_SHIM_DIR="$FAKE" PATH="$FAKE:$PATH" "$BIN" run --env analysis \
    sh -c 'command -v cvenv-e2e-only-elsewhere || echo none')"
assert_eq "$OUT" none "a command found only in another env's shims"

step "pixi tasks: other platforms, command lines, dependencies, other pixi environments"
XPROJ="$T/work/xenv"
mkdir -p "$XPROJ"
cd "$XPROJ"
cv init . python=3.12
python3 - pixi.toml <<'EOF'
import sys
p = sys.argv[1]
s = open(p).read()
tasks = """[tasks]
hello = "echo hello"
chain = { cmd = "echo chained", depends-on = ["hello"] }
main = { cmd = "python -c 'import sys; print(\\"main\\", sys.version_info[1])'", depends-on = [{ task = "prep", environment = "old" }] }
"""
assert "[tasks]\n" in s
s = s.replace("[tasks]\n", tasks, 1)
s += """
[target.win-64.tasks]
true = "echo not-on-linux"

[feature.old.dependencies]
python = "3.11.*"

[feature.old.tasks]
prep = "python -c 'import sys; print(\\"prep\\", sys.version_info[1])'"
legacy = { cmd = "python -c 'import sys; print(\\"legacy\\", sys.version_info[1])'", default-environment = "old" }

[environments]
old = { features = ["old"], no-default-feature = true }
"""
open(p, "w").write(s)
EOF
cv rebuild
XENV="$(env_path xenv)"
assert_dir "$XENV/.cvenv/companions/old/.cvenv"
assert_status xenv ok pixi
cv_out run --env xenv true   # a task only for win-64: here it is the command
assert_eq "$OUT" "" "a task of another platform's target"
cv_out run --env xenv "echo a && echo b"
assert_eq "$OUT" $'a\nb' "a command line through pixi's task shell"
cv_out run --env xenv chain   # pixi writes its task cache: the image is read-only
assert_eq "$OUT" $'hello\nchained' "a task with a dependency"
cv_out run --env xenv chain
assert_eq "$OUT" $'hello\nchained' "a task with a dependency, again (task cache in place)"
cv_out run --env xenv main
assert_eq "$OUT" $'prep 11\nmain 12' "a task depending on a task of another pixi environment"
cv_out run --env xenv legacy
assert_eq "$OUT" "legacy 11" "a task run in its default-environment"
cv_out info --env xenv
assert_contains "$OUT" "pixi env old (up to date)" "companion env in cvenv info"
cv_out envs
case "$OUT" in *xenv.old*) fail "a companion env is listed by \`cvenv envs\`" ;; esac
cv move xenv "$T/work/xenv-env"   # the companion moves along (the manifest stays)
cv_out run --env xenv main
assert_eq "$OUT" $'prep 11\nmain 12' "a task depending on another pixi environment, after a move"
# no task uses the other environment any more: the rebuild removes its image
python3 - pixi.toml <<'EOF'
import re, sys
p = sys.argv[1]
s = open(p).read()
s = s.replace(', depends-on = [{ task = "prep", environment = "old" }]', "")
s = re.sub(r"^legacy = .*\n", "", s, flags=re.M)
open(p, "w").write(s)
EOF
cv rebuild --env xenv
assert_missing "$T/work/xenv-env/.cvenv/companions/old"
cv_out run --env xenv main
assert_eq "$OUT" "main 12" "a task after its dependency on another pixi environment is gone"
cv unregister xenv --delete --yes
assert_missing "$T/work/xenv-env"
cd "$PROJ"

step "envs and info as JSON"
cv_out envs --json
python3 -c '
import json, sys
envs = {e["name"]: e for e in json.load(sys.stdin)}
a = envs["analysis"]
assert a["status"] == "ok" and a["kind"] == "pixi" and a["size"] > 0, a
assert envs["scratch"]["status"] == "not-built" and envs["scratch"]["backend"] is None
' <<<"$OUT" || fail "unexpected \`cvenv envs --json\`:"$'\n'"$OUT"
cv_out info --env analysis --json
python3 -c '
import json, sys
i = json.load(sys.stdin)
assert i["built"] and i["up_to_date"] and i["backend"] == sys.argv[1], i
assert i["commands"] > 0 and i["image_size"] > 0, i
' "$BACKEND" <<<"$OUT" || fail "unexpected \`cvenv info --json\`:"$'\n'"$OUT"

# a user's own pixi config (here: a temporary HOME, never the real one) must not move pixi's
# envs away from the image / mount point
HOSTILE="$T/hostile-home"
mkdir -p "$HOSTILE/.pixi" "$HOSTILE/.config/pixi"
printf 'detached-environments = "/nonexistent"\n' >"$HOSTILE/.pixi/config.toml"
cp "$HOSTILE/.pixi/config.toml" "$HOSTILE/.config/pixi/config.toml"
OUT="$(env -u PIXI_HOME -u XDG_CONFIG_HOME HOME="$HOSTILE" "$BIN" run --env analysis answer)" ||
    fail "a pixi task failed with detached-environments in the user's pixi config"
assert_eq "$OUT" 42 "pixi task with a hostile user pixi config"
# a workspace's own .pixi/config.toml outranks everything cvenv sets: refused with a hint
mkdir -p "$PROJ/.pixi"
printf 'detached-environments = "/nonexistent"\n' >"$PROJ/.pixi/config.toml"
expect_fail "detached-environments" rebuild --env analysis
assert_contains "$OUT" "hint:" "refused build with a workspace detached-environments"
rm "$PROJ/.pixi/config.toml"

# help of the pass-through commands needs no env; the command's own --help reaches it
OUT="$(cd / && env -u CVENV_ACTIVE -u CVENV_ACTIVE_DIR "$BIN" run --help)" || fail "cvenv run --help failed outside an env"
assert_contains "$OUT" "Usage: cvenv run" "cvenv run --help"
OUT="$(cd / && "$BIN" help shell)" || fail "cvenv help shell failed"
assert_contains "$OUT" "Usage: cvenv shell" "cvenv help shell"
cv_out run --env analysis python --version
assert_contains "$OUT" "Python 3.12" "cvenv run python --version"
# settings cvenv would misread, and versions that don't exist, are refused
expect_fail "invalid backend" config set backend bogus
expect_fail "not a release version" self-update --version bogus --check
cv_out info --env analysis --json
python3 -c 'import json,sys; i=json.load(sys.stdin); assert i["building"] is False and i["job"] is None, i' <<<"$OUT" ||
    fail "cvenv info --json lacks building/job:"$'\n'"$OUT"

step "list"
cv_out list --env analysis six
assert_contains "$OUT" "six" "cvenv list six"
cv_out list --env analysis iniconfig
assert_contains "$OUT" "iniconfig" "cvenv list iniconfig"

# ---------------------------------------------------------------------------
step "staleness: add makes the env stale, rebuild makes it ok"
# ---------------------------------------------------------------------------
cv add toolz
assert_status analysis stale
cv_out run --env analysis python -c "import six"   # old image still works
cv_out run --env analysis answer   # tasks of a stale env run as-is (no install into the image)
assert_eq "$OUT" 42 "pixi task of a stale env"
cv rebuild
assert_status analysis ok
cv run --env analysis python -c "import toolz"

# ---------------------------------------------------------------------------
step "envs selected by path: move, unregister; a store reached through a symlink"
# ---------------------------------------------------------------------------
cd "$T/work"
cv init bypath
cv move "$STORE/bypath" "$T/work/bypath-moved"
assert_eq "$(env_path bypath)" "$T/work/bypath-moved" "path of an env moved by path"
cv unregister "$T/work/bypath-moved" --delete --yes
assert_unregistered bypath
assert_missing "$T/work/bypath-moved"
# registered through a link to its directory, deleted by its real path: the real directory
# goes (not just the link), and so does the link
mkdir "$T/work/linked-real"
ln -s "$T/work/linked-real" "$T/work/linked"
cv init linked --path "$T/work/linked"
cv unregister "$T/work/linked-real" --delete --yes
assert_unregistered linked
assert_missing "$T/work/linked-real"
assert_missing "$T/work/linked"
# built through a symlinked store, then selected by its real path: not "moved"
ln -s "$STORE" "$T/store-link"
CVENV_STORE="$T/store-link" cv init symenv python=3.12
cv task add --env symenv answer "python -c 'print(6 * 7)'"
cv rebuild --env symenv
cv_out info --env "$STORE/symenv"
assert_contains "$OUT" "up to date" "an env built through a symlinked store, selected by its real path"
cv_out run --env symenv answer
assert_eq "$OUT" 42 "pixi task of an env built through a symlinked store"
if [ "$BACKEND" = apptainer ]; then
    cv_all rebuild --env symenv --incremental
    case "$OUT" in *"moved since"*) fail "--incremental refused a symlinked path as moved" ;; esac
    cv_out run --env symenv answer
    assert_eq "$OUT" 42 "pixi task after an incremental rebuild through a symlinked store"
fi
# moved by its real path: the registered manifest (under the symlinked path) moves along
cv move "$STORE/symenv" "$T/work/symenv-moved"   # it has tasks: rebuilt
cv_out info --env symenv
assert_contains "$OUT" "$T/work/symenv-moved/pixi.toml" "manifest of an env moved by its real path"
assert_contains "$OUT" "up to date" "an env with tasks after a move"
cv_out run --env symenv answer
assert_eq "$OUT" 42 "pixi task of a moved env"
cv unregister symenv --delete --yes
rm "$T/store-link"

# ---------------------------------------------------------------------------
step "git: .cvenv keeps itself out of git"
# ---------------------------------------------------------------------------
assert_gitignored() {
    assert_file "$1/.cvenv/.gitignore"
    grep -qx '\*' "$1/.cvenv/.gitignore" || fail "$1/.cvenv/.gitignore has no '*' line"
}
assert_clean_of_cvenv() {   # assert_clean_of_cvenv REPO_DIR: git status never shows .cvenv/
    local st
    st="$(git -C "$1" status --porcelain --untracked-files=all)"
    case "$st" in *.cvenv*) fail "git status in $1 shows .cvenv files:"$'\n'"$st" ;; esac
    assert_contains "$st" "pixi.toml" "git status in $1"
}
assert_gitignored "$STORE_ENV"
assert_missing "$PROJ/.cvenv"   # a project's images live in the store
assert_clean_of_cvenv "$PROJ"
assert_contains "$(git -C "$PROJ" status --porcelain)" "pixi.lock" "git status in $PROJ"
# an env whose images live next to its manifest, in a new repo (init NAME --path DIR)
cd "$T/work"
cv init tool --path "$T/work/tool"
assert_dir "$T/work/tool/.git"
assert_gitignored "$T/work/tool"
cv add --env tool python=3.12
cv rebuild --env tool
assert_status tool ok
assert_clean_of_cvenv "$T/work/tool"
cv unregister tool --delete --yes
assert_missing "$T/work/tool"

# ---------------------------------------------------------------------------
step "reproducibility: clone the project, rebuild with a fresh config and store"
# ---------------------------------------------------------------------------
git -C "$PROJ" add -A
git -C "$PROJ" commit -q -m "analysis env"
cv_out list --env analysis
PKGS1="$OUT"
mkdir -p "$T/work2"
git clone -q "$PROJ" "$T/work2/analysis"
(
    export CVENV_CONFIG_DIR="$T/config2" CVENV_STORE="$T/store2"
    cd "$T/work2/analysis"
    cv init .
    assert_eq "$(env_path analysis)" "$T/store2/analysis" "env path of the clone"
    cv rebuild
    assert_status analysis ok
    git diff --quiet HEAD -- pixi.lock pixi.toml ||
        fail "the rebuild in the clone changed pixi.lock/pixi.toml:"$'\n'"$(git diff HEAD | head -50)"
    cmp -s pixi.lock "$PROJ/pixi.lock" || fail "the clone's pixi.lock differs from the original"
    cv_out list --env analysis
    [ "$OUT" = "$PKGS1" ] ||
        fail "packages differ between original and clone:"$'\n'"$(diff <(echo "$PKGS1") <(echo "$OUT"))"
    "$T/store2/analysis/.cvenv/bin/python" -c "import six, iniconfig, toolz" ||
        fail "the clone's shim can't import the packages"
    st="$(git status --porcelain --untracked-files=all)"
    [ -z "$st" ] || fail "the clone's work tree is dirty after init + rebuild:"$'\n'"$st"
)

# ---------------------------------------------------------------------------
step "init --import environment.yml"
# ---------------------------------------------------------------------------
cd "$T/work"
cat >environment.yml <<'EOF'
name: legacy
channels:
  - conda-forge
dependencies:
  - python=3.12
  - six
  - pip
  - pip:
      - iniconfig==2.0.0
EOF
cv init legacy --import environment.yml
LEGACY="$STORE/legacy/pixi.toml"
assert_file "$LEGACY"
deps="$(toml_section "$LEGACY" dependencies)"
pypi="$(toml_section "$LEGACY" pypi-dependencies)"
grep -Eq '^python *= *"3\.12' <<<"$deps" || fail "[dependencies] lacks python 3.12:"$'\n'"$deps"
grep -Eq '^six *=' <<<"$deps" || fail "[dependencies] lacks six:"$'\n'"$deps"
grep -Eq '^iniconfig *= *"==2\.0\.0"' <<<"$pypi" ||
    fail "[pypi-dependencies] lacks iniconfig==2.0.0:"$'\n'"$pypi"
cv rebuild --env legacy
cv_out run --env legacy python -c "import six, importlib.metadata as m; print(m.version('iniconfig'))"
assert_eq "$OUT" "2.0.0" "iniconfig version in the imported env"

step "init --import requirements.txt, --cuda"
printf 'iniconfig==2.0.0\t# pinned\r\n# a comment\r\nsix \\\r\n  --hash=sha256:0000\r\n' >requirements.txt
cv init reqs --import requirements.txt
pypi="$(toml_section "$STORE/reqs/pixi.toml" pypi-dependencies)"
grep -Eq '^iniconfig *= *"==2\.0\.0"' <<<"$pypi" || fail "[pypi-dependencies] lacks iniconfig==2.0.0:"$'\n'"$pypi"
grep -Eq '^six *=' <<<"$pypi" || fail "[pypi-dependencies] lacks six:"$'\n'"$pypi"
# a failed import registers nothing and leaves no manifest behind (so init can be re-run)
printf -- '-r does-not-exist.txt\n' >broken.txt
expect_fail "does-not-exist.txt" init broken --import broken.txt
assert_unregistered broken
assert_missing "$STORE/broken/pixi.toml"
cv init gpu --cuda 12.0
assert_contains "$(toml_section "$STORE/gpu/pixi.toml" system-requirements)" 'cuda = "12.0"' "[system-requirements] of --cuda"
cv init gpu2 --import environment.yml --cuda 12.0
assert_eq "$(grep -c '^\[system-requirements\]' "$STORE/gpu2/pixi.toml")" 1 "[system-requirements] tables with --import + --cuda"
for n in reqs gpu gpu2; do cv unregister "$n" --delete --yes; done

# ---------------------------------------------------------------------------
step "a project directory with a space in its path; share it"
# ---------------------------------------------------------------------------
SPACED="$T/work/My Project"
mkdir -p "$SPACED"
cd "$SPACED"
cv init . python=3.12
cv rebuild
assert_status My-Project ok pixi
cv_out run --env My-Project python -c "import sys; print(sys.prefix != '')"
assert_eq "$OUT" True "python in a project with a space in its path"
SP_ENV="$STORE/My-Project"
mount_point_of() { "$BIN" info --env "$1" | sed -n 's/^mount point : \(.*\)  (.*/\1/p'; }
# (a mounted mount point can't be changed: release the one `cvenv run` made)
[ "$BACKEND" != squashfuse ] || unmount_below "$STORE/.cvenv-mnt"
cv share My-Project --group "$(id -gn)"
assert_group_bits "$SP_ENV" r x
assert_group_bits "$SP_ENV/.cvenv/image.json" r
grep -q '"share"' "$SP_ENV/.cvenv/env.json" || fail "cvenv share did not record the sharing in env.json"
[ "$BACKEND" != squashfuse ] || assert_group_bits "$(mount_point_of My-Project)" r w x
# rebuilt under a strict umask: still shared (re-applied, and rewrites keep modes)
(umask 077 && cv rebuild --env My-Project)
assert_group_bits "$SP_ENV/.cvenv/image.json" r
assert_group_bits "$SP_ENV/.cvenv/env.json" r
# the current squashfuse image file of My-Project
sqfs_of_sp() {
    echo "$SP_ENV/.cvenv/$(sed -n 's/^ *"squash_image": "\(.*\)",*$/\1/p' "$SP_ENV/.cvenv/image.json")"
}
if [ "$BACKEND" = squashfuse ]; then
    assert_group_bits "$(mount_point_of My-Project)" r w x
    assert_group_bits "$(sqfs_of_sp)" r
else
    assert_group_bits "$SP_ENV/.cvenv/image.sif" r
fi
if [ "$BACKEND" = squashfuse ]; then
    # --private releases an idle mount, so it can close the mount point too
    cv run --env My-Project python -c "pass"
fi
cv share My-Project --private
assert_no_group_bits "$SP_ENV"
grep -q '"share": null' "$SP_ENV/.cvenv/env.json" || fail "share --private did not record the env as private"
if [ "$BACKEND" = squashfuse ]; then
    # private, but enterable: fusermount3 mounts as root, which NFS root squashing treats as
    # another user
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "mode of a mount point made private"
    # private stays private, also under umask 0002 (where new directories are 0775)
    (umask 002 && cv rebuild --env My-Project)
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "mode of a private env's new mount point"

    step "legacy sharing (shared by cvenv <= 0.5.x: no record in env.json)"
    # what an older cvenv left: no "share" key, and the cvenv version in image.json
    as_built_by() {
        python3 - "$SP_ENV/.cvenv" "$1" <<'PY'
import json, sys
d, version = sys.argv[1], sys.argv[2]
for name, edit in (("env.json", lambda j: [j.pop(k, None) for k in ("share", "legacy_share")]),
                   ("image.json", lambda j: j.update(cvenv_version=version))):
    p = f"{d}/{name}"
    j = json.load(open(p))
    edit(j)
    json.dump(j, open(p, "w"), indent=2)
PY
    }
    # --world: also counts where the primary group is a user private group
    cv share My-Project --world
    as_built_by 0.5.4
    (umask 077 && cv rebuild --env My-Project)
    assert_group_bits "$(mount_point_of My-Project)" r w x
    # the new image too (no record: share::reapply doesn't run)
    assert_group_bits "$(sqfs_of_sp)" r
    if grep -q '"share"' "$SP_ENV/.cvenv/env.json"; then
        fail "a rebuild recorded sharing that cvenv share never recorded"
    fi
    grep -q '"legacy_share"' "$SP_ENV/.cvenv/env.json" ||
        fail "a rebuild of a legacy shared env did not record it, so the next one would close it"
    # recorded: applied without looking at the old mount point (which may be busy)
    unmount_below "$(dirname "$(mount_point_of My-Project)")"
    chmod 700 "$(mount_point_of My-Project)"
    (umask 077 && cv rebuild --env My-Project)
    assert_group_bits "$(mount_point_of My-Project)" r w x
    # shared by 0.5.x, then rebuilt by 0.6.1 (which kept the bits but recorded nothing)
    as_built_by 0.6.1
    printf '+ cvenv rebuild --env My-Project\n' >&2
    OUT="$(umask 077 && "$BIN" rebuild --env My-Project 2>&1)" || fail "cvenv rebuild failed: $OUT"
    assert_contains "$OUT" "has no recorded sharing" "warning for a legacy shared env"
    assert_group_bits "$(mount_point_of My-Project)" r w x
    # made private by cvenv 0.6.1 (no record either): stays private
    cv share My-Project --private
    as_built_by 0.6.1
    (umask 002 && cv rebuild --env My-Project)
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "mount point of an env made private by 0.6.1"
    # never shared by cvenv 0.5.x under umask 0022 (mount point 0755): not a share
    unmount_below "$(dirname "$(mount_point_of My-Project)")"
    chmod 755 "$(mount_point_of My-Project)"
    as_built_by 0.5.4
    cv rebuild --env My-Project
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "mount point of a private 0.5.x env"
    if grep -q '"legacy_share"' "$SP_ENV/.cvenv/env.json"; then
        fail "a private 0.5.x env was marked as shared"
    fi
fi
cd "$T/work"
cv unregister My-Project --delete --yes

step "a never-shared env rebuilt under umask 0002 gains no permissions"
before="$(mode_of "$STORE_ENV")"
(umask 002 && cv rebuild --env analysis)
assert_eq "$(mode_of "$STORE_ENV")" "$before" "mode of a never-shared env after a rebuild"
if grep -q '"share"' "$STORE_ENV/.cvenv/env.json"; then fail "a rebuild recorded sharing for a never-shared env"; fi

if [ "$BACKEND" = apptainer ]; then
    step "wrap an image with several --bin-dir"
    PREFIX_IN_IMAGE="$(sed -n 's/^ *"prefix": "\(.*\)",*$/\1/p' "$STORE_ENV/.cvenv/image.json")"
    [ -n "$PREFIX_IN_IMAGE" ] || fail "no prefix recorded in $STORE_ENV/.cvenv/image.json"
    cv wrap multi "$STORE_ENV/.cvenv/image.sif" --link --bin-dir /opt/cvenv/bin --bin-dir "$PREFIX_IN_IMAGE/bin"
    cv_out list --env multi
    assert_contains "$OUT" "/opt/cvenv/bin/pixi" "commands of a wrap with two --bin-dir"
    assert_contains "$OUT" "$PREFIX_IN_IMAGE/bin/python" "commands of a wrap with two --bin-dir"
    cv unregister multi --delete --yes
    # a relative image path is recorded absolute: rebuilding from elsewhere works
    (cd "$STORE_ENV/.cvenv" && cv wrap rel ./image.sif --link)
    (cd / && cv rebuild --env rel)
    cv unregister rel --delete --yes
fi

# ---------------------------------------------------------------------------
step "wrap-install --replace an existing conda env"
# ---------------------------------------------------------------------------
# a conda prefix made by pixi (much faster than conda create): <ws>/.pixi/envs/default
OLDWS="$T/work/oldproj"
mkdir -p "$OLDWS"
cat >"$OLDWS/pixi.toml" <<'EOF'
[workspace]
name = "oldproj"
channels = ["conda-forge"]
platforms = ["linux-64", "linux-aarch64"]

[dependencies]
python = "3.12.*"
six = "*"
EOF
cache="${CVENV_PIXI_CACHE:-$T/tmp/cvenv-$(id -un)/pixi-cache}"
PIXI_CACHE_DIR="$cache" RATTLER_CACHE_DIR="$cache" "$PIXI" install -q --manifest-path "$OLDWS/pixi.toml"
OLD="$OLDWS/.pixi/envs/default"
assert_dir "$OLD/conda-meta"
"$OLD/bin/python" -c "import six" || fail "the test conda env is broken before wrapping"
cv wrap-install oldenv "$OLD" --replace
assert_status oldenv ok wrap-install
# the original path now holds only the stub: a marker, and bin -> the env's shims
assert_stub() {
    local got
    got="$(cd "$OLD" && find . -mindepth 1 -maxdepth 1 | LC_ALL=C sort | tr '\n' ' ')"
    assert_eq "$got" "./.cvenv-wrapped ./bin " "contents of the replaced directory $OLD"
    [ -L "$OLD/bin" ] || fail "$OLD/bin is not a symlink to the shims"
}
assert_stub
backups=("$OLD".cvenv-orig-*)
[ -d "${backups[0]}" ] || fail "no backup $OLD.cvenv-orig-* of the original tree"
# old absolute paths keep working (scripts, kernels, shebangs)
OUT="$(cd / && "$OLD/bin/python" -c 'import six, sys; print(sys.prefix)')" ||
    fail "$OLD/bin/python no longer works after --replace"
assert_eq "$OUT" "$OLD" "sys.prefix via the original path"
cv_out run --env oldenv python -c "import six, sys; print(sys.prefix)"
assert_eq "$OUT" "$OLD" "sys.prefix via cvenv run"
# the original files can go: the env lives in its image now
rm -rf "${backups[@]}"
if [ "$BACKEND" = squashfuse ]; then
    unmount_below "$OLD"   # back to the bare stub: the next command mounts the image again
    assert_stub
fi
OUT="$(cd / && "$OLD/bin/python" -c 'import six; print("ok")')" ||
    fail "$OLD/bin/python stopped working once the backup was deleted"
assert_eq "$OUT" ok "original path after deleting the backup"

# ---------------------------------------------------------------------------
step "wrap-install, then --replace later; refusals; move a replaced env"
# ---------------------------------------------------------------------------
OLDWS2="$T/work/oldproj2"
mkdir -p "$OLDWS2"
cp "$OLDWS/pixi.toml" "$OLDWS2/pixi.toml"
PIXI_CACHE_DIR="$cache" RATTLER_CACHE_DIR="$cache" "$PIXI" install -q --manifest-path "$OLDWS2/pixi.toml"
OLD2="$OLDWS2/.pixi/envs/default"
cv_out wrap-install later "$OLD2"
assert_contains "$OUT" "--replace" "the advice after wrap-install without --replace"
assert_file "$OLD2/conda-meta/history"   # untouched
# a package installed after squashing: --replace must not silently drop it
sleep 1
SITE="$("$OLD2/bin/python" -c 'import sysconfig; print(sysconfig.get_paths()["purelib"])')"
assert_dir "$SITE"
mkdir "$SITE/e2e_fake-1.0.dist-info"
expect_fail "changed after it was squashed" wrap-install later "$OLD2" --replace
rmdir "$SITE/e2e_fake-1.0.dist-info"
if [ "$BACKEND" = squashfuse ]; then
    # the image is tried at the original path; if that fails, the original comes back
    # (a squashfuse that can't mount anything)
    if OUT="$(CVENV_SQUASHFUSE=/bin/false "$BIN" wrap-install later "$OLD2" --replace 2>&1)"; then
        fail "--replace succeeded although the image could not be mounted:"$'\n'"$OUT"
    fi
    assert_contains "$OUT" "the original tree was restored" "--replace when the image can't be mounted"
    assert_file "$OLD2/conda-meta/history"
    assert_missing "$OLD2/.cvenv-wrapped"
fi
# --replace reuses the squashed image: other build flags are refused, the recorded ones accepted
expect_fail "--bin-dir" wrap-install later "$OLD2" --bin-dir lib --replace
assert_file "$OLD2/conda-meta/history"   # refused before touching anything
cv wrap-install later "$OLD2" --bin-dir bin --replace
[ -f "$OLD2/.cvenv-wrapped" ] || fail "no stub at $OLD2 after the second --replace"
(cd / && "$OLD2/bin/python" -c "import six") || fail "$OLD2/bin/python does not work after --replace"
rm -rf "$OLD2".cvenv-orig-*
# the stub (possibly hidden by the mount the command above made) can't be re-squashed
expect_fail "nothing to" rebuild --env later
# moving the env re-points the stub (a mount on this node is released first)
cv move later "$T/work/later-moved"
# (checked before running anything: a mount over the stub would hide the link)
assert_contains "$(readlink "$OLD2/bin")" "$T/work/later-moved" "the stub's bin after cvenv move"
(cd / && "$OLD2/bin/python" -c "import six") || fail "$OLD2/bin/python does not work after cvenv move"
unmount_below "$OLD2"
cv unregister later --delete --yes

step "wrap-install: a tree moved away (empty directory left) is never re-squashed"
TINY="$T/work/tinytree"
mkdir -p "$TINY/bin"
printf '#!/bin/sh\necho tiny\n' >"$TINY/bin/tinyhello"
chmod +x "$TINY/bin/tinyhello"
cv wrap-install tiny "$TINY"
SQ="$STORE/tiny/.cvenv/install.sqfs"
size_before="$(stat -c %s "$SQ")"
mv "$TINY" "$TINY.away"
mkdir "$TINY"
expect_fail "nothing to" rebuild --env tiny
assert_eq "$(stat -c %s "$SQ")" "$size_before" "size of install.sqfs after the refused rebuild"
cv_out run --env tiny tinyhello
assert_eq "$OUT" tiny "a command of the moved-away tree, from its image"
unmount_below "$TINY"
cv unregister tiny --delete --yes
rm -rf "$TINY" "$TINY.away"

# ---------------------------------------------------------------------------
step "switching backends (only where both are installed)"
# ---------------------------------------------------------------------------
OTHER=""
if [ "$BACKEND" = squashfuse ] && command -v "${CVENV_APPTAINER:-apptainer}" >/dev/null; then
    OTHER=apptainer
elif [ "$BACKEND" = apptainer ] && command -v "${CVENV_SQUASHFUSE:-squashfuse_ll}" >/dev/null; then
    OTHER=squashfuse
fi
if [ -n "$OTHER" ]; then
    cv rebuild --env analysis --backend "$OTHER"
    assert_eq "$(env_row analysis | awk '{print $2, $3}')" "$OTHER ok" "backend and status after switching"
    cv run --env analysis python -c "import six, toolz"
    cv rebuild --env analysis --backend "$BACKEND"
    assert_status analysis ok
    cv run --env analysis python -c "import six, toolz"
else
    echo "e2e: only $BACKEND is installed here; skipping" >&2
fi

# ---------------------------------------------------------------------------
step "unregister --delete"
# ---------------------------------------------------------------------------
cv unregister scratch --delete --yes
assert_unregistered scratch
assert_missing "$STORE/scratch"
cv unregister legacy --delete --yes
assert_unregistered legacy
assert_missing "$STORE/legacy"
cv unregister analysis --delete --yes
assert_unregistered analysis
assert_missing "$STORE_ENV"
assert_file "$PROJ/pixi.toml"   # a project env's manifest is the user's: kept
assert_file "$PROJ/pixi.lock"
# the original path is a stub whose backup is gone: say so (not "restore from the backup"),
# and release the image mounted over it instead of leaving it until the mount timeout
cv_all unregister oldenv --delete --yes
assert_unregistered oldenv
assert_missing "$STORE/oldenv"
assert_contains "$OUT" "original files were already deleted" "unregister of a replaced env without backup"
if [ "$BACKEND" = squashfuse ] && awk -v m="$OLD" '$5 == m {f=1} END {exit !f}' /proc/self/mountinfo; then
    fail "$OLD is still mounted after its env was deleted"
fi

step "no known-bad warnings"
wait   # let the stderr tees finish
# (the last one: Apptainer when both APPTAINER_* and SINGULARITY_* variables are set)
for bad in "destination is already in the mount point list" "is not writable, proceeding with read-only" \
    "is set, but APPTAINER_"; do
    if grep -qF "$bad" "$T/stderr.log"; then
        fail "cvenv printed a known-bad warning: $(grep -F "$bad" "$T/stderr.log" | head -1)"
    fi
done

trap - ERR
printf '\n\033[1;32me2e: all checks passed (%s backend, %ss)\033[0m\n' "$BACKEND" "$((SECONDS - START))" >&2
