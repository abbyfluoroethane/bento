#!/usr/bin/env bash
# Tests install.sh and install-runners.sh against fakes in a temporary
# directory. `make check` runs it. Nothing here touches the real host.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

fail() {
    echo "FAIL: $*" >&2
    failures=$((failures + 1))
}

expect() { # expect <text> <haystack> <what>
    grep -qF -- "$1" <<< "$2" || fail "$3: no \"$1\" in:
$2"
}

refuse() { # refuse <text> <haystack> <what>
    if grep -qF -- "$1" <<< "$2"; then fail "$3: unexpected \"$1\""; fi
}

# A fake bentod. It names itself in what it writes, so a test can tell
# which binary made the database copy.
fake_bentod() { # fake_bentod <path> <label>
    cat > "$1" <<EOF
#!/usr/bin/env bash
echo "\$*" >> "$work/bentod.log"
echo "INFO database open" >&2
[ "\${FAIL_DUMP:-}" = 1 ] && exit 1
if [ "\$3" = dump-db ]; then echo "copy by $2 from \$2" > "\$4"; fi
EOF
    chmod +x "$1"
}

# A fake systemctl that knows the units in $UNITS.
cat > "$work/systemctl" <<'EOF'
#!/usr/bin/env bash
case $1 in
# Like systemctl, it exits 1 when no unit matches.
list-unit-files) [ -n "${UNITS:-}" ] || exit 1; for unit in $UNITS; do echo "$unit.service enabled disabled"; done ;;
show) echo "{ path=/usr/local/bin/bentod ; argv[]=/usr/local/bin/bentod -config /srv/bento.toml serve ; ignore_errors=no }" ;;
esac
EOF
chmod +x "$work/systemctl"

# fresh <name> <protocol> <schema>: a release directory and an empty
# machine with an old build installed.
fresh() {
    rm -rf "$work/release" "$work/bin" "$work/state" "$work/bentod.log"
    mkdir -p "$work/release" "$work/bin" "$work/state"
    fake_bentod "$work/release/bentod" new
    printf '#!/bin/sh\necho new monitor\n' > "$work/release/bento-monitor"
    chmod +x "$work/release/bento-monitor"
    printf 'commit=%s\nprotocol=%s\nschema=%s\n' "$1" "$2" "$3" > "$work/release/BUILD"
    fake_bentod "$work/bin/bentod" old
    printf '#!/bin/sh\necho old monitor\n' > "$work/bin/bento-monitor"
    chmod +x "$work/bin/bento-monitor"
    mkdir -p "$work/state/rollback"
    printf 'commit=aaa1111\nprotocol=1\nschema=7\n' > "$work/state/rollback/installed"
}

install() {
    BENTO_BIN_DIR=$work/bin BENTO_STATE_DIR=$work/state BENTO_SYSTEMCTL=$work/systemctl \
        "$here/install.sh" "$work/release" 2>&1
}

controller="bentod-proxy bentod-runner bentod-serve bentod-sshd"

