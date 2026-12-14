#!/usr/bin/env bash
# cvenv installer
#
#   ./installation.sh [options]
#   curl -fsSL https://raw.githubusercontent.com/amarchakitus/cvenv/main/installation.sh | bash
#
# Detects pixi, Apptainer, squashfuse and a job scheduler (Slurm or PBS), asks where envs
# should live (plus, with a job scheduler, the arguments for batch build jobs and whether builds
# run as batch jobs by default, and whether to set up your shell), shows the plan and installs
# after confirmation. Anything missing is installed into your home directory; no root needed.
# Safe to re-run: it upgrades cvenv and keeps your settings.
#
# Options
#   -y, --yes             no questions: use flags, current settings and defaults
#   --store DIR           where envs are created (default ~/.cvenv/envs)
#   --batch-args ARGS     job scheduler arguments for batch builds: sbatch's on Slurm (e.g.
#                         "-A myacct -p mypart"), qsub's on PBS (e.g. "-A myacct -q myqueue")
#   --no-batch-check      don't test them with the scheduler (Slurm: `sbatch --test-only`;
#                         PBS: a held test job, deleted at once)
#   --modify-rc, --no-modify-rc
#                         add cvenv to your shell rc (default: ask; with --yes: only
#                         update an existing cvenv block)
#   -h, --help            show this help
#
# Advanced
#   --prefix DIR          install location of bin/cvenv (default: this checkout, or ~/.cvenv)
#   --version vX.Y.Z      release to install (default: latest; X.Y.Z means vX.Y.Z)
#   --repo OWNER/NAME     GitHub repo with the releases (default: amarchakitus/cvenv)
#   --url URL, --binary FILE, --from-source, --keep-binary
#                         where the cvenv binary comes from (default: download the release);
#                         downloads (also --url) are verified against URL.sha256
#   --backend B           image backend: auto (default), apptainer or squashfuse
#   --pixi PATH, --apptainer PATH, --squashfuse PATH
#                         use these tools instead of the detected ones
#   --no-pixi-install, --no-squashfuse-install
#                         don't install missing tools
#   --build-tmpdir DIR    node-local scratch for builds (default /tmp)
#   --rebuild-mode MODE   where `cvenv rebuild` builds by default: local or batch
#   --rc-file FILE        shell rc to modify (default ~/.bashrc, or ~/.zshrc for zsh)
#
# Options that take a value also accept --option=VALUE.
#
# Machine settings go to <prefix>/etc/install.conf, user settings to ~/.config/cvenv/config.json.
set -euo pipefail

DEFAULT_GITHUB_REPO="${CVENV_GITHUB_REPO:-amarchakitus/cvenv}"

SRC_DIR=""
if [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
    SRC_DIR="$(cd -P "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

usage() {
    awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "${BASH_SOURCE[0]:-$0}" 2>/dev/null \
        || echo "see https://github.com/$DEFAULT_GITHUB_REPO"
}

# ---------------------------------------------------------------- arguments
YES=0
F_VERSION="" F_REPO="" F_URL="" F_BINARY="" F_SOURCE="" F_PREFIX="" F_STORE="" F_TMP=""
F_MODE="" F_BATCH="" F_BATCH_SET=0 F_RC="" F_RCFILE="" F_PIXI="" F_APPT="" F_SQFS="" F_BACKEND=""
PIXI_INSTALL=1 SQFS_INSTALL=1 BATCH_CHECK=1
need() { [ $# -ge 2 ] || { echo "option $1 needs a value (see --help)" >&2; exit 2; }; }
while [ $# -gt 0 ]; do
    case "$1" in  # --option=VALUE -> --option VALUE (only for options that take a value)
        --store=*|--batch-args=*|--prefix=*|--version=*|--repo=*|--url=*|--binary=*|--backend=*|\
        --pixi=*|--apptainer=*|--squashfuse=*|--build-tmpdir=*|--rebuild-mode=*|--rc-file=*)
            set -- "${1%%=*}" "${1#*=}" "${@:2}" ;;
    esac
    case "$1" in
        -y|--yes|--headless|--non-interactive) YES=1; shift ;;
        --store) need "$@"; F_STORE="$2"; shift 2 ;;
        --batch-args) need "$@"; F_BATCH="$2"; F_BATCH_SET=1; shift 2 ;;
        --no-batch-check) BATCH_CHECK=0; shift ;;
        --modify-rc) F_RC=yes; shift ;;
        --no-modify-rc) F_RC=no; shift ;;
        --prefix) need "$@"; F_PREFIX="$2"; shift 2 ;;
        --version) need "$@"; F_VERSION="$2"; shift 2 ;;
        --repo) need "$@"; F_REPO="$2"; shift 2 ;;
        --url) need "$@"; F_URL="$2"; F_SOURCE=url; shift 2 ;;
        --binary) need "$@"; F_BINARY="$2"; F_SOURCE=binary; shift 2 ;;
        --from-source) F_SOURCE=source; shift ;;
        --keep-binary) F_SOURCE=keep; shift ;;
        --backend) need "$@"; F_BACKEND="$2"; shift 2 ;;
        --pixi) need "$@"; F_PIXI="$2"; shift 2 ;;
        --apptainer) need "$@"; F_APPT="$2"; shift 2 ;;
        --squashfuse) need "$@"; F_SQFS="$2"; shift 2 ;;
        --no-pixi-install) PIXI_INSTALL=0; shift ;;
        --no-squashfuse-install) SQFS_INSTALL=0; shift ;;
        --build-tmpdir) need "$@"; F_TMP="$2"; shift 2 ;;
        --rebuild-mode) need "$@"; F_MODE="$2"; shift 2 ;;
        --rc-file) need "$@"; F_RCFILE="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done
