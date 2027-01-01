//! The command line behind `ssh bento <command>`, a client of the API.

use std::collections::HashMap;
use std::fmt::Write;
use std::time::Duration;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::guest::{Input, Output, Session};
use crate::auth::{INTERNAL_KEY, INTERNAL_USER};
use crate::config::Config;
use crate::error::{Context, Result, anyhow, bail, refuse};
use crate::store::{ImageStatus, Share, SshKey};
use crate::types::{Access, Arch, Hardware, Time, User, UserId, Visibility, Vm};

const COMMANDS: [(&str, &str); 15] = [
    ("ls", "list your instances"),
    ("new <name> [--image --arch --memory --cpu --disk --nested --no-ksm]", "create an instance"),
    ("rm <name> [--force]", "delete an instance"),
    ("start <name>", "start a stopped instance"),
    ("stop <name>", "stop a running instance"),
    ("restart <name>", "restart an instance"),
    ("rename <old> <new>", "rename an instance"),
    ("cp <source> <target>", "copy a stopped instance"),
    (
        "resize <name> [--memory --cpu --disk --nested|--no-nested] [--restart]",
        "change instance resources",
    ),
    ("port <name> <port>", "set the default HTTP port"),
    ("visibility <name> <off|private|public>", "set who can reach the instance URL"),
    (
        "share [--revoke] [--everyone] [--level <visit|connect|manage>] <name> [<user>]",
        "grant, revoke, or list access",
    ),
    ("images", "list the allowed images"),
    ("ssh-key [add <public key>|list|remove <id>]", "manage your SSH keys"),
    ("whoami", "show your account"),
];

pub struct Client {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Client {
    pub fn new(config: &Config, key: String) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { http, base: format!("http://{}", config.control_address()), key }
    }

    async fn send(
        &self,
        user: UserId,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<bytes::Bytes> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header(INTERNAL_KEY, &self.key)
            .header(INTERNAL_USER, user.0);
        if !body.is_null() {
            req = req.json(&body);
        }
        let resp = req.send().await.map_err(|err| {
            tracing::warn!("calling the control plane: {err:#}");
            anyhow!("the control plane does not answer; try again soon")
        })?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if status.is_success() {
            return Ok(bytes);
        }
        #[derive(Deserialize)]
        struct ApiError {
            error: Option<String>,
        }
        let msg = serde_json::from_slice::<ApiError>(&bytes)
            .ok()
            .and_then(|b| b.error)
            .unwrap_or_else(|| status.to_string());
        Err(refuse(status.as_u16(), msg))
    }

    pub async fn call(
        &self,
        user: UserId,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<Value> {
        Ok(serde_json::from_slice(&self.send(user, method, path, body).await?)
            .unwrap_or(Value::Null))
    }
    pub async fn get<T: DeserializeOwned>(&self, user: UserId, path: &str) -> Result<T> {
        Ok(serde_json::from_slice(&self.send(user, Method::GET, path, Value::Null).await?)?)
    }
    pub async fn post(&self, user: UserId, path: &str, body: Value) -> Result<Value> {
        self.call(user, Method::POST, path, body).await
    }
    async fn post_json<T: DeserializeOwned>(
        &self,
        user: UserId,
        path: &str,
        body: Value,
    ) -> Result<T> {
        Ok(serde_json::from_slice(&self.send(user, Method::POST, path, body).await?)?)
    }
}

pub struct Console {
    input: mpsc::Receiver<Input>,
    output: mpsc::Sender<Output>,
    typed: Vec<u8>,
    terminal: bool,
}

impl Console {
    pub fn new(session: Session) -> Self {
        Self {
            input: session.input,
            output: session.output,
            typed: Vec::new(),
            terminal: session.pty.is_some(),
        }
    }
    fn encode(&self, text: &str) -> bytes::Bytes {
        if self.terminal { text.replace('\n', "\r\n").into() } else { text.to_owned().into() }
    }
    async fn write(&self, text: &str) {
        let _ = self.output.send(Output::Out(self.encode(text))).await;
    }
    pub async fn out(&self, line: &str) {
        self.write(&format!("{line}\n")).await;
    }
    pub async fn err(&self, line: &str) {
        let _ = self.output.send(Output::Err(self.encode(&format!("{line}\n")))).await;
    }

