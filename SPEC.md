# Bento System Specification

Version 0.9. This document is the contract. When code and this document
disagree, change one of them in the same commit.

**Section numbers are frozen.** Code comments cite them as `SPEC N.N`. Add new
text as a new subsection at the end of its section. Never renumber. If a
section must go, leave its number with the word "Removed".

Bento is a self-hosted platform for Linux virtual machines. A user creates an
instance from the command line or from the dashboard. Bento publishes the
instance as a subdomain of a domain that the operator owns. An instance exists
until the user deletes it.

Bento calls libvirt. Bento implements what libvirt does not provide: tenancy,
capacity, addressing, firewall policy, image supply, and placement across
machines. Appendix 22.2 lists these.

## 1. Overview and terms

| Term | Meaning |
| --- | --- |
| instance | One virtual machine. One instance is one libvirt domain on one machine. The UI says "VM". |
| machine | A computer that runs `libvirtd` and holds instances. A `hosts` row represents it. `/etc/machine-id` is its key. The hostname is a label. |
| controller | The machine that runs `bentod serve` and holds the database. One deployment has one controller. |
| runner | A machine that runs `bentod runner`. The controller sends it host-local work over the runner protocol (section 15). |
| the operator | The person who installs and runs Bento. |
| the user | A person with a Bento account. |
| the dashboard | The web interface. `serve` serves it at the base domain. |
| the command line | The text interface. The SSH frontend serves it. |
| frontend | The HTTP proxy and the SSH frontend. Both run on the controller machine. |
| the TLS terminator | A reverse proxy in front of Bento, such as Caddy. It is not part of Bento (section 11.1). |
| image | A named entry in the operator allowlist, such as `debian-13`. It has one source for each architecture. |
| image version | One downloaded qcow2 file for an image. A checksum identifies it. It has one architecture. |
| architecture | `x86_64` or `aarch64`. A guest has the architecture of its machine (section 7). |
| user network | The libvirt bridge and the `/24` of one user. |
| slot | One equal subprefix of every user `/24`. One machine owns it (section 9.1). |
| underlay | The routed IP network that joins the machines. It is a LAN or a routed VPN. |
| lease, epoch | The lease says which controller process may send changes. The epoch counts acquisitions (section 15.4). |
| fence | The durable record on a runner that refuses stale requests (section 15.5). |
| base domain | The domain of the control plane. This document uses `bento.example.org`. |
| instance domain | The domain that instances publish under. This document uses `example.org`. It defaults to the base domain. |

## 2. Scope and non-goals

### 2.1 Scope

Bento does the following:

- Create, list, start, stop, resize, copy, and delete instances on one
  controller machine and up to eight runner slots on other machines.
- Place a new instance on a machine that can hold it, of the architecture the
  image and the user ask for (sections 7 and 8.2).
- Publish an instance at `$NAME.example.org` over HTTPS when the user asks.
- Accept SSH connections to each instance through one public port.
- Give each user a private network and a fixed address range that spans
  machines.
- Restore each instance to its last desired state after a reboot.

Bento targets fewer than about 20 users. This is a design target, not a
measured limit.

### 2.2 Non-goals

Bento does not implement virtualization. QEMU and KVM do. Bento does not run
application containers or build images. The only image source is a qcow2 file.
Bento does not bill users.

Bento does not provide:

- high availability of the control plane or the database;
- live migration, failover, or shared storage;
- a copy of an instance to another machine (section 14.2);
- more than eight owned slots;
- Ethernet broadcast or multicast between machines (section 9.9);
- a frontend on a machine other than the controller;
- placement of a guest on a machine of another architecture than its image
  version (section 7);
- a check that two machines of one architecture have compatible CPUs
  (section 6.7).

### 2.3 Bento never deletes an instance

Only the user deletes an instance. Bento has no expiry timer, no grace period,
and no idle detection. Host capacity (section 8.1) is the limit on resource
use. A clock is not. Idle detection needs a definition of activity, and every
definition is wrong for some workload. A long build with no network traffic
looks idle. A tool that deletes work is worse than a tool that runs out of
disk.

The same rule holds across machines. Bento never treats an unreachable machine
as an empty one, and it never reassigns a slot without an operator action
(section 15.7).

## 3. Architecture

### 3.1 Processes

One binary, `bentod`, runs as four kinds of process. A second binary,
`bento-monitor`, is the operator's terminal screen (section 19.4).

| Process | Where | Job |
| --- | --- | --- |
| `bentod serve` | controller | Holds the controller lease. Runs placement, the lifecycle, the poll of every runner, the dashboard, and the JSON API. |
| `bentod proxy` | controller | HTTP proxy. Listens on a main port and on ports 3000 to 9999. |
| `bentod sshd` | controller | SSH frontend and command line. Listens on port 22. |
| `bentod runner` | every machine that does not run `serve`, and the controller machine in a deployment of more than one machine (section 3.4) | Does host-local work for the controller (section 15). |

libvirt owns the domains, the storage, and the bridges on each machine. Bento
calls it at `qemu:///system` over the local Unix socket (section 5).

### 3.2 Who writes the database

All three controller processes open the one SQLite database, in WAL mode, and
run the migrations at open.

- `serve` holds the controller lease. It is the only process that polls
  runners and applies network state to them.
- `proxy` writes `last_seen_at`. It reads the rest.
- `sshd` runs its own lifecycle manager. It creates, renames, and deletes
  instances, links keys, takes dispatch generations, and writes the firewall
  table of the controller machine (section 12).

A change to a runner needs the lease epoch. A process that is not the lease
holder reads the lease from the database and speaks with its epoch. It never
acquires the lease (section 15.4). `sshd` and `serve` therefore draw
generations from one counter in the database (section 15.5).

### 3.3 Listeners

| Listener | Default | Rule |
| --- | --- | --- |
| control plane, `listen.http` | `127.0.0.1:10080` | Must sit outside the proxy port range. The proxy dials it for the base domain and for `GET /access/{uuid}`. |
| proxy main port, `listen.https` | `127.0.0.1:10443` | Plain HTTP. The name is historical. A TLS terminator forwards here. |
| proxy high ports | `3000`-`9999` | The proxy binds every port of the range, on the address of the main port. |
| SSH frontend, `listen.ssh` | `:22` | |
| runner, `[runner] listen` | `127.0.0.1:10443` | Set it to one underlay address. A wildcard stops startup (section 15.1). |

Config validation refuses two listeners on one port of overlapping addresses,
a control-plane port inside the proxy range, and a runner address that is a
wildcard.

The proxy asks `serve` to authorize each request for a `private` instance
(`GET /access/{uuid}`, section 11.4). A stopped `serve` therefore makes every
`private` instance unreachable. `public` instances do not need it.

### 3.4 The controller machine

The controller machine holds guests like any other machine. `serve` drives its
local libvirt in process and writes the local nftables table directly. Its
machine ID is its key, like any machine's (section 16.1).

**One machine.** A deployment whose only machine is the controller needs no
`[[runners]]` entry and no `bentod runner`. Placement skips the choice when one
machine can take an instance (section 8.2), and no machine routes to another.

**More than one machine.** The controller must be listed in `[[runners]]` and
must run `bentod runner`, for three reasons:

1. Placement weighs only machines that the poll has observed (section 8.2). The
   poll calls only a machine that has an `endpoint`, and `serve` does not
   observe its own machine in process. An unlisted controller machine never
   answers, so placement refuses it with `never answered the controller`.
2. The other machines route to the guests of the controller machine and admit
   its frontend through its `underlay` address (sections 9.4 and 9.7, R7). A
   machine with no `underlay` gets no route and the others get no frontend
   rule for it.
3. The entry carries the controller machine's `endpoint` and `underlay`. Its
   `name` is free. `register_runners` makes a row for the entry, and when the
   runner first answers with the machine ID of the row that `serve` made for
   this machine, the controller adopts the entry: that row keeps its identity
   and its own `name` (the hostname, a label) and takes the entry's `endpoint`
   and `underlay`, and the entry's row is deleted. This happens only when the
   controller's row has no endpoint and the entry's row holds no instance and
   no slot. Otherwise the entry becomes `mismatched` (section 15.7). On later
   starts `register_runners` finds the adopted row by its endpoint and
   refreshes only its underlay. The config name is not stored on the adopted
   row. An entry whose `name` is the hostname needs no adoption.

`[runner] listen` of the controller machine must be an address that does not
overlap the proxy's main listener. The default of both is `127.0.0.1:10443`.
Config validation does not compare the two, so the second process fails to
bind (KNOWN-ISSUES 13). The entry itself is manual (KNOWN-ISSUES 12).

**Routes.** A machine needs routes and proxy ARP only when another machine owns
a slot (section 9.4). Every 30 seconds `serve` converges the routes and the
proxy ARP flags of its own machine from the same network description that it
sends each runner (section 9.8). A machine that has never had a remote slot
runs no `ip` command. A route failure is recorded as the machine's network
result, which placement reads for a runner, and never refuses the controller
machine (section 8.2). A bridge that does not exist yet is only logged, because
the convergence loop creates it.

### 3.5 Failure domains

- `serve` down: lifecycle actions, the dashboard, network convergence, and
  `private` instances stop. Guests keep running. `public` instances and SSH
  access to running instances keep working while `proxy` and `sshd` run.
- A runner down: its instances keep their last observed state. Lifecycle
  requests for them fail. Other machines are not affected.
- The underlay down: guests of one user on different machines cannot reach each
  other. Frontend access to a remote guest fails.

## 4. Host requirements and startup checks

### 4.1 Requirements

Every machine that runs guests needs the following.

1. `/dev/kvm`. A guest runs under KVM, so the machine needs hardware
   virtualization for its own architecture.
2. `libvirtd` on a local Unix socket. Modern distributions ship modular
   daemons. Point `libvirt_uri` at the `virtqemud` socket.
3. `qemu-img` and `xorriso` on `PATH`.
4. `nft` and `ip` on `PATH`. A machine needs `ip` for routes only when another
   machine owns a slot.
5. An image directory and a storage directory that exist and are writable.
6. Root. The process runs `nft`, `ip`, and sysctl writes, and it binds port 22.
   libvirt group membership alone is not enough.

A machine that runs a guest of another architecture than its own is not
supported. KVM runs only guests of the machine architecture.

A runner takes its architecture from libvirt (section 15.6). `serve` and
`fetch-images` on the controller machine take the architecture of the binary.

### 4.2 Startup checks

`crates/preflight` is the one implementation of the host checks. Three callers
use it.

- `serve` and `runner` run the **startup checks** before they open a listener.
  An unmet fatal check stops the process and prints each failure. A warning is
  logged. `proxy` and `sshd` run no host check.
- `bentod check` runs the **full preflight** for the role of the machine. It
  prints every check with a fix, changes no setting, and exits 1 when a fatal
  check is unmet, 2 for a usage error. `--json` prints the report as JSON and
  `--online` adds the checks that need the network. Run it as root: another
  user sees what that user can do.
- `bento-monitor` shows the startup checks on its Host tab (section 19.4).

The startup checks:

| Check | Fatal | Notes |
| --- | --- | --- |
| `/dev/kvm` exists | yes | Only a `stat`. Nothing opens it. |
| libvirt socket answers | yes | |
| `qemu-img` found | yes | |
| `xorriso` found | yes | |
| image directory exists, writable | yes | Each is a check of its own. |
| storage directory exists, writable | yes | |
| `/sys/kernel/mm/ksm/run` is not 0 | no | Warning (section 6.5). |
| nested module parameter on | no | Runs only when an instance wants nesting (section 6.6). |

The startup checks do not look for `nft` or `ip`, and they do not try to load
a ruleset. A machine without `nft` starts and fails when it first applies a
ruleset. A machine without `ip` fails when it first installs a route. A runner
whose libvirt reports an unsupported architecture also stops at start (section
15.6).

`bentod check` adds these checks to the startup checks. Fatal checks are marked.

| Check | Fatal | Notes |
| --- | --- | --- |
| configuration loads | yes | A failure is a line of the report, so the host checks still show. |
| `nft` found | yes | |
| `nft -c` accepts a test table | yes | Needs root in the host network namespace. |
| listener ports free (`serve` role: `listen.http`, `listen.https`, `listen.ssh`, the proxy range; `runner` role: `runner.listen`) | yes | A port that `bentod` holds counts as free, so the check runs beside a live deployment. |
| control plane outside the proxy range | yes | |
| base domain set | yes | A name under `example.org` is a warning. |
| root privileges, a container, a dedicated host, IPv4 forwarding | no | A dedicated host means no other bridge or tunnel forwards through the machine (section 9.6). |
| open-files limit, TLS terminator, OIDC settings, image allowlist, image architecture, image files present | no | Controller role only. |
| OIDC discovery, DNS records | no | Only with `--online`. |

The role is the controller, unless the configuration lists no `[[runners]]`, no
`bentod-serve.service` unit is installed, and `[runner] listen` is a non-loopback
address. Then it is a runner, and the checks of the controller are left out.
`bentod check` does not look for the `ip` binary.

### 4.3 Configuration rules

`Config` is the only source of settings. The parser refuses unknown keys, so an
older binary refuses a newer file. This is a rollback hazard: a key that an
older binary does not know stops it. Validation stops startup on these:

