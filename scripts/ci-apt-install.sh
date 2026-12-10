#!/usr/bin/env bash
# CI: `apt-get install` the packages (or .deb files) given, quickly. The runner image's package
# lists usually still resolve, so the slow `apt-get update` runs only when an install without it
# fails (a package unknown to the lists, or a version since removed from the mirror). The man-db
# trigger and needrestart, which add seconds to every install, are skipped.
set -euo pipefail

sudo rm -f /var/lib/man-db/auto-update
install() {
    sudo NEEDRESTART_SUSPEND=1 DEBIAN_FRONTEND=noninteractive apt-get install -y -q "$@"
}
if ! install "$@"; then
    echo "ci-apt-install: retrying after apt-get update" >&2
    sudo apt-get update -q
    install "$@"
fi
