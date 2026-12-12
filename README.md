# Bento

Bento runs Linux virtual machines on one or more libvirt/KVM machines. A user
creates a machine over SSH or in the web dashboard. Bento gives the machine a
static address on the owner's private /24, boots it from an allowlisted
cloud image with cloud-init, and publishes it as `NAME.<your-domain>` over
HTTPS and as `ssh NAME@<your-domain>`. One binary, `bentod`, runs
everything.

**Mixed architectures.** One controller drives any number of machines, and the
machines may differ in architecture (x86_64 and aarch64). A guest has the
architecture of the machine that runs it, because KVM runs only native guests.
Each image in the allowlist has one source for each architecture. Each machine
fetches only the source for its own architecture, and Bento identifies every
version by its checksum, so two machines need not hold the same bytes. A new
instance goes to a machine that holds the image, of the architecture the user
asks for with `--arch` (SPEC 7, 8.2). Bento does not move an instance from one
machine to another.

[SPEC.md](SPEC.md) is the system specification. It is authoritative and
covers one controller with runners on other machines. Read it before you
change anything. [DEPLOYING.md](DEPLOYING.md) is the runbook.
[TESTING.md](TESTING.md) lists the test tiers. [KNOWN-ISSUES.md](KNOWN-ISSUES.md)
lists what is broken and not yet fixed.

## Screenshots

The dashboard, over demo data. The charts read the host and libvirt
every 30 seconds.

![The front page: provisioned resources, the instance table, and host charts](docs/screenshots/dashboard.png)

![One machine: facts, vCPU and memory charts, storage](docs/screenshots/vm.png)

![The settings of one machine](docs/screenshots/vm-settings.png)

