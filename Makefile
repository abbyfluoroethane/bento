CARGO ?= cargo

# The binaries a release build produces (DEPLOYING.md section 6).
BINARIES = bentod bento-monitor

.PHONY: build install install-runners monitor test unit script-test e2e clippy fmt fmt-check check clean

build:
	$(CARGO) build --release
	@echo
	@echo "built:"
	@ls -lh $(addprefix target/release/,$(BINARIES)) | awk '{printf "  %-28s %s\n", $$9, $$5}'
	@echo
	@echo "  bentod          the three processes, one subcommand each"
	@echo "  bento-monitor   the terminal screen over the units; run it as root"
	@scripts/build-info.sh

# `sudo make install`: keeps the old binaries and a database copy, then
# prints the restart and rollback (DEPLOYING.md section 6). No build
# dependency: root has no toolchain.
install:
	@scripts/install.sh $(CURDIR)/target/release

# Sends this tree to every other runner over SSH, builds it there for
# that machine's architecture, and installs it. Run it as yourself, not
# with sudo.
install-runners:
	@scripts/install-runners.sh

# Start the monitor against this host, without installing it first.
monitor:
	$(CARGO) run --release --bin bento-monitor

test:
	$(CARGO) test --workspace

# Unit tests only, without the integration tests.
unit:
	$(CARGO) test --workspace --lib --bins

# The install scripts, against fakes.
script-test:
	scripts/install_test.sh

# The end-to-end suite (TESTING.md). It runs the real bentod binary, so
# it needs qemu-img, xorriso, and a /dev/kvm the host check can stat.
e2e:
	$(CARGO) test --package bentod --test e2e -- --nocapture

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

fmt:
	$(CARGO) fmt --all

# Fails on unformatted code instead of rewriting it.
fmt-check:
	$(CARGO) fmt --all --check

check: fmt-check clippy test script-test

clean:
	$(CARGO) clean
