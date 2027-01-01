//! Brings a machine's network to a [`MachineNetwork`]: libvirt networks,
//! routes, proxy ARP, and the nftables table `inet bento`.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::command_output;
use super::libvirt::Libvirt;
use crate::error::{Context, Result, bail};
use crate::net::{self, MachineNetwork, Prefix};
use crate::types::lock_unpoison;

/// Reapply an unchanged network spec after this long to repair external drift.
const NETWORK_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// Recheck firewalld admission after this long.
const FIREWALLD_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

pub async fn apply(
    socket: &Path,
    network: &MachineNetwork,
    cache: &Mutex<Option<(u64, Instant)>>,
) -> Result<()> {
    let mut hasher = DefaultHasher::new();
    network.hash(&mut hasher);
    let hash = hasher.finish();
    if let Some((applied, at)) = *lock_unpoison(cache)
        && applied == hash
        && at.elapsed() < NETWORK_CACHE_TTL
    {
        return Ok(());
    }

    // Apply nftables first so no bridge or VM can come up unisolated if a later
    // step fails.
    command_output("nft", &["-f", "-"], &network.ruleset()).await?;

    let mut libvirt = Libvirt::connect(socket).await?;
    let mut errors = Vec::new();
    for (index, bridge, subnet) in network.users() {
        let name = net::network_name(index);
        let gateway = net::gateway(subnet);
        let xml = format!(
            "<network><name>{name}</name><forward mode='open'/>\
             <bridge name='{bridge}' stp='off' delay='0'/>\
             <dns enable='no'/>\
             <ip address='{gateway}' netmask='255.255.255.0'/></network>"
        );
        if let Err(error) = ensure_user_network(&mut libvirt, &name, &bridge, &xml).await {
            errors.push(format!("network {name}: {error:#}"));
        }
    }
    if let Err(error) = apply_routes(network).await {
        errors.push(format!("routes: {error:#}"));
    }
    if !network.remote_slots.is_empty() {
        admit_in_firewalld(network.private_range).await;
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }

    *lock_unpoison(cache) = Some((hash, Instant::now()));
    Ok(())
}

async fn ensure_user_network(
    libvirt: &mut Libvirt,
    name: &str,
    bridge: &str,
    xml: &str,
) -> Result<()> {
    libvirt.ensure_network(name, xml).await?;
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
    let wanted: HashSet<(Prefix, Ipv4Addr)> = network.routes().into_iter().collect();
    let mut present = HashSet::new();
    let mut batch = String::new();
    for route in installed {
        let (Ok(to), Some(Ok(via))) =
            (route.dst.parse::<Prefix>(), route.gateway.as_deref().map(str::parse::<Ipv4Addr>))
        else {
            continue;
        };
        if !network.private_range.contains(to.addr) || to.bits < 24 {
            continue;
        }
        if wanted.contains(&(to, via)) {
            present.insert((to, via));
        } else {
            let _ = writeln!(batch, "route del {to} via {via}");
        }
    }
    for (to, via) in wanted.difference(&present) {
        let _ = writeln!(batch, "route replace {to} via {via}");
    }
    if !batch.is_empty() {
        command_output("ip", &["-batch", "-"], &batch).await?;
    }
    Ok(())
}

/// firewalld rejects forwarded traffic it has no rule for, and an accept in
/// Bento's table does not override that. Where firewalld runs, this adds a
/// zone and a policy that admit the private range.
///
/// A reload disturbs the whole firewall, so a failure is tried once.
async fn admit_in_firewalld(range: Prefix) {
    static FAILED: AtomicBool = AtomicBool::new(false);
    /// When each range was last seen admitted.
    static ADMITTED: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
    if FAILED.load(Ordering::Relaxed) {
        return;
    }
    let key = range.to_string();
    let fresh =
        lock_unpoison(&ADMITTED).get(&key).is_some_and(|at| at.elapsed() < FIREWALLD_CACHE_TTL);
    if fresh || command_output("firewall-cmd", &["--state"], "").await.is_err() {
        return;
    }
    match configure_firewalld(range).await {
        Ok(()) => {
            lock_unpoison(&ADMITTED).insert(key, Instant::now());
        }
        Err(error) => {
            FAILED.store(true, Ordering::Relaxed);
            tracing::warn!(
                "firewalld is not configured and can block VMs of other machines: {error:#}"
            );
        }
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
    let _ = command_output("firewall-cmd", &["--permanent", "--new-zone=bento"], "").await;
    let _ =
        command_output("firewall-cmd", &["--permanent", "--new-policy=bento-forward"], "").await;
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
        command_output("firewall-cmd", &["--permanent", target, change], "").await?;
    }
    command_output("firewall-cmd", &["--reload"], "").await?;
    if !admitted().await {
        bail!("the new zone and policy are not in effect after a reload");
    }
    tracing::info!(%range, "firewalld now passes traffic between VMs of different machines");
    Ok(())
}
