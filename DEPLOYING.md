# Deploying Bento

A runbook for bringing Bento up, on one machine first and then on more,
written from a real first deployment: Fedora 44 on aarch64 (Asahi), behind a Caddy that
already owned port 443 for other domains.

This file is the order to do things in, and the traps that cost time the
first time through. [TESTING.md](TESTING.md) and
[KNOWN-ISSUES.md](KNOWN-ISSUES.md) are beside it.

## 1. Host requirements

`bentod serve` and `bentod runner` refuse to start when one of these is
missing:

- `/dev/kvm`
- `libvirtd` answering on a local socket
- `qemu-img` and `xorriso` on `PATH`
- a writable image directory and storage directory

A runner also refuses to start when its libvirt reports an architecture other
than x86_64 or aarch64.

`nft` and `ip` must also be on `PATH`. The startup check does not look for them,
so a machine without one starts and then fails at the first ruleset or route
(KNOWN-ISSUES 10). **Run `bentod check` on every machine before the first
start.** It lists every requirement with a fix and changes nothing. It also
looks for `nft` and loads a test table, which proves that the process may change
the firewall. It does not look for `ip`. A fatal line gives exit status 1. Run
it as root: another user sees only what that user can do.

```
sudo bentod check                # the role follows the configuration
sudo bentod check --online       # also resolves the DNS names and the OIDC issuer
```

On Fedora, `libvirt-daemon-kvm`, `qemu-img`, `xorriso`, and `nftables`
cover it. KSM is a warning, not a requirement; enable it or run
`ksmtuned` to share memory between guests that boot from the same image.
It has known side channels between guests, so weigh it when your users do
not trust each other.

A name in `operators` can download the database, which holds emails, OIDC
subjects, and token hashes. It does not give root on any machine.

### Root access

Bento needs root: it runs `nft` and `ip`, writes sysctls, and by default binds
port 22. Membership of the libvirt group is not enough. `nft` needs
`CAP_NET_ADMIN` in the host network namespace, and port 22 needs
`CAP_NET_BIND_SERVICE`.

Bento does not terminate TLS. A TLS terminator such as Caddy goes in
front of the proxy (section 5).

### Modular libvirt daemons

Bento's default socket is the monolithic
`/var/run/libvirt/libvirt-sock`. Modern Fedora ships the modular
daemons instead and that path does not exist. Point the URI at
`virtqemud` — it forwards the network driver calls Bento makes on to
`virtnetworkd`, so one socket is enough:

```toml
libvirt_uri = "qemu:///system?socket=/run/libvirt/virtqemud-sock"
```

```
systemctl enable --now virtqemud.socket virtnetworkd.socket
```

Check it before going further:

```
virsh -c 'qemu:///system?socket=/run/libvirt/virtqemud-sock' net-list --all
```

### Guest architecture

A guest has the architecture of the machine that runs it: the domains are
`type='kvm'`. A deployment may mix x86_64 and aarch64 machines, and the
controller's own machine is one of them. Give each image one source per
architecture:

```toml
[[images]]
name = "debian-13"
[[images.sources]]
arch = "x86_64"
url = "https://cloud.debian.example.org/debian-13-genericcloud-amd64.qcow2"
[[images.sources]]
arch = "aarch64"
url = "https://cloud.debian.example.org/debian-13-genericcloud-arm64.qcow2"
```

Each machine fetches only the source for its own architecture:
`bentod fetch-images` on the controller machine, and the poll of `serve` for
each runner (`bentod sync-images` forces a refetch). A machine that has no source
for its architecture skips the image. A new instance is placed on a machine that
holds a current version of the image. `bentod images` shows, for each image and
architecture, which machines hold which version. `new --arch aarch64` asks for
one architecture. Without it, placement chooses. The domain XML adapts itself:
machine `virt`, GICv3, `host-passthrough`, and the seed CD-ROM on virtio-scsi on
aarch64. A `host-passthrough` guest needs a CPU of the same model if
it ever runs on another machine, and Bento does not check CPUs.

Pin the checksum of a source when a change of bytes is not acceptable. An
unpinned source is trusted on first use, and a later build is stored beside the
old one.

A machine needs KVM for its own architecture. A hosted arm64 CI runner has no
KVM. A real aarch64 machine does, for example one running Asahi Linux.

Every domain boots UEFI, so a machine needs the firmware for its
architecture: `edk2-ovmf` on x86_64 and `edk2-aarch64` on aarch64 (Fedora
package names). `bentod check` does not look for it. On x86_64, libvirt
chooses the Secure Boot build of OVMF, with the usual keys enrolled. The
Fedora 44 cloud image boots with it. An image with an unsigned boot
loader does not.

The packages for a Fedora machine of either architecture: `libvirt-daemon-kvm
qemu-kvm qemu-img xorriso nftables ksmtuned` and the firmware. `ksmtuned`
supplies `ksm.service`. If you set the KSM values by hand, disable
`ksmtuned.service`: it counts page cache as free memory and can turn KSM off.
The package install enables the modular libvirt sockets but does not start
them until the next boot: `systemctl start virtqemud.socket
virtnetworkd.socket`. `pages_to_scan` counts pages, so a 4 KiB-page x86_64
kernel needs four times the value of a 16 KiB-page Asahi kernel for the same
scan rate.

An entry that still uses `url` and `checksum` directly is read as the source for
the architecture of the machine that reads the file, with a warning. Move it
under `[[images.sources]]`.

### Getting the binaries

