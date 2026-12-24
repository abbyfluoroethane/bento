//! Read and settings commands from SPEC 18.1: `ls`, `port`, `visibility`,
//! `share`, `images`, `ssh-key`, and `whoami`.

use std::io::Read;

use bento_types::{Access, HardwareState, Instance, Visibility};
use russh::keys::ssh_key::{HashAlg, PublicKey, authorized_keys::Entry};

use crate::parse::{ago, parse_flags};
use crate::{Cli, Env, is_not_found, render_table};

impl Cli {
    pub(crate) async fn ls(&self, env: &mut Env<'_>) -> i32 {
        if !env.args.is_empty() {
            return env.usage("ls");
        }
        let mut own = match self.store.instances_by_owner(env.user.id).await {
            Ok(instances) => instances,
            Err(error) => return env.fail(error),
        };
        sort_instances(&mut own);
        let now = self.options.clock.now();
        if own.is_empty() {
            let _ = writeln!(env.out, "no instances; create one with: new <name>");
        } else {
            let mut rows = vec![cells(&[
                "NAME",
                "STATE",
                "ADDRESS",
                "IMAGE",
                "ARCH",
                "VISIBILITY",
                "LAST USE",
            ])];
            rows.extend(own.iter().map(|instance| {
                vec![
                    instance.name.clone(),
                    instance.state.to_string(),
                    instance.address.to_string(),
                    instance.image_name.clone(),
                    instance.arch.to_string(),
                    instance.visibility.to_string(),
                    ago(now, instance.last_seen_at),
                ]
            }));
            render_table(env.out, &rows);
            for instance in &own {
                if instance.hardware == HardwareState::RestartPending {
                    let _ = writeln!(
                        env.out,
                        "{0} runs with its old size until you run: restart {0}",
                        instance.name
                    );
                }
            }
        }

        let mut shared = match self.store.instances_shared_with(env.user.id).await {
            Ok(instances) => instances,
            Err(error) => return env.fail(error),
        };
        if !shared.is_empty() {
            sort_instances(&mut shared);
            let _ = writeln!(env.out, "\nshared with you:");
            let mut rows = vec![cells(&["NAME", "STATE", "ADDRESS", "OWNER", "LAST USE"])];
            for instance in shared {
                let owner = self
                    .store
                    .user_by_id(instance.owner_id)
                    .await
                    .map_or_else(|_| "?".into(), |user| user.name);
                rows.push(vec![
                    instance.name,
                    instance.state.to_string(),
                    instance.address.to_string(),
                    owner,
                    ago(now, instance.last_seen_at),
                ]);
            }
            render_table(env.out, &rows);
        }
        0
    }

    pub(crate) async fn port(&self, env: &mut Env<'_>) -> i32 {
        if env.args.len() != 2 {
            return env.usage("port <name> <port>");
        }
        let name = env.args[0].clone();
        let port_text = env.args[1].clone();
        let Some(instance) = self.resolve_managed(env, &name).await else {
            return 1;
        };
        let port = match port_text.parse::<u16>() {
            Ok(port @ 1..) => port,
            _ => {
                return env.fail_message(format!(
                    "port: {port_text:?} is not a port between 1 and 65535"
                ));
            }
        };
        // Through the lifecycle: a port change reloads the nftables table
        // (SPEC 9.7), so it must not wait for the convergence tick.
        let name = instance.name.clone();
        if let Err(error) = self.lifecycle.set_http_port(instance, port).await {
            return env.fail(error);
        }
        let _ = writeln!(
            env.out,
            "port: the default HTTP port of {name} is now {port}"
        );
        0
    }

    pub(crate) async fn visibility(&self, env: &mut Env<'_>) -> i32 {
        if env.args.len() != 2 {
            return env.usage("visibility <name> <off|private|public>");
        }
        let name = env.args[0].clone();
        let value = env.args[1].clone();
        let Some(instance) = self.resolve_managed(env, &name).await else {
            return 1;
        };
        let visibility = match value.as_str() {
            "off" => Visibility::Off,
            "private" => Visibility::Private,
            "public" => Visibility::Public,
            _ => return env.usage("visibility <name> <off|private|public>"),
        };
        // Through the lifecycle: published ports follow visibility, and every
        // change reloads the nftables table (SPEC 9.7).
        let name = instance.name.clone();
        if let Err(error) = self.lifecycle.set_visibility(instance, visibility).await {
            return env.fail(error);
        }
        let url = self.instance_url(&name);
        match visibility {
            Visibility::Off => {
                let _ = writeln!(env.out, "visibility: {name} is now off; {url} returns 404");
            }
            Visibility::Private => {
                let _ = writeln!(
                    env.out,
                    "visibility: {name} is now private; {url} requires a login"
                );
            }
            Visibility::Public => {
                let _ = writeln!(
                    env.out,
                    "visibility: {name} is now public; anyone can reach {url}"
                );
            }
        }
        0
    }

