//! The operator's commands.

use std::path::{Path, PathBuf};

use reqwest::Method;
use serde_json::Value;

use crate::config::Config;
use crate::error::{Context, Result, bail};
use crate::ssh::cli::{self, Client, table};
use crate::ssh::keys;
use crate::store::Store;
use crate::types::{Time, UserId};

fn client(config: &Config) -> Result<Client> {
    let frontend = keys::load_or_create(&config.key_dir, keys::FRONTEND_KEY)?;
    Ok(Client::new(config, keys::internal_key(&frontend)?))
}

/// `status`: every machine, asked now.
pub async fn status(config: &Config) -> Result<()> {
    let machines: Vec<Value> = client(config)?.get(UserId(0), "/api/internal/status").await?;
    let text = |value: &Value| value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let list = |value: &Value| {
        value
            .as_array()
            .map(|items| items.iter().map(text).collect::<Vec<_>>().join(","))
            .unwrap_or_default()
    };
    let rows = machines.iter().map(|machine| {
        let error = machine["error"].as_str();
        let state = match (error, machine["active"].as_bool()) {
            (Some(error), _) => error.to_owned(),
            (None, Some(false)) => "ready, draining".to_owned(),
            (None, _) => "ready".to_owned(),
        };
        [
            text(&machine["name"]),
            machine["arch"].as_str().unwrap_or("-").to_owned(),
            list(&machine["slots"]),
            text(&machine["vms"]),
            format!("{} of {} MiB", machine["memory_provisioned_mib"], machine["memory_mib"]),
            state,
        ]
    });
    print!("{}", table(["MACHINE", "ARCH", "SLOTS", "VMS", "MEMORY PROMISED", "STATE"], rows));
    for machine in &machines {
        let name = text(&machine["name"]);
        for vm in machine["missing"].as_array().into_iter().flatten() {
            println!("{name}: {} has no libvirt domain", text(vm));
        }
        for id in machine["unknown"].as_array().into_iter().flatten() {
            println!("{name}: the libvirt domain {} is not Bento's", text(id));
        }
    }
    Ok(())
}

/// `drain` and `undrain`.
pub fn set_active(config: &Config, machine: &str, active: bool) -> Result<()> {
    Store::open(&config.db_path)?.set_active(machine, active)?;
    println!(
        "{machine} {}",
        if active { "takes new VMs again" } else { "takes no new VMs; the ones it has stay" }
    );
    Ok(())
}

pub fn images(config: &Config) -> Result<()> {
    print!("{}", cli::image_table(&Store::open(&config.db_path)?.image_status()?));
    Ok(())
}

/// `sync-images`: downloads every image again, on every machine.
pub async fn sync_images(config: &Config) -> Result<()> {
    println!("downloading; this can take a while");
    let answer = client(config)?
        .call(UserId(0), Method::POST, "/api/internal/sync-images", Value::Null)
        .await?;
    images(config)?;
    let failed: Vec<&str> =
        answer["failed"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if failed.is_empty() { Ok(()) } else { bail!("{}", failed.join("\n")) }
}

pub fn slots(config: &Config, args: &[&str]) -> Result<()> {
    let store = Store::open(&config.db_path)?;
    match args {
        [] => {}
        ["set-prefix", prefix] => {
            store.split_slots(prefix.parse().context("the prefix is 24 to 27")?)?
        }
        ["give", slot, machine] => {
            store.give_slot(slot.parse().context("the slot is a number")?, machine)?
        }
        ["plan", machine] => return plan(config, &store, machine),
        _ => bail!(
            "usage: bentod slots [set-prefix <25|26|27> | give <slot> <machine> | plan <machine>]"
        ),
    }
    let hosts = store.hosts()?;
    let prefix = store.runner_prefix()?;
    println!("prefix /{prefix}: {} slot(s) in each user's /24", crate::net::slot_count(prefix));
    let rows = store.slots()?.into_iter().map(|(slot, owner, vms)| {
        let name = hosts.iter().find(|host| host.id == owner).map(|host| host.name.clone());
        [slot.to_string(), name.unwrap_or_default(), vms.to_string()]
    });
    print!("{}", table(["SLOT", "MACHINE", "VMS"], rows));
    Ok(())
}

/// Prints the network a machine will get, and changes nothing.
fn plan(config: &Config, store: &Store, machine: &str) -> Result<()> {
    let hosts = store.hosts()?;
    let host =
        hosts.iter().find(|host| host.name == machine).context("no machine has that name")?;
    let own = crate::node::machine_id()?;
    let controller = hosts.iter().find(|host| host.machine_id.as_ref() == Some(&own));
    let controller = controller.context("run this on the controller, after serve started once")?;
    let ports = (config.listen.proxy_port_min, config.listen.proxy_port_max);
    let network = store.machine_network(host.id, controller.id, config.private_range, ports)?;
    for (to, via) in network.routes() {
        println!("ip route replace {to} via {via}");
    }
    println!("{}", network.ruleset());
    Ok(())
}

/// A name that sorts by time, for a backup.
fn stamped(path: &Path, label: &str) -> PathBuf {
    let now = Time::now().to_string().replace([':', '-'], "");
    path.with_extension(format!("{label}{now}.db"))
}

pub fn dump_db(config: &Config, destination: Option<&str>) -> Result<()> {
    let destination = destination.map_or_else(|| stamped(Path::new("bento.db"), ""), PathBuf::from);
    if !config.db_path.exists() {
        bail!("there is no database at {}", config.db_path.display());
    }
    Store::open(&config.db_path)?.dump(&destination)?;
    println!("wrote {}", destination.display());
    Ok(())
}

/// Replaces the database. The old one is kept beside it, whatever state it is
/// in.
pub fn restore_db(config: &Config, source: &str) -> Result<()> {
    let live = &config.db_path;
    let fresh = live.with_extension("restoring");
    let _ = std::fs::remove_file(&fresh);
    if !Path::new(source).exists() {
        bail!("there is no database at {source}");
    }
    // A damaged database cannot say who uses it, and it is why one restores.
    if live.exists() && Store::open(live).is_ok_and(|live| live.in_use().unwrap_or(false)) {
        bail!("bentod serve is running: stop the bentod units first");
    }
    // Opening checks the schema. Copying reads every page.
    Store::open(Path::new(source))?.dump(&fresh)?;
    Store::open(&fresh)?.clear_lease()?;
    if live.exists() {
        let aside = stamped(live, "before-restore-");
        std::fs::rename(live, &aside)?;
        for suffix in ["-wal", "-shm"] {
            let part = |path: &Path| PathBuf::from(format!("{}{suffix}", path.display()));
            if part(live).exists() {
                std::fs::rename(part(live), part(&aside))?;
            }
        }
        println!("kept the old database at {}", aside.display());
    }
    std::fs::rename(&fresh, live)?;
    println!("restored {} from {source}; start the bentod units", live.display());
    Ok(())
}