case "$F_VERSION" in ""|v*|latest) ;; *) F_VERSION="v$F_VERSION" ;; esac  # 0.6.0 -> v0.6.0 (release tags)
case "$F_MODE" in ""|local|batch) ;; *) echo "--rebuild-mode must be local or batch" >&2; exit 2 ;; esac
case "$F_BACKEND" in ""|auto|apptainer|squashfuse) ;; *) echo "--backend must be auto, apptainer or squashfuse" >&2; exit 2 ;; esac

# ---------------------------------------------------------------- output / prompts
if [ -t 2 ] && [ -z "${NO_COLOR:-}" ]; then
    B=$'\033[1m' DIM=$'\033[2m' BLUE=$'\033[1;34m' GREEN=$'\033[32m' YEL=$'\033[33m' RED=$'\033[1;31m' R=$'\033[0m'
else
    B="" DIM="" BLUE="" GREEN="" YEL="" RED="" R=""
fi
section() { printf '\n%s%s%s\n' "$B" "$*" "$R" >&2; }
found()   { printf '  %s✔%s %-11s %s\n' "$GREEN" "$R" "$1" "$2" >&2; }
missing() { printf '  %s-%s %-11s %s%s%s\n' "$DIM" "$R" "$1" "$DIM" "$2" "$R" >&2; }
row()     { printf '  %-11s %s\n' "$1" "$2" >&2; }
step()    { printf '%s==>%s %s\n' "$BLUE" "$R" "$*" >&2; }
warn()    { printf '  %s! %s%s\n' "$YEL" "$*" "$R" >&2; }
fail()    { printf '%serror:%s %s\n' "$RED" "$R" "$*" >&2; exit 1; }

# Prompts read from the terminal, so they also work under `curl ... | bash`.
TTY=""
if [ "$YES" = 0 ]; then
    if { : </dev/tty >/dev/tty; } 2>/dev/null; then
        TTY=/dev/tty
    else
        YES=1
        printf 'No terminal available: installing with defaults (see --help for options).\n' >&2
    fi
fi

ask_value() {  # ask_value "Question" "default" -> answer on stdout ("-" clears)
    local a
    printf '  %s %s[%s]%s: ' "$1" "$DIM" "${2:-none}" "$R" >"$TTY"
    IFS= read -r a <"$TTY" || a=""
    if [ -z "$a" ]; then printf '%s' "$2"; elif [ "$a" = "-" ]; then printf ''; else printf '%s' "$a"; fi
}

ask_yn() {  # ask_yn "Question" y|n -> returns 0 for yes
    local a d="$2"
    printf '  %s %s[%s]%s ' "$1" "$DIM" "$([ "$d" = y ] && echo Y/n || echo y/N)" "$R" >"$TTY"
    IFS= read -r a <"$TTY" || a=""
    [[ "${a:-$d}" =~ ^[Yy] ]]
}