Each release on GitHub has one archive per architecture,
`bento-x86_64-linux.tar.gz` and `bento-aarch64-linux.tar.gz`. The binaries
are static, so they run on any distribution and need no Rust or Node.
Download them, check that this repository's workflow built them, and
install:

```
gh release download --repo abbyfluoroethane/bento --pattern 'bento-*'
sha256sum --check bento-*.sha256
gh attestation verify bento-x86_64-linux.tar.gz --repo abbyfluoroethane/bento
tar -xzf bento-x86_64-linux.tar.gz
sudo bento-x86_64-linux/install.sh
```

The archive also holds `bento.example.toml` for section 4. The Install tab
of `bento-monitor` builds from a source tree, so with an archive do the
binary and configuration steps by hand; the other steps work.

A push to `main` or a pull request makes the same archives as workflow
artifacts, for tests only. They expire after 14 days. To publish a release,
set `version` in `Cargo.toml`, and push the tag `v<version>`.

### Building the binary

Rust stable, from `rust-toolchain.toml`. The channel is pinned to the
release that Fedora ships (the `rust` package), so a `dnf` build and a
`rustup` build use the same compiler. `rustup` picks it up on its own.
You also need Node 22.18 or later to build the dashboard app. The build
fetches npm 11 itself, because Fedora 44's npm 10 refuses the lockfile.
`make build` builds the app, then produces `target/release/bentod` with
it embedded, so the deployed artifact is one file and needs no Node
runtime. The same build produces
`target/release/bento-monitor`, the terminal screen over the units
(section 6); the host needs it only if you want it.

The build needs a C compiler for the bundled SQLite. It deliberately
does **not** need cmake or clang: every TLS user is pinned to the `ring`
crypto provider, because `aws-lc-rs` cannot build without them. If a
dependency bump ever drags `aws-lc-rs` back in, the build breaks on a
host like this one — `cargo tree -i aws-lc-rs` names the culprit.

## 2. Ports

Bento binds these:

| What | Default | Notes |
|------|---------|-------|
| control plane | `127.0.0.1:10080` | must be **outside** the proxy range |
| proxy, main port | `127.0.0.1:10443` | plain HTTP; carries the base domain and instances' default HTTP port. The TLS terminator forwards here (section 5) |
| proxy, high ports | `3000-9999` | on the address of the main port; port N goes to port N on the guest |
| SSH frontend | `:22` | |
| runner, on each machine that runs one | `127.0.0.1:10443` | the same port as the proxy default. Set `[runner] listen` to the underlay address |

**The proxy binds every port of the high range and fails if any one is
taken.** Check the range before the first start:

```
ss -tlnp | awk '{split($4,a,":"); p=a[length(a)]; if (p+0>=3000 && p+0<=9999) print $4, $6}'
```

On a stock Fedora desktop this finds two:

- `cockpit.socket` on 9090 — `systemctl disable --now cockpit.socket`
- LLMNR on 5355 — drop a file in `/etc/systemd/resolved.conf.d/` with
  `[Resolve]` / `LLMNR=no` and restart `systemd-resolved`

Or narrow `proxy_port_min`/`proxy_port_max` to a clear range.

If the host already runs sshd on 22, move it (or move Bento's
`listen.ssh`). Bento's frontend must own the port users will `ssh` to.

### The runner port, when there is more than one machine

A deployment that runs guests on more than one machine adds a runner port
on each of them. **Bento trusts the network that port sits on.** It runs
no certificate authority and authenticates nothing between the controller
and its runners, because a protected LAN or a routed VPN has already
decided who can reach the port.

That makes two rules absolute:

* Put every Bento machine on a **protected LAN, or a routed VPN** such as
  WireGuard or Tailscale. Never expose a runner port to the public
  internet, and never run Bento on a network you share with people you do
  not trust.
* Bind the runner listener to the **underlay address**, never to a
  wildcard. Bento's table drops every packet from a guest to the host's own
  addresses (its `input` chain) except TCP 80 and 443, and every packet
  from a guest to a runner or controller address (its `forward` chain).
  A guest therefore reaches the public HTTP ingress and nothing else, and
  never the runner port. The bind is a second layer; a wildcard bind
  would remove it. A service on the host
  that a guest needs, such as a resolver, must run outside the host or be
  reached through the public address of another machine.

Guests are not trusted and never were. The trust here is in your own
network, not in the virtual machines running on it.

### The host firewall

A host firewall on a Bento machine has to let guest traffic be forwarded
onto the user bridges. **On a machine that runs firewalld, Bento arranges
this itself.** With any other firewall, do it by hand before you give a
second machine a slot.

nftables runs every base chain at a hook. Bento's `accept` ends only its
own chain; the packet still meets the next table's, and one `drop` or
`reject` anywhere is final. So a host firewall that rejects forwarded
traffic overrides Bento, whatever Bento's table says.

This costs nothing on one machine, because nothing is forwarded from off
the machine. It matters the moment a guest on one machine has to reach a
guest on another: the packet arrives on the underlay interface and has to
be forwarded onto a user bridge. A firewall that rejects it produces the
same signature as a missing route: the guest sees nothing, and every
Bento rule still looks right.

When another machine owns a slot and firewalld runs, `bentod runner` and
`bentod serve` each check their own machine and write two permanent
settings if they are not in effect:

* The zone `bento`, with `private_range` as its source and the services
  `http` and `https`. These are the ports that Bento's own table lets a
  guest reach on the host.
* The policy `bento-forward`, from `ANY` to `ANY`, which accepts forwarded
  traffic to and from `private_range`. It does not open a port of the host.

