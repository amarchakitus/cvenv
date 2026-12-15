#!/usr/bin/env bash
# Build (default) or preview the documentation website from docs/ and mkdocs.yml:
#   bash scripts/docs.sh [build|serve]
# The tools come pinned through `pixi exec`, so pixi.lock stays as it is. The site is built
# outside the repository (like the binary, in node-local scratch); CI sets DOCS_SITE_DIR.
set -euo pipefail
export NO_MKDOCS_2_WARNING=1   # (the end of Material for MkDocs is noted in mkdocs.yml)
export PYTHONDONTWRITEBYTECODE=1   # (no __pycache__ next to the hook)
cd "$(dirname "$0")/.."
tools=(--spec mkdocs-material==9.8.2)
site="${DOCS_SITE_DIR:-${CVENV_BUILD_TMPDIR:-/tmp}/cvenv-${USER:-$(id -u)}/site}"
case "${1:-build}" in
    build) pixi exec "${tools[@]}" mkdocs build --strict --site-dir "$site"
           echo "site: $site" ;;
    serve) exec pixi exec "${tools[@]}" mkdocs serve ;;
    *) echo "usage: $0 [build|serve]" >&2; exit 2 ;;
esac
