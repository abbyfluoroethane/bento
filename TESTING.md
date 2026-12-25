# Testing Bento

Bento has two test tiers. Both run on every push, on x86_64 and on arm64.

| Tier | Command | What it drives |
| --- | --- | --- |
| Unit | `make unit` | Each crate against fake seams, in one process |
| End-to-end | `make e2e` | The shipped `bentod` binary, over real sockets |

CI runs the end-to-end tier a second time against the packed static binary.
`BENTO_E2E_BIN` names a `bentod` for the suite to drive instead of its own build.

`make test` runs both. `make check` adds the format check, the lint, and the install script tests (`make script-test`, `scripts/install_test.sh`).

## The unit tier

Every crate keeps its tests beside the code, in `#[cfg(test)]` modules.
The host-touching seams have fakes: `bento_hypervisor::Fake` for libvirt,
injected command runners for `qemu-img` and `xorriso`, `bento_preflight::FakeProbe`
for the host checks, and a clock trait where wall-clock time matters (the
store and the runner fence). Other timers run on tokio's paused time. `bento-monitor` follows the same rule from the
other side: it parses `systemctl show` output and `/proc` text that the
tests supply, and it builds each command as data and asserts on it rather
than running it, so a test never touches the host it describes. Three crates keep golden files: `crates/cloudinit/testdata`,
`crates/hypervisor/testdata` (domain XML for both architectures), and
`crates/network/testdata` (the nftables table and the network XML). A change
to generated output has to be stated, not slipped in.

The runner has its own tests (`crates/runner/src/tests.rs`: admission, outcomes,
clock skew). `crates/preflight` tests every host check against a fake host. The store tests cover two machines, slots, placement, and the
migrations. `bentod` tests network sync, image sync, and the restore trigger
with an in-memory runner client. A mixed-architecture fleet is tested with fake
runners of two architectures: placement, per-architecture image sync, and the
refusal of a foreign architecture.

## The end-to-end tier

The suite lives in `bentod/tests/e2e/`. Each test builds a whole
deployment in a temporary directory and runs the real binary against it.

Real, in every test:

* the `bentod` binary itself, started as a child process, one `serve` per
  test, plus `fetch-images` and `reconcile` as separate invocations;
* configuration parsing, from a generated `bento.toml`;
* the SQLite database, including its schema and the account and token
  rows the test seeds before startup;
* `qemu-img` and `xorriso`, which really do create the overlay disk and
  the seed ISO;
* the HTTP listener, reached over loopback with `reqwest`;
* bearer-token authentication, against the stored SHA-256 hash;
* the whole lifecycle path: the host capacity check, address allocation,
  overlay, seed, domain definition, the state poller, rename, and delete;
* SIGTERM shutdown, which the suite asserts exits cleanly.
* A mixed-architecture deployment (`mixed.rs`): the controller, its own
  `bentod runner`, and a second `bentod runner` whose fake libvirtd reports the
  other architecture, each with its own directories, database, ports, and
  machine ID (`BENTO_MACHINE_ID_FILE`). The image has a different source and
  different bytes for each architecture. The test asserts that each machine
  fetches only its own source (the image server records every path), that
  `/api/images` shows one holder per architecture, that a create with
  `arch` lands on the runner with the runner's checksum as the overlay base and
  the runner's architecture in the domain XML, that a create with no `arch`
  lands on the controller, that an image with a source for one architecture
  goes to its holder, and that a request for an architecture nobody holds is
  refused with the placement reason.

The metrics sampler needs no host, so it has no end-to-end test. The deltas, the ring
buffers, and the per-account totals all take readings as arguments, so
the tests supply them.

Two libvirt procedures cannot work that way, because only a real daemon
shows a wrong field width. `real_daemon_read_only_codec_validation` in
`crates/hypervisor` reads procedures 16 and 159 from the local
`virtqemud`. It carries `#[ignore]`, so run it by hand:

```
sudo -E cargo test -p bento-hypervisor -- --ignored
```

It only reads. Run it after any change to the wire format. Nothing in CI runs it.

Substituted, because a CI runner cannot supply them:

