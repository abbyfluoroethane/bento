#!/usr/bin/env bash
# Builds this source tree on every other runner and installs the result
# there (DEPLOYING.md section 6). Run it as the operator, not with sudo:
# it connects with the operator's SSH keys, builds as the operator on
# each runner, and runs install.sh there under the runner's own sudo.
#
# Each runner builds for itself, because a deployment can mix x86_64 and
# aarch64 machines and one binary cannot run on both. The
# runner already has an SSH login and a sudo for the install, so a
# compiler there is the smaller addition than a cross toolchain here.
#
# Two builds of one tree for two architectures cannot share a checksum.
# What the machines must agree on is the BUILD file: the commit, the
# runner protocol, and the schema. The script writes the
# BUILD of the tree it sends before it sends it, and refuses a runner
# whose build reports anything else. It also refuses a runner whose
# compiler is not the release that rust-toolchain.toml pins.
#
# The runners are the [[runners]] of the controller configuration. The
# entry whose endpoint is this machine's own [runner] listen address is
# this machine, which `make build` and `sudo make install` cover. A
# runner is reached by its name, so ~/.ssh/config needs a Host entry for
# each one. The SSH details stay out of bento.toml on purpose: the
# configuration refuses an unknown key, so a new key there would stop an
# older binary, and that is the binary a rollback needs to start.
#
# With --bundles it builds nothing. The directory holds the release
# archives, bento-<arch>-linux.tar.gz with a .sha256 beside each, and
# every runner gets the one for its own architecture. A runner then needs
# no compiler, and this machine needs no source tree.
#
# Usage: install-runners.sh [--bundles <dir>]
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
config=${BENTO_CONFIG:-/etc/bento/bento.toml}
bin_dir=/usr/local/bin
# On each runner, relative to the operator's home. The tree is replaced
# on each run and target/ is kept, so a second build is incremental.
build_dir=${BENTO_BUILD_DIR:-.cache/bento-build}
# Tests replace this.
ssh=${BENTO_SSH:-ssh}
binaries=(bentod bento-monitor)

die() {
    echo "install-runners: $*" >&2
    exit 1
}

bundles=
case ${1:-} in
"") ;;
--bundles)
    [ $# -eq 2 ] || die "--bundles needs one directory"
    bundles=$(cd "$2" 2> /dev/null && pwd) || die "no directory $2"
    ;;
*) die "unknown argument $1; usage: install-runners.sh [--bundles <dir>]" ;;
esac

[ -r "$config" ] || die "cannot read $config"
[ "$(id -u)" -ne 0 ] || die "run it as yourself, not with sudo; it uses your SSH keys"

