#!/usr/bin/env bash
# End-to-end runtime smoke test: drives a real cvenv binary against a real backend
# (squashfuse or Apptainer/SingularityCE) and real pixi. Pure CLI, manifest, JSON, config,
# shim/pip-guard, and permission/refusal logic lives in fast Rust tests (`pixi run test`).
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
#   CVENV_E2E_COMPRESSION  the compression image.json must record (zstd, lz4, gzip, or none)
#   CVENV_E2E_MOUNTS   squashfuse: whether mounts must be private or shared (default: either)
#   CVENV_E2E_ACTUAL_COMPRESSION  the compression the image has, if a mksquashfs wrapper
#                      changes it behind cvenv's back (default: what image.json records)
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
trap 'rc=$?; [ -e "${T:-/nonexistent}/.failed" ] && exit 1; fail "command failed (exit $rc): $BASH_COMMAND"' ERR

cv() {
    printf '+ cvenv %s\n' "$*" >&2
    "$BIN" "$@" 2> >(tee -a "$T/stderr.log" >&2) || fail "\`cvenv $*\` exited with $?"
}
cv_out() {
    printf '+ cvenv %s\n' "$*" >&2
    OUT="$("$BIN" "$@" 2> >(tee -a "$T/stderr.log" >&2))" || fail "\`cvenv $*\` exited with $?"
}

assert_file() { [ -f "$1" ] || fail "expected file $1"; }
assert_dir() { [ -d "$1" ] || fail "expected directory $1"; }
assert_missing() { [ ! -e "$1" ] && [ ! -L "$1" ] || fail "expected $1 not to exist"; }
assert_contains() {
    case "$1" in
        *"$2"*) ;;
        *) fail "$3: expected to find '$2' in:"$'\n'"$1" ;;
    esac
}
assert_eq() { [ "$1" = "$2" ] || fail "$3: expected '$2', got '$1'"; }

mode_of() { stat -c %a "$1"; }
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

env_row() {
    "$BIN" envs | sed 's/^[ *] //' | awk -v n="$1" '$1 == n {print $2, $3, $4}'
}
assert_status() {
    local row kind backend status
    row="$(env_row "$1")"
    [ -n "$row" ] || fail "env '$1' is not listed by \`cvenv envs\`:"$'\n'"$("$BIN" envs)"
    read -r kind backend status <<<"$row"
    assert_eq "$status" "$2" "status of '$1' in \`cvenv envs\`"
    [ "$status" = not ] || assert_eq "$backend" "$BACKEND" "backend of '$1' in \`cvenv envs\`"
    [ -z "${3:-}" ] || assert_eq "$kind" "$3" "kind of '$1' in \`cvenv envs\`"
}
assert_unregistered() { [ -z "$(env_row "$1")" ] || fail "env '$1' is still registered"; }

env_path() { "$BIN" info --env "$1" | sed -n 's/^path *: //p'; }
mount_point_of() { "$BIN" info --env "$1" | sed -n 's/^mount point : \(.*\)  (.*/\1/p'; }

# Unmount every FUSE mount below $1 (squashfuse images mounted by the test).
unmount_below() {
    local fm mnt
    fm="$(command -v fusermount3 || command -v fusermount || true)"
    [ -n "$fm" ] && [ -r /proc/self/mountinfo ] || return 0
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
    # the holders of private mount namespaces (they would only quit after mount-timeout)
    for p in "$T"/tmp/*/ns-*/pid; do
        [ -f "$p" ] && kill "$(cat "$p")" 2>/dev/null || true
    done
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
export GIT_CONFIG_NOSYSTEM=1
export GIT_CONFIG_GLOBAL="$T/gitconfig"
printf '[init]\n\tdefaultBranch = main\n' >"$GIT_CONFIG_GLOBAL"
export GIT_AUTHOR_NAME="cvenv e2e" GIT_AUTHOR_EMAIL="e2e@cvenv.invalid"
export GIT_COMMITTER_NAME="cvenv e2e" GIT_COMMITTER_EMAIL="e2e@cvenv.invalid"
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
step "pixi build: space in path, conda + PyPI deps, tasks, and companion env"
# ---------------------------------------------------------------------------
PROJ="$T/work/My Project"
mkdir -p "$PROJ"
git -C "$PROJ" init -q
cd "$PROJ"
cv init . python=3.12
case "$(uname -m)" in
    aarch64) HOST_PLATFORM=linux-aarch64 ;;
    *) HOST_PLATFORM=linux-64 ;;