expand_path() {  # ~ and relative paths -> absolute
    local p="$1"
    # shellcheck disable=SC2088  # matching a literal "~" typed by the user
    case "$p" in "~") p="$HOME" ;; "~/"*) p="$HOME/${p#\~/}" ;; esac
    case "$p" in /*|"") ;; *) p="$PWD/$p" ;; esac
    printf '%s' "$p"
}

# shellcheck disable=SC2088  # printing a literal "~" for display
tildify() { case "$1" in "$HOME"/*) printf '~/%s' "${1#"$HOME"/}" ;; *) printf '%s' "$1" ;; esac; }

fetch() {  # fetch URL DEST
    if command -v curl >/dev/null; then curl -fsSL --retry 3 -o "$2" "$1"
    elif command -v wget >/dev/null; then wget -q -O "$2" "$1"
    else fail "curl or wget is needed to download"; fi
}

# ---------------------------------------------------------------- detection
[ "$(uname -s)" = Linux ] || fail "cvenv supports Linux only"
case "$(uname -m)" in
    x86_64|amd64) TRIPLE=x86_64-unknown-linux-gnu ;;
    aarch64|arm64) TRIPLE=aarch64-unknown-linux-gnu ;;
    *) TRIPLE="" ;;
esac

IN_CHECKOUT=0
[ -n "$SRC_DIR" ] && [ -f "$SRC_DIR/Cargo.toml" ] && [ -f "$SRC_DIR/src/main.rs" ] && IN_CHECKOUT=1

CFG_DIR="${CVENV_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/cvenv}"
cfg_get() {  # current value from ~/.config/cvenv/config.json (flat string values, one per line)
    # Read the file itself (`cvenv config get` would mix in install.conf and CVENV_* variables)
    # and decode JSON escapes in one pass, so values written back by `cfg set` stay the same.
    [ -f "$CFG_DIR/config.json" ] || return 0
    CFG_KEY="$1" awk '
        function jstr(s,    out, c, h, n) {  # decode the JSON string starting at s[P], up to its closing quote
            out = ""; OK = 0
            while (P <= length(s)) {
                c = substr(s, P++, 1)
                if (c == "\"") { OK = 1; return out }
                if (c == "\\") {
                    c = substr(s, P++, 1)
                    if (c == "n") c = "\n"; else if (c == "t") c = "\t"; else if (c == "r") c = "\r"
                    else if (c == "b") c = "\b"; else if (c == "f") c = "\f"
                    else if (c == "u") {  # serde_json only writes \u00XX (control characters)
                        h = tolower(substr(s, P, 4)); P += 4; n = 0
                        while (h != "") { n = n * 16 + index("0123456789abcdef", substr(h, 1, 1)) - 1; h = substr(h, 2) }
                        c = n > 0 && n < 128 ? sprintf("%c", n) : "\\u" substr(s, P - 4, 4)
                    }  # anything else (\" \\ \/) is the character itself
                }
                out = out c
            }
            return out
        }
        {
            P = index($0, "\""); if (!P || substr($0, 1, P - 1) ~ /[^ \t]/) next
            P++; k = jstr($0); if (!OK || k != ENVIRON["CFG_KEY"]) next
            rest = substr($0, P); if (rest !~ /^[ \t]*:[ \t]*"/) next
            P += index(rest, "\""); v = jstr($0)
            if (OK) { print v; exit }
        }' "$CFG_DIR/config.json"
}

PREFIX="$(expand_path "${F_PREFIX:-$([ "$IN_CHECKOUT" = 1 ] && echo "$SRC_DIR" || echo "${CVENV_PREFIX:-$HOME/.cvenv}")}")"
conf_get() {  # value from an existing <prefix>/etc/install.conf
    local f="$PREFIX/etc/install.conf"
    [ -f "$f" ] || return 0
    # shellcheck disable=SC1090  # install.conf path is only known at runtime
    ( set +u; . "$f" >/dev/null 2>&1; eval "printf '%s' \"\${$1:-}\"" )
}

detect_pixi() {
    local p="${F_PIXI:-$(command -v pixi || true)}"
    if [ -z "$p" ] && [ -x "${PIXI_HOME:-$HOME/.pixi}/bin/pixi" ]; then p="${PIXI_HOME:-$HOME/.pixi}/bin/pixi"; fi
    [ -n "$p" ] && readlink -f "$p" || true
}
detect_apptainer() {
    local p="${F_APPT:-$(command -v apptainer || command -v singularity || true)}" m
    if [ -z "$p" ]; then
        # HPC sites usually provide it as an environment module
        for m in apptainer singularity singularityce; do
            p="$(bash -lc "module load $m >/dev/null 2>&1 && { command -v apptainer || command -v singularity; }" 2>/dev/null | tail -n1 || true)"
            [ -n "$p" ] && break
        done
    fi
    printf '%s' "$p"
}
detect_squashfuse() {
    local p="${F_SQFS:-$(conf_get CVENV_INSTALL_SQUASHFUSE)}"
    [ -n "$p" ] && [ -x "$p" ] && { printf '%s' "$p"; return; }
    p="$(command -v squashfuse_ll || command -v squashfuse || true)"
    [ -z "$p" ] && p="$(bundled_squashfuse "$PREFIX/opt/squashfuse")"
    printf '%s' "$p"
}
bundled_squashfuse() {  # bundled_squashfuse DIR -> squashfuse unpacked into DIR by this script
    local f
    for f in "$1/usr/bin/squashfuse_ll" "$1/bin/squashfuse_ll" "$1/usr/bin/squashfuse" "$1/bin/squashfuse"; do
        if [ -x "$f" ]; then printf '%s' "$f"; return; fi
    done
}
fuse_ok() { [ -e /dev/fuse ] && { command -v fusermount3 >/dev/null || command -v fusermount >/dev/null; }; }
# what cvenv asks for in a build job before slurm-args / pbs-args (SLURM / PBS default_args in
# src/batch.rs)
SLURM_DEFAULT_ARGS=(--cpus-per-task=8 --mem=32G --time=02:00:00)
PBS_DEFAULT_ARGS=(-l select=1:ncpus=8:mem=32gb -l walltime=02:00:00)
split_words() {  # split_words STRING -> WORDS: the words cvenv makes of it (split_shell_words in src/util.rs)
    local s="$1" c n cur="" in=0 i=0
    WORDS=()
    while [ "$i" -lt "${#s}" ]; do
        c="${s:i:1}"; i=$((i + 1))
        case "$c" in
            "'") in=1
                 while [ "$i" -lt "${#s}" ]; do c="${s:i:1}"; i=$((i + 1)); [ "$c" = "'" ] && break; cur+="$c"; done ;;
            '"') in=1
                 while [ "$i" -lt "${#s}" ]; do
                     c="${s:i:1}"; i=$((i + 1))
                     case "$c" in
                         '"') break ;;
                         "\\") n="${s:i:1}"
                              case "$n" in
                                  '"'|"\\"|'$'|'`') cur+="$n"; i=$((i + 1)) ;;
                                  $'\n') i=$((i + 1)) ;;
                                  *) cur+="\\" ;;
                              esac ;;
                         *) cur+="$c" ;;
                     esac
                 done ;;
            "\\") in=1; n="${s:i:1}"; i=$((i + 1)); [ "$n" = $'\n' ] || cur+="$n" ;;
            [[:space:]]) if [ "$in" = 1 ]; then WORDS+=("$cur"); cur=""; in=0; fi ;;
            *) in=1; cur+="$c" ;;
        esac
    done
    if [ "$in" = 1 ]; then WORDS+=("$cur"); fi
}
LEFT_TEST_JOB="if \`qstat -u \$USER\` lists a held cvenv-check job, delete it with \`qdel ID\`"
batch_check() {  # batch_check ARGS: does the job scheduler accept a build job with ARGS?
    local out rc=0 how job="" defaults
    split_words "$1"
    # (${WORDS[@]+...}: bash before 4.4 calls an empty array unbound under set -u)
    if [ "$SCHED" = slurm ]; then
        how="sbatch --test-only" defaults="${SLURM_DEFAULT_ARGS[*]}"  # submits nothing
        out="$(timeout 30 sbatch --test-only "${SLURM_DEFAULT_ARGS[@]}" ${WORDS[@]+"${WORDS[@]}"} --wrap=true 2>&1)" || rc=$?
    else
        how=qsub defaults="${PBS_DEFAULT_ARGS[*]}"  # no dry run: a held job, deleted below
        out="$(timeout 30 qsub -h -N cvenv-check "${PBS_DEFAULT_ARGS[@]}" ${WORDS[@]+"${WORDS[@]}"} -- /bin/true 2>&1)" || rc=$?
        if [ "$rc" = 0 ]; then
            # the last line that is a job id (pbs_job_id in src/batch.rs)
            job="$(printf '%s\n' "$out" | awk 'NF == 1 && $1 ~ /^[0-9]/ { j = $1 } END { print j }')"
            [ -n "$job" ] || warn "qsub printed no job id for its held test job: $LEFT_TEST_JOB"
            out=""
        fi
    fi
    out="$(printf '%s\n' "$out" | awk -v t="$SUBMIT" 'NF { sub("^" t ": ", ""); sub(/^error: /, ""); printf "%s%s", (n++ ? "; " : ""), $0 }')"
    if [ "$rc" = 0 ]; then
        if [ -n "$job" ]; then
            if qdel "$job" >/dev/null 2>&1; then out="held test job $job, deleted again"
            else warn "qsub's held test job $job could not be deleted: run \`qdel $job\`"; fi
        fi
        found batch "$how accepts these arguments${out:+ ($out)}"
    elif [ "$rc" = 124 ]; then
        warn "$how did not answer within 30s: the arguments were not checked"
        [ "$SCHED" = slurm ] || warn "$LEFT_TEST_JOB"
    else
        warn "$how rejects a build job with these arguments: ${out:-exit status $rc}"
        warn "(cvenv asks for $defaults first; your arguments can override that)"
        return 1
    fi
}
can_fetch_squashfuse() { command -v apt-get >/dev/null && command -v dpkg-deb >/dev/null && apt-cache show squashfuse >/dev/null 2>&1; }

PIXI="$(detect_pixi)"
APPT="$(detect_apptainer)"
SQFS="$(detect_squashfuse)"
# the job scheduler, as cvenv finds it (Slurm first: some Slurm clusters have a qsub wrapper)
SCHED="" SUBMIT="" EXAMPLE=""
if command -v sbatch >/dev/null; then SCHED=slurm SUBMIT=sbatch EXAMPLE="-A acct -p partition"
elif command -v qsub >/dev/null; then SCHED=pbs SUBMIT=qsub EXAMPLE="-A acct -q queue"; fi
BATCH_CHECKED=0
INSTALLED=""
[ -x "$PREFIX/bin/cvenv" ] && INSTALLED="$("$PREFIX/bin/cvenv" --version 2>/dev/null || true)"

# ---------------------------------------------------------------- decisions (no questions)
REPO_SLUG="${F_REPO:-$DEFAULT_GITHUB_REPO}"
VERSION="${F_VERSION:-latest}"
URL="$F_URL"
BINARY="$(expand_path "$F_BINARY")"
SOURCE="${F_SOURCE:-download}"
BACKEND="${F_BACKEND:-$(cfg_get backend)}"; BACKEND="${BACKEND:-auto}"
# flag > env var > user config (`cvenv config set build-tmpdir`) > install.conf of a previous run > /tmp
BUILD_TMP="${F_TMP:-${CVENV_BUILD_TMPDIR:-$(cfg_get build-tmpdir)}}"; BUILD_TMP="${BUILD_TMP:-$(conf_get CVENV_INSTALL_BUILD_TMPDIR)}"
BUILD_TMP="$(expand_path "${BUILD_TMP:-/tmp}")"
MODE="${F_MODE:-$(cfg_get rebuild-mode)}"; MODE="$(printf '%s' "${MODE:-local}" | tr '[:upper:]' '[:lower:]')"
[ "$MODE" = slurm ] && MODE="batch"  # (written by releases before `batch`)
STORE="$(expand_path "${F_STORE:-$(cfg_get store)}")"; STORE="${STORE:-$HOME/.cvenv/envs}"
# the scheduler's own setting: one cvenv config may serve clusters with different schedulers
ARGS_KEY="${SCHED:+$SCHED-args}"
if [ "$F_BATCH_SET" = 1 ]; then BATCH_ARGS="$F_BATCH"; else BATCH_ARGS="${ARGS_KEY:+$(cfg_get "$ARGS_KEY")}"; fi
RCFILE="$(expand_path "${F_RCFILE:-$HOME/.bashrc}")"
[ -z "$F_RCFILE" ] && [ "${SHELL##*/}" = zsh ] && RCFILE="$HOME/.zshrc"
RC_HAS_BLOCK=0; grep -qF "# >>> cvenv >>>" "$RCFILE" 2>/dev/null && RC_HAS_BLOCK=1
# the shell integration is for bash and zsh: other login shells (tcsh, fish, ...) never read ~/.bashrc
LOGIN_SHELL="${SHELL##*/}"
case "$LOGIN_SHELL" in ""|bash|zsh) OTHER_SHELL="" ;; *) OTHER_SHELL="$LOGIN_SHELL" ;; esac
# with --yes, a block added earlier is kept up to date (it may point at an old location)
if [ -n "$F_RC" ]; then MODIFY_RC="$F_RC"
elif [ -n "$OTHER_SHELL" ] && [ -z "$F_RCFILE" ]; then MODIFY_RC=no
elif [ "$YES" = 1 ]; then MODIFY_RC=$([ "$RC_HAS_BLOCK" = 1 ] && echo yes || echo no)
else MODIFY_RC=ask; fi