# Prints "name endpoint" for each [[runners]] entry, then "listen
# address" for this machine's [runner] section.
entries=$(awk '
    function value(line) { sub(/^[^=]*=[ \t]*"/, "", line); sub(/".*$/, "", line); return line }
    /^\[\[runners\]\]/ { if (name != "") print name, endpoint; name = ""; endpoint = ""; section = "runners"; next }
    /^\[runner\]/      { if (name != "") print name, endpoint; name = ""; section = "runner"; next }
    /^\[/              { if (name != "") print name, endpoint; name = ""; section = ""; next }
    section == "runners" && /^name[ \t]*=/     { name = value($0) }
    section == "runners" && /^endpoint[ \t]*=/ { endpoint = value($0) }
    section == "runner"  && /^listen[ \t]*=/   { print "listen", value($0) }
    END { if (name != "") print name, endpoint }
' "$config")

listen=$(awk '$1 == "listen" { print $2 }' <<< "$entries")
targets=()
while read -r name endpoint; do
    [ "$name" = listen ] && continue
    # http://10.0.0.97:10443/ becomes 10.0.0.97:10443.
    address=${endpoint#*://}
    address=${address%%/*}
    [ "$address" = "$listen" ] && continue
    targets+=("$name")
done <<< "$entries"

if [ ${#targets[@]} -eq 0 ]; then
    echo "install-runners: $config names no other runner; nothing to do"
    exit 0
fi

tty=()
[ -t 0 ] && tty=(-t)
restarts=()

# Runs install.sh on the target and keeps its restart line. Both paths
# are relative to the operator's home there.
remote_install() { # remote_install <target> <script> <release-dir>
    local target=$1 script=$2 release=$3 output line
    # tee keeps the output on the screen and gives the restart line to
    # the summary below. It appends: a plain open of /dev/stderr
    # truncates a log file that stderr is redirected to. sudo does not
    # keep a relative path's base, so the path is made absolute there.
    if ! output=$("$ssh" "${tty[@]}" "$target" "cd && sudo \"\$PWD/$script\" \"\$PWD/$release\"" | tee -a /dev/stderr); then
        die "the install on $target failed; the runners after it were not touched"
    fi
    line=$(sed -n 's/^  restart   \(sudo .*\)$/\1/p' <<< "${output//$'\r'/}")
    [ -z "$line" ] || restarts+=("ssh -t $target '$line'")
}

print_restarts() {
    [ ${#restarts[@]} -gt 0 ] || return 0
    echo
    echo "restart each runner after serve on this machine:"
    printf '  %s\n' "${restarts[@]}"
}

install_bundles() {
    local target arch name archive builds='' unready=0 sums
    local -A arches=()
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT

    # Every runner and every archive is checked before any runner changes.
    for target in "${targets[@]}"; do
        if ! arch=$("$ssh" -o BatchMode=yes "$target" uname -m); then
            echo "install-runners: cannot reach $target over SSH; add a Host $target entry to ~/.ssh/config" >&2
            unready=1
            continue
        fi
        arch=${arch//$'\r'/}
        arches[$target]=$arch
        name=bento-$arch-linux
        archive=$bundles/$name.tar.gz
        [ -d "$work/$name" ] && continue
        if ! [ -f "$archive" ] || ! [ -f "$archive.sha256" ]; then
            echo "install-runners: $target is $arch, and $bundles has no $name.tar.gz with its .sha256" >&2
            unready=1
            continue
        fi
        if [ "$(cut -d' ' -f1 "$archive.sha256")" != "$(sha256sum < "$archive" | cut -d' ' -f1)" ]; then
            echo "install-runners: $archive does not match its .sha256" >&2
            unready=1
            continue
        fi
        tar -C "$work" -xzf "$archive" || die "cannot unpack $archive"
        for file in "${binaries[@]}" BUILD install.sh; do
            [ -f "$work/$name/$file" ] || die "$archive has no $name/$file"
        done
        # One release for the whole fleet: the machines must agree on the
        # protocol, and BUILD is the same for every architecture.
        if [ -z "$builds" ]; then
            builds=$(cat "$work/$name/BUILD")
        elif [ "$builds" != "$(cat "$work/$name/BUILD")" ]; then
            die "the archives in $bundles are from different builds; nothing was sent or installed"
        fi
    done
    [ "$unready" -eq 0 ] || die "nothing was sent or installed"

    for target in "${targets[@]}"; do
        arch=${arches[$target]}
        name=bento-$arch-linux
        echo "== $target"
        "$ssh" "$target" "set -e; mkdir -p $build_dir; cd $build_dir; rm -rf bundle; mkdir bundle;
            tar -xzf - -C bundle" < "$bundles/$name.tar.gz" ||
            die "cannot unpack $name.tar.gz on $target"
        remote_install "$target" "$build_dir/bundle/$name/install.sh" "$build_dir/bundle/$name"
        for file in "${binaries[@]}"; do
            sums=$("$ssh" "$target" "sha256sum $bin_dir/$file" | cut -d' ' -f1)
            [ "$sums" = "$(sha256sum < "$work/$name/$file" | cut -d' ' -f1)" ] ||
                die "$target has a different $file in $bin_dir than the release"
        done
        echo "  checked   $bin_dir holds the $arch build of $(sed -n 's/^commit=//p' <<< "$builds")"
    done
    print_restarts
}

if [ -n "$bundles" ]; then
    install_bundles
    exit 0
fi

channel=$(sed -n 's/^channel[ \t]*=[ \t]*"\([^"]*\)".*/\1/p' "$root/rust-toolchain.toml")
[ -n "$channel" ] || die "no channel in $root/rust-toolchain.toml"

# The BUILD of the tree that goes out, written now, so a change to the
# tree after `make build` here cannot pass unseen.
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
"$root/scripts/build-info.sh" "$work" > /dev/null
commit=$(sed -n 's/^commit=//p' "$work/BUILD")
if ! cmp -s "$work/BUILD" "$root/target/release/BUILD"; then
    echo "install-runners: note: target/release does not hold $commit; run make build and sudo make install here too"
fi

# The tracked files and the untracked ones git does not ignore: the tree
# as `make build` here sees it, without target/ and .git/. A tracked
# file deleted in the work tree is left out.
git -C "$root" ls-files -z --cached --others --exclude-standard |
    while IFS= read -r -d '' file; do
        [ -e "$root/$file" ] && printf '%s\0' "$file"
    done > "$work/files"
# The built dashboard goes too. It is the same bytes on every
# architecture, and git ignores it, so without it a runner would need
# Node and npm to build the app again.
dashboard=crates/dashboard/web/build
[ -f "$root/$dashboard/index.html" ] ||
    die "$dashboard is missing; run make build first"
(cd "$root" && find "$dashboard" -type f -print0) >> "$work/files"
tar -C "$root" --null -T "$work/files" -czf "$work/source.tar.gz"

# Each remote command runs in the operator's login environment, where a
# rustup install puts cargo.
remote_env='[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env";'

# Every runner is checked before any is changed, so a machine that cannot
# build does not leave the fleet on two versions. The pin goes over on its
# own, because a rustup there reads it from the directory, and the tree of
# the last run still holds the old one.
unready=0
for target in "${targets[@]}"; do
    if ! "$ssh" -o BatchMode=yes "$target" true; then
        echo "install-runners: cannot reach $target over SSH; add a Host $target entry to ~/.ssh/config" >&2
        unready=1
        continue
    fi
    if ! version=$("$ssh" "$target" "$remote_env mkdir -p $build_dir/pin && cd $build_dir/pin &&
        cat > rust-toolchain.toml && rustc --version" < "$root/rust-toolchain.toml" 2> /dev/null); then
        echo "install-runners: $target has no rustc; install Rust $channel there (dnf install rust cargo gcc make)" >&2
        unready=1
        continue
    fi
    case " $version " in
    *" $channel "*) ;;
    *)
        echo "install-runners: $target has $version, not the $channel that rust-toolchain.toml pins; run dnf upgrade there, or move the pin if Fedora has moved" >&2
        unready=1
        ;;
    esac
done
[ "$unready" -eq 0 ] || die "nothing was sent or installed"

for target in "${targets[@]}"; do
    echo "== $target"
    # Swap the tree in and carry target/ over, so files deleted here go
    # there too and the build stays incremental.
    "$ssh" "$target" "set -e; mkdir -p $build_dir; cd $build_dir; rm -rf src.new; mkdir src.new;
        tar -xzf - -C src.new; if [ -d src/target ]; then mv src/target src.new/; fi;
        rm -rf src; mv src.new src" < "$work/source.tar.gz" ||
        die "cannot unpack the source on $target"

    # Inside the tree, so a rustup there reads rust-toolchain.toml.
    version=$("$ssh" "$target" "$remote_env cd $build_dir/src && rustc --version")
    arch=$("$ssh" "$target" uname -m)
    echo "  build     $commit on $target ($arch, $version)"

    # As the operator: a build as root would leave target/ owned by
    # root. The build log goes to stderr, and to the screen.
    "$ssh" "$target" "$remote_env cd $build_dir/src && BENTO_COMMIT=$commit make binaries" >&2 ||
        die "the build on $target failed; the runners after it were not touched"

    remote_build=$("$ssh" "$target" cat "$build_dir/src/target/release/BUILD")
    [ "$remote_build" = "$(cat "$work/BUILD")" ] ||
        die "$target built a different BUILD:
$remote_build
not:
$(cat "$work/BUILD")"

    release=$build_dir/src/target/release
    remote_install "$target" "$build_dir/src/scripts/install.sh" "$release"

    # The installed binaries must be the ones this run built there.
    for name in "${binaries[@]}"; do
        sums=$("$ssh" "$target" "sha256sum $release/$name $bin_dir/$name" | awk '{print $1}' | sort -u | wc -l)
        [ "$sums" -eq 1 ] || die "$target has a different $name in $bin_dir than the one it built"
    done
    echo "  checked   $bin_dir holds the $arch build of $commit"
done

print_restarts