    pub(crate) async fn share(&self, env: &mut Env<'_>) -> i32 {
        const USAGE: &str =
            "share [--revoke] [--everyone] [--level <visit|connect|manage>] <name> [<user>]";
        let flags = match parse_flags(env.args, &["level"], &["revoke", "everyone"]) {
            Ok(flags) => flags,
            Err(error) => {
                let _ = writeln!(env.err, "{error}");
                return 2;
            }
        };
        let revoke = flags.booleans.get("revoke").copied().unwrap_or(false);
        let everyone = flags.booleans.get("everyone").copied().unwrap_or(false);
        // With --everyone the instance is the only name; otherwise a user
        // may follow it.
        let names = if everyone { 1..=1 } else { 1..=2 };
        if !names.contains(&flags.positionals.len()) {
            return env.usage(USAGE);
        }
        let level = match flags.values.get("level") {
            // A level makes no sense on a revoke.
            Some(_) if revoke => return env.usage(USAGE),
            Some(text) => match text.parse::<Access>() {
                Ok(level) => level,
                Err(_) => {
                    return env.fail_message(format!(
                        "share: {text} is not a level; use visit, connect, or manage"
                    ));
                }
            },
            // What a share granted before levels existed (SPEC 13.6).
            None => Access::Connect,
        };
        let name = flags.positionals[0].clone();
        let Some(instance) = self.resolve_owned(env, &name).await else {
            return 1;
        };
        if everyone {
            let granted = (!revoke).then_some(level);
            if let Err(error) = self.store.set_everyone_share(instance.uuid, granted).await {
                return env.fail(error);
            }
            let _ = match granted {
                Some(level) => writeln!(
                    env.out,
                    "share: everyone {} {}",
                    level_phrase(level),
                    instance.name
                ),
                None => writeln!(
                    env.out,
                    "share: {} is no longer shared with everyone",
                    instance.name
                ),
            };
            return 0;
        }
        if flags.positionals.len() == 1 {
            if revoke || flags.values.contains_key("level") {
                return env.usage(USAGE);
            }
            return self.list_shares(env, instance).await;
        }
        let target_name = &flags.positionals[1];
        let target = match self.store.user_by_name(target_name).await {
            Ok(user) => user,
            Err(error) if is_not_found(&error) => {
                return env.fail_message(format!("share: no such user: {target_name}"));
            }
            Err(error) => return env.fail(error),
        };
        if revoke {
            if let Err(error) = self.store.remove_share(instance.uuid, target.id).await {
                if is_not_found(&error) {
                    return env.fail_message(format!(
                        "share: {} has no share on {}",
                        target.name, instance.name
                    ));
                }
                return env.fail(error);
            }
            let _ = writeln!(
                env.out,
                "share: {} no longer has access to {}",
                target.name, instance.name
            );
            return 0;
        }
        if target.id == env.user.id {
            return env.fail_message(format!("share: you own {} already", instance.name));
        }
        if let Err(error) = self.store.add_share(instance.uuid, target.id, level).await {
            return env.fail(error);
        }
        let _ = writeln!(
            env.out,
            "share: {} {} {}",
            target.name,
            level_phrase(level),
            instance.name
        );
        0
    }

    async fn list_shares(&self, env: &mut Env<'_>, instance: Instance) -> i32 {
        let shares = match self.store.shares_for(instance.uuid).await {
            Ok(shares) => shares,
            Err(error) => return env.fail(error),
        };
        let everyone = match self.store.everyone_share(instance.uuid).await {
            Ok(everyone) => everyone,
            Err(error) => return env.fail(error),
        };
        if shares.is_empty() && everyone.is_none() {
            let _ = writeln!(env.out, "share: {} is shared with nobody", instance.name);
            return 0;
        }
        let mut rows = vec![cells(&["USER", "LEVEL", "SINCE"])];
        if let Some(level) = everyone {
            rows.push(cells(&["(everyone)", level.as_str(), "-"]));
        }
        for share in shares {
            let name = self
                .store
                .user_by_id(share.user_id)
                .await
                .map_or_else(|_| format!("user-{}", share.user_id), |user| user.name);
            rows.push(vec![
                name,
                share.level.to_string(),
                share.created_at.date().to_string(),
            ]);
        }
        render_table(env.out, &rows);
        0
    }