INSTALL_PIXI=0
if [ -z "$PIXI" ]; then
    [ "$PIXI_INSTALL" = 1 ] || fail "pixi was not found; install it or pass --pixi PATH"
    INSTALL_PIXI=1
fi
INSTALL_SQFS=0
if [ -z "$SQFS" ] && [ "$SQFS_INSTALL" = 1 ] && fuse_ok && can_fetch_squashfuse; then
    if { [ -z "$APPT" ] && [ "$BACKEND" != apptainer ]; } || [ "$BACKEND" = squashfuse ]; then INSTALL_SQFS=1; fi
fi

# what builds will use
if [ "$BACKEND" = apptainer ] || { [ "$BACKEND" = auto ] && [ -n "$APPT" ]; }; then
    USES=apptainer
elif [ -n "$SQFS" ] || [ "$INSTALL_SQFS" = 1 ]; then
    USES=squashfuse
else
    USES=none
fi

# fail early on impossible flag combinations
case "$SOURCE" in
    download) [ -n "$REPO_SLUG" ] || fail "no GitHub repo for the download (--repo OWNER/NAME)"
              [ -n "$TRIPLE" ] || [ "$IN_CHECKOUT" = 1 ] || fail "no prebuilt binary for $(uname -m); use --from-source in a checkout" ;;
    binary) [ -f "$BINARY" ] || fail "binary not found: $BINARY" ;;
    source) [ "$IN_CHECKOUT" = 1 ] || fail "--from-source needs a git checkout of cvenv" ;;
    keep) [ -n "$INSTALLED" ] || fail "--keep-binary: no working cvenv in $PREFIX/bin" ;;