- `base_domain` missing, or `dns` empty;
- `overcommit_ratio` below 1.0, or `restore_batch_size` below 1;
- `private_range` narrower than `/24`;
- a runner `endpoint` or `underlay` inside `private_range`;
- a runner `listen` that is a wildcard or has no port;
- overlapping listeners, or `listen.http` inside the proxy range;
- a duplicate image name, or `defaults.image` that names no entry;
- an image entry with no source, an empty source URL, a duplicate architecture,
  an unknown architecture, or both `[[images.sources]]` and a top-level `url`.

Validation does not compare `[runner] listen` with the other listeners
(section 3.4, KNOWN-ISSUES 13).

Retired keys load with a warning that names them: `[acme]` with
`listen.tls = "off"`, `listen.tls = "off"`, and `[bootc]` (section 19.5). Any
other `listen.tls` value, an `[acme]` table without `tls = "off"`, and an `oci`
image entry stop startup.

An image entry that has `url` and `checksum` directly, with no
`[[images.sources]]`, is the legacy form. Bento reads it as one source for the
architecture of the machine that reads the file, and logs a warning.

## 5. The libvirt client

Bento speaks libvirt's remote protocol itself: XDR over the local Unix socket.
It links no libvirt library and no C binding. It implements only the
procedures it needs (`crates/hypervisor/src/rpc.rs`). They cover connection
open, domain list, lookup by name and UUID, define, create, shutdown, destroy,
reboot, undefine with NVRAM, state, autostart, memory and CPU statistics for
procedures 16 and 159, and network define, start, and lookup.

**Deadline.** Each call has a deadline of 120 seconds. When a call exceeds it,
or the caller goes away before the reply is read, the client closes the socket.
The next call opens a new socket with the full handshake. The client never
reads a reply on a socket that has an unanswered request.

**Socket.** The URI selects the socket with `?socket=`. The default is the
monolithic socket path.

Bento does not subscribe to libvirt events. The state poll is the only source
of observed state (section 14.6).

Treat every string that reaches the domain XML as hostile. Escape every value.


## 6. Domains

One instance is one libvirt domain of type `kvm`. The domain name is the
instance name. The UUID is the key (section 10.2). A rename redefines the
domain.

### 6.1 Device set

The domain XML uses a fixed device set:

- One `virtio-blk` disk for the root volume.
- One `virtio` network interface on the network of the owner.
- One `virtio-rng` device backed by `/dev/urandom`.
- One `virtio` memory balloon with free page reporting on (section 6.4).
- One `virtio` serial console.
- One `qemu-guest-agent` channel at `org.qemu.guest_agent.0`.
- Firmware that libvirt picks with `<os firmware='efi'>`.
- A read-only CD-ROM that holds the seed (section 6.3), until first boot ends.

Bento assigns the MAC address from the locally administered range. It derives
the address from the instance UUID, so the guest interface name stays
stable across restarts (section 9.2).

The runner renders the XML on the machine that runs the guest. The controller
sends facts, never paths or XML (section 15.2).

### 6.2 Per architecture

The instance records its architecture at creation. Every later render uses
that value, never the architecture of the controller or of the machine that
renders it.

| | `x86_64` | `aarch64` |
| --- | --- | --- |
| machine type | `q35` | `virt` |
| interrupt controller | `<apic/>` | `<gic version='3'/>` |
| CPU mode | `host-model`, or `host-passthrough` when nested | `host-passthrough` always |
| seed CD-ROM bus | SATA | `virtio-scsi` controller, SCSI bus |

Golden files: `crates/hypervisor/testdata/{default,nested,noksm,iso}.xml` for
`x86_64`, and `arm64.xml` and `arm64-iso.xml` for `aarch64`.

### 6.3 First boot

Bento creates the root volume as a copy-on-write overlay:

1. Create a qcow2 file with the machine's current image version as its backing
   file.
2. Resize the overlay to the requested disk size.
3. Record the backing checksum and the architecture in the `instances` row.

Bento configures first boot with `cloud-init` and the NoCloud source. The seed
is an ISO with `meta-data` and `user-data`. The guest image must support
cloud-init NoCloud and run systemd. `user-data` does the following:

- Set the host name to the instance name.
- Create one account named `bento`, with passwordless sudo and a locked
  password.
- Install the public keys of the owner and the frontend key (section 12).
- Set the static address, the gateway, and the DNS servers (section 9.3).
- Install and start `qemu-guest-agent`.
- Write `/etc/systemd/system/bento-damon-reclaim.service` and enable it.

DAMON_RECLAIM finds cold pages in the guest and reclaims them. Free page
reporting (section 6.4) returns only free pages to the host, and page cache is
not free. With DAMON_RECLAIM, cold page cache becomes free and reporting
returns it. The unit sets these module parameters at every boot, because the
kernel resets them:

- `min_age` is 300000000 microseconds (5 minutes).
- `skip_anon` is `Y`: only page cache is reclaimed.
- The watermarks are 1000, 999, and 0, so the module is always active.

The unit writes every parameter before `enabled`. If the module already runs,
it writes `commit_inputs` instead. The feature is best effort. It needs a guest
kernel with DAMON_RECLAIM, and a correct one from Linux 6.17. When the kernel
lacks the module, the unit condition is false and systemd skips it. A guest
kernel older than 6.17 runs the unit and reclaims nothing.

**Seed build.** Build the ISO under a temporary name and rename it when the
build ends. A file at the final path is always complete.

**Seed removal.** The seed holds the public keys of the owner, so Bento
detaches and deletes it after first boot. The settle rule is in section 14.7.

### 6.4 Memory

The balloon reports free pages:

```xml
<memballoon model='virtio' freePageReporting='on'/>
```

Free page reporting lets the guest return unused pages to the host. Without it,
a guest fills unused memory with page cache and never releases it.

**Do not inflate the balloon to change the memory of a running instance.**
A balloon-driven decrease is slow and often does not reach the target. A memory
change edits the domain XML and needs a restart. A restart is a clear event
that a user can plan.

Overcommit is an operator setting, `overcommit_ratio`. The default is 1.0, no
overcommit. Two conditions apply before you raise it:

1. Give the machine swap or `zram`. Otherwise the out-of-memory killer ends a
   QEMU process and one user loses a machine with no warning.
2. Monitor the resident set size of every QEMU process, and alert on the total.

### 6.5 Kernel same-page merging

KSM is on by default. Instances that boot from the same image version hold many
identical pages, and KSM merges them. It needs two things:

1. The machine runs KSM: `/sys/kernel/mm/ksm/run` is 1. Run `ksmtuned`, or set
   `pages_to_scan` and `sleep_millisecs` by hand.
2. Guest memory is mergeable. QEMU marks it so by default. libvirt suppresses
   the mark only for `<memoryBacking><nosharepages/></memoryBacking>`. An
   instance with `ksm=false` gets that element.

KSM costs CPU in the `ksmd` thread. Measure it and lower `pages_to_scan` if it
is high.

**Accepted trade.** Page deduplication across a security boundary has known
side channels. KSM weakens the boundary between users. Bento accepts this at a
scale where the users know each other. Revisit it for users who do not trust
each other.

### 6.6 Nested virtualization

Nested virtualization is a per-instance setting, off by default. An instance
with `nested=true` gets `host-passthrough`. The machine must load KVM with
nesting on (`kvm_intel.nested=1` or `kvm_amd.nested=1`). A `new` or `resize`
that asks for nesting on a machine without it fails, and the message names the
module parameter. Nested virtualization adds KVM attack surface, so it is off
unless asked for.

Placement does not check nesting per machine (section 8.2).

### 6.7 CPU compatibility

`host-passthrough` ties a domain to the CPU of its machine. Every `aarch64`
instance uses it, and so does every nested `x86_64` instance. Bento does not
compare CPUs. An instance stays on its machine. No operation moves an instance
between machines (section 2.2), so a mismatch cannot arise today. A future slot
move needs a CPU admission check (section 21.3).

## 7. Images

### 7.1 The allowlist

The configuration is the whole allowlist. An image has a name and one source
for each architecture it is offered for. A source is a qcow2 URL and an
optional pinned checksum.

```toml
[[images]]
name = "debian-13"
[[images.sources]]
arch = "x86_64"
url = "https://cloud.debian.example.org/debian-13-genericcloud-amd64.qcow2"
[[images.sources]]
arch = "aarch64"
url = "https://cloud.debian.example.org/debian-13-genericcloud-arm64.qcow2"
checksum = "sha256-..."
```

`serve`, `images`, `fetch-images`, and `sync-images` sync the stored allowlist
from the configuration. A source that is no longer configured is deleted. An
image that is no longer configured keeps its row and has no source: it is
retired. A retired image is never fetched and cannot back a new instance. Its
instances start, stop, copy, and are removed as before. The sync never deletes
a version or an instance.

### 7.2 Versions and content addressing

An image version is one file. Its checksum is its identity. Its path on a
machine is

```
<image_dir>/sha256-<hex>.qcow2
```

This path never changes and never holds different content. A qcow2 overlay
records the absolute path of its backing file. A backing file that moves or
changes destroys every overlay above it. Never move the image directory after
the first instance exists. Never write to a stored version.

A version row holds the checksum, the image name, the architecture, the size,
the virtual size, and the fetch time. It holds no path: each machine derives
the path from its own image directory.

**Checksum forms.** The canonical text is `sha256-<64 lowercase hex>`. The
parser also takes bare hex and `sha256:<hex>`. The database stores bare
lowercase hex. The API and the runner protocol carry the canonical text. File
names carry the canonical text.

### 7.3 Fetching

A machine fetches only the source for its own architecture. `bentod
fetch-images` does this on the machine that runs it. A runner does it when the
controller sends `EnsureImage`. An image with no source for the architecture is
skipped with an information line, not an error.

For each image, the fetch does the following:

1. Download the file from the URL.
2. Compute the checksum.
3. Reject the file if the source pins a checksum and the two differ. Nothing is
   stored.
4. Sync the file to disk and store it at its content address, unless a complete
   file of the same size is already there.
5. Read the virtual size with `qemu-img info`.
6. Record the version for this machine and mark it that machine's current
   version of the image.

An unpinned source is trusted on first use. When its content changed, the new
checksum becomes current and Bento logs a warning that names both checksums.
Pin a checksum where a change is not acceptable.

**Durability.** Sync a file to disk before it gets its final name. When a file
of a known checksum has a different size from the download, replace it. After
the version row is written, keep the file even when a later step fails.

### 7.4 Readiness per machine and architecture

There is no deployment-wide current version. Each machine holds its own
versions of its own architecture. `host_images` records which versions a
machine holds and which one is current. A machine has at most one current
version of an image.

The controller syncs every healthy runner on each 30-second poll. For each
image it picks the source for the architecture that the runner reported, and it
sends `EnsureImage` with the checksum the runner already holds as `have`. A
runner that holds `have` on disk keeps it and fetches nothing. Otherwise it
fetches what the URL serves now. `bentod sync-images` sends `have` as empty,
which makes every runner fetch again. That is the operator's update action.

A new instance is placed on a machine that holds a current version of the
image, and is backed by that version (section 8.2).

Readiness of one image on one machine:

| State | Meaning | Next state and cause |
| --- | --- | --- |
| no source | The image has no source for the machine's architecture. | `absent` when the operator adds a source. |
| `absent` | The machine has no version of the image. | `current` when a fetch succeeds. A failed fetch or a pin mismatch leaves `absent`. |
| `current` | The machine holds a current version. New instances can use it. | `current` (new checksum) when a refetch of an unpinned source serves new bytes. `absent` never: Bento does not remove a current version. |
| `held` | A version that is no longer current but backs an instance on the machine. | Collected when no instance on that machine uses it. |

A machine of an architecture that an image does not support stays in `no
source`. It is not a candidate for that image.

### 7.5 Collection

**Never delete an image version while an overlay depends on it.** A machine
deletes a version only when it is not current there and no instance on that
machine has its checksum as base. `fetch-images` runs the collection at its
end. For a runner, the controller's poll finds the unused versions of the
machine in the database and sends `ReleaseImage` for each. The runner deletes
the file under its store lock, and the controller then forgets the version. Collection holds the store lock, so a concurrent overlay create cannot
lose its backing file.

### 7.6 Virtual size

The version row records the virtual size. A create whose disk is smaller than
the virtual size fails with `disk must be at least N GiB for IMAGE`. A version
whose virtual size could not be read has none, and the check is skipped.

### 7.7 Reports

`bentod images`, `ssh bento images`, and `GET /api/images` list each image and
architecture with its source, the machines that hold a current version, and the
number of instances whose base is not their machine's current version.

## 8. Tenancy and capacity

### 8.1 Capacity

**There is no per-user quota.** Bento gives an account to a person the operator
trusts. A limit per person costs a table, a command, and a number that someone
must keep true. **Capacity belongs to a machine.** A create is refused because
the chosen machine cannot hold it, never because a deployment-wide total was
reached. The dashboard compares provisioned resources against one machine at a
time (section 17.4).

A create or resize is refused if it takes more than the machine holds:

1. **Memory.** The memory of every instance on the machine, plus the request,
   must not pass the machine's memory times `overcommit_ratio`.
2. **Disk.** The virtual disk size of every instance on the machine, plus the
   request, must not pass the size of the storage volume.

Both sums count every user's instances on that machine. A resize leaves out
the current figures of the instance it changes.

