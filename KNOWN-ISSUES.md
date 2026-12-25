# Known issues

Problems that are true at the current commit. Each entry says what happens, why,
and what the fix is. Remove an entry when its fix lands. A number is
never reused, so an old reference stays clear.

## 4. Nothing mints an API token

**What happens.** The `tokens` table and the Bearer check exist. No command, API
route, or dashboard page creates a token, so the JSON API is reachable only with
a session cookie.

**Cause.** `mint_token` is called only from tests.

**Fix.** A command (`ssh bento token`) or a dashboard button.

## 6. No command sets machine enablement, placement, or slot state

**What happens.** `hosts.enabled`, `hosts.placement` (`draining`, `removed`), and
the slot states `draining` and `moving` are read by placement and the network
description. Nothing writes them outside tests. An operator cannot drain or
remove a machine except by editing the database.

**Fix.** Commands to enable, disable, drain, and remove a machine, and a workflow
that moves a slot: it fences the old owner before the new one defines a domain,
and stopping the runner service is not a fence.

## 7. `console` is a stub

**What happens.** `ssh bento console NAME` fails with `the serial console is not
available; connect with ssh instead`. The help text still lists it.

**Fix.** Wire the libvirt console stream, or remove the command.

## 8. Bento cannot tell a good host firewall from a bad one

**What happens.** `bentod runner` logs that another nftables table filters the
forward hook, on any machine that routes to another machine, whether or not
anything is wrong.

**Cause.** A `drop` or `reject` in any base chain is final, and Bento does not
read other tables' rules.

**Fix.** A probe: the controller asks one machine to send a packet from a guest
address to a guest address on another and report whether it arrived. It needs a
protocol operation.

**Meanwhile.** Follow "the host firewall" in `DEPLOYING.md` on every machine.

## 9. A create reaches the machine ceiling only at the end

**What happens.** A create returns 409 with the limit only after the user filled in
the form.

**Cause.** The ceiling works as designed. The form does not show what
is left.

**Fix.** Show the headroom of each machine in the create form and bound the
inputs by it.

## 10. The startup check does not look for `nft` or `ip`

**What happens.** `serve` and `runner` check `/dev/kvm`, the libvirt socket,
`qemu-img`, `xorriso`, and the two directories. They do not look for
`nft` or `ip`, and they do not try a ruleset. A machine without `nft` starts and
fails when it first applies a ruleset. A machine without `ip` fails when it first
installs a route.

**Meanwhile.** `bentod check` looks for `nft` and loads a test table with
`nft -c`. Nothing checks for `ip`. Run `bentod check` as root before the first
start.

**Fix.** Add `nft`, `nft -c`, and `ip` to the startup checks. `ip` is fatal only
when another machine owns a slot. Add `ip` to `bentod check`.

## 12. Fixed: the controller machine joins a multi-machine deployment by hand

**What happens.** A deployment with one machine needs no `[[runners]]` entry and
no `bentod runner`. When a second machine joins, a create is refused with
`<hostname>: never answered the controller`, and the other machines have no route
to the guests of the controller machine. Nothing says why.

**Cause.** The poll calls only a machine that has an endpoint, and `serve` does
not observe its own machine in process. Placement weighs only machines that the
poll observed. The other machines get the next hop to the controller
machine from its `underlay`, which only a `[[runners]]` entry sets.

**Fixed.** The operator lists the controller machine in `[[runners]]`, with any
`name` and its `underlay`, and runs `bentod runner` there. When the entry's runner
first reports the controller's machine ID, the controller adopts the entry into its
own host row and the entry's row goes. The entry itself is still manual.
`[runner] listen` must not equal the proxy's main address.
Config validation checks neither. A better fix is for `serve` to write the
observation of its own machine, and to take the controller's underlay from a
config key that needs no runner.

## 13. A runner and the controller proxy share one default port

**What happens.** `[runner] listen` and `listen.https` both default to
`127.0.0.1:10443`. On the controller machine in a multi-machine deployment, the
runner or the proxy fails to bind, whichever starts second.

**Cause.** Config validation compares only `listen.http`, `listen.https`, and
`listen.ssh`.

**Fix.** Include `runner.listen` in the overlap check of the controller
role, or give the runner another default port.

## 14. A start over SSH can tear a copy on the controller's machine

**What happens.** A copy of an instance on the controller's own machine can read
its disk while the instance starts, when someone connects to the source over SSH
during the copy. The clone can then have a damaged file system. A copy on a
runner does not have this problem: the runner locks the source.

**Cause.** The lock on the source is in the memory of one process. `bentod sshd`
is another process with its own lifecycle manager, and it starts a stopped
instance on connect.

**Fix.** A lock that both processes take, such as a file lock beside the overlay.

**Meanwhile.** Do not connect to an instance while it is copied.
