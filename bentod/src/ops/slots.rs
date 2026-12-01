//! `slots`: show, plan, subdivide, and hand out runner slots (SPEC 9.1).
//!
//! Subdividing moves nothing: each slot splits into children that stay with
//! the old owner. Giving a slot to another machine is the separate step, and
//! is refused while the slot holds an instance, because moving a slot in use
//! is the fenced workflow of SPEC 21.4.

use std::ffi::OsString;

use anyhow::Result;
use bento_types::SlotNumber;

use crate::setup::App;

/// What the operator asked of `bentod slots`.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Show,
    Plan(Option<String>),
    SetPrefix(u8),
    Give { slot: SlotNumber, machine: String },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum UsageError {
    #[error("usage: bentod slots set-prefix <24|25|26|27>")]
    SetPrefix,
    #[error("usage: bentod slots give <slot> <machine>")]
    Give,
    #[error("{0:?} is not a slot prefix")]
    BadPrefix(String),
    #[error("{0:?} is not a slot number")]
    BadSlot(String),
    #[error("unknown slots command {0:?}; try show, plan, set-prefix, or give")]
    Unknown(String),
}

impl Command {
    fn parse(args: &[String]) -> Result<Self, UsageError> {
        let Some((verb, rest)) = args.split_first() else {
            return Ok(Command::Show);
        };
        match (verb.as_str(), rest) {
            ("show", []) => Ok(Command::Show),
            ("plan", rest) => Ok(Command::Plan(rest.first().cloned())),
            ("set-prefix", [prefix]) => prefix
                .parse()
                .map(Command::SetPrefix)
                .map_err(|_| UsageError::BadPrefix(prefix.clone())),
            ("set-prefix", _) => Err(UsageError::SetPrefix),
            ("give", [slot, machine]) => Ok(Command::Give {
                slot: slot
                    .parse()
                    .map_err(|_| UsageError::BadSlot(slot.clone()))?,
                machine: machine.clone(),
            }),
            ("give", _) => Err(UsageError::Give),
            (other, _) => Err(UsageError::Unknown(other.to_owned())),
        }
    }
}

/// What a new runner prefix does to the slot division (SPEC 9.1).
#[derive(Debug, PartialEq, Eq)]
enum PrefixChange {
    Unchanged,
    /// A longer prefix: more, smaller slots.
    Subdivide,
    /// A shorter prefix: fewer, larger slots.
    Merge,
}

impl PrefixChange {
    fn between(before: u8, after: u8) -> Self {
        match after.cmp(&before) {
            std::cmp::Ordering::Equal => PrefixChange::Unchanged,
            std::cmp::Ordering::Greater => PrefixChange::Subdivide,
            std::cmp::Ordering::Less => PrefixChange::Merge,
        }
    }
}

pub(crate) async fn run_slots(config: &std::path::Path, args: &[OsString]) -> Result<()> {
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let command = Command::parse(&args)?;
    let app = App::new(config).await?;
    let result = match command {
        Command::Show => show_slots(&app).await,
        Command::Plan(machine) => show_plan(&app, machine.as_deref()).await,
        Command::SetPrefix(prefix) => set_prefix(&app, prefix).await,
        Command::Give { slot, machine } => give_slot(&app, slot, &machine).await,
    };
    app.close().await;
    result
}

async fn show_slots(app: &App) -> Result<()> {
    let deployment = app.store.deployment().await?;
    let hosts = app.store.hosts().await?;
    let instances = app.store.instances().await?;
    println!(
        "runner prefix /{} ({} slot(s) per user /24)",
        deployment.runner_prefix,
        deployment.slot_count()
    );
    println!("{:<6}  {:<10}  {:<20}  INSTANCES", "SLOT", "STATE", "OWNER");
    for slot in app.store.slots().await? {
        let owner = hosts
            .iter()
            .find(|host| host.id == slot.owner_host_id)
            .map_or("(unknown)".to_owned(), |host| host.name.clone());
        let count = instances
            .iter()
            .filter(|instance| instance.slot == Some(slot.number))
            .count();
        println!(
            "{:<6}  {:<10}  {:<20}  {count}",
            slot.number,
            slot.state.name(),
            owner
        );
    }
    let unplaced = instances.iter().filter(|i| i.slot.is_none()).count();
    if unplaced > 0 {
        println!("\n{unplaced} instance(s) hold no slot; run `bentod reconcile`.");
    }
    Ok(())
}

