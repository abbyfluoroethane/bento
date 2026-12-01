# Known issues

Problems that are true at the current commit. Each entry says what happens, why,
and what the fix is. Remove an entry when its fix lands. The numbers are cited
from SPEC.md.

## 1. Fixed: the controller machine needed a hostname-named runner entry

`serve` now converges the routes and proxy ARP of its own machine; no `[[runners]]` entry is needed (SPEC 3.4).

## 2. Fixed: the seed ISO of an instance on a runner was never removed

The controller poll settles the first boot from the runner inventory and sends `RemoveSeed` (SPEC 14.7).

## 3. Fixed: a `private` instance under a parent instance domain could not sign in

The session cookie now has `Domain` set to the suffix that the base domain and
the instance domain share (SPEC 13.3).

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

## 11. Fixed: `bentod sync-images` could not run while `serve` held the lease

It now speaks under the lease that `serve` holds, as `sshd` does (SPEC 15.4).

