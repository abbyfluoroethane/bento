CARGO ?= cargo
WEB = web
ARCH := $(shell uname -m)
MUSL = $(ARCH)-unknown-linux-musl

.PHONY: build static dashboard dashboard-check dashboard-test dashboard-dev dev-server test e2e lint fmt check install deploy clean

build: dashboard
	$(CARGO) build --release

# One file that runs on any distribution. It needs musl-gcc.
static: dashboard
	rustup target add $(MUSL)
	CC_$(subst -,_,$(MUSL))=$${MUSL_CC:-musl-gcc} $(CARGO) build --release --locked --target $(MUSL)
	mkdir -p dist && cp target/$(MUSL)/release/bentod dist/bentod-$(ARCH)

# ---- dashboard. npm 11 by name: npm 10 refuses this lockfile.
$(WEB)/node_modules/.package-lock.json: $(WEB)/package-lock.json
	cd $(WEB) && npx -y npm@11 ci
dashboard: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run build
dashboard-check: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run check
dashboard-test: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm test
# Hot reload on http://localhost:5173, against `make dev-server`.
dashboard-dev: $(WEB)/node_modules/.package-lock.json
	cd $(WEB) && npm run dev

# ---- tests. The end-to-end suite is root in a user namespace of its own, so
# it needs no privileges and cannot touch this machine's network.
NAMESPACE = unshare --user --map-root-user --net --mount
test:
	$(CARGO) test
e2e:
	$(CARGO) test --test e2e --no-run
	$(NAMESPACE) $(CARGO) test --test e2e -- --ignored --nocapture a_fleet
# A simulated fleet on port 18080, for work on the dashboard.
DEV_SOCKET = $(CURDIR)/target/dev.sock
dev-server:
	$(CARGO) test --test e2e --no-run
	socat TCP-LISTEN:18080,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:$(DEV_SOCKET) & trap "kill $$!" EXIT; \
	BENTO_DEV_SOCKET=$(DEV_SOCKET) $(NAMESPACE) $(CARGO) test --test e2e -- --ignored --nocapture dev_server
lint:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets -- -D warnings
fmt:
	$(CARGO) fmt
check: dashboard dashboard-check dashboard-test lint test e2e

# ---- this machine: sudo make install. Others: make deploy HOSTS="a b".
install:
	scripts/install.sh target/release/bentod
deploy:
	scripts/deploy.sh $(HOSTS)

clean:
	$(CARGO) clean
	rm -rf dist $(WEB)/build $(WEB)/.svelte-kit
