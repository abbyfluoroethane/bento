# Deploying Bento

Bento is one static binary, `bentod`. One machine is the **controller**: it runs
`serve` (database, API, and dashboard), `proxy` (websites of VMs), and `sshd`
(the SSH frontend), and it can hold VMs. Every other machine is a **runner** and
runs only `bentod runner`. A fleet has one controller.

## 1. A machine

Each machine needs KVM, libvirt, `qemu-img`, `nft`, `ip`, and the UEFI firmware
for its architecture.

| | Fedora | Debian |
| --- | --- | --- |
| packages | `libvirt-daemon-kvm qemu-kvm qemu-img nftables iproute` | `libvirt-daemon-system qemu-system qemu-utils nftables iproute2` |
| firmware | `edk2-ovmf` or `edk2-aarch64` | `ovmf` or `qemu-efi-aarch64` |

On x86_64, libvirt chooses the Secure Boot firmware, so an image with an unsigned
boot loader does not boot. `bentod check` does not look for the firmware.

Install Bento from a release archive, or from source (`make static` writes
`dist/bentod-<arch>`; it needs Node 22.18 or later and `musl-gcc`):

```
tar -xzf bento-x86_64-linux.tar.gz
sudo bento-x86_64-linux/install.sh bento-x86_64-linux/bentod controller   # or: runner
sudo install -Dm 0600 bento-x86_64-linux/bento.example.toml /etc/bento/bento.toml
sudoedit /etc/bento/bento.toml
sudo bentod check
sudo systemctl daemon-reload
sudo systemctl enable --now bentod-serve bentod-proxy bentod-sshd         # a runner: bentod-runner
```

`bentod check` names everything that is missing and how to fix it. The services
make the same checks when they start. `serve` downloads the images by itself, and
a VM can be created when `bentod images` shows a holder.

**Memory.** With `overcommit_ratio` above 1.0, add swap or zram and turn on KSM
(`echo 1 > /sys/kernel/mm/ksm/run`, or the `ksm` service of your distribution).

## 2. Ports

| What | Default | Who may reach it |
| --- | --- | --- |
| `listen.http`: control plane | `127.0.0.1:10080` | nobody else |
| `listen.https`: proxy, plain HTTP | `127.0.0.1:10443` | the TLS terminator |
| `proxy_port_min` to `max`: port N of a VM | `3000-9999` | the TLS terminator |
| `listen.ssh` | `:22` | users |
| `runner.listen` | `127.0.0.1:10443` | the controller |

- If the machine's own sshd has port 22, move one of the two.
- Before a registered key signs in, `sshd` serves 16 connections from one address
  (an IPv6 /64) and 512 in all, each for 30 seconds, or 3.5 minutes while a link
  waits. A forwarder or NAT in front makes everyone one address.
- SSH key exchange is `curve25519-sha256` or `mlkem768x25519-sha256`, from users
  and to VMs. Diffie-Hellman is not offered, so a client in FIPS mode cannot
  connect.
- The proxy logs each high port that another program holds, and serves the rest.

> **The runner port has no authentication.** Whoever reaches it controls the
> machine. Put the fleet on a protected LAN or a VPN such as WireGuard, bind
> `runner.listen` to that address, and open the port only to the controller:
>
> ```
> firewall-cmd --permanent --zone=<zone> --add-rich-rule='rule family="ipv4" source address="<controller>" port port="10443" protocol="tcp" accept'
> firewall-cmd --reload
> ```

Bento's own nftables table, `inet bento`, keeps VMs away from the runner port,
from the machines, and from the VMs of other people.

**VMs reach the internet, not your networks.** A VM cannot open a connection to a
private or special-use IPv4 address: your LAN, Tailscale (`100.64.0.0/10`),
link-local addresses such as cloud metadata, and the like. Name the networks it
may reach in `vm_private_access`, on the controller. A resolver from `dns` with a
private address needs no entry: VMs reach its port 53 and nothing else there.

The machines stay closed whatever these keys say, so a resolver on one of them
does not answer VMs. Bento knows a machine by the addresses in its `[[runners]]`
entry (`underlay`, and `endpoint` when that is an IPv4 address). Its other
addresses are ordinary ones, which `vm_private_access` can open.