Bento then reloads firewalld once. **A reload drops runtime rules that you
did not save with `--permanent`**, so save them first. The settings name no
bridge, so a new user needs no change. Bento owns this zone and this policy;
put your own rules in another zone. Look at them with:

```
firewall-cmd --zone=bento --list-all
firewall-cmd --policy=bento-forward --list-all
```

This does not widen what a guest may reach. Bento's own table still
carries the whole policy: it permits traffic only between two addresses
of the same user, and it permits a frontend on another machine only to an
instance's published ports.

Older versions of this document gave the `bento` zone the target `ACCEPT`.
Bento changes it to `default`, because `ACCEPT` opened every port of the
host to a packet with a source in the guest range.

If the change fails, the log has `firewalld not configured` with the reason,
and Bento does not try again until the unit restarts. One cause is
another zone that already has `private_range` as a source.

**Bento does not open the runner port.** That port has no authentication,
so open it yourself, and only to the controller. On each runner, with the
address of the controller and the zone of the underlay interface:

```
firewall-cmd --permanent --zone=<zone> --add-rich-rule='rule family="ipv4" source address="10.0.0.188" port port="10443" protocol="tcp" accept'
firewall-cmd --reload
```

`firewall-cmd --get-zone-of-interface=<interface>` names the zone. The
public ports of the controller (section 2) are also yours to open.

`bentod runner` names any other table it finds filtering the forward hook,
once the machine has a slot another machine routes to:

```
another nftables table filters the forward hook; Bento cannot accept
what it rejects  tables="ip filter FORWARD"
```

That message is advice, not a fault. It appears when Docker or libvirt has
a table there, even one that rejects nothing. It leaves out firewalld when
the settings above are in effect.

## 3. DNS

Two records pointing at the host:

```
bento.example.org      A   <host address>
*.bento.example.org    A   <host address>
```

**Use an A record for the base domain, not a CNAME.** A CNAME at
`bento.example.org` masks the `_acme-challenge.bento.example.org` name
underneath it, and the DNS-01 challenge for the wildcard certificate
then fails. This is easy to miss because the CNAME itself resolves fine.

A second, related trap: the `*.bento.example.org` wildcard also matches
`_acme-challenge.bento.example.org`, so a resolver with the wildcard
cached can answer the propagation check from the wildcard instead of the
TXT record. Point the propagation check of the TLS terminator's ACME
client at public resolvers if it lets you (section 5).

## 4. Configuration

Copy `bento.example.toml` to `/etc/bento/bento.toml`. The minimum is
`base_domain`, one `[[images]]` entry, and a private `listen.https` for
the TLS terminator to forward to (section 5).

```
mkdir -p /etc/bento /var/lib/bento/storage
install -m 0600 bento.example.toml /etc/bento/bento.toml
$EDITOR /etc/bento/bento.toml
bentod fetch-images
```

**Create `storage_dir` yourself.** Bento checks that the storage and
image directories exist and are writable but does not create them, so a
plain `mkdir /var/lib/bento` leaves `serve` refusing to start:

```
bentod serve: host requirements not met:
  storage directory: No such file or directory (os error 2)
```

The image directory is easy to miss as a trap because `fetch-images`
creates it on the way past; nothing does the same for storage.

`fetch-images` downloads, verifies, and stores each allowlist entry by
checksum. Instances cannot be created until it has run: the allowlist
row alone is not enough, the image needs a fetched version.
`bentod images` lists what is stored, with the current checksum of each
allowlist entry and how many instances still run an older one.

### Upgrading a database that had container images

Bento no longer builds container images. Before the upgrade, remove every `oci`
image entry from the configuration, because an `oci` entry stops startup. A
`[bootc]` table still loads, with a warning, and has no effect. Migration 12
deletes such images that no instance uses. One that an instance still uses stays
as a retired image: the instance runs on, but no new instance can use it.

## 5. The TLS terminator

Bento does not terminate TLS. Its proxy speaks plain HTTP, and
a TLS terminator in front of it owns port 443 and the one certificate.
The one deployment so far runs Caddy for this, next to other domains on
the same port. Set:

```toml
[listen]
https = "127.0.0.1:10443"   # private: these listeners have no TLS
```

The proxy routes on the `Host` header, which is what a forwarded request
carries. From a loopback peer it keeps the terminator's
`X-Forwarded-Proto` and adds to its `X-Forwarded-For`, so a guest sees
`https` and the client address. From any other peer it replaces both. A terminator on another machine therefore cannot report the
client, and guests see `http`. The proxy logs a warning at startup when `listen.https` is not
a loopback address, because the internet must not reach plain HTTP
listeners directly.

A configuration from the version that terminated TLS can still hold
`tls = "off"` under `[listen]` and an `[acme]` table. Bento ignores both
and logs a warning at startup that asks you to remove them. Any other `tls`
value stops startup, and so does an `[acme]` table without `tls = "off"`:
that file expects TLS from Bento, and Bento no longer gives it. Before the
upgrade, put the TLS terminator in front, set `listen.https` to a loopback
address, and remove `[acme]`.

The port in `listen.https` becomes the proxy's main port, so pick one
outside the high range. A matching Caddy site:

```caddy
*.bento.example.org, bento.example.org {
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1 9.9.9.9
	}

	reverse_proxy 127.0.0.1:10443
}
```

Two things about that block:

- A wildcard certificate covers **one** label. `*.example.org` does not
  cover `*.bento.example.org`; the site needs its own certificate.