/// Prints the network one machine should have, without applying it: what the
/// controller would send it on its next poll (SPEC 9.8).
async fn show_plan(app: &App, machine: Option<&str>) -> Result<()> {
    let hosts = app.store.hosts().await?;
    let controller = bento_hostinfo::read_machine_id()?;
    let here = hosts
        .iter()
        .find(|host| host.machine_id.as_deref() == Some(controller.as_str()))
        .ok_or_else(|| anyhow::anyhow!("this machine has no host row; run serve once"))?;
    let target = match machine {
        Some(name) => hosts
            .iter()
            .find(|host| host.name == name)
            .ok_or_else(|| anyhow::anyhow!("no machine named {name:?}"))?,
        None => here,
    };

    let high_ports = bento_network::PortRange {
        from: app.cfg.listen.proxy_port_min,
        to: app.cfg.listen.proxy_port_max,
    };
    let network =
        crate::netstate::machine_network(&app.store, app.plan, high_ports, target.id, here.id)
            .await?;
    match network.check() {
        Ok(()) => {}
        Err(error) => println!("this plan would be refused: {error}\n"),
    }

    println!("machine {} (host {})", target.name, target.id);
    println!(
        "underlay {}",
        target.underlay.as_deref().unwrap_or("(none)")
    );
    println!("\nroutes:");
    let routes = network.routes()?;
    if routes.is_empty() {
        println!("  (none; this machine owns every slot that has an owner)");
    }
    for route in &routes {
        println!(
            "  ip route replace {}/{} via {}",
            route.destination.addr, route.destination.bits, route.next_hop
        );
    }
    println!("\nproxy ARP and forwarding:");
    for bridge in network.proxy_arp_bridges() {
        println!("  net.ipv4.conf.{bridge}.proxy_arp = 1");
    }
    println!("\nnftables:");
    for line in network.ruleset().render()?.lines() {
        println!("  {line}");
    }
    Ok(())
}

async fn set_prefix(app: &App, prefix: u8) -> Result<()> {
    let before = app.store.deployment().await?;
    match PrefixChange::between(before.runner_prefix, prefix) {
        PrefixChange::Unchanged => {
            println!("the runner prefix is already /{prefix}");
            return Ok(());
        }
        // Merging needs one child evacuated first so both share an owner;
        // that workflow does not exist yet (SPEC 9.1, 21.4).
        PrefixChange::Merge => anyhow::bail!(
            "narrowing /{} to /{prefix} merges slots, which is not implemented (SPEC 9.1)",
            before.runner_prefix
        ),
        PrefixChange::Subdivide => {}
    }
    let after = app.store.set_runner_prefix(prefix).await?;
    let slots = app.store.slots().await?;
    println!(
        "runner prefix /{} -> /{}; {} slot(s) per user /24",
        before.runner_prefix,
        after.runner_prefix,
        after.slot_count()
    );
    // Each old slot splits into children that keep the old owner, and every
    // guest keeps its address and its /24 configuration (SPEC 9.1).
    println!(
        "{} slot(s) owned; each new slot kept the owner of the slot it split from. \
         Move one with `bentod slots give`.",
        slots.len()
    );
    println!("no instance moved and no address changed.");
    Ok(())
}

async fn give_slot(app: &App, slot: SlotNumber, machine: &str) -> Result<()> {
    let host = app
        .store
        .hosts()
        .await?
        .into_iter()
        .find(|host| host.name == machine)
        .ok_or_else(|| anyhow::anyhow!("no machine named {machine:?}"))?;
    if host.underlay.is_none() {
        // Without an address no machine can route to the slot (SPEC 9.5).
        anyhow::bail!(
            "machine {machine:?} has no underlay address; add one to its \
             [[runners]] entry before giving it a slot"
        );
    }
    let claimed = app.store.claim_slot(slot, host.id).await?;
    println!(
        "slot {} -> {} (ownership epoch {})",
        claimed.number, host.name, claimed.ownership_epoch
    );
    println!("the controller installs the routes on its next poll.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Result<Command, UsageError> {
        Command::parse(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn commands_parse_or_say_the_usage() {
        assert_eq!(parse(&[]), Ok(Command::Show));
        assert_eq!(parse(&["show"]), Ok(Command::Show));
        assert_eq!(parse(&["plan"]), Ok(Command::Plan(None)));
        assert_eq!(
            parse(&["plan", "a.example.org"]),
            Ok(Command::Plan(Some("a.example.org".into())))
        );
        assert_eq!(parse(&["set-prefix", "26"]), Ok(Command::SetPrefix(26)));
        assert_eq!(parse(&["set-prefix"]), Err(UsageError::SetPrefix));
        assert_eq!(
            parse(&["set-prefix", "x"]),
            Err(UsageError::BadPrefix("x".into()))
        );
        assert_eq!(
            parse(&["give", "3", "a.example.org"]),
            Ok(Command::Give {
                slot: SlotNumber(3),
                machine: "a.example.org".into()
            })
        );
        assert_eq!(parse(&["give", "3"]), Err(UsageError::Give));
        assert_eq!(
            parse(&["give", "x", "m"]),
            Err(UsageError::BadSlot("x".into()))
        );
        assert_eq!(parse(&["frob"]), Err(UsageError::Unknown("frob".into())));
    }

    #[test]
    fn a_prefix_change_subdivides_merges_or_stays() {
        assert_eq!(PrefixChange::between(25, 25), PrefixChange::Unchanged);
        assert_eq!(PrefixChange::between(25, 26), PrefixChange::Subdivide);
        assert_eq!(PrefixChange::between(26, 25), PrefixChange::Merge);
    }
}