    async fn read_until(&mut self, done: impl Fn(&u8) -> bool) -> String {
        while !self.typed.iter().any(&done) && self.typed.len() < 64 * 1024 {
            match self.input.recv().await {
                Some(Input::Data(data)) => self.typed.extend_from_slice(&data),
                Some(Input::Resize { .. }) => {}
                Some(Input::Eof) | None => break,
            }
        }
        String::from_utf8_lossy(&std::mem::take(&mut self.typed)).into_owned()
    }

    async fn confirm(&mut self, question: &str) -> bool {
        self.write(&format!("{question} [y/N] ")).await;
        let answer = self.read_until(|b| matches!(b, b'\r' | b'\n' | 3 | 4)).await;
        if self.terminal {
            self.write("\n").await;
        }
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    pub async fn interrupted(&mut self) {
        loop {
            match self.input.recv().await {
                Some(Input::Data(d)) if d.iter().any(|b| matches!(b, 3 | 4)) => return,
                None => return,
                _ => {}
            }
        }
    }
}

pub async fn run(
    config: &Config,
    client: &Client,
    user: &User,
    command: &str,
    console: Console,
) -> u32 {
    let mut shell = Shell { config, client, user, console };
    let words = split_words(command);
    let result = match words.split_first() {
        None => shell.help().await,
        Some((name, _)) if name == "help" => shell.help().await,
        Some((name, args)) => shell.dispatch(name, args).await,
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            let is_usage = err.is::<UsageError>();
            let prefix = if is_usage { "" } else { "bento: " };
            shell.console.err(&format!("{prefix}{err:#}")).await;
            if is_usage { 2 } else { 1 }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct UsageError(String);

fn usage(cmd: &str) -> anyhow::Error {
    let line = COMMANDS.iter().map(|(u, _)| *u).find(|u| u.split(' ').next() == Some(cmd));
    UsageError(format!("usage: {}", line.unwrap_or(cmd))).into()
}

#[derive(Deserialize)]
struct Listed {
    #[serde(flatten)]
    vm: Vm,
    access: Access,
}

struct Shell<'a> {
    config: &'a Config,
    client: &'a Client,
    user: &'a User,
    console: Console,
}

impl Shell<'_> {
    async fn help(&mut self) -> Result<()> {
        let host = &self.config.base_domain;
        let mut text = format!(
            "bento: ssh {host} <command> [arguments], or ssh <instance>@{host} for a shell\n\n"
        );
        for (u, summary) in COMMANDS {
            if u.len() <= 35 {
                let _ = writeln!(text, "  {u:<35}{summary}");
            } else {
                let _ = writeln!(text, "  {u}\n  {:<35}{summary}", "");
            }
        }
        self.console.write(&text).await;
        Ok(())
    }

    async fn dispatch(&mut self, cmd: &str, words: &[String]) -> Result<()> {
        let (values, switches): (&[&str], &[&str]) = match cmd {
            "new" => (&["image", "arch", "memory", "cpu", "disk"], &["nested", "no-ksm"]),
            "resize" => (&["memory", "cpu", "disk"], &["nested", "no-nested", "restart"]),
            "rm" => (&[], &["force"]),
            "share" => (&["level"], &["revoke", "everyone"]),
            _ => (&[], &[]),
        };
        let flags = Flags::parse(words, values, switches)?;
        let args: Vec<&str> = flags.args.iter().map(String::as_str).collect();
        match (cmd, &*args) {
            ("ls", []) => self.ls().await,
            ("new", [name]) => self.create(name, &flags).await,
            ("rm", [name]) => self.remove(name, flags.has("force")).await,
            ("start" | "stop" | "restart", [name]) => self.power(cmd, name).await,
            ("rename", [old, new]) => self.rename(old, new).await,
            ("cp", [src, dst]) => {
                let copy: Vm = self.act_json(src, "copy", json!({ "name": dst })).await?;
                self.say(format!("cp: created {} from {src}, address {}", copy.name, copy.address))
                    .await
            }
            ("resize", [name]) => self.resize(name, &flags).await,
            ("port", [name, port]) => {
                let Ok(port @ 1..) = port.parse::<u16>() else {
                    bail!("port: {port:?} is not a port between 1 and 65535");
                };
                self.act(name, "port", json!({ "port": port })).await?;
                self.say(format!("port: the default HTTP port of {name} is now {port}")).await
            }
            ("visibility", [name, level @ ("off" | "private" | "public")]) => {
                self.act(name, "visibility", json!({ "visibility": level })).await?;
                let url = format!("https://{name}.{}/", self.config.instance_domain);
                let effect = match *level {
                    "off" => format!("{url} returns 404"),
                    "private" => format!("{url} requires a login"),
                    _ => format!("anyone can reach {url}"),
                };
                self.say(format!("visibility: {name} is now {level}; {effect}")).await
            }
            ("share", [name]) if flags.has("everyone") => self.share(name, None, &flags).await,
            ("share", [name]) if !flags.has("revoke") => self.shares(name).await,
            ("share", [name, user]) if !flags.has("everyone") => {
                self.share(name, Some(user), &flags).await
            }
            ("images", []) => {
                let images: Vec<ImageStatus> = self.get("/api/images").await?;
                self.console.write(&image_table(&images)).await;
                Ok(())
            }
            ("ssh-key", [] | ["list"]) => self.keys().await,
            ("ssh-key", ["add", key @ ..]) => {
                let joined = key.join(" ");
                let key = if joined.is_empty() {
                    self.console.read_until(|_| false).await
                } else {
                    joined
                };
                let added = self
                    .client
                    .post(self.user.id, "/api/ssh-keys", json!({ "public_key": key }))
                    .await?;
                self.say(format!(
                    "ssh-key: added {}",
                    added["fingerprint"].as_str().unwrap_or_default()
                ))
                .await
            }
            ("ssh-key", ["remove", id]) => {
                let id: i64 = id.parse().map_err(|_| {
                    anyhow!("ssh-key: {id:?} is not a key id; find the id with: ssh-key list")
                })?;
                self.client
                    .call(self.user.id, Method::DELETE, &format!("/api/ssh-keys/{id}"), Value::Null)
                    .await?;
                self.say(format!("ssh-key: removed key {id}")).await
            }
            ("whoami", []) => {
                let u = self.user;
                self.say(format!("name    {}\nemail   {}\nsubnet  {}", u.name, u.email, u.subnet))
                    .await
            }
            _ if COMMANDS.iter().any(|(u, _)| u.split(' ').next() == Some(cmd)) => Err(usage(cmd)),
            _ => Err(UsageError(format!(
                "bento: unknown command {cmd:?}; run \"help\" for the command list"
            ))
            .into()),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.client.get(self.user.id, path).await
    }
    async fn say(&self, line: String) -> Result<()> {
        self.console.out(&line).await;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<Listed>> {
        #[derive(Deserialize)]
        struct Instances {
            instances: Vec<Listed>,
        }
        Ok(self.get::<Instances>("/api/instances").await?.instances)
    }

    async fn find(&self, name: &str) -> Result<Vm> {
        let found = self.list().await?.into_iter().find(|l| l.vm.name == name);
        Ok(found.with_context(|| format!("no such instance or no access: {name}"))?.vm)
    }

    async fn act(&self, name: &str, action: &str, body: Value) -> Result<Value> {
        let vm = self.find(name).await?;
        self.client.post(self.user.id, &format!("/api/instances/{}/{action}", vm.uuid), body).await
    }

    async fn act_json<T: DeserializeOwned>(
        &self,
        name: &str,
        action: &str,
        body: Value,
    ) -> Result<T> {
        let vm = self.find(name).await?;
        self.client
            .post_json(self.user.id, &format!("/api/instances/{}/{action}", vm.uuid), body)
            .await
    }

    async fn ls(&self) -> Result<()> {
        let (own, shared): (Vec<_>, Vec<_>) =
            self.list().await?.into_iter().partition(|l| l.access == Access::Owner);
        let mut text = String::new();
        if own.is_empty() {
            text.push_str("no instances; create one with: new <name>\n");
        } else {
            let rows = own.iter().map(|l| {
                let v = &l.vm;
                [
                    v.name.clone(),
                    v.state.to_string(),
                    v.address.to_string(),
                    v.image.clone(),
                    v.arch.to_string(),
                    v.visibility.to_string(),
                    ago(v.last_seen_at),
                ]
            });
            text.push_str(&table(
                ["NAME", "STATE", "ADDRESS", "IMAGE", "ARCH", "VISIBILITY", "LAST USE"],
                rows,
            ));
            for vm in own.iter().map(|l| &l.vm).filter(|v| v.hardware == Hardware::RestartPending) {
                let _ = writeln!(
                    text,
                    "{0} runs with its old size until you run: restart {0}",
                    vm.name
                );
            }
        }
        if !shared.is_empty() {
            let rows = shared.iter().map(|l| {
                let v = &l.vm;
                [
                    v.name.clone(),
                    v.state.to_string(),
                    v.address.to_string(),
                    v.owner.clone(),
                    l.access.to_string(),
                    ago(v.last_seen_at),
                ]
            });
            let _ = write!(
                text,
                "\nshared with you:\n{}",
                table(["NAME", "STATE", "ADDRESS", "OWNER", "ACCESS", "LAST USE"], rows)
            );
        }
        self.console.write(&text).await;
        Ok(())
    }

    async fn create(&self, name: &str, flags: &Flags) -> Result<()> {
        let body = json!({
            "name": name, "image": flags.value("image").unwrap_or_default(),
            "arch": flags.value("arch").map(str::parse::<Arch>).transpose()?,
            "vcpu": flags.cpu()?, "memory_mib": flags.memory()?, "disk_gib": flags.disk()?,
            "nested": flags.has("nested"), "ksm": !flags.has("no-ksm"),
        });
        let vm: Vm = self.client.post_json(self.user.id, "/api/instances", body).await?;
        self.say(format!(
            "created {}: image {} ({}), {} vCPU, {} MiB memory, {} GiB disk\naddress {}\nconnect with: ssh {}@{}",
            vm.name, vm.image, vm.arch, vm.vcpu, vm.memory_mib, vm.disk_gib, vm.address, vm.name, self.config.base_domain
        )).await
    }

    async fn remove(&mut self, name: &str, force: bool) -> Result<()> {
        let vm = self.find(name).await?;
        if !force
            && !self
                .console
                .confirm(&format!("delete instance {name:?}? this destroys its disk."))
                .await
        {
            bail!("rm: aborted");
        }
        self.client
            .call(self.user.id, Method::DELETE, &format!("/api/instances/{}", vm.uuid), Value::Null)
            .await?;
        self.say(format!("rm: deleted {name}")).await
    }

    async fn power(&self, action: &str, name: &str) -> Result<()> {
        let answer = self.act(name, action, Value::Null).await?;
        self.say(match (action, answer["result"].as_str()) {
            ("start", _) => format!("start: {name} is starting"),
            ("restart", _) => format!("restart: {name} is restarting"),
            (_, Some("forced")) => {
                format!("stop: {name} ignored the ACPI request for 60s and was forced off")
            }
            (_, Some("already-stopped")) => format!("stop: {name} was already stopped"),
            _ => format!("stop: {name} shut down"),
        })
        .await
    }

    async fn rename(&mut self, old: &str, new: &str) -> Result<()> {
        let vm = self.find(old).await?;
        if vm.visibility == Visibility::Public {
            let q = format!(
                "rename: {old:?} is public. Every link to it stops working, and there is no redirect.\nrename {old:?} to {new:?}?"
            );
            if !self.console.confirm(&q).await {
                bail!("rename: aborted");
            }
        }
        self.client
            .post(
                self.user.id,
                &format!("/api/instances/{}/rename", vm.uuid),
                json!({ "new_name": new }),
            )
            .await?;
        self.say(format!("rename: {old} is now {new}; nobody else can take {old:?} for a while"))
            .await
    }

    async fn resize(&self, name: &str, flags: &Flags) -> Result<()> {
        let nested = match (flags.has("nested"), flags.has("no-nested")) {
            (true, true) => bail!("resize: --nested and --no-nested exclude each other"),
            (false, false) => None,
            (on, _) => Some(on),
        };
        let (vcpu, memory, disk) = (flags.cpu()?, flags.memory()?, flags.disk()?);
        if vcpu == 0 && memory == 0 && disk == 0 && nested.is_none() {
            return Err(usage("resize"));
        }
        let body = json!({ "vcpu": vcpu, "memory_mib": memory, "disk_gib": disk, "nested": nested, "restart": flags.has("restart") });
        let vm: Vm = self.act_json(name, "resize", body).await?;
        self.say(match vm.hardware {
            Hardware::Current => format!("resize: {name} updated"),
            Hardware::RestartPending => format!(
                "resize: {name} updated; it keeps its old size until you run: restart {name}"
            ),
        })
        .await
    }

    async fn share(&self, name: &str, with: Option<&str>, flags: &Flags) -> Result<()> {
        let (revoke, level) = (flags.has("revoke"), flags.value("level").unwrap_or("connect"));
        let phrase = match level.parse::<Access>()? {
            Access::Visit => "can visit",
            Access::Connect => "can connect to",
            Access::Manage => "can manage",
            Access::Owner => bail!("share: use visit, connect, or manage"),
        };
        let base = format!("/api/instances/{}", self.find(name).await?.uuid);
        let who = with.unwrap_or("everyone");
        match with {
            None => {
                self.client
                    .call(
                        self.user.id,
                        Method::PUT,
                        &format!("{base}/everyone"),
                        json!({ "level": (!revoke).then_some(level) }),
                    )
                    .await?
            }
            Some(u) if revoke => {
                self.client
                    .call(
                        self.user.id,
                        Method::DELETE,
                        &format!("{base}/shares/{}", utf8_percent_encode(u, NON_ALPHANUMERIC)),
                        Value::Null,
                    )
                    .await?
            }
            Some(u) => {
                self.client
                    .post(
                        self.user.id,
                        &format!("{base}/shares"),
                        json!({ "user": u, "level": level }),
                    )
                    .await?
            }
        };
        self.say(if revoke {
            format!("share: {name} is no longer shared with {who}")
        } else {
            format!("share: {who} {phrase} {name}")
        })
        .await
    }

    async fn shares(&self, name: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Shares {
            everyone: Option<Access>,
            users: Vec<Share>,
        }
        let shares: Shares =
            self.get(&format!("/api/instances/{}/shares", self.find(name).await?.uuid)).await?;
        let everyone = shares.everyone.map(|l| ["(everyone)".into(), l.to_string(), "-".into()]);
        let users = shares
            .users
            .into_iter()
            .map(|s| [s.user, s.level.to_string(), s.created_at.0.date().to_string()]);
        let rows: Vec<_> = everyone.into_iter().chain(users).collect();
        if rows.is_empty() {
            return self.say(format!("share: {name} is shared with nobody")).await;
        }
        self.console.write(&table(["USER", "LEVEL", "SINCE"], rows)).await;
        Ok(())
    }

    async fn keys(&self) -> Result<()> {
        let keys: Vec<SshKey> = self.get("/api/ssh-keys").await?;
        if keys.is_empty() {
            return self.say("no keys; add one with: ssh-key add <public key>".into()).await;
        }
        let rows = keys.into_iter().map(|k| {
            [k.id.to_string(), k.fingerprint, k.comment, k.created_at.0.date().to_string()]
        });
        self.console.write(&table(["ID", "FINGERPRINT", "COMMENT", "ADDED"], rows)).await;
        Ok(())
    }
}

pub fn image_table(images: &[ImageStatus]) -> String {
    let short = |s: String| s.chars().take(14).collect::<String>();
    let mut rows = Vec::new();
    for image in images {
        if image.retired {
            rows.push([&*image.name, "-", "retired", "-", "-", "-"].map(str::to_owned));
        }
        for arch in &image.arches {
            let holders = if arch.holders.is_empty() {
                "none".into()
            } else {
                arch.holders
                    .iter()
                    .map(|h| format!("{} {}", h.host, short(h.checksum.to_string())))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            rows.push([
                image.name.clone(),
                arch.source.arch.to_string(),
                arch.source.url.clone(),
                arch.source.pinned.as_ref().map_or("no".into(), |p| short(p.to_string())),
                holders,
                arch.older_instances.to_string(),
            ]);
        }
    }
    table(["IMAGE", "ARCH", "SOURCE", "PIN", "HOLDERS", "OLDER"], rows)
}

pub fn table<const N: usize>(
    header: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> String {
    let rows: Vec<[String; N]> = std::iter::once(header.map(str::to_owned)).chain(rows).collect();
    let mut widths = [0usize; N];
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut text = String::new();
    for row in &rows {
        for (col, (cell, &w)) in row.iter().zip(&widths).enumerate() {
            let _ =
                if col + 1 == N { write!(text, "{cell}") } else { write!(text, "{cell:<w$}  ") };
        }
        text.push('\n');
    }
    text
}

fn ago(then: Option<Time>) -> String {
    let Some(then) = then else { return "never".into() };
    match (Time::now().0 - then.0).whole_minutes() {
        ..1 => "just now".into(),
        m @ 1..60 => format!("{m}m ago"),
        m @ 60..1440 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / 1440),
    }
}

#[derive(Debug, Default)]
struct Flags {
    args: Vec<String>,
    flags: HashMap<String, String>,
}

impl Flags {
    fn parse(words: &[String], values: &[&str], switches: &[&str]) -> Result<Self> {
        let wrong = |m: String| -> anyhow::Error { UsageError(m).into() };
        let (mut parsed, mut it) = (Self::default(), words.iter());
        while let Some(word) = it.next() {
            let Some(flag) = word.strip_prefix("--") else {
                parsed.args.push(word.clone());
                continue;
            };
            let (name, inline) = flag.split_once('=').map_or((flag, None), |(n, v)| (n, Some(v)));
            let val = if switches.contains(&name) && inline.is_none() {
                String::new()
            } else if values.contains(&name) {
                inline
                    .or_else(|| it.next().map(String::as_str))
                    .ok_or_else(|| wrong(format!("--{name} needs a value")))?
                    .to_owned()
            } else {
                return Err(wrong(format!("unknown flag --{flag}")));
            };
            parsed.flags.insert(name.to_owned(), val);
        }
        Ok(parsed)
    }
    fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }
    fn value(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(String::as_str)
    }
    fn cpu(&self) -> Result<u64> {
        let Some(t) = self.value("cpu") else { return Ok(0) };
        t.parse().ok().filter(|&n| n > 0).with_context(|| format!("invalid value {t:?} for --cpu"))
    }
    fn memory(&self) -> Result<u64> {
        self.size("memory", |u| match u {
            "" | "M" | "MB" | "MIB" => Some(1),
            "G" | "GB" | "GIB" => Some(1024),
            _ => None,
        })
    }
    fn disk(&self) -> Result<u64> {
        self.size("disk", |u| matches!(u, "" | "G" | "GB" | "GIB").then_some(1))
    }
    fn size(&self, name: &str, unit: impl Fn(&str) -> Option<u64>) -> Result<u64> {
        let Some(t) = self.value(name) else { return Ok(0) };
        let upper = t.trim().to_ascii_uppercase();
        let (num, suf) =
            upper.split_at(upper.find(|c: char| !c.is_ascii_digit()).unwrap_or(upper.len()));
        num.parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .zip(unit(suf.trim()))
            .and_then(|(n, u)| n.checked_mul(u))
            .with_context(|| {
                format!("invalid {name} size {t:?} (use a whole number of MiB or GiB)")
            })
    }
}

fn split_words(command: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut chars) =
        (Vec::new(), None::<String>, None, command.chars());
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(o), cl) if o == cl => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => word.get_or_insert_default().extend(chars.next()),
            (None, s) if s.is_whitespace() => words.extend(word.take()),
            (_, ch) => word.get_or_insert_default().push(ch),
        }
    }
    words.extend(word);
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        split_words(text)
    }

    #[test]
    fn commands_split_like_a_shell() {
        assert_eq!(words("  new web  --cpu 2 "), ["new", "web", "--cpu", "2"]);
        assert_eq!(words(r#"a 'b c' "d \"e" f\ g '' "#), ["a", "b c", "d \"e", "f g", ""]);
        assert!(words("  ").is_empty());
    }

    #[test]
    fn flags_can_stand_anywhere() {
        let f = Flags::parse(
            &words("--cpu=4 web --nested --memory 2G"),
            &["cpu", "memory"],
            &["nested"],
        )
        .unwrap();
        assert_eq!(f.args, ["web"]);
        assert_eq!((f.cpu().unwrap(), f.memory().unwrap()), (4, 2048));
        assert!(f.has("nested") && !f.has("force"));
        assert!(Flags::parse(&words("--what"), &[], &[]).is_err());
        assert!(Flags::parse(&words("--cpu"), &["cpu"], &[]).is_err());
    }

    #[test]
    fn sizes_take_units_and_refuse_nonsense() {
        let f = |t: &str| Flags::parse(&words(t), &["memory", "disk"], &[]).unwrap();
        for (t, mib) in [("512", 512), ("512MiB", 512), ("4g", 4096), ("'2 GiB'", 2048)] {
            assert_eq!(f(&format!("--memory {t}")).memory().unwrap(), mib);
        }
        for bad in ["0", "1.5G", "-1", "4T", "x", "99999999999999999999"] {
            assert!(f(&format!("--memory={bad}")).memory().is_err(), "{bad}");
        }
        assert_eq!(f("--disk 30G").disk().unwrap(), 30);
        assert!(f("--disk 30M").disk().is_err());
    }

    #[test]
    fn tables_align() {
        let rows = [["a".to_owned(), "1".to_owned()], ["long".to_owned(), "2".to_owned()]];
        assert_eq!(table(["N", "V"], rows), "N     V\na     1\nlong  2\n");
    }
}