**vCPU has no rule.** Processor time is shared. A machine that runs out of
processor time becomes slow. A machine that runs out of memory or disk fails.

The ceiling of the controller machine is read from `/proc/meminfo` and the
storage volume at startup. If Bento cannot read one, it stops. The ceiling of
a runner is its last reported `memory_total_mib` and `storage_total_gib` with
the same ratio. A runner that has reported none answers 503. The check and the
insert run in one SQLite transaction, so two concurrent creates cannot both
pass when only one fits.

Placement adds a second disk test: the request must also fit the machine's last
reported free storage (section 8.2).

### 8.2 Placement

Placement chooses the machine, before address allocation, because the slot that
the machine owns bounds the address search. A machine is eligible when all of
these hold:

1. Its `hosts` row is enabled and its placement is `active`.
2. Its last observation has health `ok` (section 15.7).
3. It has no recorded network error. The refusal reads `degraded-network:
   <error>`. The controller machine is never refused for this.
4. It owns at least one `active` slot.
5. It holds a current version of the requested image, and when the request
   names an architecture, that version has it. The refusal reads `holds no
   aarch64 version of debian-13`.
6. It reported a non-zero memory figure, and the request fits its memory limit.
7. The request fits its last reported free storage.

Among eligible machines, placement takes the lowest reserved-memory ratio,
then the lowest reserved-vCPU ratio, then the lowest host id. The result is
deterministic. When no machine is eligible, the refusal lists every machine
with its reason.

Placement returns the machine and that machine's current version. The instance
is backed by that version and records its architecture. The row is inserted in
one transaction that also re-checks capacity (section 14.4).

With one placeable machine, placement still requires that machine to hold a
current version of the image, and it fails with a clear error otherwise.

Placement does not check nested-virtualization support or CPU compatibility
per machine.

### 8.3 Reconcile

`bentod reconcile` compares the libvirt domains of the machine that runs it
with that machine's rows:

1. List every domain on this machine.
2. Report every domain with no row on this host.
3. Report every row of this host with no domain.

**It reports and never deletes.** A reconcile bug that deletes a domain is
worse than a row that is wrong. The operator corrects the difference by hand.
Reconcile does not read runners.


## 9. Networking

### 9.1 User networks and slots

Each user has one libvirt network and one `/24` from `private_range`. The
network is named `bento-user-N` and its bridge `bentoN`, where N is the subnet
index. The network uses `<forward mode='open'/>`. libvirt then creates the
bridge and the gateway address and installs no firewall rules, so Bento owns
the whole policy.

Bento divides every user `/24` into the same number of slots. The deployment
stores the slot prefix (`deployment.runner_prefix`). It is not a configuration
key.

| Machines expected | Slots | Slot prefix | Assignable addresses per slot (at most) |
| ---: | ---: | ---: | ---: |
| 1 | 1 | `/24` | 253 |
| 2 | 2 | `/25` | 125 |
| 3-4 | 4 | `/26` | 61 |
| 5-8 | 8 | `/27` | 29 |

A machine may own more than one slot. A slot has exactly one owner. Ownership
is deployment-wide: the machine that owns slot 1 owns slot 1 of every user
network. An address therefore says which machine runs its instance, and no
per-instance route is needed.

For the user network `10.100.7.0/24` at `/26`:

| Slot | Routed prefix | Assignable addresses |
| ---: | --- | --- |
| 0 | `10.100.7.0/26` | `.2`-`.62` |
| 1 | `10.100.7.64/26` | `.65`-`.126` |
| 2 | `10.100.7.128/26` | `.129`-`.190` |
| 3 | `10.100.7.192/26` | `.193`-`.254` |

The allocator never assigns the `/24` network address, the gateway `.1`, the
`/24` broadcast address, or the first and last address of any slot prefix. An
address assigned before a subdivision keeps its value. It joins the slot whose
prefix contains it. Guests keep the `/24` and the `.1` gateway.

**Why slots, not `/32` routes.** A route per instance makes every create,
delete, and move a distributed route update. A failed update leaves the
database and the machines disagreeing about ownership. Slots make routes
independent of ordinary lifecycle actions.

**Slot state.**

| State | Meaning | Reached by |
| --- | --- | --- |
| `active` | Normal. The owner takes new addresses and gets no route to itself. | `ensure_host` (slot 0 for the first machine, when no slot row exists), `bentod slots give`, `bentod slots set-prefix` |
| `draining` | Reserved. Placement ignores the slot. | Nothing sets it today. |
| `moving` | Reserved. The slot has no single owner, so no machine gets a route to it. | Nothing sets it today. |

Operations on slots:

| Operation | Rule |
| --- | --- |
| first machine starts | With no slot row, it takes slot 0. A second machine never claims a slot this way. |
| `slots give N MACHINE` | Assigns the owner. Refused when the slot holds an instance of another machine. The check reads the instance address, not the stored slot number. |
| `slots set-prefix P` | Subdivision splits each slot into children that keep the owner and renumber the instances. A merge needs both children to have one owner. A prefix that strands an owned slot is refused. |
| `slots plan MACHINE` | Prints the network that the machine would be sent. Applies nothing. |

A trigger on `instances` refuses a row whose `slot` belongs to another machine.
There is no workflow that moves instances between machines (section 21.4).

### 9.2 Addressing

Bento is the address manager. It picks the address at creation, inside a slot
that the chosen machine owns, and writes it to the instance row and the seed.
There is no DHCP, no lease file, and no wait for the guest agent. The proxy and
the SSH frontend can reach an instance that has never started.

The MAC address derives from the instance UUID, in the locally administered
unicast range. It stays the same across restarts and redefines.

### 9.3 Guest configuration

A guest gets, from the seed: the address with a `/24` prefix, the gateway `.1`,
and the resolvers in `dns` (default `1.1.1.1` and `9.9.9.9`). The guest treats
the whole user network as on-link. For an address on another machine it sends
ARP, and its own machine answers (section 9.4).

### 9.4 Routes and proxy ARP

Every machine carries a bridge for every user, also a user with no instance on
it. For every slot that another machine owns, a machine installs a route:

```
10.100.7.64/26 via <underlay address of the owner>
```

A slot route must be narrower than the user `/24`. The bridge has a connected
route of exactly that prefix. A route of the same prefix would replace it and
cut the machine off from its own guests. At `/24` there is one slot, so no
machine installs a route.

On each user bridge, a machine turns on IPv4 forwarding and proxy ARP. It does
not touch other interfaces. When a guest asks for the MAC of an address in a
remote slot, the kernel sees the more specific route and answers. The guest
sends the frame to its machine, which routes the packet over the underlay.

**Apply order.** The runner applies a network in this order: bridges, routes,
proxy ARP flags, nftables. A proxy ARP answer without a route is a convincing
black hole.

**Rules the controller checks before it sends.**

- A slot gets no route when its owner has no `underlay` address, or when the
  slot is `moving`. The controller logs the reason and leaves the slot
  unrouted.
- A route destination must be a slot prefix, never the whole `/24`.
- Every endpoint and underlay address lies outside `private_range`.

**Packet paths.**

| Path | How |
| --- | --- |
| same user, same machine | Direct on the bridge. nftables rule R4. |
| same user, different machines | Proxy ARP, route over the underlay, forward onto the destination bridge. The source address is kept. Rules R2b and R6. |
| frontend to instance | The frontend runs on the controller. It dials the guest address. A remote guest is reached by the slot route, and rule R7 admits the controller's underlay address to the published ports. |
| instance to internet | Routed and masqueraded when the destination is outside `private_range`. Rules R2 and R5. |
| different users | Dropped. Rule R3 on one machine, and the same-user match of R6 across machines. |

### 9.5 Underlay

The underlay joins the machines. It is a protected LAN or a routed VPN such as
WireGuard or Tailscale. Bento trusts it (section 15.1). It needs these
properties:

1. Stable addresses for each machine.
2. Bidirectional unicast reachability among all machines.
3. Preservation of guest source addresses between machines. A VPN that applies
   source NAT to routed subnets does not qualify. Tailscale subnet routers do
   this by default and must have it turned off.
4. A path MTU that carries guest traffic.
5. Anti-spoofing at the network edge. The data plane does not authenticate IP
   packets. A supported LAN is isolated, and its switches stop a machine
   from sending the source addresses of another.

Bento installs routes with `ip route` on each machine itself. It does not
program a router, a VPN, or an ACL. If the underlay needs a route or an
approval for each slot, the operator does that. `underlay` in `[[runners]]`
names the next hop for a machine. It defaults to the host of `endpoint`. It is
separate so that management and guest traffic may use different paths.

Reverse-path filtering must agree with the underlay routing. Strict mode works
only when the reverse lookup picks the interface the packet arrived on. Bento
does not check or change this.

### 9.6 The host firewall

nftables runs every base chain at a hook. An `accept` in one chain ends that
chain only. A `drop` or `reject` in any chain is final. So Bento's table cannot
pass a packet that a host firewall rejects.

On one machine this never shows. It shows when a guest on one machine reaches
a guest on another: the packet arrives on the underlay and is forwarded onto a
bridge. A host firewall that rejects it looks like a missing route.

Bento does not edit another firewall. Each machine's operator must let the
`private_range` be forwarded (DEPLOYING.md section 2 has the `firewalld`
commands). This does not widen what a guest may reach, because Bento's table
carries the whole guest policy. A machine with remote slots logs the names of
other tables that filter the forward hook. The message is advice. Bento cannot
tell a correct host firewall from a rejecting one.

### 9.7 nftables policy

Each machine has one table, `inet bento`. The text is deleted and redefined in
one nft transaction, so a reload never leaves a partial policy. Bento owns every
rule in the table. Nobody edits it by hand.

Both the controller machine and a runner build the table from one function
over the same database state (`machine_network`). The controller applies its
own table directly. It sends a runner a description, and the runner renders its
own table.

Code comments cite these rules by the names below, not by the numbers in the
rendered text.

| Name | Chain | Rule |
| --- | --- | --- |
| R1 host ingress | output | Permit the host to an instance on TCP 22, on the instance's published HTTP port, and on the high port range. Drop other traffic from the host to a bridge. An instance with visibility `off` publishes no HTTP port and no high ports. |
| R2 internet egress | forward | Permit a guest to an address outside `private_range`. |
| R2b cross-machine egress | forward | Permit a guest to an address in its own user `/24`, leaving over the underlay. Present when another machine owns a slot. |
| R3 user isolation | forward | Drop traffic between the bridges of two different users. |
| R4 same-user | forward | Permit traffic within one bridge. The isolation boundary is the user, not the instance. |
| R5 masquerade | postrouting | Masquerade a guest source address to an address outside `private_range`. |
| R6 underlay ingress | forward | Permit a packet from a remote slot to a local slot of the same user `/24`. Present when another machine owns a slot. |
| R7 frontend ingress | forward | Permit the controller's underlay address to an instance's published ports. Present on a machine other than the controller. |
| G1 anti-spoofing | forward | Drop a packet from a bridge whose source is not in a slot this machine owns in that user's `/24`. |
| G2 management denial | forward | Drop a packet from a bridge to any machine endpoint or underlay address. |
| G3 host denial | input | Drop every packet from a bridge to the host itself, except ICMP echo, destination-unreachable and time-exceeded, TCP 80 and 443, and replies. |

Forward chain order: established and related, G1, G2, R3, R6, R7, R4, R2b, R2.
The policy of the chain is drop. Ports 80 and 443 are the public ingress, and
the proxy enforces visibility. Guests have no DHCP and no host resolver, so
they need nothing else from the host.

There are no named sets or maps: the rules use inline sets. No setting names the
underlay interface. R6 and R7 match on "not a bridge", with exact slot and
address predicates. A named interface setting is future work (section 21.2).

The ruleset is untested against a real kernel except by the operator's own
checks (section 20).

### 9.8 Convergence

The network of a machine is a full description, not a set of increments.
Applying it twice changes nothing the second time. The controller therefore
converges a machine by sending the whole description again.

- Each 30-second poll builds the description for each healthy runner and
  digests it. It sends only when the digest changed, when the last
  acknowledgement is older than 5 minutes, or when the runner's boot ID
  changed.
- A boot ID change means a reboot, which erased routes and rules. The
  controller drops its cached digest and sends again.
- After each send the controller records the result: success clears
  `network_error`, a failure stores the text. A skipped send writes nothing.
  A health poll never clears the error.
- A failed send is repeated on the next poll.
- A runner with a recorded error is not eligible for placement (section 8.2).
- `serve` converges its own machine every 30 seconds: it ensures every user
  network and reloads the table, and in the same poll it converges the routes
  and proxy ARP flags (section 3.4). `sshd` applies the table before it accepts a
  connection. Both write the same kernel table from the same state.

The description of one machine holds: the users and their bridges, the
published instances that run on that machine, the slots owned by other machines
with their next hops, the controller's underlay address as the frontend, and
the management addresses.

### 9.9 Layer 2

Bento preserves `/24` addressing and unicast connectivity. It does not make one
Ethernet segment across machines. Broadcast, multicast, and mDNS do not cross
machines. VXLAN or EVPN would need per-user overlay state, broadcast
replication, and duplicate-gateway handling. Appendix 22.3 gives the decision.

## 10. Names and DNS

### 10.1 DNS records

Create these records:

1. An `A` record for the base domain that points to the controller machine.
2. An `A` record for `*.example.org` that points to the controller machine.

Create a third when the instance domain is not a parent of the base domain:

3. An `A` record for `*.bento.example.org`.

IPv6 is not supported. Every name resolves to one address, so a stale DNS cache
never sends a request to the wrong machine. The proxy resolves the name to an
instance on every request. The operator may set the instance domain to a parent
of the base domain. The apex of the instance domain then stays free.

### 10.2 The name lifecycle

An instance name is unique across the deployment. It appears in the URL and in
the SSH user name, so it is public.

**A name is not an identifier.** The UUID identifies an instance. Every table
that refers to an instance uses the UUID. The libvirt domain name is the label,
and a rename redefines the domain. A share keyed on a name would survive a
delete and grant the old holders access to a later instance with that name.

Deleting or renaming an instance releases the old name into a cooldown:

1. The owner who released a name may take it again at once.
2. Any other user must wait for the cooldown to end.
3. The default cooldown is 24 hours (`name_cooldown`).

Rule 1 covers a user who rebuilds a machine and wants the same URL. Rules 2 and
3 reduce an opportunity: a user who watches for a released name and takes it to
receive traffic meant for someone else. The cooldown is not a security control.
`released_names` keeps a row after the cooldown ends.

### 10.3 Rename

The `rename` command works on a **stopped** instance only, because the libvirt
domain carries the name. For an instance on a runner, the controller sends
`RedefineInstance`. The runner undefines the old name first and refuses a
running domain. It keeps the overlay.

The command asks for confirmation when the visibility is `public`. The prompt
says that every link to the old URL stops working and the SSH user name changes.

**Bento does not redirect the old name.** An alias table would let a visitor
probe old names, and section 11.4 requires that an `off` instance and a name
that does not exist give the same response.

### 10.4 Reserved names

A reserved name cannot become an instance name. Create and rename both refuse
it. One rule decides the set:

1. The first label of the base domain, when the base domain sits one label
   under the instance domain.
2. Every name in `reserved_names`. The default is `www` and `bento`.

A reserved name is public knowledge, so the refusal states the reason.

## 11. TLS and the HTTP proxy

### 11.1 TLS

Bento does not terminate TLS. A TLS terminator such as Caddy holds the
certificate and forwards plain HTTP to the proxy. The proxy listeners must not
be reachable from the internet, so bind them to loopback. The proxy logs a
warning at startup when it listens on another address.

The terminator needs a wildcard certificate for `*.example.org` and the base
domain, and `*.bento.example.org` when the instance domain is not a parent of
the base domain. A wildcard certificate needs the ACME DNS-01 challenge. It
keeps instance names out of the Certificate Transparency logs, avoids the
Let's Encrypt limit of 50 certificates per domain per week, and makes `rename`
free.

The terminator needs write access to the DNS zone. Limit its token to
`_acme-challenge` records if the provider can.

### 11.2 Routing

The proxy reads the `Host` header. A request for the base domain goes to the
control plane. The proxy tests the base domain first, because the base domain
can itself be a name under the instance domain. A request for `$NAME.example.org`
goes to the instance: the proxy strips the instance domain, and a remaining
label that holds a dot does not resolve.

The proxy sets `X-Forwarded-Proto`, `X-Forwarded-Host`, and `X-Forwarded-For`.

**Trusted hop.** Only a loopback peer counts as the terminator. From a
loopback peer the proxy keeps `X-Forwarded-Proto` when it is `http` or `https`,
and appends the peer address to `X-Forwarded-For`. From any other peer it
removes `Forwarded` and the three headers and writes its own values. A
terminator on another machine therefore cannot report the client address.

**Credentials.** The proxy removes each cookie whose name starts with `bento_`
and an `Authorization: Bearer bento_...` token before it forwards to a guest.
The guest's own cookies and `Authorization` values pass.

The proxy dials the guest address. For a remote guest the slot route carries the
connection. The proxy decides from `instances.state` alone. It does not look at
the health of the guest's machine.

### 11.3 Ports

Each instance has one default HTTP port, 80 by default, set with `port`. The
proxy also listens on ports 3000 to 9999. A request to
`https://$NAME.example.org:3456/` goes to port 3456 on the instance. The
terminator must listen on each port it publishes and forward it to the same
port of the proxy. A name prefix such as `3456-$NAME` would need a certificate
for `*.*.example.org`, which does not exist.

### 11.4 Visibility

| Value | Behavior |
| --- | --- |
| `off` | HTTP 404 on every port. The firewall opens no HTTP port. |
| `private` | The default port and the high ports require a session of the owner or a user with a share at any level (section 13.6). An unauthenticated request is redirected to the login page. A user without access gets the same 404 as a missing name. |
| `public` | The default port forwards without authentication. High ports stay private. |

`off` is the default. Ports 3000 to 9999 are always private, and they are
reachable only when the visibility is `private` or `public`. The 404 for `off`
equals the response for a name that does not exist and for a name in the
cooldown, so the existence of an instance stays hidden.

The proxy asks the control plane `GET /access/{uuid}` with the visitor's
cookies for every private request.

**Upgraded connections.** The proxy repeats the visibility and access check
for an upgraded connection (WebSocket) every 30 seconds. It closes the
connection when the instance is no longer visible to that visitor, is not
running, or when the name now belongs to another instance. It also closes
upgraded connections at shutdown.

### 11.5 Unavailable instance

The proxy returns HTTP 503 when the instance is not `running`, and when the
connection to the target port is refused. It does not hold the request. The
response is a static page with inline CSS. It names the instance and its state,
sets `Retry-After: 5`, and does not name the owner.

## 12. SSH frontend

The user connects with `ssh $NAME@bento.example.org`. SSH has no server name
indication, so the instance name travels in the user name field.

The frontend does the following:

1. Accept the connection and read the client public key.
2. Look up the key to find the user.
3. Offer an unknown key a link instead of a session (section 13.2).
4. Read the SSH user name as the instance name.
5. Resolve the name to a UUID.
6. Check that the user owns the instance or has a share for the UUID at
   `connect` or above (section 13.6).
7. Start the instance if its observed state is `stopped`.
8. Wait for `sshd` in the instance to accept a connection.
9. Open a second SSH connection to the instance on its address.
10. Join the two connections.

With no user name, the frontend runs the command line (section 18.1).

Steps 7 and 8 write `bento: starting $NAME` to the session, wait at most 120
seconds, and then report a clear failure. Step 7 does not change the desired
state (section 14.2). A later reboot returns that instance to `stopped`. Start
for a connection succeeds when the domain already runs.

The frontend presents one host key for every instance, so a rename or a name
reuse gives no `known_hosts` warning. Step 6 protects the instance. The
frontend authenticates to the guest with its own key, which every seed carries.

The web terminal (section 17.6) does steps 5 to 10 for a browser. One function
holds steps 7 to 10 for both transports.

**Limits.** After step 8 the frontend reads the instance again by name. If the
UUID or the address changed, or the user lost access, the session fails with
`bento: NAME was not found` and exit status 1. A client close ends the guest
session. A client EOF ends only the input. The frontend sends a keepalive
after 30 seconds of silence and drops a client that misses three. An unknown key
gets one link offer and no session channel. A known user holds at most 10
session channels per connection. A subsystem request, and a second shell or exec
request on one channel, fail. More than 64 KiB of input before the shell or exec
request closes the channel.

The lifecycle manager has its own 5-minute start timeout. The 120 seconds is the
frontend wait for `sshd` after a start.

When the machine of a remote guest is unreachable, the connection fails at step
9. The frontend does not check machine health first.

## 13. Identity

### 13.1 Dashboard login and accounts

The dashboard uses OIDC. Pocket ID is a suitable provider. The login returns the
user to a `next` address. `serve` accepts the base domain, and a name one label
under the instance domain that matches an instance. It sends every other
address to `/`.

**OIDC is the only way an account comes to exist.** A verified login for a
subject that no `users` row carries creates the row. The account name comes
from `preferred_username`, then the local part of the email, then the display
name. It is reduced to lowercase letters, digits, and inner hyphens. A taken
name gets `-2`, `-3`. Account creation also allocates the subnet and the libvirt
network. The provider decides who has an account. `allow_signup = false` under
`[oidc]` refuses logins for identities with no row.

OIDC discovery runs in a background retry loop with a capped back-off. Login
answers 500 until discovery succeeds.

A dashboard request without a session is answered before it reaches the page
bundle. A visitor with a session at the provider gets a `prompt=none`
authorization request first. A refusal renders a sign-in page and sets a
short-lived cookie so the next request does not go back to the provider. Logout
sets the same cookie.

### 13.2 Key linking

The command line uses SSH public keys. A key is attached to an account by
linking:

1. An unknown key connects to `ssh bento.example.org`.
2. The frontend stores a pairing with a random token. It stores only the hash of
   the token. It prints a URL and the key fingerprint. It creates no user,
   subnet, or network. It can therefore face the public internet.
3. The link lasts three minutes and works once. The session waits for it.
4. Opening the link needs a session, so a new user passes through OIDC.
5. The page shows the fingerprint and the account name. Only a `POST` from that
   page attaches the key. The session cookie is `SameSite=Lax`, so a
   cross-site submission arrives without it.

A fingerprint is unique across all accounts. Registering a key that is already
registered, by any account, answers `409 Conflict`. Migration 8 enforces this
on old data: it deletes every row of a fingerprint that more than one account
held, and keeps the oldest row of a fingerprint that one account held twice.

An account with no keys is normal. Add keys by linking again from a signed-in
browser.

**Pairing states.**

| State | Meaning | Next |
| --- | --- | --- |
| pending | `linked_user_id` is null and `expires_at` is in the future. | linked, or expired |
| linked | `linked_user_id` is set. The row is spent. | none |
| expired | `expires_at` has passed. | Swept. |

### 13.3 Sessions and cookies

A session lives in `serve` memory for 7 days. A sweep runs every 5 minutes. A
`serve` restart signs every dashboard user out. The cookie is `HttpOnly`,
`Secure`, and `SameSite=Lax`. It identifies the user only. Authorization runs on every request against the owner
and the shares.

`Domain` is the longest label suffix that the base domain and the instance
domain share, with at least two labels. With `base_domain = bento.example.org`
and `instance_domain = example.org` it is `example.org`, so a `private`
instance at `web.example.org` receives the cookie. When the two share no such
suffix, `Domain` is the base domain, and a `private` instance cannot sign in.

A guest on an instance host therefore sees the cookie in the browser. The proxy
removes every `bento_` cookie before it forwards a request (section 11.2), so
the guest never receives it. The Origin check (section 13.5) and the web
terminal checks (section 17.6) do not depend on the cookie scope.

### 13.4 Tokens

A row in `tokens` gives programmatic access: the JSON API with
`Authorization: Bearer bento_...`. Only the hash is stored. `expires_at` is
null for a token that never expires. No command, API route, or page mints a
token today (KNOWN-ISSUES 4).

### 13.5 Origin of a request

A request that changes state (not GET, HEAD, or OPTIONS) must come from the
dashboard origin `https://<base_domain>`. A request with `Origin` passes only
when it equals that value. A request without `Origin` passes when
`Sec-Fetch-Site` is `same-origin` or `none`, or when it carries no `Cookie`
header, because a client with only a Bearer token has no ambient credential. All
others get 403. One layer on the control-plane router checks this, and the web
terminal uses the same function. A JSON API handler requires `Content-Type:
application/json` and answers 415 otherwise.

### 13.6 Sharing

The owner of an instance can share it with another user, or with every account
on the deployment. A share has a level. Each level includes the levels before
it.

| Level | Dashboard name | What it opens |
| --- | --- | --- |
| `visit` | Can visit | The instance's website when its visibility is `private` (section 11.4). Nothing else: the instance is not in the user's lists. |
| `connect` | Can connect | Also the instance in the dashboard and the command line, its charts, a shell over SSH, and the web terminal. |
| `manage` | Can manage | Also every change to it: start, stop, restart, rename, resize, port, visibility, and copy. A copy belongs to the user who made it. |

Only the owner can delete the instance and change its shares. No level gives
either.

**The share with everyone.** An instance has at most one. It gives every
account its level. An instance shared with everyone at `connect` or above is in
every user's lists, as an instance shared with that user is.

**The level a user holds** is the higher of the user's own share and the share
with everyone. `Store::has_level` is the one check: it passes the owner, and it
passes a user who holds at least the level asked for. The proxy asks for
`visit`. The SSH frontend, the web terminal, and a read through the API or the
command line ask for `connect`. A change asks for `manage`.

**What a refusal says.** A user who cannot see the instance gets the same answer
as for an instance that does not exist. A user who can see it and asks for more
than the level allows gets 403 from the API, and a message that names the
missing level from the command line.

**Finding a user.** `GET /api/user-names` gives every account name to any
signed-in user, so that a share can name one. It gives names only.

A share made before levels existed opened the website and a shell and changed
nothing. Migration 14 gives every such share `connect`, and a share request
that names no level gets `connect`.


## 14. Instance lifecycle

### 14.1 States

An instance has an observed state (`state`) and a desired state
(`desired_state`).

- **Observed:** `provisioning`, `starting`, `running`, `stopped`. libvirt is
  authoritative, read by the poll (section 14.6).