- The `resolvers` line is the wildcard-shadowing fix from section 3.
  Without it the DNS-01 check times out with "timed out waiting for
  record to fully propagate" even though the TXT record is correct at
  the authoritative servers. Verify with
  `dig +short TXT _acme-challenge.bento.example.org @1.1.1.1` against a
  public resolver and against the local one — a difference is the tell.

The high ports stay on whatever `listen.https` binds. On loopback they
are not reachable from the internet, and a Caddyfile site address cannot
express a port range, so publishing them through Caddy means one site
block per port. Narrow the range first.

The front proxy must pass the `Origin` header with no change, and users
must open the dashboard at `https://<base_domain>`. Bento compares the
`Origin` of each request that changes state with that value,
so a second domain for the dashboard cannot send such a request.

### Reaching instances under a second domain

A front proxy can also publish instances under a domain that is not
`base_domain` — a short alias zone, say, with `<service>.example.net` a
CNAME onto `<service>.bento.example.org`:

```
git.example.net   CNAME   git.bento.example.org
wiki.example.net  CNAME   outline.bento.example.org
```

Both names already resolve to the host, so the requests arrive at the
front proxy either way. Two things are needed to serve them.

The alias domain needs **its own certificate**, for the same
one-label reason as above: `*.bento.example.org` does not cover
`*.example.net`. If the alias zone sits in a different DNS account, that
is a second API token, not the one for the base domain.

The alias name must then be **rewritten to the `base_domain` name it
stands for** before the request is forwarded. The proxy routes on the
`Host` header alone. A `Host` outside `base_domain` fails the suffix
strip and answers 404:

```caddy
*.example.net, example.net {
	tls {
		dns cloudflare {env.ALIAS_CF_API_TOKEN}
	}

	map {host} {bento_host} {
		wiki.example.net           outline.bento.example.org
		~^([^.]+)\.example\.net$   "${1}.bento.example.org"
		default                    ""
	}

	@instance vars_regexp {bento_host} .
	handle @instance {
		reverse_proxy 127.0.0.1:10443 {
			header_up Host {bento_host}
		}
	}

	handle {
		abort
	}
}
```

The regex row carries every alias whose label already matches the
instance name; spell out the ones that differ above it, since `map`
takes the first matching row. The empty `default` drops the apex and
anything more than one label deep — the regex is deliberately
`[^.]+`, because the proxy rejects a name containing a dot before it
ever reaches the instance lookup.

That 404 is the trap worth knowing about. It is the same 404 that a
missing name, a released name, and an instance with visibility off all
return, byte for byte and by design — so a missing `Host`
rewrite reads as "the instance does not exist" rather than as a routing
mistake. `curl -sI --resolve <alias>:443:<host address> https://<alias>/`
against both the alias and the `base_domain` name is the quick tell: the
`.bento` name answers and the alias 404s.

One consequence to expect. The proxy forwards the rewritten name to the
guest, in both `Host` and `X-Forwarded-Host`, so the application inside
the instance sees `<service>.bento.example.org` and never learns the
alias. An application configured with a canonical URL will redirect
visitors from the alias back to that name. Nothing in the proxy can fix
this — the guest's own configuration has to name the alias.

## 6. Running it

Four units, one per process. `bentod-serve` owns the database;
start it first. The fourth, `bentod-runner`, is only needed once a
deployment runs guests on more than one machine; see below.

```ini
[Unit]
Description=Bento control plane
After=network-online.target virtqemud.socket virtnetworkd.socket
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/bentod serve
Restart=on-failure
RestartSec=5s

[Install]
WantedBy=multi-user.target
```

The `proxy` and `sshd` units are the same with the subcommand changed
and `After=bentod-serve.service` added — but the proxy needs one more
line:

```ini
LimitNOFILE=65536
```

**Without it the proxy dies partway through binding the high range**:

```
bentod proxy: proxy: bind port 4011: Too many open files (os error 24)
```

The range is one listening descriptor per port — about 7000 of them —
and systemd hands a service a soft `RLIMIT_NOFILE` of 1024 even where
the hard limit is 524288. The failing port number moves around, which
makes this look like the "some other process holds a port" failure from
section 2; the `Too many open files` text is what tells the two apart.
Check the limit a unit will actually get with
`systemctl show bentod-proxy -p LimitNOFILESoft`.

The proxy does not raise its own limit, so the unit has to set it.

```
systemctl enable --now bentod-serve bentod-proxy bentod-sshd
```

### bentod-runner, on a machine that holds guests

`bentod-runner` is the service the controller calls to act on one
machine's libvirt. A deployment with one machine does not need it,
and nothing breaks if it never runs.

**Which units go where.** A machine that only holds guests runs
`bentod-runner` **alone**. The controller machine runs `serve`, `proxy`, and
`sshd`. Once the deployment has a second machine, it also runs
`bentod-runner` and has its own `[[runners]]` entry:

* Placement weighs only machines that the poll has observed, and the poll calls
  only a machine with an `endpoint`. An unlisted controller machine never
  answers, and a create fails with `never answered the controller`.
* The other machines route to the guests of the controller machine, and admit
  the frontend, through its `underlay` address. With no entry they have neither.
* The `name` of the entry is free. On the first poll the controller adopts the
  entry into the host row that `serve` made for its own machine. That row keeps
  the hostname as its label, and the dashboard and `bento-monitor` show the
  hostname, not the config name. Do not reuse the `endpoint` of the entry for
  another name later: the endpoint finds the adopted row.
* `[runner] listen` must be an address of its own, normally the underlay
  address. Its default, `127.0.0.1:10443`, is also the default of the proxy's
  main listener, and config validation does not compare the two
  (KNOWN-ISSUES 13).