esac
[ "$F_BATCH_SET" = 0 ] || [ -n "$SCHED" ] || fail "--batch-args: no job scheduler (sbatch or qsub) found here"
[ -z "$APPT" ] || [ -x "$APPT" ] || fail "apptainer not executable: $APPT"
[ -z "$SQFS" ] || [ -x "$SQFS" ] || fail "squashfuse not executable: $SQFS"
mkdir -p "$BUILD_TMP" 2>/dev/null && [ -w "$BUILD_TMP" ] || fail "build scratch not writable: $BUILD_TMP (--build-tmpdir DIR)"

# ---------------------------------------------------------------- what we found
printf '%scvenv installer%s\n' "$B" "$R" >&2
section "Detected"
if [ -n "$PIXI" ]; then found pixi "$(tildify "$PIXI") ($("$PIXI" --version 2>/dev/null | awk '{print $2}'))"; else missing pixi "not found (will be installed to ~/.pixi/bin)"; fi
if [ -n "$APPT" ]; then found apptainer "$APPT"; else missing apptainer "not found"; fi
if [ -n "$SQFS" ]; then found squashfuse "$(tildify "$SQFS")"
elif [ "$INSTALL_SQFS" = 1 ]; then missing squashfuse "not found (will be fetched, no root needed)"
else missing squashfuse "not found"; fi
case "$SCHED" in
    slurm) found scheduler "Slurm ($(command -v sbatch))" ;;
    pbs) found scheduler "PBS ($(command -v qsub))" ;;
esac
case "$USES" in
    apptainer) found backend "apptainer$([ "$BACKEND" = auto ] && echo " (auto)")" ;;
    squashfuse) found backend "squashfuse$([ "$BACKEND" = auto ] && echo " (auto: no Apptainer)")" ;;
    none) warn "no backend: install Apptainer, or squashfuse with FUSE, to build envs"
          if ! fuse_ok; then
              warn "squashfuse needs FUSE (/dev/fuse and fusermount), which this machine lacks: ask your admins for Apptainer"
          else
              if [ "$SQFS_INSTALL" = 1 ]; then
                  warn "squashfuse is only fetched automatically on Debian/Ubuntu (apt)"
              fi
              warn "get it with \`pixi global install squashfuse\` (or load Apptainer, e.g. \`module load apptainer\`),"
              warn "then run this installer again"
          fi ;;
esac
[ -n "$INSTALLED" ] && found installed "$(tildify "$PREFIX/bin/cvenv") ($INSTALLED)"

# ---------------------------------------------------------------- the questions
if [ "$YES" = 0 ]; then
    echo >"$TTY"
    [ -n "$F_STORE" ] || STORE="$(expand_path "$(ask_value "Where should envs be stored?" "$(tildify "$STORE")")")"
    if [ -n "$SCHED" ] && [ "$F_BATCH_SET" = 0 ]; then
        while :; do
            BATCH_ARGS="$(ask_value "$SUBMIT arguments for batch build jobs (e.g. $EXAMPLE)" "$BATCH_ARGS")"
            [ "$BATCH_CHECK" = 1 ] || break
            BATCH_CHECKED=1
            batch_check "$BATCH_ARGS" && break
            ask_yn "Change the $SUBMIT arguments?" y || break
        done
    fi
    if [ -n "$SCHED" ] && [ -z "$F_MODE" ]; then
        if ask_yn "Build envs as batch jobs by default?" "$([ "$MODE" = batch ] && echo y || echo n)"; then MODE="batch"; else MODE="local"; fi
    fi
    if [ "$MODIFY_RC" = ask ]; then
        if ask_yn "$([ "$RC_HAS_BLOCK" = 1 ] && echo Update || echo Add) cvenv in $(tildify "$RCFILE")?" y; then MODIFY_RC=yes; else MODIFY_RC=no; fi
    fi
fi
[ -n "$STORE" ] || fail "the env store can't be empty"

# ---------------------------------------------------------------- plan
case "$SOURCE" in
    download) SRC_DESC="$([ "$VERSION" = latest ] && echo "latest release" || echo "release $VERSION")$([ "$REPO_SLUG" = "$DEFAULT_GITHUB_REPO" ] || echo " of $REPO_SLUG")" ;;
    url) SRC_DESC="from $URL" ;;
    binary) SRC_DESC="copy of $BINARY" ;;
    source) SRC_DESC="built from this checkout" ;;
    keep) SRC_DESC="keep $INSTALLED" ;;
esac
section "Plan"
row install "$(tildify "$PREFIX/bin/cvenv") ($SRC_DESC)"
[ "$INSTALL_PIXI" = 1 ] && row pixi "install to ~/.pixi/bin"
[ "$INSTALL_SQFS" = 1 ] && row squashfuse "fetch into $(tildify "$PREFIX/opt/squashfuse")"
row store "$(tildify "$STORE")"
if [ -n "$SCHED" ]; then
    if [ "$MODE" = batch ]; then row batch "builds run as batch jobs: $SUBMIT ${BATCH_ARGS:-(no extra arguments)}"
    else row batch "\`cvenv rebuild --batch\` uses: $SUBMIT ${BATCH_ARGS:-(no extra arguments)}"; fi
    # checked here unless the question above did (a rejection only warns: the arguments are still saved)
    if [ "$BATCH_CHECK" = 1 ] && [ "$BATCH_CHECKED" = 0 ]; then batch_check "$BATCH_ARGS" || true; fi