- **Desired:** `running` or `stopped`. The last user action sets it. Bento is
  authoritative.

The two differ during a change, after a reboot, and after a guest shuts itself
down.

**Desired state transitions.**

| From | Cause | To |
| --- | --- | --- |
| (none) | `new`, `cp` | `running` |
| any | `start`, `restart` | `running` |
| any | `stop` | `stopped` |
| any | restore finds a `provisioning` row with no domain | `stopped` |
| any | start for a connection (SSH, web terminal) | unchanged |
| any | a create on another machine fails and the domain is not confirmed absent | `stopped` |

**Observed state transitions.**

| From | Cause | To |
| --- | --- | --- |
| (none) | `new`, `cp` inserts the row | `provisioning` |
| `provisioning` | the create ends and the machine reports a state | the reported state |
| `provisioning` | restore, domain exists | the state libvirt shows |
| `provisioning` | restore, no domain | `stopped` |
| `provisioning` | create fails on another machine, domain not confirmed absent | `stopped` |
| not `provisioning` | `start` ends | `running` |
| not `provisioning` | `stop` ends | `stopped` |
| `stopped` | restore starts the instance | `starting` |
| `starting` | the domain reaches `running` | `running` |
| `starting` | the start fails or times out | the state libvirt shows |
| not `provisioning` | poll sees the domain | the state libvirt reports |
| not `stopped`, not `provisioning` | poll finds no domain | `stopped` |

No transition leaves `provisioning` except one that ends the create or settles
the leftover. The poll never writes `provisioning`, and never overwrites it.

### 14.2 Actions

| Action | Local machine | Runner operation | Desired after |
| --- | --- | --- | --- |
| `new` | overlay, seed, `define` and `create` | `ProvisionInstance` | `running` |
| `start` | `virDomainCreate` | `StartInstance` | `running` |
| `stop` | `virDomainShutdown`, then `virDomainDestroy` | `StopInstance` | `stopped` |
| `restart` | `virDomainReboot` | `RebootInstance` | `running` |
| `rm` | destroy, undefine, delete files | `RemoveInstance` | row deleted |
| `rename` | undefine and define under the new name | `RedefineInstance` | unchanged |
| `resize` | edit XML, grow overlay | `RedefineInstance`, `ResizeDisk` | unchanged |
| `cp` | copy overlay, new seed, define | refused | `running` |

`stop` sends an ACPI shutdown, waits 60 seconds, and calls destroy only after
the timeout. It reports which path it took. It writes desired `stopped` before
the wait, so a crash cannot restore the instance as running.

A `resize` that changes memory, vCPU, or nesting edits the XML and needs a
restart. The command tells the user first. A disk resize grows the overlay and
never shrinks it. The guest sees it after a restart. The controller never runs
`qemu-img` for a disk on another machine and writes the new size to the row
only after the runner reports success.

`rm` does four things in order:

1. Destroy and undefine the domain.
2. Delete the overlay and the seed.
3. Delete every share for the UUID, and the share with everyone.
4. Insert the name into `released_names`.

The last two share one transaction. `rm` asks for confirmation, and `--force`
skips it. On a runner, remove is idempotent: a missing domain or file is not an
error, and any other failure to delete a file is returned, so the controller
keeps the row and the user can retry. The controller sends the remove also when
the runner's inventory lacks the domain.

`remove` and `redefine` differ. Remove deletes the disk. Redefine replaces the
definition and keeps every file. A rename or a resize never goes through
remove.

`cp` copies a stopped instance. The copy keeps the source's image version,
architecture, and machine. It is refused when the source runs on a runner, and
when the copy would be placed on a machine other than the source's. The refusal
answers 409 and changes nothing (KNOWN-ISSUES 5).

Every action addressed at an instance resolves the row first and goes to its
`host_id`. No hypervisor call picks a machine from a name alone. Runner calls
carry the controller epoch, a generation, and a request ID (section 15).

### 14.3 One action at a time

Actions on one instance (create, start, stop, restart, remove, resize, rename,
copy) run one after another within a process. Each reads the row again after it
gets its turn. On a runner, the runner also admits one change per object at a
time (section 15.5).

When the redefine of a resize fails, Bento writes the old vCPU, memory, and
nested values back and keeps the new disk size. A shutdown or destroy that
libvirt refuses as an invalid operation counts as success when the domain is
shut off afterwards. When the reply to a domain start is lost, Bento destroys
the domain before the undefine.

### 14.4 Create and provisioning

The create does the following:

1. Validate the request. Refuse a retired image.
2. Place it: choose a machine and that machine's current version of the image
   (section 8.2).
3. Refuse a disk smaller than the version's virtual size (section 7.6).
4. Allocate an address from a slot the machine owns.
5. In one transaction, check capacity (section 8.1) and insert the row as
   `provisioning`, desired `running`, with the architecture of the chosen
   version.
6. Build the overlay, the seed, and the domain on that machine, and start it.
7. Record the state the machine reports and end `provisioning`.

An action on a `provisioning` row answers 409. That covers start, stop,
restart, resize, rename, copy of it, and a start for a connection. Remove
works. The poll does not change the row, and restore does not start it.

When the create fails on the controller machine, it unwinds the partial files
and deletes the row. When it fails on another machine, the controller deletes
the row only after that machine confirms the domain is absent. If the machine
does not answer, the row stays, as `stopped` with desired `stopped`. The name,
the address, and the capacity stay reserved, and the user removes it or creates
it again. Bento never deletes it on its own.

### 14.5 Restore after a reboot

**Bento restores each instance to its last recorded desired state.** An
instance left running comes back running. An instance the user stopped stays
stopped. libvirt does not do this. Bento clears the libvirt autostart flag on
every domain it sees, so one component decides.

At startup, `serve` restores the controller machine:

1. Read the state of every domain from libvirt.
2. Settle each row still `provisioning` whose create does not run in this
   process (section 14.1).
3. Record the observed states.
4. Select each instance with desired `running` and observed `stopped`.
5. Start them in batches of `restore_batch_size` (default 4). Wait for each
   batch to reach `running` before the next. Twenty instances started at once
   would make a large memory and disk spike.

Before it starts an instance, restore takes the instance lock and reads the row
again. It skips the instance when the row is gone, the desired state is not
`running`, or the observed state is not `stopped`. It writes `starting`, so a
user who connects during the restore sees `starting`, not an error. While the
restore runs, the poll does not overwrite `starting` with `stopped`. A row with
no domain is skipped, and a warning names `bentod reconcile`.

**Runners.** The controller restores a runner's instances with the same rules,
through that runner. The trigger is a state machine per runner:

| State | Meaning | Next |
| --- | --- | --- |
| unknown | The controller has not seen the runner healthy since it started. | `pending` on the first healthy poll. |
| `pending` | A restore is wanted. | `running` when the runner's network is converged in the same poll and no restore is running for it. |
| `running` | One restore task runs. At most one per runner. The poll does not wait for it. | `idle` on success. `pending` on an error or a panic. |
| `idle` | Nothing wanted. | `pending` when the boot ID changes. |

If the network apply fails in that poll, the restore stays `pending` until a
later apply succeeds. The restore of the controller machine is the local one
above. It is not scheduled again after a boot ID change.

### 14.6 The observed-state poll

Every 30 seconds, the poll on each machine reads the domain list and updates
all rows of that machine in one transaction. `serve` polls its own machine
through libvirt. It polls each runner through the `Inventory` operation. A
runner's rows change only when the answer says something about them. A row with
no domain becomes `stopped`. Before it writes `stopped` for a local row, the
poll asks libvirt about that one domain, because the list is a moment old.

An unreachable runner leaves its rows as they were: the last state is kept. It
is not written as `stopped`.

### 14.7 First-boot seed settle

The seed ISO is detached and deleted only after first boot. The controller
tracks this in memory, per instance and per machine:

| State | Meaning | Next |
| --- | --- | --- |
| untracked | No seed file exists, or the row is `provisioning`. | `waiting` when a seed file exists and the poll sees `running`. |
| `waiting(since)` | The poll saw `running` on every poll since `since`. | `settled` when two minutes passed. `untracked` on a poll that does not list the domain as running, or that fails. |
| `settled` | Two minutes of continuous `running`. | `untracked` when the cleanup succeeds and the seed is gone. It retries on the next poll if it fails or an action holds the instance. |

A `bentod serve` restart empties the table. The clock then starts again, which
only delays the cleanup. The cleanup redefines the domain without the CD-ROM
and then deletes the ISO. The running guest keeps the device until it stops.

For an instance on the controller machine the lifecycle poller does this
against local libvirt. For an instance on a runner the controller's poll reads
the `seed_present` flag of each `Inventory` domain, runs the same table, and
sends `RemoveSeed` with the instance facts when the state is `settled`. The
runner redefines the domain without the CD-ROM and then deletes the file. A
repeat of the request after the file is gone still succeeds.

## 15. The runner protocol

The controller drives the machines that hold guests through one typed protocol.
Sections 15.1 to 15.9 give the trust model, the transport, admission, the
lease, the operations, machine health, and versioning.

### 15.1 Trust model

The runner transport is the operator's own network. Bento trusts it. It runs no
certificate authority, issues no credential, and rotates no key. A person who
can open a connection to a runner is already on the network that carries the
guests, the database, and the operator's shell.

Guests are not trusted. A guest must never reach a management address. Three
things keep that true: rule G2 drops guest traffic to every management address,
rule G3 drops it to the host's own addresses, and the runner listener binds to
one underlay address, never to a wildcard.

This is a deliberate limit. Bento is not safe to expose to the public internet,
or on a network shared with people the operator does not trust.

The fence rules below defend against crashes, restarts, and bugs, not against
an attacker. Two controllers that drive one runner would corrupt state by
accident as thoroughly as on purpose.

### 15.2 Connection

The controller dials every runner. A runner never opens a connection to the
controller. The protocol is one endpoint, `POST /rpc`, JSON. One `Envelope` goes
in and one `Reply` comes out. Both ends are one binary at one version.

The protocol is typed. It carries no path, XML, shell command, or nftables
text. The controller sends facts, and the runner renders XML, paths, and rules
itself from its own configuration. This keeps one machine's layout out of
another's database.

Requests time out after 5 seconds, and an image request after 30 minutes.

### 15.3 Envelope and admission

An envelope holds: `protocol_version`, `target_machine_id`, `epoch`,
`holder_id`, `lease_expires_at`, `sent_at`, `request_id`, an optional
`object` (`object_id`, `generation`, `digest`), and the operation.

A runner checks, in this order:

1. The protocol version equals its own. This is the only accepted value, 3.
2. The request names this machine. An unaddressed read passes. An unaddressed
   change is refused.
3. The epoch is not lower than the highest epoch the runner accepted.
4. The clocks differ by at most `max_clock_skew` (default 60 seconds).
5. The lease has not expired, by the runner's clock.
6. A read stops here. It records nothing. A change must name an object.
7. The generation is not lower than the accepted one for that object, and an
   equal generation has the same digest.
8. If the request ID already has an outcome, the runner returns it.
9. Otherwise the runner records the epoch and the object generation and
   performs the change.

**Admission result.** `decide` in `crates/runner/src/fence.rs` is a pure
function of the envelope and what the fence store holds. It returns one of:

| Outcome | Cause |
| --- | --- |
| `Read` | A read passed steps 1 to 5. Nothing is recorded. |
| `Change` | A change passed all steps. The runner records and performs it. |
| `Replay(outcome)` | The request ID has a recorded outcome. It is returned. |
| refused: `ProtocolVersion` | Step 1. |
| refused: `WrongMachine`, `UnaddressedChange` | Step 2. |
| refused: `StaleEpoch` | Step 3. |
| refused: `ClockUntrusted`, `LeaseExpired` | Steps 4 and 5. |
| refused: `UnfencedChange` | A change names no object. |
| refused: `StaleGeneration`, `GenerationConflict` | Step 7. |

A refusal is an answer, not an error. It tells the controller something true:
it is too old, it talks to the wrong machine, or it lost the lease.

### 15.4 Lease and epoch

The controller lease lives in the database. Acquisition uses one write
transaction. It refuses a lease that another holder holds and that has not
expired. Otherwise it takes the lease and raises the epoch by one. The lease
holds a random holder ID, the epoch, and an expiry.

| State | Meaning | Next |
| --- | --- | --- |
| free | No holder, or the holder's expiry passed. | `held` by a new holder with epoch + 1 (`acquire`). |
| `held(holder, epoch, expiry)` | The holder may send changes. | `held` with a later expiry, same epoch (`renew`, same holder only). `free` (`release`). Lost when another holder acquired after the expiry. |

`serve` takes the lease at start with a TTL of 30 seconds. It renews every 10
seconds. If renewal fails for any reason, `serve` stops: it must not dispatch.
If `serve` finds the lease held, it does not start. Taking a lease raises
the epoch and fences the previous holder out of every runner.

`bentod sync-images` reads the lease when an unexpired one exists, and speaks
under it like `sshd`, so it runs beside `serve` and does not raise the epoch.
When no unexpired lease exists, it takes one with a TTL of 31 minutes and
releases it at the end.

A process that is not the holder, such as `sshd`, reads the lease and sends
changes with the holder's epoch. It never acquires.

`bento-monitor` never calls a runner, because it would need a lease and taking
one would fence `serve` out.