# The controller: the old binary copies the database, then the new
# binaries go in.
fresh bbb2222 1 7
new_sum=$(sha256sum < "$work/release/bentod" | cut -c1-8)
old_sum=$(sha256sum < "$work/bin/bentod" | cut -c1-8)
out=$(UNITS=$controller install)
backup=$(ls -d "$work"/state/rollback/*-aaa1111-sha-"$old_sum")
expect "installed bbb2222 sha-$new_sum (was aaa1111 sha-$old_sum)" "$out" "controller"
expect "sudo systemctl restart bentod-serve && sudo systemctl restart bentod-proxy bentod-runner bentod-sshd" "$out" "serve restarts first"
expect "the schema stays at 7, so keep the database" "$out" "same schema"
refuse "INFO database open" "$out" "the copy's log stays off the screen"
expect "rollback  sudo install -m 0755 $backup/bentod $backup/bento-monitor $work/bin/" "$out" "rollback line"
refuse "WARNING" "$out" "same protocol"
grep -q "copy by old" "$backup/bento.db" || fail "the installed binary must make the copy"
grep -q -- "--config /srv/bento.toml dump-db" "$work/bentod.log" || fail "the copy must use serve's configuration"
grep -q "old monitor" "$backup/bento-monitor" || fail "the old monitor is kept"
grep -q "new monitor" "$work/bin/bento-monitor" || fail "the new monitor is installed"
grep -q "commit=bbb2222" "$work/state/rollback/installed" || fail "the record follows the install"

# The same build again changes nothing.
out=$(UNITS=$controller install)
expect "bbb2222 sha-$new_sum is already installed; nothing to do" "$out" "second run"
[ "$(ls -d "$work"/state/rollback/*-* | wc -l)" -eq 1 ] || fail "a second run must not add a backup"

# A runner: no database copy, and only its own unit restarts.
fresh bbb2222 1 7
out=$(UNITS=bentod-runner install)
backup=$(ls -d "$work"/state/rollback/*-aaa1111-sha-*)
expect "restart   sudo systemctl restart bentod-runner" "$out" "runner restart"
[ -e "$backup/bento.db" ] && fail "a runner holds no database to copy"
[ -e "$work/bentod.log" ] && fail "a runner must not run dump-db"

# A new machine has no bentod unit yet. The install still goes in.
fresh bbb2222 1 7
out=$(UNITS= install) || fail "a machine with no unit must install: $out"
expect "no bentod units here yet" "$out" "no units"
grep -q "new monitor" "$work/bin/bento-monitor" || fail "a machine with no unit gets the new monitor"

# A schema and a protocol change are both called out.
fresh ccc3333 2 8
out=$(UNITS=$controller install)
expect "the runner protocol changes from 1 to 2" "$out" "protocol change"
expect "if serve migrated (schema 7 to 8)" "$out" "schema change"
expect "--config /srv/bento.toml restore-db" "$out" "restore uses serve's configuration"

# A failed copy installs nothing and leaves no backup behind.
fresh ddd4444 1 7
out=$(UNITS=$controller FAIL_DUMP=1 install) && fail "a failed copy must fail the install"
expect "the database copy failed; nothing was installed" "$out" "failed copy"
expect "INFO database open" "$out" "a failed copy shows its log"
grep -q "old monitor" "$work/bin/bento-monitor" || fail "a failed copy must keep the old monitor"
[ -z "$(ls -d "$work"/state/rollback/*-* 2> /dev/null)" ] || fail "a failed copy must remove its backup"

# A machine with no record names its old build by checksum.
fresh ggg7777 1 7
rm "$work/state/rollback/installed"
sum=$(sha256sum < "$work/bin/bentod" | cut -c1-8)
out=$(UNITS=bentod-runner install)
expect "(was sha-$sum)" "$out" "no record"
ls -d "$work"/state/rollback/*[0-9]-sha-"$sum" > /dev/null || fail "the backup is named by checksum"

# Without BUILD, nothing is installed.
fresh eee5555 1 7
rm "$work/release/BUILD"
out=$(UNITS=$controller install) && fail "a missing BUILD must fail the install"
expect "BUILD is missing; run make build first" "$out" "missing BUILD"

# In an unpacked release, install.sh without an argument installs the
# directory it is in.
fresh abc7777 1 7
cp "$here/install.sh" "$work/release/install.sh"
out=$(cd / && UNITS=bentod-runner BENTO_BIN_DIR=$work/bin BENTO_STATE_DIR=$work/state \
    BENTO_SYSTEMCTL=$work/systemctl "$work/release/install.sh" 2>&1) || fail "an unpacked release must install: $out"
expect "installed abc7777" "$out" "unpacked release"
grep -q "new monitor" "$work/bin/bento-monitor" || fail "an unpacked release installs its monitor"

# Only the newest BENTO_KEEP backups stay.
fresh fff6666 1 7
for n in 1 2 3; do
    printf 'build %s\n' "$n" >> "$work/release/bento-monitor"
    UNITS=bentod-runner BENTO_KEEP=2 install > /dev/null
    sleep 1
done
[ "$(ls -d "$work"/state/rollback/*-* | wc -l)" -eq 2 ] || fail "only two backups must stay"

# install-runners: the entry at this machine's listen address is this
# machine, and every other runner gets the tree by its name, builds it,
# and installs its own build.
cat > "$work/bento.toml" <<'EOF'
[runner]
listen = "10.0.0.188:10443"

[[runners]]
name = "konata"
endpoint = "http://10.0.0.188:10443"

[[runners]]
name = "tsukasa"
endpoint = "http://10.0.0.97:10443/"
underlay = "10.0.0.97"
EOF
channel=$(sed -n 's/^channel[ \t]*=[ \t]*"\([^"]*\)".*/\1/p' "$here/../rust-toolchain.toml")
# The BUILD this tree gives, which the runner must report back.
mkdir -p "$work/expected"
"$here/build-info.sh" "$work/expected" > /dev/null
# A fake ssh. The unpack keeps the archive, the build writes the BUILD
# the test asks for, and the checksums agree unless SUMS_DIFFER is set.
cat > "$work/ssh" <<EOF
#!/usr/bin/env bash
echo "ssh \$*" >> "$work/ssh.log"
case "\$*" in
*"tar -xzf"*) cat > "$work/sent.tar.gz" ;;
*"misao "*"rustc --version"*) echo "\${MISAO_RUSTC:-rustc $channel (0000000 2026-01-01)}" ;;
*"rustc --version"*) echo "\${REMOTE_RUSTC:-rustc $channel (0000000 2026-01-01)}" ;;
*"uname -m"*) echo x86_64 ;;
*"make binaries"*) echo "compiling" ;;
*"cat "*BUILD) cat "\${REMOTE_BUILD:-$work/expected/BUILD}" ;;
*install.sh*) echo "installed abc1234 (was aaa1111)"; echo "  restart   sudo systemctl restart bentod-runner" ;;
*sha256sum*) echo "aaaa  built"; echo "\${SUMS_DIFFER:-aaaa}  installed" ;;
esac
EOF
chmod +x "$work/ssh"
runners() {
    rm -f "$work/ssh.log" "$work/sent.tar.gz"
    BENTO_CONFIG=$work/bento.toml BENTO_SSH=$work/ssh \
        "$here/install-runners.sh" 2>&1 < /dev/null
}
out=$(runners)
log=$(cat "$work/ssh.log")
# The install output reaches a log file that stderr goes to, with what
# came before it.
BENTO_CONFIG=$work/bento.toml BENTO_SSH=$work/ssh "$here/install-runners.sh" \
    > /dev/null 2> "$work/stderr.log" < /dev/null || fail "install-runners with stderr in a file"
