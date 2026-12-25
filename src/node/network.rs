//! Brings a machine's network to a [`MachineNetwork`]: libvirt networks,
//! routes, proxy ARP, and the nftables table `inet bento`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;

use super::libvirt::Libvirt;
use super::{command, command_output};
use crate::error::{Context, Result, bail};
use crate::net::{self, MachineNetwork, Prefix};

pub async fn apply(socket: &Path, network: &MachineNetwork) -> Result<()> {
    let mut libvirt = Libvirt::connect(socket).await?;
    for (index, bridge, subnet) in network.users() {
        let name = net::network_name(index);
        let gateway = net::gateway(subnet);
        let xml = format!(
            "<network><name>{name}</name><forward mode='open'/>\
             <bridge name='{bridge}' stp='off' delay='0'/>\
             <ip address='{gateway}' netmask='255.255.255.0'/></network>"
        );
        libvirt.ensure_network(&name, &xml).await.with_context(|| format!("network {name}"))?;
        // Answer ARP for the addresses of this /24 that other machines hold,
        // and at once: by default the kernel waits up to 0.8 seconds.
        for (setting, value) in [
            (format!("conf/{bridge}/forwarding"), "1"),
            (format!("conf/{bridge}/proxy_arp"), "1"),
            (format!("neigh/{bridge}/proxy_delay"), "0"),
        ] {
            let path = format!("/proc/sys/net/ipv4/{setting}");
            std::fs::write(&path, value).with_context(|| path)?;
        }
    }
    apply_routes(network).await?;
    apply_ruleset(&network.ruleset()).await?;
    if !network.remote_slots.is_empty() {
        admit_in_firewalld(network.private_range).await;
    }
    Ok(())
}

#[derive(Deserialize)]
struct InstalledRoute {
    dst: String,
    gateway: Option<String>,
}

/// Bento owns every route with a next hop into the private range.
async fn apply_routes(network: &MachineNetwork) -> Result<()> {
    let listed = command_output("ip", &["-j", "-4", "route", "show"], "").await?;
    let installed: Vec<InstalledRoute> =
        serde_json::from_str(&listed).context("read the routes")?;
    let wanted: Vec<(String, String)> =
        network.routes().iter().map(|(to, via)| (to.to_string(), via.to_string())).collect();
    let mut present = Vec::new();
    for route in installed {
        let (Ok(to), Some(via)) = (route.dst.parse::<Prefix>(), route.gateway) else { continue };
        if !network.private_range.contains(to.addr) || to.bits < 24 {
            continue;
        }
        if wanted.contains(&(route.dst.clone(), via.clone())) {
            present.push((route.dst, via));
        } else {
            command("ip", &["route", "del", &route.dst, "via", &via]).await?;
        }
    }
    for (to, via) in wanted.iter().filter(|route| !present.contains(route)) {
        command("ip", &["route", "replace", to, "via", via]).await?;
    }
    Ok(())
}

pub async fn apply_ruleset(ruleset: &str) -> Result<()> {
    command_output("nft", &["-f", "-"], ruleset).await.map(drop)
}

/// firewalld rejects forwarded traffic it has no rule for, and an accept in
/// Bento's table does not override that. Where firewalld runs, this adds a
/// zone and a policy that admit the private range.
///
/// A reload disturbs the whole firewall, so a failure is tried once.
async fn admit_in_firewalld(range: Prefix) {
    static FAILED: AtomicBool = AtomicBool::new(false);
    if FAILED.load(Ordering::Relaxed) || command("firewall-cmd", &["--state"]).await.is_err() {
        return;
    }
    if let Err(error) = configure_firewalld(range).await {
        FAILED.store(true, Ordering::Relaxed);
        tracing::warn!(
            "firewalld is not configured and can block VMs of other machines: {error:#}"
        );
    }
}

async fn configure_firewalld(range: Prefix) -> Result<()> {
    let rules = ["source", "destination"]
        .map(|side| format!("rule family=\"ipv4\" {side} address=\"{range}\" accept"));
    let admitted = async || {
        let zone = command_output("firewall-cmd", &["--zone=bento", "--list-all"], "").await;
        let policy =
            command_output("firewall-cmd", &["--policy=bento-forward", "--list-all"], "").await;
        zone.is_ok_and(|zone| zone.contains(&range.to_string()))
            && policy.is_ok_and(|policy| rules.iter().all(|rule| policy.contains(rule)))
    };
    if admitted().await {
        return Ok(());
    }
    // Both already exist after a change of range.
    let _ = command("firewall-cmd", &["--permanent", "--new-zone=bento"]).await;
    let _ = command("firewall-cmd", &["--permanent", "--new-policy=bento-forward"]).await;
    let (zone, policy) = ("--zone=bento", "--policy=bento-forward");
    let mut changes = vec![
        (zone, "--set-target=default".to_owned()),
        (zone, format!("--add-source={range}")),
        (zone, "--add-service=http".to_owned()),
        (zone, "--add-service=https".to_owned()),
        (policy, "--add-ingress-zone=ANY".to_owned()),
        (policy, "--add-egress-zone=ANY".to_owned()),
        (policy, "--set-priority=-100".to_owned()),
    ];
    changes.extend(rules.iter().map(|rule| (policy, format!("--add-rich-rule={rule}"))));
    for (target, change) in &changes {
        command("firewall-cmd", &["--permanent", target, change]).await?;
    }
    command("firewall-cmd", &["--reload"]).await?;
    if !admitted().await {
        bail!("the new zone and policy are not in effect after a reload");
    }
    tracing::info!(%range, "firewalld now passes traffic between VMs of different machines");
    Ok(())
}