| Substitute | File | Why |
| --- | --- | --- |
| libvirtd | `libvirtd.rs` | Speaks the libvirt RPC protocol on a Unix socket. `bentod` connects to it unmodified and cannot tell the difference. It records every procedure it answers, and the assertions read that recording. |
| The image mirror | `imageserver.rs` | Serves one small qcow2 on loopback, so `fetch-images` runs its real download, checksum, and pin-verification path without the network. |
| `ip`, `sysctl` | stubs on `PATH` | Routes and proxy ARP flags need `CAP_NET_ADMIN`. The stubs accept every change, so the mixed test proves placement and image handling, not routing between its two machines. |
| `nft` | a stub on `PATH` | Loading a real ruleset needs `CAP_NET_ADMIN` and would rewrite the runner's own firewall. The stub records the ruleset instead, and the assertions read what would have been loaded. |

The fake libvirtd writes out the wire encoding again rather than sharing
the client's codec. A fake built on the same encoder could not catch an
encoding mistake.

### What this tier does not cover

No guest ever boots. Nothing verifies that a Debian image really comes up,
that cloud-init really applies the seed, that the SSH frontend really
reaches a guest, or that the nftables ruleset really isolates one user
from another, that routes and proxy ARP converge on two real machines, that a
host firewall lets forwarded traffic through, or that an aarch64 guest boots. Those need real hardware virtualization and real network
namespaces.

Multi-machine support does not
ship on fakes alone. This tier is not that. It is the layer below: everything up to the hypervisor and the
kernel, on any machine, in under a second.

## Running the end-to-end suite locally

It needs three things on the host:

```sh
qemu-img --version     # from qemu-utils
xorriso --version
ls -l /dev/kvm         # only stat'ed, never opened
```

Then:

```sh
make e2e
```

A failing test prints the daemon's own stderr with the assertion, because
a failure here is usually explained by one log line.

Each test gets its own temporary directory, its own loopback port, and its
own daemon, so the suite runs in parallel and leaves nothing behind.

## Continuous integration

`.github/workflows/ci.yml` runs format, lint, unit, and end-to-end on two
runners (it does not run `make script-test`, which `make check` does): `ubuntu-24.04` for x86_64 and `ubuntu-24.04-arm` for arm64. The
matrix does not fail fast, so one architecture failing still reports the
other.

One thing about the arm64 runner is worth knowing. GitHub's hosted arm64
runners have no nested virtualization and therefore no `/dev/kvm`, while
the x86_64 ones do. `bentod serve` treats a missing `/dev/kvm` as a fatal
host requirement, so the workflow creates a stub device
node when the real one is absent. Nothing in this tier opens the device —
the fake libvirtd stands in for everything behind it — so the stub only
satisfies the check that the host claims a KVM device.

That stub is also the boundary of what CI can do. A tier that boots real
guests can never run on the hosted arm64 runners, and would need a
self-hosted runner or a machine with working KVM.

## Dashboard in a browser

The JSON API the dashboard reads is covered by the in-process tests in
`crates/api/src/tests.rs`. `make dashboard-check` type-checks the app with
`svelte-check`. For a look at the real thing, serve the API and the built app
over the test fakes:

```
make dashboard                                                         # build the app
BENTO_DEV_PORT=18080 cargo test -p bento-api dev_server -- --nocapture # leave running
# open http://127.0.0.1:18080/ — signed in as "abby", an operator
make dashboard-dev                                                     # optional: hot reload on :5173
# To restart the server, stop only the listener; a bare `lsof -ti tcp:18080`
# also matches browsers connected to it:
#   lsof -ti tcp:18080 -sTCP:LISTEN | xargs kill
```

The data is in memory and the charts are generated, so they show the "Sample
data" badge. The terminal refuses the dev server, because its origin is not the
base domain; the socket has its own tests in
`crates/api/src/terminal.rs`.

The dev server also runs the MCP connector over a scratch database,
with the demo viewer always signed in. An MCP client on the same machine can
connect to `http://127.0.0.1:18080/mcp` and work on the demo data, and the
consent page and the Connected apps list can be looked at that way. Its origin
is plain HTTP on loopback, which a real deployment never is. The connector's own
tests are in `crates/mcp/src/tests.rs`: they run whole connections over the
real database, and `crates/mcp/src/storage.rs` runs the OAuth library's storage
conformance suite.