grep -q "compiling" "$work/stderr.log" || fail "the build output is kept in the log"
grep -q "installed abc1234" "$work/stderr.log" || fail "the install output is kept in the log"
expect "== tsukasa" "$out" "the other runner"
refuse "konata" "$log" "this machine is not a target"
# A list first: grep -q stops reading early, and under pipefail the
# SIGPIPE that tar then gets fails the check.
tar -tzf "$work/sent.tar.gz" > "$work/sent.list"
grep -qx "scripts/install.sh" "$work/sent.list" || fail "the tree goes over"
grep -q "^target/" "$work/sent.list" && fail "target/ stays here"
grep -qx "crates/dashboard/web/build/index.html" "$work/sent.list" || fail "the built dashboard goes over"
expect "BENTO_COMMIT=$(sed -n 's/^commit=//p' "$work/expected/BUILD") make binaries" "$log" "the runner builds the commit sent"
expect "/.cache/bento-build/src/scripts/install.sh" "$log" "the install runs there"
expect "holds the x86_64 build of" "$out" "checksum check"
expect "ssh -t tsukasa 'sudo systemctl restart bentod-runner'" "$out" "restart summary"

out=$(REMOTE_RUSTC="rustc 1.1.0 (0000000 2020-01-01)" runners) && fail "another compiler must fail"
expect "tsukasa has rustc 1.1.0" "$out" "compiler mismatch"
grep -q "make binaries" "$work/ssh.log" && fail "no build with the wrong compiler"

# One runner that cannot build stops the run before any runner changes.
cp "$work/bento.toml" "$work/two.toml"
cat >> "$work/bento.toml" <<'EOF'

[[runners]]
name = "misao"
endpoint = "http://10.0.0.249:10443"
EOF
out=$(MISAO_RUSTC="rustc 1.1.0 (0000000 2020-01-01)" runners) && fail "one bad runner must fail the run"
expect "misao has rustc 1.1.0" "$out" "the bad runner is named"
expect "nothing was sent or installed" "$out" "nothing changes"
grep -qE "tar -xzf|install.sh" "$work/ssh.log" && fail "a good runner must stay as it was"
mv "$work/two.toml" "$work/bento.toml"