`serve` converges the routes and proxy ARP flags of its own machine itself, so
a single-machine deployment runs no `ip` command. The entry
itself is manual (KNOWN-ISSUES 12). Do not enable `bentod-serve`, `bentod-proxy`,
or `bentod-sshd` on any other machine: one deployment has
one control plane, and a second `serve` against a second database would
be a second Bento.

`bento-monitor` reads the role from the machine and writes only the unit
files that role calls for, so a runner-only machine gets `bentod-runner`
and nothing else. The role follows the configuration: write the
`[runner]` section below, with `listen` on this machine's own underlay
address, before the unit-file step. A machine still on the loopback
default reads as a controller, and the step would then write all four.

```ini
[Unit]
Description=Bento runner service
After=network-online.target virtqemud.socket virtnetworkd.socket
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/bentod --config /etc/bento/runner.toml runner
Restart=on-failure
RestartSec=5s

[Install]
WantedBy=multi-user.target
```

Its configuration needs the `[runner]` section from section 2, and the
`listen` address must be that machine's own underlay address. A wildcard
is refused at startup, because it would put the management port on the
user bridges.

### Adding a machine to the fleet

The order matters. The new machine is prepared first, and the controller
is told about it last, so the controller never calls an address that
answers with something unexpected.

**On the new machine**, run `bento-monitor` and work down the Install
tab, exactly as for a first host:

1. Build and install the binaries. Install the pinned compiler first
   (`dnf install rust cargo gcc make` on Fedora). From the controller,
   `make install-runners` can do the build and the install before the
   machine is in `bento.toml`: give it a `Host` entry and a file that
   names only it, for example
   `BENTO_CONFIG=/tmp/new.toml make install-runners`, where the file holds
   one `[[runners]]` entry with its `name` and `endpoint`.
2. Write the configuration. Set `[runner] listen` to this machine's own
   underlay address, and `fence_db` to a path on local disk. The header
   reads `runner` from here on, and the Install and Services tabs then
   expect one unit rather than four.
3. Create the directories.
4. Install the unit file.
5. Enable it at boot.

Then start `bentod-runner` on the Services tab. Leave `bentod-serve`,
`bentod-proxy`, and `bentod-sshd` alone: one deployment has one control
plane. The Fleet tab reports `accepted 0` until the controller first
reaches it.

Check the log says what you expect:

```
runner listening addr=10.0.0.97:10443 machine_id=0123abcd... accepted_epoch=0
```

The machine ID is that machine's `/etc/machine-id`. It is the identity
Bento keys the host row on, so a rename never makes a second row.

**On the controller**, add the machine to the configuration. The first time you
add a second machine, also add the controller machine itself, under any `name`,
with its own underlay address, and a `[runner] listen` of its
own, and start `bentod-runner` there (see "Which units go where"):

```toml
[[runners]]
name = "controller.example.org"      # any name; the row keeps the hostname as its label
endpoint = "http://10.0.0.188:10443"
underlay = "10.0.0.188"

[[runners]]
name = "runner-a"
endpoint = "http://10.0.0.97:10443"
```

Restart `bentod-serve`. It creates the host row, calls the endpoint, and
learns the machine ID from the first answer. Nothing needs an enrollment
secret: the network is the trust boundary.

**Give it a slot.** A machine with no slot owns no addresses and takes no
instances. Slot ownership is deployment-wide: the runner
that owns slot 1 owns slot 1 of every user's `/24`.

```
bentod slots                     # what the division is now
bentod slots set-prefix 25       # divide each user /24 into two halves
bentod slots give 1 runner-a      # give the second half to the new machine
bentod slots plan runner-a        # what it will be told, before it is told
```

Subdivision moves nothing. Each old slot splits into children that stay
with their old owner, and every guest keeps its address and its `/24`
configuration. A guest treats the whole user network as
on-link and asks for a remote address by ARP; the machine it is on
answers and routes the packet. Nothing inside a guest
changes, and nothing needs restarting.

`bentod slots plan` prints the routes, the proxy ARP settings, and the
firewall a machine will be given, without applying any of it. Read it
before a prefix change to see what the change will do.

The controller installs the network on its next poll, at most 30 seconds
later. Check both machines:

```
ip -4 route | grep 10.100        # a route for each slot another machine owns
```

**Wait for the image sync.** The poll fetches, on the new machine, the source
for that machine's architecture of every allowlisted image. The machine takes
placement for an image when it holds a current version of it. Other machines
are not held back. `bentod images` shows, for each image and architecture,
which machines hold which version. A create that no machine can take lists the
reason for each machine, for example `tsukasa: holds no aarch64 version of
debian-13`. This clears by itself. A large image on a slow link takes a while.

> **A machine keeps every version its own guests need.** An image
> version is the qcow2 backing file of every overlay built from it, so
> Bento never replaces one; a newer build lands beside it.
> Pulling a new version with `bentod sync-images` is safe with guests
> running, and it runs beside `bentod-serve`.

> **The SSH frontend creates nothing.** An unknown key connecting to
> `bentod sshd` gets a three-minute link to sign in with and nothing
> else — no user row, no /24, no libvirt network. It is
> designed to answer the public internet.
>
> Who gets an account is decided by your OIDC provider, because a
> verified login for an identity Bento has not seen creates the account.
> Set `allow_signup = false` under `[oidc]` to refuse those logins and
> freeze the user list at whoever already exists.

Verify:

```
bentod reconcile                       # "libvirt and the database agree"
curl -sI https://bento.example.org/    # dashboard
```

### Upgrading