![The operator's users page](docs/screenshots/users.png)

![The sign-in page](docs/screenshots/sign-in.png)

## Operator quickstart

**DNS** (SPEC 10.1). Create two `A` records that point at the host:

1. `bento.example.org`
2. `*.bento.example.org`

**Host.** You need a Linux machine with `/dev/kvm`, `libvirtd` on
`qemu:///system`, and `qemu-img`, `xorriso`, `nft`, and `ip` on `PATH`. Run
`bentod` as root: it runs `nft` and `ip` and binds port 22. `bentod serve`
refuses to start when `/dev/kvm`, the libvirt socket, `qemu-img`, `xorriso`, or
a directory is missing (SPEC 4.2). It does not look for `nft` or `ip`. Run
`bentod check` first. It lists every requirement with a fix and changes nothing.

**Config.** Copy [`bento.example.toml`](bento.example.toml) to
`/etc/bento/bento.toml`. Set `base_domain`, the `[oidc]` provider for
the dashboard, and one `[[images]]` entry with a source for each architecture you run. Then
download the images for this machine:

```
bentod fetch-images
```

**Processes** (SPEC 3). Run each one under systemd with
`Restart=on-failure`, after the libvirt sockets:

```
bentod serve    # control plane: database, policy, restore, dashboard (port 10080)
bentod proxy    # HTTP proxy: the main port and ports 3000-9999
bentod sshd     # SSH frontend and CLI: port 22
bentod runner   # on every other machine that holds guests; on the controller machine too, once there are two machines
```

One machine needs no runner. With more than one machine, list every machine in
`[[runners]]`, the controller machine included (under any name), and run `bentod runner` on each
(SPEC 3.4). `DEPLOYING.md` section 6 has the steps, and SPEC 9 and 15 have the
network and the protocol.

**TLS** (SPEC 11.1). Bento does not terminate TLS. Put a TLS terminator such
as Caddy in front, with a wildcard certificate for the base domain, and
bind `listen.https` to a private address for it to forward to.
`DEPLOYING.md` section 5 has a Caddy site.

`serve` owns the database. Back it up with `bentod dump-db`, never with a
file copy, together with the image and storage directories (SPEC 16.3).
`bentod restore-db` puts a copy back, with the units stopped; it keeps a
copy of the database it replaces. `bentod reconcile` reports
disagreements between libvirt and the database and changes nothing.
`bentod images` lists the images.

**`bento-monitor`** is a terminal screen for the same work. It installs
both binaries, the directories, the configuration, and the units the
machine's role calls for. It starts, stops, and watches them, and its
Fleet screen reports every machine of the deployment. It is a shim over
`systemctl`: it shows each command, then runs it in your terminal. See
`DEPLOYING.md` section 6.

**Users.** The first OIDC login for an identity creates the account and
its /24 (SPEC 13). To use the command line, a user runs
`ssh bento.example.org` with an unknown key, opens the link it prints, and
confirms the fingerprint. Set `allow_signup = false` under `[oidc]` to
freeze the user list. There is no per-user quota: an account can use
whatever its machine still has (SPEC 8.1).

Names in `operators` get the database download, the users page, and the
configuration page (SPEC 19.6).

## Development quickstart

You need the Rust release that `rust-toolchain.toml` pins, a C compiler
for the bundled SQLite, and Node 22 or later with npm to build the
dashboard app (`crates/dashboard/web`). The deployed binary embeds the
built app and needs no Node. You do not need cmake or clang: every TLS
user is pinned to the `ring` provider.

```
make build       # target/release/bentod and target/release/bento-monitor
sudo make install   # install on this machine, with a backup and a rollback line
make install-runners  # every other runner builds this tree and installs it, over SSH
make monitor     # build and start the terminal screen against this host
make check       # fmt, clippy -D warnings, every test, install script tests
make unit        # the in-process tests only
make e2e         # the end-to-end suite: the real binary, over real sockets
```

Everything that touches the host sits behind a small trait with an
in-memory fake, so the unit tests run anywhere. `bentod/tests/e2e/` runs
the real binary against a fake libvirtd on a unix socket. `TESTING.md`
says what is real and what is substituted. CI runs both tiers on x86_64
and arm64.

The crates:

- `bentod`: subcommand dispatch and the wiring of all crates.
- `bento-monitor`: the operator's terminal screen.
- `crates/types`, `crates/config`, `crates/store`: domain types, TOML
  configuration, and SQLite persistence (SPEC 4.3, 16).
- `crates/hypervisor`, `crates/images`, `crates/cloudinit`,
  `crates/network`, `crates/lifecycle`: host-side machinery (SPEC 5, 6, 7,
  9, 14). The hypervisor crate speaks libvirt's XDR RPC directly and binds
  no C library.
- `crates/runner`: the runner protocol and its fence (SPEC 15).
- `crates/hostinfo`: machine ID, hostname, and host figures.
- `crates/preflight`: the host checks behind `bentod check`, the startup
  checks of `serve` and `runner`, and the Host tab of `bento-monitor`
  (SPEC 4.2).
- `crates/sshfront`, `crates/cli`: SSH frontend and command line (SPEC 12,
  18).
- `crates/proxy`: the HTTP proxy behind the TLS terminator (SPEC 11).
- `crates/auth`, `crates/api`, `crates/dashboard`: identity, the JSON API,
  the dashboard pages and templates, and the dashboard's static assets
  (SPEC 13, 17).

## Status

Bento runs for one operator on a real deployment. Every crate has unit tests
against fakes, and the end-to-end suite drives the real binary through the
instance lifecycle, including a controller and a runner of different
architectures as real processes. These have no automated test and need live
hardware: a guest boot, the nftables policy on a real kernel, routes and proxy
ARP across two machines, the effect of a host firewall, and a guest of each
architecture (SPEC 20).

Known gaps are in [KNOWN-ISSUES.md](KNOWN-ISSUES.md). The ones that matter first:

- `console` is a stub. Use `ssh NAME@<domain>`.
- `rename` needs a stopped machine, because the libvirt domain carries the name.
- `cp` works only for an instance on the controller machine.
- The three controller processes share one SQLite database over WAL, and the SSH
  frontend also writes to it (SPEC 3.2).
- Dashboard sessions live in `serve` memory. A restart signs dashboard users out.
- Only OIDC creates accounts. No command mints an API token.
