# Known issues

Remove an entry when its fix lands. A number is never reused.

## 5. A copy stays on the machine of its source

`cp` fails when that machine has no memory or address left, even if another has.
A copy to another machine needs a transfer of the disk between runners.

## 6. A machine cannot be removed, and a slot in use cannot move

`bentod drain` stops new VMs, but nothing moves the VMs a machine has. That needs the
transfer of issue 5 and a workflow that fences the old owner of a slot first.

## 8. Bento cannot tell a good host firewall from a bad one

A `drop` in another nftables table overrides Bento's, and Bento does not read other
tables. VMs of one user then cannot reach each other across machines. See
"Ports" in `DEPLOYING.md`. A fix would send a probe from machine to machine.

## 9. A create reaches the machine ceiling only at the end

The form does not show how much memory is left, so a create that is too large fails
after it was filled in.

## 15. Going back to 0.9 loses renamed VMs on the controller

See "From 0.9 to 0.10" in `DEPLOYING.md`.