    pub(crate) async fn images(&self, env: &mut Env<'_>) -> i32 {
        if !env.args.is_empty() {
            return env.usage("images");
        }
        let mut images = match self.store.image_status().await {
            Ok(images) => images,
            Err(error) => return env.fail(error),
        };
        images.sort_by(|left, right| left.name.cmp(&right.name));
        // SPEC 7.7: one row per image and architecture, with the machines
        // that hold the current version and the instances on older ones.
        let mut rows = vec![cells(&[
            "IMAGE", "ARCH", "SOURCE", "PIN", "HOLDERS", "OLDER",
        ])];
        for image in images {
            if image.arches.is_empty() {
                rows.push(cells(&[&image.name, "-", "retired", "-", "-", "-"]));
                continue;
            }
            for arch in image.arches {
                let holders = if arch.holders.is_empty() {
                    "none".to_string()
                } else {
                    arch.holders
                        .iter()
                        .map(|holder| {
                            let checksum = holder.checksum.to_string();
                            format!("{} {}", holder.host, &checksum[..checksum.len().min(14)])
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                rows.push(vec![
                    image.name.clone(),
                    arch.arch.to_string(),
                    arch.url,
                    arch.pinned.map_or_else(
                        || "no".to_string(),
                        |pin| {
                            let pin = pin.to_string();
                            pin[..pin.len().min(14)].to_string()
                        },
                    ),
                    holders,
                    arch.older_instances.to_string(),
                ]);
            }
        }
        render_table(env.out, &rows);
        0
    }

    pub(crate) async fn ssh_key(&self, env: &mut Env<'_>) -> i32 {
        let subcommand = env.args.first().map_or("list", String::as_str);
        match subcommand {
            "list" => self.ssh_key_list(env).await,
            "add" => {
                let args = env.args[1..].to_vec();
                self.ssh_key_add(env, &args).await
            }
            "remove" => {
                if env.args.len() != 2 {
                    return env.usage("ssh-key remove <id>");
                }
                let text = env.args[1].clone();
                let id = match text.parse::<i64>() {
                    Ok(id) => id,
                    Err(_) => {
                        return env.fail_message(format!(
                            "ssh-key: {text:?} is not a key id; find the id with: ssh-key list"
                        ));
                    }
                };
                if let Err(error) = self.store.delete_ssh_key(env.user.id, id).await {
                    if is_not_found(&error) {
                        return env.fail_message(format!("ssh-key: you have no key with id {id}"));
                    }
                    return env.fail(error);
                }
                let _ = writeln!(env.out, "ssh-key: removed key {id}");
                0
            }
            _ => env.usage("ssh-key [add <public key>|list|remove <id>]"),
        }
    }

    async fn ssh_key_list(&self, env: &mut Env<'_>) -> i32 {
        let mut keys = match self.store.ssh_keys_for_user(env.user.id).await {
            Ok(keys) => keys,
            Err(error) => return env.fail(error),
        };
        if keys.is_empty() {
            let _ = writeln!(env.out, "no keys; add one with: ssh-key add <public key>");
            return 0;
        }
        keys.sort_by_key(|key| key.id);
        let mut rows = vec![cells(&["ID", "FINGERPRINT", "COMMENT", "ADDED"])];
        rows.extend(keys.into_iter().map(|key| {
            vec![
                key.id.to_string(),
                key.fingerprint,
                key.comment,
                key.created_at.date().to_string(),
            ]
        }));
        render_table(env.out, &rows);
        0
    }

    async fn ssh_key_add(&self, env: &mut Env<'_>, args: &[String]) -> i32 {
        let mut raw = args.join(" ");
        if raw.trim().is_empty() {
            let mut limited = env.input.take(64 * 1024);
            if let Err(error) = limited.read_to_string(&mut raw) {
                return env.fail(crate::BackendError::other(error));
            }
        }
        let key = match parse_authorized_key(&raw) {
            Some(key) => key,
            None => {
                return env.fail_message("ssh-key: not a public key in authorized_keys format");
            }
        };
        let comment = key.comment().as_str_lossy().to_owned();
        let line = match key.to_openssh() {
            Ok(line) => line,
            Err(_) => {
                return env.fail_message("ssh-key: not a public key in authorized_keys format");
            }
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        if let Err(error) = self
            .store
            .add_ssh_key(env.user.id, line.trim(), &fingerprint, &comment)
            .await
        {
            return env.fail(error);
        }
        let _ = writeln!(env.out, "ssh-key: added {fingerprint}");
        0
    }

    pub(crate) async fn whoami(&self, env: &mut Env<'_>) -> i32 {
        if !env.args.is_empty() {
            return env.usage("whoami");
        }
        render_table(
            env.out,
            &[
                vec!["name".into(), env.user.name.clone()],
                vec!["email".into(), env.user.email.clone()],
                vec!["subnet".into(), env.user.subnet.to_string()],
            ],
        );
        0
    }
}

fn sort_instances(instances: &mut [Instance]) {
    instances.sort_by(|left, right| left.name.cmp(&right.name));
}

fn cells(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn parse_authorized_key(input: &str) -> Option<PublicKey> {
    input.lines().find_map(|line| {
        let line = line.split('\r').next().unwrap_or(line).trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        line.parse::<Entry>().ok().map(Into::into)
    })
}

/// "can visit", "can connect to", "can manage": what a level lets its
/// holder do, as the dashboard names it.
fn level_phrase(level: Access) -> &'static str {
    match level {
        Access::Visit => "can visit",
        Access::Connect => "can connect to",
        Access::Manage => "can manage",
    }
}