printf 'commit=other\nprotocol=0\nschema=0\n' > "$work/other-BUILD"
out=$(REMOTE_BUILD=$work/other-BUILD runners) && fail "another BUILD must fail"
expect "tsukasa built a different BUILD" "$out" "BUILD mismatch"
grep -q "install.sh" "$work/ssh.log" && fail "no install after a BUILD mismatch"

out=$(SUMS_DIFFER=bbbb runners) && fail "an installed binary that differs must fail"
expect "tsukasa has a different bentod" "$out" "checksum mismatch"

# --bundles: each runner gets the archive of its architecture, and nothing
# is built. tsukasa is x86_64 and misao is aarch64.
cat >> "$work/bento.toml" <<'EOF'

[[runners]]
name = "misao"
endpoint = "http://10.0.0.249:10443"
EOF
bundle() { # bundle <arch> <commit>
    local name=bento-$1-linux
    rm -rf "$work/pack"
    mkdir -p "$work/pack/$name" "$work/dist"
    echo "bentod $1" > "$work/pack/$name/bentod"
    echo "monitor $1" > "$work/pack/$name/bento-monitor"
    printf 'commit=%s\nprotocol=1\nschema=7\n' "$2" > "$work/pack/$name/BUILD"
    cp "$here/install.sh" "$work/pack/$name/"
    tar -C "$work/pack" -czf "$work/dist/$name.tar.gz" "$name"
    (cd "$work/dist" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
}
# A fake ssh that keeps what each runner was sent and reports the
# checksums of that archive as the installed ones.
cat > "$work/ssh" <<EOF
#!/usr/bin/env bash
echo "ssh \$*" >> "$work/ssh.log"
case "\$*" in *misao*) host=misao arch=aarch64 ;; *) host=tsukasa arch=x86_64 ;; esac
case "\$*" in
*"uname -m"*) echo \$arch ;;
*"tar -xzf"*) rm -rf "$work/on-\$host"; mkdir "$work/on-\$host"; tar -xzf - -C "$work/on-\$host" ;;
*install.sh*) echo "  restart   sudo systemctl restart bentod-runner" ;;
*sha256sum*) [ -z "\${SUMS_DIFFER:-}" ] || { echo "bbbb  x"; exit 0; }
    command="\$*"
    sha256sum "$work/on-\$host/bento-\$arch-linux/\${command##*/}" ;;
esac
EOF
bundles() {
    rm -rf "$work/ssh.log" "$work"/on-*
    BENTO_CONFIG=$work/bento.toml BENTO_SSH=$work/ssh \
        "$here/install-runners.sh" --bundles "$work/dist" 2>&1 < /dev/null
}
bundle x86_64 abc1234
bundle aarch64 abc1234
out=$(bundles) || fail "the bundles must install: $out"
log=$(cat "$work/ssh.log")
grep -q "bentod x86_64" "$work/on-tsukasa/bento-x86_64-linux/bentod" || fail "tsukasa gets x86_64"
grep -q "bentod aarch64" "$work/on-misao/bento-aarch64-linux/bentod" || fail "misao gets aarch64"
refuse "rustc" "$log" "a bundle needs no compiler"
refuse "make binaries" "$log" "a bundle is not built"
expect "holds the aarch64 build of abc1234" "$out" "bundle checksum check"
expect "ssh -t misao 'sudo systemctl restart bentod-runner'" "$out" "bundle restart summary"

out=$(SUMS_DIFFER=1 bundles) && fail "a bundle that installs other bytes must fail"
expect "different bentod" "$out" "bundle checksum mismatch"

# Every problem is found before a runner changes.
unchanged() { # unchanged <what>
    if grep -qE "tar -xzf|install.sh" "$work/ssh.log"; then fail "$1: a runner changed"; fi
}
bundle aarch64 def5678
out=$(bundles) && fail "two builds must not mix"
expect "from different builds" "$out" "mixed builds"
unchanged "mixed builds"
echo damage >> "$work/dist/bento-aarch64-linux.tar.gz"
out=$(bundles) && fail "a damaged archive must fail"
expect "does not match its .sha256" "$out" "damaged archive"
unchanged "damaged archive"
rm "$work/dist/bento-aarch64-linux.tar.gz"
out=$(bundles) && fail "a missing architecture must fail"
expect "misao is aarch64" "$out" "missing architecture"
unchanged "missing architecture"

if [ "$failures" -gt 0 ]; then
    echo "install_test: $failures failed" >&2
    exit 1
fi
echo "install_test: ok"