esac
assert_contains "$(grep '^platforms' "$PROJ/pixi.toml")" "$HOST_PLATFORM" "platforms in new pixi.toml"
cv add six
cv add --pypi iniconfig
python3 - pixi.toml <<'EOF'
import sys
p = sys.argv[1]
s = open(p).read()
tasks = """[tasks]
answer = "python -c 'print(6 * 7)'"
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
STORE_ENV="$(env_path My-Project)"
assert_status My-Project ok pixi
assert_file "$PROJ/pixi.lock"
assert_dir "$STORE_ENV/.cvenv/companions/old/.cvenv"
# the image is compressed as image.json records, and as CI expects `auto` to pick
# (CVENV_E2E_COMPRESSION: zstd, lz4, gzip, or none for "the user's mksquashfs arguments")
python3 - "$STORE_ENV/.cvenv" "${CVENV_E2E_COMPRESSION-}" "${CVENV_E2E_ACTUAL_COMPRESSION-}" <<'PY' ||
import json, os, sys
art, want, want_actual = sys.argv[1:]
m = json.load(open(os.path.join(art, "image.json")))
recorded = m.get("compression") or "none"
img = os.path.join(art, m.get("squash_image") or "image.sif")
with open(img, "rb") as f:
    head = f.read(64 << 20)  # a SIF's squashfs partition follows its header and definition file
i = head.find(b"hsqs")
assert i >= 0, "no squashfs in %s" % img
actual = {1: "gzip", 4: "xz", 5: "lz4", 6: "zstd"}.get(int.from_bytes(head[i + 20:i + 22], "little"), "?")
assert actual == (want_actual or (actual if recorded == "none" else recorded)), \
    "image.json says %s, the image is %s" % (recorded, actual)
assert not want or recorded == want, "expected %s, got %s" % (want, recorded)
print("e2e: image compression %s (recorded: %s)" % (actual, recorded), file=sys.stderr)
PY
    fail "unexpected image compression"
# the build marked the conda packages it installed as used in the package cache (by name)
cv_out cache dir
python3 - "$PROJ/pixi.lock" "$OUT/pkgs" "$HOST_PLATFORM" <<'PY' || fail "packages not marked as used in the package cache"
import os, re, sys, time
lock, pkgs, plat = sys.argv[1:]
text = open(lock).read()
env = re.search(r"\n  default:\n(.*?)(?=\n  \S|\npackages:)", text, re.S).group(1)
sect = re.search(r"\n      %s:\n(.*?)(?=\n      [^-\s]|\Z)" % re.escape(plat), "\n" + env, re.S).group(1)
names = [re.sub(r"\.(conda|tar\.bz2)$", "", u.rsplit("/", 1)[1]) for u in re.findall(r"- conda: (\S+)", sect)]
assert names, "no conda packages in the lock"
stale = [n for n in names if not os.path.isdir(os.path.join(pkgs, n))
         or time.time() - os.path.getmtime(os.path.join(pkgs, n)) > 3600]
assert not stale, "not marked as used: %s" % stale[:5]
print("e2e: %d packages marked as used in the package cache" % len(names), file=sys.stderr)
PY

# ---------------------------------------------------------------------------
step "run, shims, activate, tasks, companions, and PATH/pixi-config isolation"
# ---------------------------------------------------------------------------
cv_out run --env My-Project python -c "import six, iniconfig, sys; print(sys.version_info[:2])"
assert_eq "$OUT" "(3, 12)" "python version via cvenv run"
# private mounts are invisible on the host; shared ones are listed in its mount table
if [ "$BACKEND" = squashfuse ] && [ -n "${CVENV_E2E_MOUNTS-}" ]; then
    MP="$(mount_point_of My-Project)"
    cv_out info --env My-Project --json
    state="$(python3 -c 'import json, sys; print(json.loads(sys.argv[1])["mount"]["state"])' "$OUT")"
    on_host="$(awk -v m="$MP" '$5 == m {f = 1} END {print f ? "yes" : "no"}' /proc/self/mountinfo)"
    case "$CVENV_E2E_MOUNTS:$state:$on_host" in
        private:private:no | shared:mounted:yes) ;;
        *) fail "expected a $CVENV_E2E_MOUNTS mount of $MP: cvenv info says '$state', on the host's mount table: $on_host" ;;
    esac
    echo "e2e: $CVENV_E2E_MOUNTS mounts" >&2
    if [ "$CVENV_E2E_MOUNTS" = private ]; then
        # a relative path from the working directory crosses into the private mount
        OUT="$(cd "$(dirname "$MP")" && "$BIN" run --env My-Project ls "$(basename "$MP")")"
        [ -n "$OUT" ] || fail "a relative path into $MP shows an empty directory inside the namespace"
        # a cvenv command run by one in the namespace mounts through its holder
        # shellcheck disable=SC2016 # expanded by the inner bash
        cv_out run --env My-Project bash -c '"$0" run --env My-Project python -c "print(42)"' "$BIN"
        assert_eq "$OUT" 42 "a nested cvenv command in the private namespace"
        # a mount made on the node after the namespace was created still shows up in it
        LATE="$T/work/late-mount"
        mkdir -p "$LATE"
        sq="${CVENV_SQUASHFUSE:-$(command -v squashfuse_ll || command -v squashfuse)}"
        images=("$STORE_ENV"/.cvenv/image-*.sqfs)
        "$sq" "${images[0]}" "$LATE"
        cv_out run --env My-Project ls "$LATE"
        [ -n "$OUT" ] || fail "a mount made on the node after the namespace's doesn't show up in it"
        fusermount3 -u "$LATE" 2>/dev/null || fusermount -u "$LATE"
    fi
fi
SHIM="$STORE_ENV/.cvenv/bin/python"
[ -x "$SHIM" ] || fail "shim $SHIM is missing"
(cd / && "$SHIM" -c "import six, iniconfig") || fail "the shim $SHIM can't import the packages"
OUT="$(cd / && "$SHIM" -c 'import sys; print(sys.executable)')"
if [ "$BACKEND" = apptainer ]; then
    assert_eq "$OUT" "$SHIM" "sys.executable via the shim"
else
    case "$OUT" in
        "$STORE/.cvenv-mnt/"*/bin/python) ;;
        *) fail "sys.executable via the shim: expected a path under $STORE/.cvenv-mnt, got $OUT" ;;
    esac
fi
"$BIN" run --env My-Project python -c "import sys; sys.exit(7)" && rc=0 || rc=$?
assert_eq "$rc" 7 "exit code of \`cvenv run\`"
(
    eval "$("$BIN" activate My-Project)"
    assert_eq "$(command -v python)" "$SHIM" "python on PATH after activate"
    python -c "import six, iniconfig" || fail "python after activate can't import the packages"
    assert_eq "${CVENV_ACTIVE:-}" My-Project "CVENV_ACTIVE after activate"
)

# Tasks, companion env execution, read-only task cache, and platform target filtering
cv_out run --env My-Project answer
assert_eq "$OUT" 42 "pixi task via cvenv run"
cv_out run --env My-Project true
assert_eq "$OUT" "" "win-64 target task ignored on linux"
cv_out run --env My-Project "echo a && echo b"
assert_eq "$OUT" $'a\nb' "quoted shell string through pixi"
cv_out run --env My-Project chain
assert_eq "$OUT" $'hello\nchained' "task with dependency"
cv_out run --env My-Project chain
assert_eq "$OUT" $'hello\nchained' "task with dependency (task cache in place)"
cv_out run --env My-Project main
assert_eq "$OUT" $'prep 11\nmain 12' "cross-env companion task"
cv_out run --env My-Project legacy
assert_eq "$OUT" "legacy 11" "task with default-environment"

# Hostile user pixi config must not move pixi's envs away from the image/mount point
HOSTILE="$T/hostile-home"
mkdir -p "$HOSTILE/.pixi" "$HOSTILE/.config/pixi"
printf 'detached-environments = "/nonexistent"\n' >"$HOSTILE/.pixi/config.toml"
cp "$HOSTILE/.pixi/config.toml" "$HOSTILE/.config/pixi/config.toml"
OUT="$(env -u PIXI_HOME -u XDG_CONFIG_HOME HOME="$HOSTILE" "$BIN" run --env My-Project answer)" ||
    fail "pixi task failed with detached-environments in user's pixi config"
assert_eq "$OUT" 42 "pixi task with hostile user pixi config"

# Another env's shims on PATH must not leak into this env's commands
FAKE="$T/other-env-shims"
mkdir -p "$FAKE"
ln -s "$BIN" "$FAKE/.cvenv-shim"
ln -s .cvenv-shim "$FAKE/cvenv-e2e-only-elsewhere"
OUT="$(CVENV_SHIM_DIR="$FAKE" PATH="$FAKE:$PATH" "$BIN" run --env My-Project \
    sh -c 'command -v cvenv-e2e-only-elsewhere || echo none')"
assert_eq "$OUT" none "command found only in another env's shims"

# ---------------------------------------------------------------------------
step "unset-env strips host values across run, shims, and shell"
# ---------------------------------------------------------------------------
cp pixi.toml "$T/pixi.toml.before-unset-env"
show_env='import os; print(os.environ.get("LD_LIBRARY_PATH", "") + "|" + os.environ.get("CVENV_E2E_HOST", "unset"))'
HOST_LD=/e2e/host/lib
BASE="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" run --env My-Project python -c "$show_env")" ||
    fail "cvenv run without unset-env failed"
assert_contains "$BASE" "|host" "CVENV_E2E_HOST without unset-env"
WANT="$(printf '%s' "${BASE%|*}" | tr ':' '\n' | { grep -vx -e "$HOST_LD" -e '' || true; } | paste -sd: -)|unset"
printf '\n[tool.cvenv]\nunset-env = ["LD_LIBRARY_PATH", "CVENV_E2E_HOST"]\n' >>pixi.toml
OUT="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" run --env My-Project python -c "$show_env")" ||
    fail "cvenv run with unset-env failed"
assert_eq "$OUT" "$WANT" "LD_LIBRARY_PATH|CVENV_E2E_HOST via cvenv run"
OUT="$(cd / && LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$SHIM" -c "$show_env")" ||
    fail "shim with unset-env failed"
assert_eq "$OUT" "$WANT" "LD_LIBRARY_PATH|CVENV_E2E_HOST via shim"
# shellcheck disable=SC2016 # expanded by the shell in the env
OUT="$(LD_LIBRARY_PATH=$HOST_LD CVENV_E2E_HOST=host "$BIN" shell --env My-Project -c 'echo "${CVENV_E2E_HOST-unset}"')" ||
    fail "cvenv shell with unset-env failed"
assert_eq "$OUT" unset "CVENV_E2E_HOST in cvenv shell"
assert_status My-Project ok pixi
cp "$T/pixi.toml.before-unset-env" pixi.toml

# ---------------------------------------------------------------------------
step "staleness: add marks stale, old image/tasks still run, rebuild updates"
# ---------------------------------------------------------------------------
cv add toolz
assert_status My-Project stale pixi
cv run --env My-Project python -c "import six"
cv_out run --env My-Project answer
assert_eq "$OUT" 42 "pixi task on a stale env"
# A never-shared env rebuilt under umask 0002 gains no permissions and records no share
before_mode="$(mode_of "$STORE_ENV")"
companion_meta="$STORE_ENV/.cvenv/companions/old/.cvenv/image.json"
cp "$companion_meta" "$T/old-image.json"
(umask 002 && cv rebuild)
assert_status My-Project ok pixi
# toolz is in the default feature only: the `old` companion's image stays as it was
cmp -s "$companion_meta" "$T/old-image.json" ||
    fail "rebuild rebuilt the 'old' companion although only the default feature changed"
assert_eq "$(mode_of "$STORE_ENV")" "$before_mode" "mode of a never-shared env after rebuild"
if grep -q '"share"' "$STORE_ENV/.cvenv/env.json"; then
    fail "rebuild recorded sharing for a never-shared env"
fi
cv run --env My-Project python -c "import toolz"
# Reproducibility: clone the locked project into a fresh config/store and rebuild
git -C "$PROJ" add -A
git -C "$PROJ" commit -q -m "project env"
cv_out list --env My-Project
PKGS1="$(printf '%s\n' "$OUT" | sed -n '/^Name[[:space:]]/,$p')"
[ -n "$PKGS1" ] || fail "empty package list for original env"
mkdir -p "$T/work2"
git clone -q "$PROJ" "$T/work2/My Project"
(
    export CVENV_CONFIG_DIR="$T/config2" CVENV_STORE="$T/store2"
    cd "$T/work2/My Project"
    cv init .
    cv rebuild
    assert_status My-Project ok pixi
    git diff --quiet HEAD -- pixi.lock pixi.toml ||
        fail "rebuild in clone changed pixi.lock/pixi.toml:"$'\n'"$(git diff HEAD | head -50)"
    cmp -s pixi.lock "$PROJ/pixi.lock" || fail "clone pixi.lock differs from original"
    cv_out list --env My-Project
    PKGS2="$(printf '%s\n' "$OUT" | sed -n '/^Name[[:space:]]/,$p')"
    assert_eq "$PKGS2" "$PKGS1" "packages between original and clone"
    st="$(git status --porcelain --untracked-files=all)"
    [ -z "$st" ] || fail "clone work tree dirty after init + rebuild:"$'\n'"$st"
)

# Real pixi --import smoke check (manifest generation only, no redundant rebuild)
cat >"$T/work/environment.yml" <<'EOF'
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
cv init legacy --import "$T/work/environment.yml"
assert_contains "$(cat "$STORE/legacy/pixi.toml")" "iniconfig" "imported environment.yml manifest"
cv unregister legacy --delete --yes

# ---------------------------------------------------------------------------
step "share across rebuilds, symlinked store, wrap (apptainer), and move"
# ---------------------------------------------------------------------------
[ "$BACKEND" != squashfuse ] || unmount_below "$STORE/.cvenv-mnt"
# `cvenv share` refuses envs the group couldn't reach: mktemp made $T private
chmod go+x "$T"
cv_out share My-Project --group "$(id -gn)" --check
assert_contains "$OUT" "ok       the env: $STORE_ENV" "share --check"
case "$OUT" in *blocked*) fail "share --check found problems:"$'\n'"$OUT" ;; esac
cv share My-Project --group "$(id -gn)"
assert_group_bits "$STORE_ENV" r x
assert_group_bits "$STORE_ENV/.cvenv/image.json" r
[ "$BACKEND" != squashfuse ] || assert_group_bits "$(mount_point_of My-Project)" r w x
# Rebuilt under strict umask 077: sharing is re-applied and image/metadata stay group-readable.
# --companions rebuilds the up-to-date `old` companion too, shared like the env.
cp "$companion_meta" "$T/old-image.json"
(umask 077 && cv rebuild --env My-Project --companions)
assert_group_bits "$STORE_ENV/.cvenv/image.json" r
assert_group_bits "$STORE_ENV/.cvenv/env.json" r
! cmp -s "$companion_meta" "$T/old-image.json" ||
    fail "rebuild --companions left the up-to-date 'old' companion as it was"
assert_group_bits "$companion_meta" r
if [ "$BACKEND" = squashfuse ]; then
    assert_group_bits "$(mount_point_of My-Project)" r w x
    sqfs="$STORE_ENV/.cvenv/$(sed -n 's/^ *"squash_image": "\(.*\)",*$/\1/p' "$STORE_ENV/.cvenv/image.json")"
    assert_group_bits "$sqfs" r
    # --private releases an active idle mount so it can close the mount point too
    cv run --env My-Project python -c "pass"
else
    assert_group_bits "$STORE_ENV/.cvenv/image.sif" r
fi
cv share My-Project --private
assert_no_group_bits "$STORE_ENV"
if [ "$BACKEND" = squashfuse ]; then
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "private mount point mode"
    # Private stays private across rebuilds, even under permissive umask 0002
    (umask 002 && cv rebuild --env My-Project)
    assert_eq "$(mode_of "$(mount_point_of My-Project)")" 711 "mode of a private env's new mount point"
fi

if [ "$BACKEND" = apptainer ]; then
    PREFIX_IN_IMAGE="$(sed -n 's/^ *"prefix": "\(.*\)",*$/\1/p' "$STORE_ENV/.cvenv/image.json")"
    [ -n "$PREFIX_IN_IMAGE" ] || fail "no prefix recorded in $STORE_ENV/.cvenv/image.json"
    cv wrap multi "$STORE_ENV/.cvenv/image.sif" --link --bin-dir /opt/cvenv/bin --bin-dir "$PREFIX_IN_IMAGE/bin"
    cv_out list --env multi
    assert_contains "$OUT" "/opt/cvenv/bin/pixi" "commands of a wrap with two --bin-dir"
    assert_contains "$OUT" "$PREFIX_IN_IMAGE/bin/python" "commands of a wrap with two --bin-dir"
    cv unregister multi --delete --yes
    # Relative image path is recorded absolute: rebuilding from elsewhere works
    (cd "$STORE_ENV/.cvenv" && cv wrap rel ./image.sif --link)
    (cd / && cv rebuild --env rel)
    cv unregister rel --delete --yes
fi

# External manifest: move relocates store dir + companion without rebuilding
built_before="$(sed -n 's/^ *"built_at": "\(.*\)",*$/\1/p' "$STORE_ENV/.cvenv/image.json")"
[ -n "$built_before" ] || fail "no built_at in $STORE_ENV/.cvenv/image.json"
cv move My-Project "$T/work/My-Project-env"
built_after="$(sed -n 's/^ *"built_at": "\(.*\)",*$/\1/p' "$T/work/My-Project-env/.cvenv/image.json")"
assert_eq "$built_after" "$built_before" "built_at after move (should not rebuild)"
cv_out run --env My-Project main
assert_eq "$OUT" $'prep 11\nmain 12' "cross-env task after move"

# Symlinked store + selection and move by real path
ln -s "$STORE" "$T/store-link"
CVENV_STORE="$T/store-link" cv init symenv bzip2
cv task add --env symenv answer "echo 42"
cv rebuild --env symenv
cv_out info --env "$STORE/symenv"
assert_contains "$OUT" "up to date" "env built through a symlinked store, selected by real path"
cv_out run --env symenv answer
assert_eq "$OUT" 42 "pixi task of an env built through a symlinked store"
if [ "$BACKEND" = apptainer ]; then
    OUT="$("$BIN" rebuild --env symenv --incremental 2>&1)" || fail "incremental rebuild via symlinked store failed:"$'\n'"$OUT"
    case "$OUT" in *"moved since"*) fail "--incremental refused a symlinked store path as moved" ;; esac
    cv_out run --env symenv answer
    assert_eq "$OUT" 42 "pixi task after incremental rebuild through symlinked store"
fi
cv move "$STORE/symenv" "$T/work/symenv-moved"
cv_out info --env symenv
assert_contains "$OUT" "$T/work/symenv-moved/pixi.toml" "manifest of an env moved by its real path"
assert_contains "$OUT" "up to date" "env with tasks after real-path move"
cv_out run --env symenv answer
assert_eq "$OUT" 42 "pixi task of an env moved by its real path"
cv unregister symenv --delete --yes
rm "$T/store-link"

# Switching backends (only where both are installed locally)
OTHER=""
if [ "$BACKEND" = squashfuse ] && command -v "${CVENV_APPTAINER:-apptainer}" >/dev/null; then
    OTHER=apptainer
elif [ "$BACKEND" = apptainer ] && command -v "${CVENV_SQUASHFUSE:-squashfuse_ll}" >/dev/null; then
    OTHER=squashfuse
fi
if [ -n "$OTHER" ]; then
    step "switching backends ($BACKEND -> $OTHER -> $BACKEND)"
    cv rebuild --env My-Project --backend "$OTHER"
    assert_eq "$(env_row My-Project | awk '{print $2, $3}')" "$OTHER ok" "backend and status after switch"
    cv run --env My-Project python -c "import six, iniconfig"
    cv rebuild --env My-Project --backend "$BACKEND"
    assert_status My-Project ok
fi

cd "$T/work"
cv unregister My-Project --delete --yes
assert_unregistered My-Project
assert_missing "$T/work/My-Project-env"
assert_file "$PROJ/pixi.toml"
assert_file "$PROJ/pixi.lock"

# ---------------------------------------------------------------------------
step "wrap-install --replace on a real conda env"
# ---------------------------------------------------------------------------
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
cv wrap-install oldenv "$OLD" --replace
assert_status oldenv ok wrap-install
assert_stub() {
    local got
    got="$(cd "$OLD" && find . -mindepth 1 -maxdepth 1 | LC_ALL=C sort | tr '\n' ' ')"
    assert_eq "$got" "./.cvenv-wrapped ./bin " "contents of the replaced directory $OLD"
    [ -L "$OLD/bin" ] || fail "$OLD/bin is not a symlink to the shims"
}
assert_stub
backups=("$OLD".cvenv-orig-*)
[ -d "${backups[0]}" ] || fail "no backup $OLD.cvenv-orig-* of the original tree"
OUT="$(cd / && "$OLD/bin/python" -c 'import six, sys; print(sys.prefix)')" ||
    fail "$OLD/bin/python failed after --replace"
assert_eq "$OUT" "$OLD" "sys.prefix via original path"
cv_out run --env oldenv python -c "import six, sys; print(sys.prefix)"
assert_eq "$OUT" "$OLD" "sys.prefix via cvenv run"
rm -rf "${backups[@]}"
if [ "$BACKEND" = squashfuse ]; then
    unmount_below "$OLD"
    assert_stub
fi
OUT="$(cd / && "$OLD/bin/python" -c 'import six; print("ok")')" ||
    fail "$OLD/bin/python stopped working after deleting backup"
assert_eq "$OUT" ok "original path after deleting backup"
cv unregister oldenv --delete --yes
assert_unregistered oldenv
if [ "$BACKEND" = squashfuse ] && awk -v m="$OLD" '$5 == m {f=1} END {exit !f}' /proc/self/mountinfo; then
    fail "$OLD is still mounted after its env was deleted"
fi

# ---------------------------------------------------------------------------
step "wrap-install rollback on mount failure and move of a replaced stub"
# ---------------------------------------------------------------------------
TINY="$T/work/tinytree"
mkdir -p "$TINY/bin"
printf '#!/bin/sh\necho tiny\n' >"$TINY/bin/tinyhello"
chmod +x "$TINY/bin/tinyhello"
cv wrap-install tiny "$TINY"
if [ "$BACKEND" = squashfuse ]; then
    if OUT="$(CVENV_SQUASHFUSE=/bin/false "$BIN" wrap-install tiny "$TINY" --replace 2>&1)"; then
        fail "--replace succeeded although image could not be mounted:"$'\n'"$OUT"
    fi
    assert_contains "$OUT" "the original tree was restored" "--replace rollback on mount failure"
    assert_file "$TINY/bin/tinyhello"
    assert_missing "$TINY/.cvenv-wrapped"
fi
cv wrap-install tiny "$TINY" --replace
rm -rf "$TINY".cvenv-orig-*
cv move tiny "$T/work/tiny-moved"
assert_contains "$(readlink "$TINY/bin")" "$T/work/tiny-moved" "stub bin link after cvenv move"
OUT="$(cd / && "$TINY/bin/tinyhello")" || fail "$TINY/bin/tinyhello failed after move"
assert_eq "$OUT" tiny "tinyhello after move"
unmount_below "$TINY"
cv unregister tiny --delete --yes

# ---------------------------------------------------------------------------
step "no known-bad warnings"
# ---------------------------------------------------------------------------
wait
for bad in "destination is already in the mount point list" "is not writable, proceeding with read-only" \
    "is set, but APPTAINER_"; do
    if grep -qF "$bad" "$T/stderr.log"; then
        fail "cvenv printed a known-bad warning: $(grep -F "$bad" "$T/stderr.log" | head -1)"
    fi
done

trap - ERR
printf '\n\033[1;32me2e: all checks passed (%s backend, %ss)\033[0m\n' "$BACKEND" "$((SECONDS - START))" >&2
