#!/usr/bin/env bash
# Installs dist/bentod-<arch> on other machines over SSH. Run it as yourself:
#
#   scripts/deploy.sh [--role controller|runner] <host>...
#
# Each host needs your SSH key and lets you use sudo.
set -euo pipefail
cd "$(dirname "$0")/.."

role=
[ "${1:-}" != --role ] || { role=$2; shift 2; }
[ $# -gt 0 ] || { echo "usage: deploy.sh [--role controller|runner] <host>..." >&2; exit 1; }
for host in "$@"; do
    arch=$(ssh "$host" uname -m)
    binary=dist/bentod-$arch
    [ -f "$binary" ] || { echo "$host is $arch and there is no $binary: run make static there" >&2; exit 1; }
    echo "== $host ($arch)"
    dir=$(ssh "$host" mktemp -d)
    scp -q "$binary" scripts/install.sh deploy/*.service "$host:$dir/"
    ssh -t "$host" "chmod +x $dir/bentod-$arch && sudo $dir/install.sh $dir/bentod-$arch $role; rm -rf $dir"
done
