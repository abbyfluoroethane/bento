#!/usr/bin/env bash
# Installs a bentod binary on this machine, as root:
#
#   scripts/install.sh <bentod> [controller|runner]
#
# The first install names a role, which adds the systemd units. An upgrade
# keeps the units and needs no role. It keeps the old binary and a copy of the
# database, and it restarts nothing: it prints the commands instead.
set -euo pipefail

die() { echo "install: $*" >&2; exit 1; }
[ $# -ge 1 ] && [ -x "$1" ] || die "usage: install.sh <bentod> [controller|runner]"
bin_dir=${BENTO_BIN_DIR:-/usr/local/bin}
unit_dir=${BENTO_UNIT_DIR:-/etc/systemd/system}
state_dir=${BENTO_STATE_DIR:-/var/lib/bento}
here=$(cd "$(dirname "$0")" && pwd)
units=$here
[ -d "$here/../deploy" ] && units=$here/../deploy
"$1" --version > /dev/null || die "$1 does not run on this machine"

case ${2:-} in
controller) services="serve proxy sshd" ;;
runner) services="runner" ;;
"") services="" ;;
*) die "the role is controller or runner" ;;
esac

if [ -x "$bin_dir/bentod" ]; then
    keep=$state_dir/rollback/$(date +%Y%m%d-%H%M%S)
    mkdir -p "$keep"
    chmod 700 "$state_dir/rollback"
    if [ -f "$unit_dir/bentod-serve.service" ] && [ -f "$state_dir/bento.db" ]; then
        # The old binary makes the copy, because it knows its own database.
        "$bin_dir/bentod" dump-db "$keep/bento.db" || die "the database copy failed; nothing changed"
    fi
    cp -p "$bin_dir/bentod" "$keep/bentod"
    echo "kept the old version in $keep"
fi
install -m 0755 "$1" "$bin_dir/bentod"
for service in $services; do
    install -m 0644 "$units/bentod-$service.service" "$unit_dir/"
done
echo "installed $("$bin_dir/bentod" --version)"
if [ -n "$services" ]; then
    [ -f /etc/bento/bento.toml ] || echo "write /etc/bento/bento.toml next (see bento.example.toml)"
    echo "then: bentod check && systemctl daemon-reload && systemctl enable --now$(printf ' bentod-%s' $services)"
else
    echo "then: systemctl restart 'bentod-*'"
fi