**The host firewall must forward VM traffic between machines.** A `drop` or
`reject` in any nftables table is final, whatever Bento's table accepts. With
firewalld, Bento adds the zone `bento` and the policy `bento-forward` itself and
reloads firewalld once, which drops runtime rules you did not save. With any other
firewall (Docker's too), accept forwarded traffic from and to `private_range`.

## 3. DNS and TLS

Point both names at the controller:

```
bento.example.org      A   <address>
*.bento.example.org    A   <address>
```

Use an A record for the base domain. A CNAME there hides `_acme-challenge`, and
the DNS challenge for the wildcard certificate fails.

Bento speaks plain HTTP, and a TLS terminator goes in front. With Caddy:

```caddy
*.bento.example.org, bento.example.org {
	tls {
		dns cloudflare {env.CF_API_TOKEN}
		resolvers 1.1.1.1 9.9.9.9
	}
	reverse_proxy 127.0.0.1:10443
}
```

- `resolvers` matters. The wildcard record also answers for `_acme-challenge`, so
  a local resolver can hide the TXT record until the challenge times out.
- A wildcard certificate covers one label: `*.example.org` does not cover
  `*.bento.example.org`.
- Run the terminator on the controller. The proxy believes `X-Forwarded-Proto` and
  `X-Forwarded-For` only from a loopback address.
- Pass `Host` and `Origin` unchanged. The dashboard accepts changes only from
  `https://<base_domain>`.
- The high ports are reachable from outside only if the terminator publishes them,
  one site block for each port.

**A second domain for VMs.** Give the alias its own certificate and rewrite `Host`
to the Bento name. Without the rewrite the answer is the same 404 as for a VM that
does not exist. The website sees only the Bento name.

```caddy
*.example.net {
	tls {
		dns cloudflare {env.ALIAS_CF_API_TOKEN}
	}
	map {host} {vm} {
		wiki.example.net           outline.bento.example.org
		~^([^.]+)\.example\.net$   "${1}.bento.example.org"
	}
	reverse_proxy 127.0.0.1:10443 {
		header_up Host {vm}
	}
}
```

## 4. Accounts

Register Bento at your OIDC provider with the redirect URL
`https://<base_domain>/callback`, and fill in `[oidc]`. A first login creates
the account, so the provider decides who gets one; `allow_signup = false` stops new
accounts. An unknown SSH key gets a short-lived link to sign in with, and nothing
else. Names in `operators` see the users, the configuration, and the database
download.

`[mcp] enabled = true` lets users connect an AI app at `https://<base_domain>/mcp`.
The app acts as the user who approves it.

## 5. More machines

1. Install the new machine with the role `runner`. Its `bento.toml` needs
   `base_domain`, the same `private_range` as the controller, and `runner.listen`
   with its own LAN or VPN address. Start `bentod-runner`.
2. On the controller, list every machine, **the controller too**. Its entry has the
   address of its own `runner.listen`. It needs no `bentod-runner`; the entry tells
   the others where its VMs are.

   ```toml
   [runner]
   listen = "10.0.0.188:10443"

   [[runners]]
   name = "controller"
   endpoint = "http://10.0.0.188:10443"

   [[runners]]
   name = "two"
   endpoint = "http://10.0.0.97:10443"
   ```

3. `systemctl restart bentod-serve`, and give the machine addresses. A slot is the
   same part of every user's /24:

   ```
   bentod slots set-prefix 25     # two halves; every VM keeps its address
   bentod slots give 1 two
   bentod slots plan two          # the routes and firewall it will get
   bentod status
   ```

`new` picks a machine that has the image, the memory, and a free address.
Machines may differ in architecture: give each image one source for each `arch`.

`bentod drain two` stops new VMs there, for maintenance. The VMs it has stay, and
start again by themselves after a reboot. Nothing moves a VM to another machine.

## 6. Backups

```
bentod dump-db /backup/bento.db      # while everything runs; never copy the file
```

Back up `storage_dir` and `image_dir` together: each disk is an overlay on an
image. Also keep `key_dir`, because its key is the one every VM trusts. To restore, stop the units, run
`bentod restore-db <file>`, and start them. It keeps the database it replaces.

## 7. Upgrades

```
make static && make deploy HOSTS="controller two"     # over SSH, with sudo there
```

This copies `dist/bentod-<arch>` to each host and runs `install.sh`, which keeps the
old binary and a database copy in `/var/lib/bento/rollback/`. It restarts nothing.
**When `bentod --version` shows another runner protocol, install every machine
first, and then restart them together.** VMs run on throughout.

### From 0.9 to 0.10

0.10 uses the same database, disks, keys, and configuration, and it takes over
running VMs. Upgrade all machines together (protocol 3 or 4 to 6).

- **VMs no longer reach private networks** (section 2). If yours used the LAN,
  list it in `vm_private_access`. Connections that are open at the upgrade stay
  open. 0.9 refuses a config file with a key it does not know, so remove this one
  before going back.
- On the controller, `systemctl disable --now bentod-runner`: `serve` does that work
  now. Keep its `[[runners]]` entry, and check that the endpoint is exactly its
  `runner.listen` address.
- A database older than schema 14 must be started once with 0.9 first.
- `bento-monitor` is gone. Use `bentod status`, `bentod check`, and `systemctl`.
- `bentod reconcile` is now `bentod status`. `bentod fetch-images` is an alias of
  `sync-images` and needs `serve` to run.
- `listen.tls`, `[acme]`, `[bootc]`, and `runner.max_clock_skew` load and do nothing.

**Going back to 0.9** is a swap of the binaries (and `systemctl enable --now
bentod-runner` on the controller), with one trap. 0.9 finds VMs on the controller by
their libvirt name, and 0.10 does not change that name in a rename. So 0.9 cannot
manage a VM on the controller that was renamed under 0.10, or one that
`virsh list --title` shows as `bento-<uuid>`. **Do not delete such a VM with 0.9: it
removes the disk while the VM still runs.** Rename nothing until you are sure you
will stay.
