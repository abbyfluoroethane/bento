# Known issues

Problems that are true at the current commit. Each entry says what happens, why,
and what the fix is. Remove an entry when its fix lands. The numbers are cited
from SPEC.md.

## 1. The controller machine reaches remote slots only through a hostname-named runner entry

**What happens.** A guest on another machine is reachable from the proxy and the
SSH frontend only if the controller machine has a route to that machine's slot.
`serve` installs no routes and no proxy ARP. Only `bentod runner` does.

**Cause.** `serve` drives local libvirt in process and writes the local nftables
table. It sends `ApplyNetwork` only to hosts that have an endpoint. The row of
the controller machine has none. The one way to give it one is a `[[runners]]`
entry whose `name` equals the kernel hostname, with `bentod runner` running on
the controller machine. A different name makes a second row for the same machine
and the controller marks it `mismatched`. The hostname is the transient name,
which this project says never to key on.

**Fix.** Apply routes and proxy ARP in `serve` for its own machine, or key the
`[[runners]]` entry for the controller machine on the machine ID. Verify on two
real machines.

**Meanwhile.** Follow SPEC 3.4. The cause is read from the code. It is not tested
on two machines.

## 2. The seed ISO of an instance on a runner is never removed

**What happens.** The seed CD-ROM stays attached to the domain and the file stays
on the runner's disk. The seed holds the owner's public keys.

**Cause.** The first-boot cleanup checks the seed path on the controller's disk
and redefines the domain through the controller's own libvirt. A runner has no
operation for it.

**Fix.** Add a runner operation that detaches and deletes the seed, and call it
from the poll for an instance on a runner (SPEC 21.10).

## 3. A `private` instance under a parent instance domain cannot sign in

**What happens.** With `instance_domain = "example.org"` and
`base_domain = "bento.example.org"`, a visitor to `web.example.org` has no
session cookie. A `private` instance there redirects to the login page again.

**Cause.** The session cookie has `Domain=bento.example.org`. A browser does not
send it to `web.example.org`.

**Fix.** Hand the session to the instance host after login, or set the cookie
for the shared parent domain. Verify in a browser first. This is from the code.

**Meanwhile.** Keep `instance_domain` equal to `base_domain`, or use `public`.

## 4. Nothing mints an API token

**What happens.** The `tokens` table and the Bearer check exist. No command, API
route, or dashboard page creates a token, so the JSON API is reachable only with
a session cookie.

**Cause.** `mint_token` is called only from tests.

**Fix.** A command (`ssh bento token`) or a dashboard button (SPEC 21.11).

## 5. A copy of an instance on another machine is refused

**What happens.** `cp` answers 409 when the source runs on a runner, and when the
copy would be placed on a machine other than the source's.

**Cause.** A copy is a file copy of the overlay on the machine that holds it. The
runner has no copy operation. Copying between machines is a transfer.

**Fix.** A runner operation that copies, grows, and seeds an overlay (SPEC 21.10),
and later a verified transfer (SPEC 21.4).

**Meanwhile.** Create a new instance.

## 6. No command sets machine enablement, placement, or slot state

**What happens.** `hosts.enabled`, `hosts.placement` (`draining`, `removed`), and
the slot states `draining` and `moving` are read by placement and the network
description. Nothing writes them outside tests. An operator cannot drain or
remove a machine except by editing the database.

**Fix.** The machine lifecycle of SPEC 21.5 and the slot workflow of SPEC 21.4.

## 7. `console` is a stub

**What happens.** `ssh bento console NAME` prints that the serial console is not
wired. The help text still lists it.

**Fix.** Wire the libvirt console stream (SPEC 21.9), or remove the command.

## 8. Bento cannot tell a good host firewall from a bad one

**What happens.** `bentod runner` logs that another nftables table filters the
forward hook, on any machine that routes to another machine, whether or not
anything is wrong.

**Cause.** A `drop` or `reject` in any base chain is final, and Bento does not
read other tables' rules (SPEC 9.6).

**Fix.** A probe: the controller asks one machine to send a packet from a guest
address to a guest address on another and report whether it arrived. It needs a
protocol operation.

**Meanwhile.** Follow "the host firewall" in `DEPLOYING.md` on every machine.

## 9. A create reaches the machine ceiling only at the end

**What happens.** A create returns 409 with the limit only after the user filled in
the form.

**Cause.** The ceiling of SPEC 8.1 works as designed. The form does not show what
is left.

**Fix.** Show the headroom of each machine in the create form and bound the
inputs by it.

## 10. The startup check does not look for `nft` or `ip`

**What happens.** A machine without `nft` starts and fails when it first applies a
ruleset. A machine without `ip` fails when it first installs a route.

**Fix.** Add both to the host checks (SPEC 4.2).

## 11. `bentod sync-images` cannot run while `serve` holds the lease

**What happens.** `sync-images` fails with "controller lease is held" while `serve`
runs. It also raises the epoch, so a `serve` that starts afterwards must wait
for its lease to expire.

**Cause.** The command takes the controller lease to speak to the runners
(SPEC 15.4).

**Fix.** Ask `serve` to refetch, or read the lease as `sshd` does.

**Meanwhile.** The poll of `serve` already syncs every runner every 30 seconds.
Use `sync-images` only to force a refetch of an unpinned source, with `serve`
stopped.
