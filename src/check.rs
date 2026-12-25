//! `bentod check`: what this machine needs, with a fix for each thing that is
//! missing. The services run the same checks when they start.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::config::Config;
use crate::error::{Result, bail};
use crate::node::libvirt::Libvirt;
use crate::node::{machine_id, nested_virtualization};

struct Check {
    name: String,
    /// What is wrong and how to fix it.
    problem: Option<String>,
    fatal: bool,
}

async fn checks(config: &Config) -> Vec<Check> {
    let need = |name: &str, ok: bool, fix: &str| Check {
        name: name.to_owned(),
        problem: (!ok).then(|| fix.to_owned()),
        fatal: true,
    };
    let on_path = |program: &str| {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&paths).any(|directory| directory.join(program).is_file())
    };
    let mut checks = vec![
        need(
            "root",
            rustix::process::geteuid().is_root(),
            "run it as root: it changes the firewall and routes",
        ),
        need(
            "hardware virtualization",
            Path::new("/dev/kvm").exists(),
            "there is no /dev/kvm: turn on virtualization in the firmware",
        ),
        need("machine identity", machine_id().is_ok(), "run systemd-machine-id-setup"),
    ];
    for (program, package) in
        [("qemu-img", "qemu-img or qemu-utils"), ("nft", "nftables"), ("ip", "iproute")]
    {
        checks.push(need(program, on_path(program), &format!("install {package}")));
    }
    let socket = config.libvirt_socket();
    let libvirt = Libvirt::connect(&socket).await;
    checks.push(Check {
        name: "libvirt".into(),
        problem: libvirt.err().map(|error| {
            format!("{error:#}: install libvirt and run systemctl enable --now virtqemud.socket virtnetworkd.socket (or libvirtd)")
        }),
        fatal: true,
    });
    for directory in [&config.image_dir, &config.storage_dir] {
        let made = std::fs::create_dir_all(directory);
        // QEMU does not run as root, and it opens files in here.
        let closed = directory.ancestors().find(|directory| {
            std::fs::metadata(directory).is_ok_and(|found| found.permissions().mode() & 0o001 == 0)
        });
        checks.push(Check {
            name: directory.display().to_string(),
            problem: match (made, closed) {
                (Err(error), _) => Some(format!("cannot create it: {error}")),
                (_, Some(closed)) => {
                    Some(format!("QEMU's user cannot enter it: run chmod o+x {}", closed.display()))
                }
                _ => None,
            },
            fatal: true,
        });
    }
    let swap = std::fs::read_to_string("/proc/swaps").unwrap_or_default().lines().count() > 1;
    checks.push(Check {
        name: "swap".into(),
        problem: (config.overcommit_ratio > 1.0 && !swap)
            .then(|| "overcommit_ratio is above 1.0 and there is no swap: add swap or zram".into()),
        fatal: false,
    });
    let ksm = std::fs::read_to_string("/sys/kernel/mm/ksm/run").unwrap_or_default();
    checks.push(Check {
        name: "memory sharing".into(),
        problem: (ksm.trim() != "1").then(|| {
            "KSM is off, so VMs do not share equal memory: write 1 to /sys/kernel/mm/ksm/run".into()
        }),
        fatal: false,
    });
    checks.push(Check {
        name: "nested virtualization".into(),
        problem: (!nested_virtualization()).then(|| {
            "VMs cannot run VMs: load kvm_intel or kvm_amd with nested=1 if you want that".into()
        }),
        fatal: false,
    });
    checks
}

/// Prints every check. Returns whether this machine can run Bento.
pub async fn report(config: &Config) -> bool {
    let checks = checks(config).await;
    for check in &checks {
        match &check.problem {
            None => println!("ok    {}", check.name),
            Some(problem) => {
                println!(
                    "{}  {}: {problem}",
                    if check.fatal { "FAIL" } else { "note" },
                    check.name
                );
            }
        }
    }
    checks.iter().all(|check| check.problem.is_none() || !check.fatal)
}

pub async fn require(config: &Config) -> Result<()> {
    let checks = checks(config).await;
    let failed = checks.iter().filter(|check| check.fatal);
    let failed: Vec<String> = failed
        .filter_map(|check| Some(format!("{}: {}", check.name, check.problem.as_ref()?)))
        .collect();
    if !failed.is_empty() {
        bail!("this machine is not ready:\n  {}", failed.join("\n  "));
    }
    Ok(())
}
