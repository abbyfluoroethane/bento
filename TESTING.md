# Testing

| Command | What it runs |
| --- | --- |
| `make test` | Unit tests, beside the code in `mod tests` |
| `make e2e` | The real `bentod` as a fleet of two machines |
| `make check` | Everything: dashboard, lint, unit, and end-to-end |

`make e2e` needs no root, KVM, or libvirt. It runs in its own user and network
namespaces, with real processes, routes, bridges, nftables, SSH, and `qemu-img`
disks. Only libvirt (`tests/e2e/libvirtd.rs`, which speaks its RPC protocol) and the
guests are simulated. `BENTO_E2E_BIN` tests another binary, such as the static one.
It needs `nft`, `ip`, `qemu-img`, `ping`, `ssh`, `bash`, unprivileged user namespaces, and a
`/dev/kvm` that exists.

Not covered: a guest that boots, cloud-init, UEFI, and firewalld. Before a release,
try these on a real machine: create, `ssh`, resize, stop, and delete.

To work on the dashboard, run `make dev-server` (needs `socat`) and
`make dashboard-dev`. That is a simulated fleet, signed in as the user `ada`.