An upgrade is a binary swap. Build as yourself, install as root, and
then restart the units yourself:

```
make build                 # also writes target/release/BUILD
sudo make install          # this machine
make install-runners       # every other runner builds and installs, over SSH; not with sudo
```

`sudo make install` does not build. Under sudo, root has no toolchain,
and a build as root makes `target/` belong to root. Before it replaces
the binaries, it keeps a way back in `/var/lib/bento/rollback/`: the
old `bentod` and `bento-monitor`, and on the machine that runs `serve`,
a database copy. It keeps the newest five sets. It then prints the
restart command for the units on this machine and the rollback
command. If the build is already installed, it does nothing.

**The installed binary makes the database copy, never the new one.**
`dump-db` does not migrate the database, but in older builds it did. A
copy made by such a build would migrate the live database under the
running `serve` first, and then the copy would be worth nothing.

`BUILD` records the commit, the runner protocol version, and the newest
migration. The install compares it with the build it replaces:

* A new schema means `serve` migrates the database at its next start.
  The printed rollback then includes the `restore-db` step.
* A new protocol version means the machines cannot talk across the
  change. Install every machine, then restart them all together.

**From release archives**, no machine compiles. Put the archives of every
architecture you have, with their `.sha256` files, in one directory. Install
this machine with `sudo bento-<arch>-linux/install.sh`, and then run:

```
make install-runners BUNDLES=<dir>
bento-x86_64-linux/install-runners.sh --bundles <dir>    # the same, with no source tree
```

Each runner gets the archive for its `uname -m`, over SSH. The command checks
every archive and runner first, and changes nothing if one is missing, does
not match its checksum, or comes from another build. The runner needs the same
`Host` entry as below, and no compiler.

**Without archives, `make install-runners` builds on every other runner.** It reads the
`[[runners]]` of `/etc/bento/bento.toml`, skips the entry at this
machine's own `[runner] listen` address, and connects to each other
runner **by its name**. Each runner therefore needs a `Host` entry in
your `~/.ssh/config`:

```
Host runner-a
    HostName 10.0.0.97
    Port 2222
    User operator
```

The SSH details stay out of `bento.toml` on purpose. The configuration
refuses an unknown key, so a new key there stops an older binary, and
that is the binary a rollback must start.

A deployment can mix x86_64 and aarch64 machines, and one binary does
not run on both. So the command does not send a binary. It sends the
source tree (the files git tracks, and the untracked files git does not
ignore, without `target/`) to `~/.cache/bento-build/src` on each
runner, builds it there as you with `make binaries`, and then runs
`scripts/install.sh` from that tree under `sudo`. The `target/`
directory stays between runs, so the next build is incremental.

The dashboard app is the same on every architecture, so it is built
once, here, by `make build`. The command sends
`crates/dashboard/web/build` with the tree and stops when it is
missing. `make binaries` is the Rust half of `make build`. Thus a
runner needs Rust, but not Node.

Each runner needs the compiler that `rust-toolchain.toml` pins, in the
login environment of your SSH user. On Fedora, `dnf install rust cargo
gcc make` gives the same release when the pin follows Fedora. A
`rustup` install also works: it reads the pin from the tree. The command
checks every runner first, and changes none of them when one has another
release. Run `dnf upgrade` on every machine before a deploy. When Fedora has
moved to a new Rust, move the pin to it.

Two builds for two architectures cannot have the same checksum, so the
check is the `BUILD` file, not the binary. Before it sends the tree, the
command writes the `BUILD` of that tree. A runner whose build reports
another commit, protocol, or schema is refused before the install.
After the install, it checks that `/usr/local/bin` holds the binaries
that the runner built. A runner that fails stops the run, and the
runners after it are not touched.

It restarts nothing. At the end it prints one `ssh -t <runner> 'sudo
systemctl restart bentod-runner'` line for each runner. Restart `serve`
on the controller first, then its other units, then each runner. Then
check `bentod slots` and `bentod reconcile`.

The controller does not send binaries over the runner port. That port
has no authentication, and a binary sent over it would make it a way
to run code as root on every runner.

### bento-monitor, the terminal screen

Everything in sections 4 and 6 also has a screen. `make build` produces
`target/release/bento-monitor` beside `bentod` and names both when it
finishes. Run it on the host:

```
sudo bento-monitor                     # -config, -binary, -monitor, and -source override the paths
```

Run it as root, or as a user who can `sudo` — it adds the `sudo` itself,
per action. **Do not make it setuid.** The monitor's whole method is to
run a command the operator chose, in the operator's terminal: setuid root
would turn `EDITOR`, `-source` (which builds, so `build.rs` runs), and
`-binary` into a local root shell, and it would drop the authentication
and the audit line that `sudo` supplies. Where the password prompt is
unwanted, a sudoers rule that names the `systemctl` commands, or a polkit
rule on `org.freedesktop.systemd1.manage-units`, gives the same relief
without the escalation.

Five screens: **Services** drives the units (start, stop, restart,
enable, disable, and the journal); **Fleet** reports the deployment, and
is described below; **Install** reports each step of sections 4 and 6 as
done, missing, or waiting on an earlier one, and runs the ones that are
missing; **Config** shows what `/etc/bento/bento.toml` parses to, with
the OIDC secret reported as set or missing but never printed,
and runs `fetch-images`, `images`, and `reconcile`; **Host** shows the
startup checks of section 1, processor, memory, swap, free space on the
image and storage directories, and the libvirt domains.