fi
case "$MODIFY_RC" in
    yes) row "shell rc" "$([ "$RC_HAS_BLOCK" = 1 ] && echo update || echo add to) $(tildify "$RCFILE")" ;;
    *) row "shell rc" "leave alone$([ -n "$OTHER_SHELL" ] && echo " (login shell $OTHER_SHELL: the integration is for bash and zsh)")" ;;
esac
[ -n "$OTHER_SHELL" ] && [ "$MODIFY_RC" = yes ] && [ -z "$F_RCFILE" ] && warn "your login shell is $OTHER_SHELL, which doesn't read $(tildify "$RCFILE")"
case "$(stat -f -c %T "$BUILD_TMP" 2>/dev/null || echo '?')" in
    nfs*|gpfs|lustre|beegfs*|ceph*) warn "$BUILD_TMP is a shared filesystem: builds will be slow there (--build-tmpdir DIR)" ;;
esac
[ "$MODE" = batch ] && [ -z "$SCHED" ] && warn "builds run as batch jobs, but no job scheduler (sbatch or qsub) was found here"

if [ "$YES" = 0 ]; then
    echo >"$TTY"
    ask_yn "Proceed?" y || { echo "Nothing was changed." >&2; exit 1; }
fi
echo >&2

# ================================================================= apply
mkdir -p "$PREFIX/bin" "$PREFIX/etc"
PREFIX="$(cd -P "$PREFIX" && pwd)"
CVENV="$PREFIX/bin/cvenv"
CONF="$PREFIX/etc/install.conf"

# node-local scratch for every cache used below - never $HOME or the repo
SCRATCH="$BUILD_TMP/cvenv-${USER:-$(id -u)}"
mkdir -p "$SCRATCH" && chmod 700 "$SCRATCH"
export PIXI_CACHE_DIR="${PIXI_CACHE_DIR:-$SCRATCH/pixi-cache}"
export CVENV_BUILD_TMPDIR="$BUILD_TMP"

if [ "$INSTALL_PIXI" = 1 ]; then
    step "Installing pixi"
    command -v curl >/dev/null || fail "curl is needed to install pixi"
    curl -fsSL https://pixi.sh/install.sh | PIXI_NO_PATH_UPDATE=1 bash >/dev/null
    PIXI="${PIXI_HOME:-$HOME/.pixi}/bin/pixi"
    [ -x "$PIXI" ] || fail "pixi installation failed"
fi
PIXI="$(readlink -f "$PIXI")"

