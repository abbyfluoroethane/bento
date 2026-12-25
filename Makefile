CARGO ?= cargo

# The binaries a release build produces (DEPLOYING.md section 6).
BINARIES = bentod bento-monitor

.PHONY: build binaries install install-runners monitor test unit script-test e2e clippy fmt fmt-check check clean dashboard dashboard-check dashboard-test dashboard-dev

# The dashboard app. Node and npm build it into
# crates/dashboard/web/build, which bentod embeds. Every target that
# compiles bentod builds it first; the deployed binary needs no Node.
WEB = crates/dashboard/web

# npm 11 by name: Fedora 44 ships npm 10, which refuses this lockfile.
$(WEB)/node_modules/.package-lock.json: $(WEB)/package-lock.json
	cd $(WEB) && npx -y npm@11 ci

dashboard: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run build

# Type-checks the Svelte and TypeScript sources.
dashboard-check: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run check

# The dashboard's state machines, in Node. No browser and no build.
dashboard-test: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm test

# The app with hot reload on http://localhost:5173, against the dev server
# over the test fakes (TESTING.md). Start that first:
#   BENTO_DEV_PORT=18080 cargo test -p bento-api dev_server -- --nocapture
dashboard-dev: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run dev

build: dashboard
	@$(MAKE) --no-print-directory binaries

# The Rust half of `build`, over a dashboard that is already built.
# install-runners builds the app here and sends it, and each runner runs
# only this, so a runner needs Rust but not Node.
binaries:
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
# with sudo. With BUNDLES=<dir> it sends the release archives in that
# directory instead, and builds nothing.
install-runners:
	@scripts/install-runners.sh $(if $(BUNDLES),--bundles "$(BUNDLES)")

# Start the monitor against this host, without installing it first.
monitor: dashboard
	$(CARGO) run --release --bin bento-monitor

test: dashboard
	$(CARGO) test --workspace

# Unit tests only, without the integration tests.
unit: dashboard
	$(CARGO) test --workspace --lib --bins

# The install scripts, against fakes.
script-test:
	scripts/install_test.sh

# The end-to-end suite (TESTING.md). It runs the real bentod binary, so
# it needs qemu-img, xorriso, and a /dev/kvm the host check can stat.
e2e: dashboard
	$(CARGO) test --package bentod --test e2e -- --nocapture

clippy: dashboard
	$(CARGO) clippy --workspace --all-targets -- -D warnings

fmt:
	$(CARGO) fmt --all

# Fails on unformatted code instead of rewriting it.
fmt-check:
	$(CARGO) fmt --all --check

check: fmt-check dashboard-check dashboard-test clippy test script-test

clean:
	$(CARGO) clean
	rm -rf $(WEB)/build $(WEB)/.svelte-kit