### 15.5 Generations, outcomes, one change at a time

Every changed object has a generation that increases. The controller draws it
from `dispatch_generations` in the database, so `serve` and `sshd` never send
one generation twice for one object. The epoch floors it: the first generation
after an acquisition is at least `epoch * 1,000,000 + 1`. A controller that
restored an older database therefore still sends generations above what any
runner accepted.

The runner stores, in its own SQLite file (`fence_db`), the highest accepted
epoch, the highest generation and digest per object, and the outcome of each
change request ID. It never lowers any of them.

A runner admits, performs, and records one change per object at a time. A later
change to the same object waits. A second delivery of a request ID then gets
the recorded outcome. The work runs to its end and records its outcome even if
the controller drops the request.

**Request outcome.**

| State | Meaning | Next |
| --- | --- | --- |
| unseen | No record of the request ID. | admitted |
| admitted | The runner recorded the generation and holds the object lock. | done |
| done(outcome) | The runner recorded the result. | A retry with the same ID returns the outcome. |

A timeout leaves the result unknown. The controller retries with a new request
ID and the same generation and digest, until it learns the outcome. It does not
infer success from a timeout.

### 15.6 Operations

| Operation | Kind | Purpose |
| --- | --- | --- |
| `Health` | read | Machine ID, hostname, accepted epoch, boot ID (absent when the machine cannot read it), protocol version. |
| `Capabilities` | read | Architecture, CPU count, memory, storage total and free, hypervisor version. |
| `Inventory` | read | Domains with UUID, name, state, and `seed_present`: whether the seed file is still on the machine. |
| `Sample` | read | Counters for the host and each running domain, for the metrics (section 17.7). |
| `EnsureImage` | change | Make one image version present (section 7.4). Carries name, architecture, URL, pin, and `have`. Replies `ImageReady` with checksum, size, virtual size, and whether it was present. |
| `ApplyNetwork` | change | Converge bridges, routes, proxy ARP, and the table (section 9.8). |
| `ProvisionInstance` | change | Build the overlay and the seed, define the domain, and start it or not. Carries the architecture. |
| `StartInstance`, `StopInstance`, `RebootInstance` | change | Power actions. |
| `RemoveInstance` | change | Destroy, undefine with NVRAM, delete overlay and seed. |
| `RedefineInstance` | change | Replace the definition, keep the files. Carries the architecture. |
| `RemoveSeed` | change | Redefine without the seed CD-ROM and delete the seed file (section 14.7). |
| `ReleaseImage` | change | Delete one image version file that the controller found unused (section 7.5). |
| `ResizeDisk` | change | Grow the overlay. |

A runner's own architecture is the one libvirt reports for the host CPU
(`<capabilities><host><cpu><arch>`). The binary's architecture serves only when
libvirt names none. A runner whose libvirt reports an unsupported architecture
does not start. A runner refuses `EnsureImage`, `ProvisionInstance`, and
`RedefineInstance` for an architecture other than its own. The refusal is an
error, not a panic.

A runner whose report lacks a memory or storage figure has an unknown capacity.
The controller refuses to place or resize an instance there.

The runner has no operation to compare a CPU or copy an overlay (section 21).

### 15.7 Machine health

The controller polls each machine with an endpoint every 30 seconds with
`Health` and `Capabilities`. It records an observation.

| Health | Meaning | Next |
| --- | --- | --- |
| `unknown` | The controller never called the machine. | Any other value on the first call. |
| `ok` | The call worked and the machine is the one recorded. | `unreachable` when a call fails. `mismatched` when it answers as another machine. |
| `unreachable` | The call failed. The last reported figures and the last contact time stay. | `ok` on the next good answer. |
| `mismatched` | The machine ID differs from the one recorded, or a different row already holds it. | `ok` when it answers as the recorded machine. Placement refuses it until then. |

The first good answer from a row with no machine ID records the machine ID,
unless another row already holds it. Once learned, the ID never changes by
itself. Only a good answer writes the figures and the accepted epoch.

A second state is independent of health: the result of the last network apply
(`network_error`, `network_checked_at`). Placement refuses a runner with a
recorded error (section 8.2). `hosts.enabled` and `hosts.placement` (`active`,
`draining`, `removed`) are read by placement. No command sets them (KNOWN-ISSUES
6).

Placement and the poll scope everything by `host_id`. A domain seen on machine A
is compared only with rows of A.

### 15.8 Restoring an older database

`restore-db` keeps the higher of the live and the restored epoch and dispatch
generations. It clears the lease holder. With the generation floor of section
15.5, a restored controller sends generations above what runners accepted from
the controller before it. The operator must first make sure that no controller
of the newer database can run. There is no recovery mode that reads the epochs
of the runners (section 21.6).

### 15.9 Versioning

The protocol version is 3. A runner accepts only its own version. Upgrading the
protocol means installing every machine and then restarting them together.
`scripts/install.sh` compares the version in the `BUILD` file and prints this
instruction.

## 16. Data model

### 16.1 Tables

SQLite with write-ahead logging. The default path is `/var/lib/bento/bento.db`.

| Table | Columns |
| --- | --- |
| `users` | `id`, `name`, `email`, `oidc_subject`, `subnet`, `created_at` |
| `ssh_keys` | `id`, `user_id`, `public_key`, `fingerprint` (unique), `comment`, `created_at` |
| `pairings` | `id`, `token_hash`, `public_key`, `fingerprint`, `comment`, `created_at`, `expires_at`, `linked_user_id` |
| `hosts` | `id`, `machine_id` (unique), `name`, `libvirt_uri`, `endpoint`, `underlay`, `enabled`, `placement`, `created_at` |
| `host_observations` | `host_id`, `health`, `last_contact_at`, `accepted_epoch`, `arch`, `cpu_count`, `memory_total_mib`, `storage_total_gib`, `storage_available_gib`, `hypervisor_version`, `last_error`, `network_error`, `network_checked_at` |
| `images` | `name` |
| `image_sources` | `image_name`, `arch`, `url`, `pinned_checksum` |
| `image_versions` | `checksum`, `image_name`, `arch`, `size`, `virtual_size`, `fetched_at` |
| `host_images` | `host_id`, `image_name`, `checksum`, `verified_at`, `current` |
| `instances` | `uuid`, `name`, `owner_id`, `host_id`, `slot`, `image_name`, `base_checksum`, `arch`, `state`, `desired_state`, `address`, `mac`, `vcpu`, `memory`, `disk`, `nested`, `ksm`, `http_port`, `visibility`, `created_at`, `last_seen_at` |
| `shares` | `instance_uuid`, `user_id`, `created_at`, `level` |
| `everyone_shares` | `instance_uuid`, `level`, `created_at` |
| `released_names` | `name`, `previous_owner_id`, `released_at` |
| `tokens` | `id`, `user_id`, `hash`, `expires_at` (nullable) |
| `deployment` | `id`, `runner_prefix` |
| `controller_lease` | `id`, `holder_id`, `epoch`, `expires_at` |
| `runner_slots` | `slot`, `state`, `owner_host_id`, `ownership_epoch`, `source_host_id`, `destination_host_id`, `operation_id` |
| `dispatch_generations` | `object_id`, `generation` |
| `schema_migrations` | `version`, `name`, `applied_at` |

Each runner also keeps `runner.db`: the fence store of section 15.5. Bento uses
no network database.

Rules:

- `instances.uuid` is the primary key. `name` has a unique index. A share keys
  on the UUID.
- `hosts.machine_id` holds `/etc/machine-id`, which systemd writes once at
  first boot. It is the identity of a machine. `name` is a label. Never key a
  host on the kernel hostname: it is the transient one and a DHCP lease or
  NetworkManager can change it. The column is nullable for two cases: a row of
  an older database that no machine has claimed, and a runner row that its
  machine has not yet reported. A machine claims an unclaimed row only when it
  is the one row without an endpoint.
- `hosts.endpoint` says where the controller reaches that machine's runner.
  `underlay` says where other machines send that machine's guest traffic.
- `host_id` and `slot` on an instance say where it runs and which slot gave its
  address. Triggers refuse an `instances` row whose slot another host owns.
- `state` holds the observed state and `desired_state` the last user action.
- `base_checksum` links an instance to the image version it was built from.
  Section 7.5 uses it to decide which versions a machine may delete.
- `host_images` has at most one `current` row per machine and image.
- `last_seen_at` records the last SSH connection or HTTP request. Bento does not
  act on it.
- `pairings`: only the hash of the token is stored. Unused rows are swept after
  they expire.

### 16.2 Migrations

`schema.sql` is the baseline for a new database. Every later change is one
numbered migration in `crates/store/src/migrate.rs`, recorded in
`schema_migrations`. A migration inspects before it mutates and runs in one
transaction with its record, so a failure records nothing. A database that
already has the change only records the version. A database whose recorded
version is higher than the last migration of the build is refused. Never edit
an applied migration. Add the next number.

| # | Name | Change |
| ---: | --- | --- |
| 1 | `image_source_columns` | Columns for the earlier image kinds. |
| 2 | `host_machine_id` | Key a host on the machine ID. Collapse the rows of one machine. |
| 3 | `runners_and_slots` | Deployment prefix, lease, endpoints, slots, `instances.slot`, triggers. |
| 4 | `host_observations` | Health and figures per host. |
| 5 | `host_images` | Which machine holds which version. |
| 6 | `host_underlay` | The underlay address. |
| 7 | `dispatch_generations` | Generation counters. |
| 8 | `unique_ssh_key_fingerprints` | One account per fingerprint. |
| 9 | `nullable_token_expiry` | A token that never expires. |
| 10 | `instance_provisioning_state` | The `provisioning` state. Rebuilds the table with foreign keys off. |
| 11 | `host_network_result` | `network_error`, `network_checked_at`. |
| 12 | `retire_oci_images` | Ends the former container-image kind. Section 19.5. |
| 13 | `image_architectures` | Per-architecture sources, per-machine versions, instance architecture. |
| 14 | `share_levels` | A level on each share, `connect` for the shares that exist, and the share with everyone. Section 13.6. |

**Migration 13.** It rebuilds the image tables. A version takes the
architecture observed on a machine that holds it, else the architecture of the
controller that runs the migration. The old URL becomes the source for that
architecture. The old current pointer becomes `current` on each machine that
holds it, and a machine that holds only other versions gets its newest. An
instance takes the architecture of its base version. Checksums are stored as
bare lowercase hex.

### 16.3 Backup

Backup is the operator's job. Bento does not schedule, rotate, or copy one. It
gives the operator:

1. One documented database path, printed at startup.
2. `bentod dump-db` and a dashboard "Download database" control. Both write a
   consistent copy with the SQLite backup API. A direct file copy is unsafe
   under WAL.
3. A note that disks live in `storage_dir`. Back up that directory and
   `image_dir` together: an overlay is useless without its backing file.
4. `bentod restore-db`, which puts a copy back.

A backup covers the controller database only. Disks on a runner are backed up
by the operator on that runner. A distributed, consistent backup is future work
(section 21.8).

### 16.4 Restore

The operator stops the units first, because a restore replaces the whole
database and does not coordinate with a writer. `restore-db`:

1. Copies the source to a temporary file next to the live database.
2. Migrates that file forward. A copy from a newer build is refused before
   anything changes.
3. Applies the epoch rule: keep the higher epoch and generations, clear the
   lease holder.
4. Checks the file with `integrity_check` and `foreign_key_check`.
5. Copies the live database aside to `<db_path>.before-restore-<stamp>`.
6. Copies the checked content into the live database in one step.

If a step before the last fails, the live database is unchanged and the error
says so. The temporary files are always removed.


## 17. Dashboard

The dashboard exposes every operation of section 18.1. A user who prefers a
browser loses no capability. The page bundle assumes a session and has no
sign-in of its own (section 13.1).

### 17.1 Stack