if [ "$INSTALL_SQFS" = 1 ]; then
    # The distro's squashfuse plus the libraries this machine lacks, unpacked into the
    # prefix: `apt-get download` and `dpkg-deb -x` need no root (cvenv sets LD_LIBRARY_PATH).
    step "Fetching squashfuse"
    SQ_DIR="$PREFIX/opt/squashfuse"
    sq_tmp="$(mktemp -d "$SCRATCH/squashfuse-XXXXXX")"
    # (Pre)Depends, recursively from squashfuse, skipping what the host has: an OR-group
    # (`|Depends:` lines up to the next plain one) is skipped if any of its packages is
    # installed, else its first non-virtual (not <name>) package is taken, and only the
    # packages taken are followed further.
    sq_deps="$(apt-cache depends --recurse --no-recommends --no-suggests --no-conflicts --no-breaks \
                   --no-replaces --no-enhances squashfuse 2>/dev/null || true)"
    sq_have=""
    for p in $(printf '%s\n' "$sq_deps" | awk '$1 ~ /^[|]?(Pre)?Depends:$/ && $2 !~ /^</ {print $2}' | sort -u); do
        case "$(dpkg-query -W -f='${Status}' "$p" 2>/dev/null || true)" in *"install ok installed"*) sq_have="$sq_have $p" ;; esac
    done
    sq_pkgs="squashfuse$(printf '%s\n' "$sq_deps" | awk -v have="$sq_have" '
        /^[^ \t]/ { pkg = $1; grouped = 0; next }  # "pkg" starts the block of its dependencies
        $1 ~ /^[|]?(Pre)?Depends:$/ {
            if (!grouped) n = ++ngroups[pkg]
            alts[pkg, n] = alts[pkg, n] " " $2
            grouped = ($1 ~ /^[|]/)  # "|Depends: a" is OR-ed with the next dependency line
        }
        END {
            split(have, h, " "); for (i in h) installed[h[i]] = 1
            queue[1] = "squashfuse"; taken["squashfuse"] = 1; nq = 1
            for (qi = 1; qi <= nq; qi++) {
                pkg = queue[qi]
                for (g = 1; g <= ngroups[pkg]; g++) {
                    m = split(alts[pkg, g], a, " "); pick = ""
                    for (i = 1; i <= m; i++) {
                        if (a[i] in installed) { pick = ""; break }
                        if (pick == "" && a[i] !~ /^</) pick = a[i]
                    }
                    if (pick != "" && !(pick in taken)) { taken[pick] = 1; queue[++nq] = pick; out = out " " pick }
                }
            }
            printf "%s", out
        }')"
    # shellcheck disable=SC2086  # $sq_pkgs is a space-separated package list
    ( cd "$sq_tmp" && apt-get download $sq_pkgs >/dev/null ) || { rm -rf "$sq_tmp"; fail "apt-get download $sq_pkgs failed"; }
    rm -rf "$SQ_DIR"; mkdir -p "$SQ_DIR"
    for f in "$sq_tmp"/*.deb; do dpkg-deb -x "$f" "$SQ_DIR"; done
    rm -rf "$sq_tmp"
    SQFS="$(bundled_squashfuse "$SQ_DIR")"
    [ -n "$SQFS" ] || fail "the fetched packages have no squashfuse_ll or squashfuse in $SQ_DIR/usr/bin or $SQ_DIR/bin"
    triple="$(uname -m)-linux-gnu"
    sq_out="$(LD_LIBRARY_PATH="$SQ_DIR/usr/lib/$triple:$SQ_DIR/lib/$triple${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" "$SQFS" --help 2>&1 || true)"
    case "$sq_out" in *squashfuse*) ;; *) fail "the fetched squashfuse does not run ($SQFS): $sq_out" ;; esac
fi

install_bin() {  # install_bin FILE
    chmod 755 "$1"
    "$1" --version >/dev/null 2>&1 || { rm -f "$1"; fail "$1 does not run on this machine"; }
    mv -f "$1" "$CVENV"
}
build_from_source() {
    # The Rust toolchain comes from the checkout's pixi.toml. Its env is detached to
    # node-local scratch (thousands of files); only the final binary lands in bin/.
    ( cd "$SRC_DIR" && "$PIXI" config set --local detached-environments "$SCRATCH/pixi-envs" >/dev/null )
    ( cd "$SRC_DIR" && "$PIXI" run build >&2 ) || fail "building cvenv failed"
    if [ "$(readlink -f "$SRC_DIR/bin/cvenv")" != "$(readlink -f "$CVENV" 2>/dev/null || echo x)" ]; then
        cp "$SRC_DIR/bin/cvenv" "$CVENV.new" && install_bin "$CVENV.new"
    fi
}
case "$SOURCE" in
    source)
        step "Building cvenv from source"
        build_from_source ;;
    binary)
        step "Installing cvenv"
        cp "$BINARY" "$CVENV.new" && install_bin "$CVENV.new" ;;
    keep)
        "$CVENV" --version >/dev/null 2>&1 || fail "$CVENV does not run" ;;
    download|url)
        step "Downloading cvenv"
        if [ -z "$URL" ]; then
            if [ "$VERSION" = latest ]; then
                URL="https://github.com/$REPO_SLUG/releases/latest/download/cvenv-$TRIPLE"
            else
                URL="https://github.com/$REPO_SLUG/releases/download/$VERSION/cvenv-$TRIPLE"
            fi
        fi
        if [ -n "$TRIPLE$F_URL" ] && fetch "$URL" "$CVENV.new" 2>/dev/null; then
            # like `cvenv self-update`: never install a download without a matching checksum
            # (to install an unverified file anyway, download it yourself and use --binary FILE)
            if ! fetch "$URL.sha256" "$CVENV.sha256" 2>/dev/null; then
                rm -f "$CVENV.new" "$CVENV.sha256"
                fail "no checksum at $URL.sha256; refusing to install an unverified binary (to install it anyway, download it yourself and use --binary FILE)"
            fi
            want="$(awk '{print tolower($1); exit}' "$CVENV.sha256")"; got="$(sha256sum "$CVENV.new" | awk '{print $1}')"
            rm -f "$CVENV.sha256"
            [ "$want" = "$got" ] || { rm -f "$CVENV.new"; fail "checksum mismatch for $URL (expected ${want:-nothing}, got $got)"; }
            install_bin "$CVENV.new"
        elif [ "$SOURCE" = download ] && [ -z "$F_SOURCE$F_VERSION$F_REPO" ] && [ "$IN_CHECKOUT" = 1 ]; then
            rm -f "$CVENV.new"
            warn "download failed ($URL); building from this checkout instead"
            build_from_source
        else
            rm -f "$CVENV.new"
            fail "download failed ($URL)"
        fi ;;
esac

step "Saving settings"
APPT_CONF=""
if [ -n "$APPT" ]; then
    APPT_CONF="$("$APPT" buildcfg 2>/dev/null | sed -n 's/^\(APPTAINER\|SINGULARITY\)_CONF_FILE=//p' | head -n1 || true)"
    [ -n "$APPT_CONF" ] && [ -f "$APPT_CONF" ] || APPT_CONF=""
    n="$(cat /proc/sys/user/max_user_namespaces 2>/dev/null || echo 0)"
    [ "$n" -gt 0 ] 2>/dev/null || warn "user namespaces look disabled: Apptainer builds may need fakeroot or --backend squashfuse"
fi
cat > "$CONF" <<EOF
# Written by installation.sh on $(hostname) at $(date). Machine-local; do not commit.
# Precedence: CVENV_* env vars > ~/.config/cvenv/config.json (cvenv config set) > this file.
export CVENV_INSTALL_PIXI=$(printf '%q' "$PIXI")
export CVENV_INSTALL_APPTAINER=$(printf '%q' "$APPT")
export CVENV_INSTALL_APPTAINER_CONF=$(printf '%q' "$APPT_CONF")
export CVENV_INSTALL_SQUASHFUSE=$(printf '%q' "$SQFS")
export CVENV_INSTALL_BUILD_TMPDIR=$(printf '%q' "$BUILD_TMP")
export CVENV_INSTALL_REPO=$(printf '%q' "$REPO_SLUG")
EOF
cfg() {  # cfg set|unset KEY [VALUE] - quiet unless it fails
    local out
    out="$("$CVENV" config "$@" 2>&1)" || fail "cvenv config $*: $out"
}
cfg set store "$STORE"
mkdir -p "$STORE"
# releases before `batch` (e.g. --version) only build as Slurm jobs, which they call `slurm`
if [ "$MODE" = batch ] && ! "$CVENV" rebuild --help 2>/dev/null | grep -q -- --batch; then
    if [ "$SCHED" = slurm ]; then cfg set rebuild-mode slurm
    else
        warn "$("$CVENV" --version) can't build as batch jobs here; rebuild-mode stays local"
        cfg set rebuild-mode local
    fi
else cfg set rebuild-mode "$MODE"; fi
# settings newer than the installed binary (e.g. an older release) are skipped
supports() { "$CVENV" config get "$1" >/dev/null 2>&1; }
if [ -n "$SCHED" ]; then
    if ! supports "$ARGS_KEY"; then
        [ -z "$BATCH_ARGS" ] || warn "$("$CVENV" --version) has no '$ARGS_KEY' setting; the $SUBMIT arguments were not saved"
    elif [ -z "$BATCH_ARGS" ]; then cfg unset "$ARGS_KEY"
    # checked above already (or skipped with --no-batch-check); releases before the check lack --no-check
    elif "$CVENV" config set --help 2>/dev/null | grep -q -- --no-check; then cfg set --no-check "$ARGS_KEY" "$BATCH_ARGS"
    else cfg set "$ARGS_KEY" "$BATCH_ARGS"; fi
fi
if supports backend; then
    if [ "$BACKEND" = auto ]; then cfg unset backend; else cfg set backend "$BACKEND"; fi
elif [ "$BACKEND" != auto ]; then
    warn "$("$CVENV" --version) has no 'backend' setting; --backend $BACKEND was not saved"
fi
if [ "$USES" = squashfuse ] && ! supports squashfuse; then
    warn "$("$CVENV" --version) predates the squashfuse backend, so it can't build envs here."
    warn "Install a newer release, or build from a checkout: ./installation.sh --from-source"
fi
# an explicit build-tmpdir in the user config would shadow install.conf: when --build-tmpdir
# changes it, update the user config too (without the flag, BUILD_TMP already came from there
# unless $CVENV_BUILD_TMPDIR is set, which must not be saved over the user's choice)
if [ -n "$F_TMP" ] && [ -n "$(cfg_get build-tmpdir)" ]; then cfg set build-tmpdir "$BUILD_TMP"; fi

BLOCK_START="# >>> cvenv >>>"
BLOCK_END="# <<< cvenv <<<"
block="$BLOCK_START
export PATH=\"$PREFIX/bin:\$PATH\"
eval \"\$(\"$CVENV\" shell-init)\"
$BLOCK_END"
rc_block_complete() {  # rc_block_complete FILE: every start line has an end line after it
    awk -v s="$BLOCK_START" -v e="$BLOCK_END" '$0 == s { inblk = 1 } $0 == e && inblk { inblk = 0; n++ }
        END { exit !(n > 0 && !inblk) }' "$1"
}
if [ "$MODIFY_RC" = yes ]; then
    step "Setting up $(tildify "$RCFILE")"
    touch "$RCFILE"
    if grep -qF "$BLOCK_START" "$RCFILE" && ! rc_block_complete "$RCFILE"; then
        # replacing up to a missing end line would delete the rest of the file
        warn "$(tildify "$RCFILE") has a '$BLOCK_START' line without a matching '$BLOCK_END' line after it;"
        warn "it was left unchanged: update the cvenv block in it by hand (see below)"
        MODIFY_RC=no
    elif grep -qF "$BLOCK_START" "$RCFILE"; then
        # replace the existing block (the install may have moved)
        tmp="$(mktemp)"
        awk -v s="$BLOCK_START" -v e="$BLOCK_END" '$0==s{skip=1} !skip{print} $0==e{skip=0}' "$RCFILE" > "$tmp"
        printf '%s\n' "$block" >> "$tmp"
        cat "$tmp" > "$RCFILE"; rm -f "$tmp"
    else
        printf '\n%s\n' "$block" >> "$RCFILE"
    fi
fi

# ---------------------------------------------------------------- done
printf '\n%s%s is installed.%s\n\n' "$B" "$("$CVENV" --version)" "$R" >&2
# what changed incompatibly since the version this replaced, as the new binary's changelog says
# (releases before `cvenv __breaking-changes` fail it: nothing is shown)
if [ -n "$INSTALLED" ]; then
    if notes="$(CLICOLOR_FORCE="$([ -n "$B" ] && echo 1 || echo 0)" "$CVENV" __breaking-changes "${INSTALLED#cvenv }" 2>&1)" && [ -n "$notes" ]; then
        printf '%s\n\n' "$notes" >&2
    fi
fi
if [ "$USES" = none ]; then
    printf '  %sNo backend yet:%s envs can only be built once Apptainer or squashfuse is available\n' "$B" "$R" >&2
    printf '  (see the warnings above).\n\n' >&2
fi
if [ "$MODIFY_RC" = yes ]; then
    printf '  Open a new shell (or run: source %s), then:\n' "$(tildify "$RCFILE")" >&2
elif [ -n "$OTHER_SHELL" ]; then
    case "$OTHER_SHELL" in
        fish) path_line="fish_add_path $PREFIX/bin" ;;
        tcsh|csh) path_line="set path = ($PREFIX/bin \$path)   # in ~/.${OTHER_SHELL}rc" ;;
        *) path_line="put $PREFIX/bin on PATH" ;;
    esac
    printf '  Your login shell is %s. Put cvenv on PATH:\n\n    %s\n\n' "$OTHER_SHELL" "$path_line" >&2
    cat >&2 <<'EOF2'
  `cvenv run` and the shims work in any shell; `cvenv activate` needs bash or zsh
  (in bash: eval "$(cvenv shell-init)"). Then:
EOF2
else
    printf '  Add this to your shell rc to use cvenv:\n\n%s\n\n  Then:\n' "$(printf '%s\n' "$block" | sed 's/^/    /')" >&2
fi
cat >&2 <<'EOF'
    cvenv init myenv python=3.12 numpy
    cvenv rebuild --env myenv
    cvenv run --env myenv python

  Settings: cvenv config    Help: cvenv --help    Update: cvenv self-update
EOF