**The screen knows what the machine is.** A controller runs `serve`, the
proxy, the SSH frontend, and a runner (needed once there is a second machine).
A machine that holds only
guests runs the runner service alone. The header names
the role, and the Services and Install screens count only the units that
role calls for, so a healthy runner does not read as a controller three
units short. The role is read from the machine, not configured: a
configuration that names `[[runners]]` belongs to the controller that
calls them; so does a machine that already has a `bentod-serve` unit
file; a machine with neither, whose `[runner] listen` binds an underlay
address rather than loopback, is a runner.

**The binary step installs both binaries.** `bentod` and `bento-monitor`
come from one build and go in together, because a deployment whose halves
came from different commits is one you cannot reason about. The step runs
`make build` and then the same script as `sudo make install`, so it keeps
the same way back (see Upgrading above). The step is
done only when both are installed **and** neither is older than the copy
in `target/release`; a rebuilt binary that was never installed is named
on the screen. That is the check a version number cannot do: every commit
of one release carries the same version.

### The Fleet screen

**Fleet** is the whole deployment, not this machine. On a
controller it lists every machine with its slots, health, and instance
count, and the selected one in full: machine ID, endpoint, guest route,
last contact, whether it takes new instances and why not, the controller
epoch it has accepted, provisioned vCPU, memory and disk against the size
it reported, architecture, image readiness, and its last error. Above
them sit the slot prefix, the controller lease, and the row counts. There
is no deployment total for memory or disk: memory added across machines
that cannot share it describes a machine that does not exist. A machine
that stops answering keeps its row and shows what it last reported.

`s` prints the slot table, `p` the slot plan for the selected machine,
and `c` runs `reconcile`.

**The monitor never calls a runner.** A runner refuses any request that
does not carry the controller epoch and an unexpired lease, and taking a
lease raises the epoch, which would fence the running control plane out
of its own deployment. So the Fleet screen reads what
the controller already recorded: the controller polls each runner every
thirty seconds and writes what it saw. The database is opened read-only,
and never migrated — a migration is yours to run, after a copy.

On a machine that holds only guests there is no controller database, so
Fleet shows that machine's own fence instead: which controller epoch it
has accepted, how many objects it has been told to build, and when it
last finished a change. An accepted epoch that matches the controller's
lease epoch is a runner the controller has reached since it last started.

The monitor is a shim, not a second control plane. It holds no state, it
starts no process of its own, and it changes nothing quietly: an action
first shows the exact command, and the command then runs in your own
terminal. So `sudo` can still ask for a password, `journalctl -f` scrolls
as it always does, and what the monitor did is what you would have typed.

Read-only from the start: with no configuration and no units installed,
every screen still draws, and the Install tab is the list of what is
missing.

After the binary step replaces `bento-monitor`, the screen you are
looking at is still the old copy. Quit and start it again.

## 7. Users, capacity, and the dashboard

A user signs in to the dashboard through OIDC; the first such login
creates the account and allocates its /24 and libvirt network. To use
the command line, they then run `ssh bento.example.org`, open the link
it prints, and confirm the fingerprint. The same flow adds a second key
later — a laptop, a phone — from an already signed-in browser.

**There is no per-user quota, and nothing to grant.** An account can use
whatever its machine still has. The only ceiling is the machine itself. Bento refuses a create or a resize in two cases. The first
is when the memory of every instance on that machine together would pass its
memory times `overcommit_ratio`. The second is when the virtual disk of every
instance on it together would pass the size of its storage volume. Bento sets
no ceiling on vCPU.

`bentod serve` reads both figures of its own machine once at startup and logs
them. A runner's figures are the ones it last reported:

```
host capacity: the ceiling on create and resize
  memory_mib=65536 disk_gib=900 overcommit_ratio=1
```

Two consequences are easy to miss:

- The sums cover **every** instance on the machine, so the instances of one
  user take room from another user. A refusal names the resource, the
  ceiling, and what the machine already holds. Each machine has its own
  ceiling.
- The disk figure is the whole filesystem that holds `storage_dir`. If
  that directory sits on the root filesystem, the ceiling is the root
  filesystem, not a share of it. Give storage its own volume when that
  matters.

Raise `overcommit_ratio` to fit more memory than the host has. First give
the machine swap or `zram`, or the out-of-memory killer ends a QEMU process
and a user loses a machine with no warning. Then watch the resident memory
of the QEMU processes, and alert on their total.

### The dashboard charts

The charts read every machine every 30 seconds: `/proc/stat` for
processor time, `/proc/meminfo` for memory, and the storage volume for
disk. The per-instance figures come from libvirt, and the disk figure of
an instance is the real size of its overlay rather than the virtual size
that the capacity check counts.

`bentod serve` reads its own machine through the local libvirt socket
and asks every other machine over the runner endpoint. A machine that
holds guests therefore needs `bentod-runner` running and its endpoint
reachable, or its guests have no charts. The front page shows one card
for each machine, and each card counts only the instances that machine
holds. Capacity belongs to a machine, so the tiles above the table show
a ceiling only when there is one machine to name.

The series live in memory. **A restart of `bentod-serve` empties every
chart**, and they refill as readings arrive. The ring holds 24 hours. Nothing is lost that
was not a picture.

Two figures can be missing rather than wrong:

- A machine that did not answer keeps its card, with the size it last
  reported, and its charts stay flat until it answers again.
- An instance that is not running has no processor or memory reading.
- A guest whose balloon driver never reported has no memory reading, so
  its memory chart stays empty while its processor chart fills. The
  processor figure comes from the host, so it does not need the guest.

A chart with no readings says "No samples yet." A chart drawn from
generated figures carries a "sample data" badge; a deployed `bentod`
never generates them.