The dashboard is a single-page app in [Svelte](https://svelte.dev) 5 and
SvelteKit with the static adapter, built from the
[shadcn-svelte](https://shadcn-svelte.com) components and blocks. The sidebar,
the header, the charts, and the instance table start from the
`dashboard-01` block. Charts use the shadcn-svelte chart component (LayerChart).
The web terminal of section 17.6 uses
[ghostty-web](https://github.com/coder/ghostty-web). The source is in
`crates/dashboard/web`.

Node and npm are build tools. `make dashboard` builds the app into
`crates/dashboard/web/build`, and `rust-embed` puts that tree in the binary.
Every Make target that compiles `bentod` builds the app first, and the crate
refuses to compile without it. The deployed artifact is one binary with no Node
runtime. Versions are pinned in `crates/dashboard/web/package-lock.json`.

The app reads only the JSON API of section 18.3. `serve` answers every path that
is not an API route, a login route, or a built file with `index.html`, behind
the sign-in gate (section 13.3). The page assumes a session. A 401 from the API
reloads the page, which reaches the gate. Built files under `/_app/immutable/`
have content-hashed names and are cached for a year; every other answer is
revalidated on each load.

The dashboard needs JavaScript. A browser without it sees nothing useful, and
the command line of section 18.1 is the fallback. The sign-in page and the 503
page of section 17.5 do not need it.

Keyboard navigation comes from the components: shadcn-svelte builds on Bits UI,
which handles focus, menus, dialogs, selects, and tabs. Do not replace a
control with a plain `div`. An infrastructure tool gets used by keyboard.

Pages: `/` (instances and machines), `/new`, `/images`, `/vm/{uuid}` with
`/terminal`, `/settings`, `/sharing`, and `/danger`, `/settings/account`
(identity, SSH keys, appearance), `/settings/users` (operators only), and
`/settings/configuration` (operators only). Every operation of section 18.1
that the API carries has a control. `console` has none, because it is a stub
(section 21.9).

### 17.2 Color

Use the stock shadcn-svelte theme: the `lyra` style (square corners, compact
controls) on the `neutral` base, light and dark, with the corner radius at zero. Also offer Catppuccin from the official port
(`catppuccin/shadcn-ui`, the `blue` accent): Latte is its light mode and Mocha
its dark mode. The port ships bare HSL channels; `crates/dashboard/web/src/routes/layout.css`
wraps each in `hsl()`.

1. Follow the operating system preference on first load.
2. Give the user a manual override of the mode (system, light, dark) and of the
   theme (default or Catppuccin).
3. Store both in `localStorage`. `mode-watcher` applies them before the first
   paint: the mode as the `dark` class, the theme as `data-theme`.

Never use color alone to carry state. Pair each color with a text label. The
state badge shows an icon and the state name; the sidebar dot sits beside the
state name. A user with a color vision deficiency reads the label.

### 17.3 Typography

The only change to the stock theme is the font. All text uses IBM Plex Sans,
headings included.

Use IBM Plex Mono only for data: any value that a user can type, copy, or compare. These values include instance names, addresses, MAC addresses, checksums, image names, and command examples. A monospace font makes a transposed character visible.

Self-host both fonts. Do not load a font from a third-party CDN. A dashboard that reaches an external host on every load contradicts the purpose of a self-hosted tool. Subset the fonts to the Latin range and serve `woff2`. The files live under `/assets/fonts/`, where the sign-in page also finds them.

Declare `font-display: swap`. The dashboard must render before the fonts arrive.

### 17.4 Layout

A table is the primary view. A user compares rows.

The instance table shows the name, the observed state, the address, the image,
the architecture, the visibility, and the last use time. It sorts by name.

Above the table the page shows what the user has provisioned: instances, vCPU,
memory, and disk. There are no per-user limits. With one machine, each figure is
shown against that machine's total. With more than one, the figure stands alone:
a total across machines names a machine that does not exist.

Each machine has an entry with its processor chart, its memory chart, and its
provisioning bars. An entry counts only the instances that machine holds. A
machine the controller cannot reach keeps its entry, with the size it last
reported and flat charts.

The dashboard calls a machine a "node". This document and the code say
"machine".

Do not frame content in cards. A page is one column of sections: a heading and
the content, with a rule between sections. A section has no description text;
a control that is off says why in one short line beside it. A setting that
needs the instance down (the name, the size, nesting, a clone) stays editable while it
runs. Its button says Apply, and a dialog confirms that applying stops the
instance and starts it again. Every action that changes an instance asks
first, from every place it can be started: start, stop, restart, the
terminal's start, apply, clone, and delete. Cancel sends no request. The page then stops it, makes the change, and
starts it, also when the change is refused. On an
instance page the tabs sit in the header row beside the name, and the power
actions are on the Danger zone tab. A form
section puts its heading beside the fields on a wide page. Only a table, the
danger zone, and the two cards of a machine have a border. A machine shows its
name, then a "Used" card (processor, memory, storage) above a "Provisioned to
VMs" card (vCPU, memory, disk), so measured and promised figures stay apart. A chart stays inside its column: its value axis
covers every reading, and its labels fit in fixed padding.

A reading leads as a figure: the name of the measure, the value now, and what it
is out of, in one unit ("0.6 GiB of 2 GiB"). Its chart sits under the figure. A
chart plots one series as a 2px line over a light wash of the same hue, with a
hairline grid, three value ticks at round numbers (0, half, all), and a
crosshair tooltip that gives the time and the value. Every chart uses one hue,
`--series`, with one step for each theme; each step passes the lightness,
chroma, and 3:1 contrast checks against its surface. A ratio with no history
(disk used, provisioned against a machine) is a thin bar in that hue on a
lighter track; past the limit it takes the destructive color and the figure
says so. An instance that is not running shows no reading now.

The instance overview lists its facts in three groups, a name and a value on
each row: Access (how to reach it), Hardware (what it has), About (where it
came from). A value a user copies has a copy button.

Every view needs three states beyond the normal one: loading, empty (it says
what to do next), and error (it names the failure). A destructive action needs a
confirmation dialog that names the instance. `rm` and `rename` are destructive.
The create form shows an architecture select only when the fleet has more than
one architecture.

### 17.5 The error page

The proxy serves the 503 page (section 11.5). The dashboard does not. The page
renders without JavaScript, as static HTML with inline CSS, in the same palette
and fonts. It works when the dashboard bundle is unavailable. It names the
instance and the state and does not name the owner.

### 17.6 The web terminal

The Terminal tab of an instance gives a shell in the browser. **The web terminal is equal to `ssh $NAME@bento.example.org`.** It is not a serial console and it is not a rescue path. It gives the same account, the same shell, and the same access as the SSH frontend. It needs the same things: a running guest, a working guest network, and a running `sshd`. When the guest network is broken, none of them helps. The serial console is meant for that case (section 21.9).

**Transport.** The page opens a WebSocket to `/vm/{uuid}/terminal/ws`. The path uses the UUID, not the name, because the UUID is the instance key. The control plane joins the WebSocket to a guest SSH session. It uses the frontend key and the internal address, as in section 12 steps 8 to 10. The control plane already holds the frontend key, so no new secret is necessary.

**Authorization.** The WebSocket request uses the dashboard session cookie. Do these checks before the upgrade:

1. Find the user from the session. Refuse a request with no session.
2. Compare the `Origin` header with `https://` and the base domain. Refuse a request with a different or missing `Origin`.
3. Resolve the UUID to an instance.
4. Check that the user owns the instance or has a share for the UUID at `connect` or above. This is section 12 step 6.

Step 2 is necessary. A browser does not apply the same-origin policy to a WebSocket. The session cookie is `SameSite=Lax` and its domain covers the instance domain (section 13.3). A page on an instance subdomain is therefore same-site, and the browser sends the cookie with its WebSocket request. Without step 2, a `public` instance could open a shell on every instance of each visitor.

Refuse each failed check with the status that `error_parts` gives. Do not tell a user without access that the instance exists.

**Start.** Section 12 step 7 starts a stopped instance. The web terminal does the same, but only after a click. The page connects on load only when the observed state is `running`. For another state, the page shows a Connect button, and the button text says that it starts the instance. A page load must not start an instance. The server enforces this too: it starts a stopped instance only when the URL has `start=1`, and the page adds that value only after a click. Write `bento: starting $NAME` to the terminal before the wait, as in section 12.

**Messages.**

| Direction | Frame | Content |
| --- | --- | --- |
| Browser to server | binary | Keyboard input, as raw bytes. |
| Browser to server | text | One JSON control object: `{"type":"resize","cols":N,"rows":N}`. |
| Server to browser | binary | Guest output, as raw bytes. |
| Server to browser | close | Code 1000 with the exit status as the reason, code 1011 with the failure message, code 1008 when the access ended, or code 4409 when the instance is stopped and the URL has no `start=1`. |

The WebSocket URL carries the first size as `cols` and `rows` query values. The server requests a PTY of that size with `TERM=xterm-256color`. It then requests a shell. Clamp `cols` and `rows` to 1 through 1000.

**Development server.** The dashboard development server has no guest. Its `Origin` is not the base domain, so the terminal refuses it. Test the terminal with the page tests.

**Lifetime.** One WebSocket is one SSH session. The server checks the session and the read access again every 30 seconds, and closes the WebSocket with code 1008 when a check fails. When the WebSocket closes, the server closes the guest session. When the guest session ends, the server closes the WebSocket. The server keeps no session after a disconnect, and it does not replay output. A user who wants a session that continues after a disconnect runs `tmux` in the guest, as with SSH. The page does not reconnect automatically. It shows the close reason and a Reconnect button.

**Records.** Update `last_seen_at` when the guest session opens (section 16.1). Log the user, the instance UUID, the open time, and the close time. Do not log the terminal bytes.

**Client.** The app imports the ES module build of ghostty-web from npm. That build includes the WebAssembly parser as an inline data URL, so the page loads no second file. The module loads only on the Terminal tab. The terminal uses IBM Plex Mono and the foreground, card, and muted colors of the theme in effect. It fits its container and sends a resize message when the container size changes. A theme change takes effect at the next connect, and the page says so.


### 17.7 Metrics

The charts read the `Metrics` interface in `crates/api`. `serve` runs a sampler
that takes one reading every 30 seconds. It reads its own machine from
`/proc/stat`, `/proc/meminfo`, the storage volume, and local libvirt. It reads
every other machine through the `Sample` operation. A runner answers with
counters and byte counts, not rates. The controller holds the previous reading
and computes each rate the same way for every machine.

The sampler keeps one series per machine and one per instance, keyed by UUID,
so a guest is charted by the machine that runs it. It holds 24 hours in memory
(2,880 points). A restart empties the charts. The disk figure of an instance is
the real size of its overlay, not the virtual size that section 8.1 counts.

A user total counts CPU and memory only for instances read in the last two
sampling intervals. Storage always counts.

**A figure that is generated rather than measured must say so.** The `Metrics`
interface carries a `placeholder` flag, and every chart drawn from a flagged
figure shows a "sample data" badge. Only the tests and the dashboard preview
server generate such figures.

## 18. Command line and JSON API

### 18.1 Command line

The form is `ssh bento.example.org <command> [arguments]`.

| Command | Action |
| --- | --- |
| `ls` | List the instances of the user. |
| `new <name>` | Create an instance. Options: `--image`, `--arch`, `--memory`, `--cpu`, `--disk`, `--nested`, `--no-ksm`. |
| `rm <name> [--force]` | Delete an instance. Asks for confirmation. |
| `start <name>`, `stop <name>`, `restart <name>` | Power actions. |
| `rename <old> <new>` | Rename a stopped instance. Asks for confirmation when `public`. |
| `cp <source> <target>` | Copy a stopped instance that runs on the controller machine. |
| `resize <name>` | Options: `--memory`, `--cpu`, `--disk`, `--nested`, `--no-nested`. Warns when a restart is needed. |
| `console <name>` | A stub. It fails with `the serial console is not available; connect with ssh instead` (section 21.9). |
| `port <name> <port>` | Set the default HTTP port. |
| `visibility <name> <off\|private\|public>` | Set the visibility. |
| `share [--revoke] [--everyone] [--level <visit\|connect\|manage>] <name> [<user>]` | Grant, revoke, or list access (section 13.6). Without `--level` a share is `connect`. `--everyone` shares with every account and takes no user. Flags come before the names. |
| `images` | List each image by architecture, the machines that hold it, and instances on an older version. |
| `ssh-key [add\|list\|remove]` | Manage SSH keys. |
| `whoami` | Show the account, the email, and the subnet. |

`rm` and `share` need the owner. `start`, `stop`, `restart`, `rename`, `cp`,
`resize`, `port`, and `visibility` need the owner or a `manage` share. The rest
need `connect` (section 13.6).

A `new` fails when it names a released name that another user holds. The error
gives the remaining cooldown. `--arch` asks for one architecture. Without it,
placement chooses. `bentod` takes `--config PATH`; the older `-config PATH` still works.

### 18.2 Operator commands

The operator runs these as root. A command that opens the database needs the
configuration file.

| Command | Where | Purpose |
| --- | --- | --- |
| `serve`, `proxy`, `sshd` | controller | The processes of section 3.1. |
| `runner` | any machine that runs guests | The runner service. |
| `check` | any machine | The host preflight of section 4.2. |
| `fetch-images` | any machine | Fetch the images for this machine's architecture (section 7.3). |
| `sync-images` | controller | Make every enabled runner fetch its source again (section 7.4). Runs beside `serve` under its lease (section 15.4). |
| `images` | controller | Section 7.7. |
| `reconcile` | any machine | Section 8.3. |
| `dump-db`, `restore-db` | controller | Sections 16.3 and 16.4. |
| `slots [show]`, `slots set-prefix P`, `slots plan MACHINE`, `slots give N MACHINE` | controller | Section 9.1. |

### 18.3 JSON API

Authentication is a session cookie or `Authorization: Bearer bento_...`.
`error_parts` in `crates/api/src/lib.rs` maps domain errors from the lifecycle
and the store to statuses. Input validation at the edge answers 400, 403, 404,
and 415 in the handler. A request that changes state obeys section 13.5.

| Route | Purpose |
| --- | --- |
| `GET /api/whoami` | Account, with an `operator` flag, the base domain, and the instance domain. |
| `GET, POST /api/instances` | List and create. |
| `/api/instances/{uuid}` and `/start`, `/stop`, `/restart`, `/rename`, `/resize`, `/port`, `/visibility` | Read and act. A read needs `connect`, an action needs `manage`, and `DELETE` needs the owner (section 13.6). Each row carries `access`: `owner`, `manage`, or `connect`. |
| `POST /api/instances/{uuid}/copy` | Copy a stopped instance (`cp`). Body: `name`, and `disk_gib` to grow the disk. Owner only. |
| `GET /api/instances/{uuid}/metrics` | The charts of one instance (section 17.7). A share at `connect` or above can read them. |
| `/api/instances/{uuid}/shares` and `/shares/{user}` | Sharing with a user (section 13.6). `GET` gives `everyone` and `users`, each user with a `level`. `POST` takes `user` and `level`, and changes the level of a share that exists. Owner only. |
| `PUT /api/instances/{uuid}/everyone` | The share with everyone: `{"level": "connect"}`, or `null` to end it. Owner only. |
| `GET /api/user-names` | Every account name, for the user picker. Any signed-in user. |
| `GET /api/images` | Image status (section 7.7). |
| `GET /api/create-options` | The images that can back a new instance, the fleet architectures, the defaults, and the reserved names. |
| `GET /api/machines` | One entry for each machine: its size, its charts, and what its instances have provisioned (sections 8.1, 17.4). No total across machines. |
| `/api/ssh-keys`, `/api/ssh-keys/{id}` | Key management. |
| `GET /api/users` | Each account and what it holds. Operators only. |
| `GET /api/config` | The domains, the database path, the defaults, the reserved names, the operators, and every configuration key with the value in effect, secrets redacted. Operators only. |
| `GET /api/db.sqlite` | Database copy. Operators only. |

A metrics route takes `?window=` in seconds: 3600 by default, from 60 to 86400.
A series is two arrays of equal length, `at` (Unix seconds) and `value`, oldest
first.

The control plane also serves `GET /access/{uuid}` to the proxy (section 11.4),
`/link/{token}` (section 13.2), `/callback` (OIDC), the terminal socket
`/vm/{uuid}/terminal/ws` (section 17.6), and the dashboard (section 17.1).

## 19. Operations

DEPLOYING.md has the runbook. This section states the rules.

### 19.1 Install, upgrade, and roll back

An upgrade is a binary swap. The operator builds as a normal user, then runs
`sudo make install` on each machine, or `make install-runners` for every other
runner over SSH. `install-runners` sends the source tree, and each runner builds
it for its own architecture with the compiler that `rust-toolchain.toml` pins.
The machines agree on the `BUILD` file (commit, protocol, schema), not on a
checksum, because two architectures cannot share a binary. The install keeps a way back in `/var/lib/bento/rollback/`
(the old binaries and, where `serve` runs, a database copy; the newest five
sets). It prints the restart and rollback commands and restarts nothing.

**The installed binary makes the database copy, never the new one.** Opening
the store applies the migrations. A copy made by the new binary would migrate
the live database first.

`BUILD` records the commit, the protocol version, and the newest migration. A
new migration means `serve` migrates at its next start, and the rollback then
includes `restore-db`. A new protocol version means installing every machine
and restarting them together (section 15.9).

Restart order: `serve`, then `proxy` and `sshd`, then each runner.

### 19.2 Adding a machine

1. Prepare the machine: binaries, a configuration with `[runner] listen` set to
   its underlay address, directories, and the `bentod-runner` unit. Start it.
   Do not run `serve`, `proxy`, or `sshd` there. One deployment has one
   controller.
2. On the controller, add `[[runners]]` with a `name` and an `endpoint`, and
   restart `serve`. The first answer supplies the machine ID. The first time a
   second machine joins, also list the controller machine itself, with its
   any `name` and its `underlay`, and run `bentod runner` there
   (section 3.4).
3. Configure the host firewall on every machine (section 9.6).
4. Give the machine a slot (section 9.1). Check `bentod slots plan MACHINE`
   first.
5. Wait for the next poll, which sends the network and then syncs the images.
   The machine takes placement when it holds a current version of an image
   (section 8.2).

### 19.3 Changing slots

`slots set-prefix` and `slots give` change ownership in the database. The next
poll sends each machine its new network. Subdivision moves no guest. There is no
command that moves an instance to another slot or machine (section 21.4).

### 19.4 bento-monitor

`bento-monitor` is a terminal screen for the same work, on any machine of the
deployment. It has five screens: Services, Fleet, Install, Config, and Host. The
Host screen shows the startup checks of section 4.2. It reads the role of the
machine (controller or runner) with the same rule as `bentod check`, and shows
only the units that role needs. The controller role includes the runner unit. It is a shim over `systemctl`: it shows each command and runs
it in the operator's terminal. It never calls a runner. It opens the controller
database through a read-only API and never migrates it. A machine with no
controller database shows its own fence: the accepted epoch, the number of
objects it was told to build, and the time of its last change. Do not install it
setuid.

### 19.5 Upgrading a database that had container images

Earlier versions built bootc container images from OCI references. Bento no
longer does. Migration 12 deletes such images that no instance uses. An image that an
instance still uses stays as a retired image: the instance runs, stops, and is
removed as before, but the image is never fetched and no new instance can use
it. Remove every `oci` image entry from the configuration before the upgrade,
because an `oci` entry stops startup. A `[bootc]` table still loads, with a
warning that names it, and has no effect.

### 19.6 Operators

Names in `operators` get three controls: the database download (`/api/db.sqlite`
and the dashboard button), the users page, and the configuration page. The
database holds emails, OIDC subjects, and token hashes. `operators` does not
grant root on any machine. Root on the machines is the operator's own.

### 19.7 Known operator gaps

These need a direct database write or have no command: setting `oidc_subject`
on a user, minting a token, enabling, disabling, or draining a machine, and
removing a machine. KNOWN-ISSUES lists them.

## 20. Testing

TESTING.md has the tiers. The rules:

- Code that touches the host sits behind a trait with an in-memory fake. A new
  trait comes with a fake. A change of behavior comes with a test.
- Golden files fix the generated XML (`crates/hypervisor/testdata`), the
  cloud-init data (`crates/cloudinit/testdata`), and the nftables table and
  network XML (`crates/network/testdata`).
- The end-to-end suite runs the real `bentod` against a fake libvirtd.
- Placement, slot arithmetic, fence admission, restore triggers, network
  sync, and image sync have unit tests over fakes. A mixed-architecture fleet is
  tested with fake runners of two architectures. The end-to-end suite also runs a
  controller and a runner of the other architecture as real processes.

No test boots a guest, applies the nftables table to a real kernel, converges
routes and proxy ARP on two real machines, checks a host firewall's effect, runs
a real aarch64 guest, or compares CPUs. Only live hardware proves these.
The live acceptance list for more than one machine is: same-machine and
cross-machine unicast for one user; cross-user denial locally and over the
underlay; frontend access to guests on both machines; internet egress without
NAT of Bento-private traffic; a reboot of a runner and of the controller;
underlay interruption and recovery; a failed create at each runner step; a
spoofed guest source and a spoofed underlay source being dropped; and a guest of
each architecture booting from its own image.

## 21. Future work

Each item names the constraint to keep when someone builds it.

### 21.1 Network generations and a convergence worker

Today the controller sends a machine its whole network and records the result
(section 9.8). A worker with a durable generation per user network, a participant
set, retry limits, and alarms would let placement wait for the machines that
matter. Keep these: a proxy ARP answer must never precede its route, and a stale
peer must never read as healthy while it black-holes traffic.

### 21.2 Underlay ownership ACLs and an interface setting

An adapter could update a WireGuard or Tailscale route ACL when slot ownership
changes. The nft rules could name the underlay interface. Keep this: the
underlay must preserve guest source addresses and must reject spoofed ones.

### 21.3 CPU contract and admission

Capture a concrete CPU definition for each `host-passthrough` instance, compare
it on the destination with libvirt's `virConnectCompareHypervisorCPU`, and cache
the verdict keyed on the destination's capability fingerprint. Keep this: a
missing or stale verdict is not eligibility.

### 21.4 Slot evacuation and moving an instance

A workflow that drains a slot, transfers disks, fences the old owner, commits a
higher ownership epoch, converges routes, and restarts the instances. Keep
these: the destination must not define a domain until the old owner is fenced
(stopping the runner service is not a fence); rollback after the fence uses a
higher ownership epoch; the plan names every affected instance and the bytes to
move; a prefix change takes a deployment-wide lock.

### 21.5 Machine lifecycle

Commands to enable, disable, drain, and remove a machine, and `declare-lost`
after a recorded external fence, which preserves rows and reservations until a
later decision. Keep this: Bento never equates unreachable with empty. Abandon
writes an audit tombstone and retires the UUID.

### 21.6 Recovery mode after restoring an older database

The restored controller would read the epochs and generations of every reachable
runner before it sends a change, and then allocate above them. Keep this: no
stale backup is authority to start, remove, or overwrite a newer object.

### 21.7 Staleness and per-machine reconcile

Mark an instance as stale in the API, the CLI, and the dashboard when its
machine is unreachable. Return a generic 503 and a prompt SSH failure that do
not name the machine. Report reconcile through the protocol for every machine.
Keep this: an unreachable machine gives one finding, not a list of missing
domains.

### 21.8 Consistent backup and separable frontends

A quiesce protocol, runner manifests, and a snapshot backend would give a
consistent recovery point. A frontend on another machine needs its own path to
the database. Keep this: the backup report must not claim a consistent recovery
point it did not take.

### 21.9 Serial console

`console` is a stub. It needs the libvirt console stream. The browser version
would reuse the WebSocket and ghostty-web of section 17.6. Build it when a user
asks.

### 21.10 Runner-side operations

A copy of an overlay, which enables `cp` on a runner. Keep this: the controller
never touches the files of another machine.

### 21.11 Smaller items

- **virtio-mem** for a live memory change. It does not combine with balloon
  inflation. Confirm that free page reporting still works with it.
- **Secure boot and a virtual TPM** with OVMF and `swtpm`. No user asked.
- **IPv6** with a public address per instance. It would remove the user-name
  method of section 12.
- **Libvirt events** instead of the poll.
- **A token mint path** (KNOWN-ISSUES 4).
- **Rename `listen.https`**, which speaks plain HTTP.

## 22. Appendices

### 22.1 Open items

- The cooldown of 24 hours is a guess. Pick a number and watch for complaints.
- The disk ceiling counts virtual size, not real size. Ten 10 GiB instances count
  as 100 GiB against the volume, though they may use 4 GiB. It is a worst-case
  bound. Decide whether the dashboard shows both.

### 22.2 What libvirt does not give you

| Capability | Where |
| --- | --- |
| Tenancy | Section 8. Bento owns users and isolation. |
| Capacity accounting | Section 8.1. |
| Placement | Section 8.2. |
| Network isolation | Section 9.7. Bento writes nftables. |
| Address assignment | Section 9.2. Bento is the address manager. |
| Image supply, versioning, caching | Section 7. |
| Copy-on-write creation | Section 6.3. Bento manages qcow2 overlays. |
| Restart after a reboot | Section 14.5. Bento holds the desired state. |
| A typed API | Section 5. Bento writes XML and speaks the protocol. |

Bento gets in return direct control of the memory configuration, per-instance
nested virtualization, direct control of the firewall, a known address before
boot, and a machine model that needs no cluster.

### 22.3 Decisions and alternatives

**Why a wildcard certificate.** A certificate per instance publishes every
instance name to a public log and spends the issuance limit on each create. A
wildcard publishes only the base domain and makes `rename` free.

**Why KSM is accepted.** Section 6.5. The users know each other.

**Why static addressing.** There is no DHCP server, lease file, or wait for the
agent. The proxy and the frontend know the address before boot.

**Why slots, not `/32` routes.** Section 9.1.

**Pin one user to one machine.** It makes routing simple, but it strands capacity
and keeps a user's instances on one machine. Rejected.

**A proxy on every machine.** A TCP proxy per machine avoids guest routes for
frontend traffic. It loses direct same-user unicast across machines and adds a
second hop and a second protocol to HTTP and SSH. Rejected.

**Shared storage.** It would simplify copy and move, but adds an availability
dependency that Bento does not otherwise have. The design allows it without
requiring it.

**Remote libvirt plus remote shell commands.** Remote libvirt covers domains,
not files, routes, firewall state, or feature probes. A typed runner service
gives all of them one security and idempotency model, and keeps libvirt's remote
service off the underlay.

**VXLAN or another layer 2 overlay.** It keeps broadcast, but needs per-user
overlay state, broadcast replication, and duplicate-gateway handling. Routed
prefixes plus proxy ARP give the unicast that Bento needs with less state.

**A route adapter inside `serve`.** `serve` converges the routes and proxy ARP of
its own machine from the same network description that the runners get
(section 3.4). It shares the route code with the runner and adds no second
convergence rule. Rejected for the rest of the fleet: another machine's routes
are that machine's runner's job.

### 22.4 External behavior that Bento relies on

1. libvirt `forward mode="open"` sends guest traffic through the host routing
   stack and adds no firewall rules (<https://libvirt.org/formatnetwork.html>).
2. Linux proxy ARP answers when the kernel would route the address through
   another interface
   (<https://docs.kernel.org/networking/ip-sysctl.html>).
3. nftables `forward` filters routed packets, and `postrouting` runs after the
   route decision (<https://www.netfilter.org/projects/nftables/manpage.html>).
4. Tailscale subnet routers use source NAT by default. Advertised routes need
   approval, and Linux peers must accept routes
   (<https://tailscale.com/docs/features/subnet-routers>).
5. DAMON_RECLAIM works correctly from Linux 6.17.

Revalidate these in the live acceptance environment, especially when the
underlay uses policy routing.