### OIDC

OIDC is how accounts are created, so `bentod serve` needs it configured
before anyone can sign in — including over SSH, since the key-linking
page requires a session. API tokens, once minted, do not need it. With
Pocket ID:

1. Create an OIDC client with the callback URL
   **`https://bento.example.org/callback`**, exactly.
2. Put the client ID and secret in `[oidc]` and restart `bentod serve`.
3. Sign in. That is the whole of it — the first login for an identity
   creates the account, records its subject, and allocates its /24.

The account name comes from the provider's `preferred_username`, then
the email's local part, then the display name, reduced to lowercase
letters, digits, and inner hyphens; a name already taken is suffixed
`-2`. Rename with a direct database write if you dislike the result. The libvirt
network is named by the subnet index, not by the account name, so the rename
does not touch it.

With Pocket ID the subject is the user's UUID, and it is stable across
clients as long as `subject_types_supported` is `["public"]`.

If a login fails, the log names the branch — missing state cookie, state
mismatch, code exchange failed, ID token invalid, nonce mismatch, or
(with `allow_signup = false`) an unmatched subject. If **nothing** is
logged, the flow never reached Bento and the problem is at the provider. Check its logs for a redirect
to its own error page after a successful authentication; with Pocket ID
the usual cause is a client marked group-restricted with no groups in
its allowed list, which refuses every user.

Names listed in `operators` in the config get the operator-only dashboard
controls: the database download, the users page, and the configuration page.

### Connecting an AI app (MCP)

Bento can act as an MCP server, so a user can connect an app such as Claude and
manage their VMs from it. It is off by default. To turn it on, add this to
`bento.toml` and restart `serve`:

```toml
[mcp]
enabled = true
```

A user then adds `https://<base_domain>/mcp` as a connector in their app. The
URL is also on their Account page, under Connected apps. The app sends them to
Bento to sign in and allow it, and it then acts as that user, with their access
and no more. They can disconnect it from the same page.

- The connector is served by the control plane on the dashboard's domain, so the
  TLS terminator of section 5 needs no change.
- An app that connects from the internet, such as claude.ai, reaches Bento from
  its provider's servers. It only works if the dashboard is reachable from the
  internet. An app on the user's own machine, such as Claude Code, works
  wherever that machine can reach the dashboard.
- The release that adds the connector applies database migration 16 at its
  first start, whether or not the connector is on. Take a copy with
  `bentod dump-db` before upgrading.
- A `bentod` older than this key refuses to start with `[mcp]` in the file.
  Remove it before rolling back.

## 8. Backups

`bentod dump-db` writes a consistent copy through the SQLite backup API.
**Never copy the database file directly** — WAL makes that unsafe. Back
it up together with the image and storage directories.

**Back up these too, and keep a copy on another machine:**

* `key_dir` (by default `/var/lib/bento/keys`). `frontend_ed25519_key` is
  the key that opens every guest, and each guest trusts only that key. If
  you lose it, SSH and the web terminal fail for every existing guest. Keep
  the backup secret.
* `/etc/bento/`, which holds the configuration.
* `/etc/machine-id` of the controller machine. Bento knows a machine by
  this ID. A replacement machine with a new ID becomes a new machine, and
  the old one keeps its instances.

To replace a lost controller machine, install Bento, put back
`/etc/machine-id`, `/etc/bento/`, and `key_dir`, run `bentod restore-db`,
and then start the units. The guests of that machine are lost unless you
also put back its storage and image directories.

`bentod restore-db <copy>` puts one back. Stop the three units first: a
restore replaces the whole database and does not coordinate with a
running writer. It copies the current database aside before it replaces
it, to `<db_path>.before-restore-<stamp>`, so a restore of the wrong file
is still recoverable. It then applies any schema migrations the copy has
not had, which is what lets an older backup come back on a newer build.

A restore also works when the current database is newer than the build,
as in a rollback, and when it is damaged or missing. A damaged database
moves to the `.before-restore-` name as it is. Bento then cannot read the
last controller epoch, so it continues from a much higher one, and the
runners accept the restored controller.

`bento-monitor` has both on the Config tab: `b` copies the database
beside itself, and `r` offers the newest `.backup-` copy that is there.
`r` refuses while a Bento unit runs: stop the units first. `r` does not
offer a `.before-restore-` copy; restore that one by hand. After an
install, `b` refuses until the running units are restarted, because the
installed `bentod` would migrate the live database. Take a copy before
an upgrade that carries a schema migration.

On the Install tab, Enter opens a prompt for the selected step. `y` runs
it, and any other key cancels. A long prompt scrolls, and `y` works only
after the end was shown. A step that is done does not run again. The
unit and enable steps wait while the configuration file does not load.

## 9. Containers and user namespaces

Run Bento on a dedicated host or in a dedicated virtual machine. In a container
or a user namespace, `nft` cannot change the firewall of the host, because the
namespace does not own the host network namespace, and `nft -c` fails with
`Operation not permitted` even for root. The libvirt host must also see the
image and storage directories at the same paths that Bento uses, because a
qcow2 overlay records the absolute path of its backing file.
`bentod check` reports both (`container` and `nftables changes permitted`).

## Known operator gaps

Some work has no command and needs a direct database write:

- setting `oidc_subject` on an existing user
- enabling, disabling, or draining a machine, and removing one
- minting an API token

KNOWN-ISSUES lists them. Use a `sqlite3` one-liner against the database. Install
`sqlite3` first if the host lacks it. Stop `bentod serve` first, or rely on the
WAL busy timeout for a single small write.
