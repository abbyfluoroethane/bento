//! The command line behind `ssh bento <command>`, a client of the API.

use std::collections::HashMap;
use std::fmt::Write;

use reqwest::Method;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::guest::{Input, Output, Session};
use crate::auth::{INTERNAL_KEY, INTERNAL_USER};
use crate::config::Config;
use crate::error::{Context, Result, anyhow, bail, refuse};
use crate::store::{ImageStatus, Share, SshKey};
use crate::types::{Access, Arch, Hardware, Time, User, UserId, Vm};

/// Usage and summary of each command, in the order `help` lists them.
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

// ----------------------------------------------------------- API client

/// Calls the API of `bentod serve` on this machine, for a user.
pub struct Client {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Client {
    pub fn new(config: &Config, key: String) -> Self {
        let mut address = config.listen.http;
        if address.ip().is_unspecified() {
            address.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        Self { http: reqwest::Client::new(), base: format!("http://{address}"), key }
    }

    pub async fn call(
        &self,
        user: UserId,
        method: Method,
        path: &str,
        body: Value,
    ) -> Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header(INTERNAL_KEY, &self.key)
            .header(INTERNAL_USER, user.0);
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|error| {
            tracing::warn!("calling the control plane: {error:#}");
            anyhow!("the control plane does not answer; try again soon")
        })?;
        let status = response.status();
        let text = response.text().await?;
        let answer: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(answer);
        }
        let message = answer["error"].as_str().map_or_else(|| status.to_string(), str::to_owned);
        Err(refuse(status.as_u16(), message))
    }

    pub async fn get<T: DeserializeOwned>(&self, user: UserId, path: &str) -> Result<T> {
        Ok(serde_json::from_value(self.call(user, Method::GET, path, Value::Null).await?)?)
    }

    pub async fn post(&self, user: UserId, path: &str, body: Value) -> Result<Value> {
        self.call(user, Method::POST, path, body).await
    }
}

// --------------------------------------------------------------- console

/// A person's terminal, or the pipe in its place.
pub struct Console {
    input: mpsc::Receiver<Input>,
    output: mpsc::Sender<Output>,
    typed: Vec<u8>,
    /// A terminal in raw mode wants a carriage return in each line end.
    terminal: bool,
}

impl Console {
    pub fn new(session: Session) -> Self {
        let Session { pty, input, output, .. } = session;
        Self { input, output, typed: Vec::new(), terminal: pty.is_some() }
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

    /// Reads until `done` or the end of the input, at most 64 KiB.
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
        // Return, line feed, Control-C, or Control-D.
        let answer = self.read_until(|byte| matches!(byte, b'\r' | b'\n' | 3 | 4)).await;
        if self.terminal {
            self.write("\n").await;
        }
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    /// Returns when the person presses Control-C or Control-D, or leaves.
    pub async fn interrupted(&mut self) {
        loop {
            match self.input.recv().await {
                Some(Input::Data(data)) if data.iter().any(|byte| matches!(byte, 3 | 4)) => return,
                None => return,
                _ => {}
            }
        }
    }
}

// -------------------------------------------------------------- commands

/// Runs one command and returns its exit code: 2 for a mistake in the
/// command, 1 for a failure.
pub async fn run(client: &Client, user: &User, command: &str, console: Console) -> u32 {
    let mut shell = Shell { client, user: user.id, console };
    let words = split_words(command);
    let result = match words.split_first() {
        None => shell.help().await,
        Some((name, _)) if name == "help" => shell.help().await,
        Some((name, args)) => shell.dispatch(name, args).await,
    };
    match result {
        Ok(()) => 0,
        Err(error) => {
            let usage = error.is::<UsageError>();
            let prefix = if usage { "" } else { "bento: " };
            shell.console.err(&format!("{prefix}{error:#}")).await;
            if usage { 2 } else { 1 }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct UsageError(String);

fn usage(command: &str) -> anyhow::Error {
    let line = COMMANDS
        .iter()
        .map(|(usage, _)| *usage)
        .find(|usage| usage.split(' ').next() == Some(command));
    UsageError(format!("usage: {}", line.unwrap_or(command))).into()
}

#[derive(Deserialize)]
struct Listed {
    #[serde(flatten)]
    vm: Vm,
    access: Access,
}

struct Shell<'a> {
    client: &'a Client,
    user: UserId,
    console: Console,
}

impl Shell<'_> {
    async fn help(&mut self) -> Result<()> {
        let who: Value = self.get("/api/whoami").await?;
        let host = who["base_domain"].as_str().unwrap_or("bento");
        let mut text = format!(
            "bento: ssh {host} <command> [arguments], or ssh <instance>@{host} for a shell\n\n"
        );
        for (usage, summary) in COMMANDS {
            if usage.len() <= 35 {
                let _ = writeln!(text, "  {usage:<35}{summary}");
            } else {
                let _ = writeln!(text, "  {usage}\n  {:<35}{summary}", "");
            }
        }
        self.console.write(&text).await;
        Ok(())
    }

    async fn dispatch(&mut self, command: &str, words: &[String]) -> Result<()> {
        let (values, switches): (&[&str], &[&str]) = match command {
            "new" => (&["image", "arch", "memory", "cpu", "disk"], &["nested", "no-ksm"]),
            "resize" => (&["memory", "cpu", "disk"], &["nested", "no-nested", "restart"]),
            "rm" => (&[], &["force"]),
            "share" => (&["level"], &["revoke", "everyone"]),
            _ => (&[], &[]),
        };
        let flags = Flags::parse(words, values, switches)?;
        let args: Vec<&str> = flags.args.iter().map(String::as_str).collect();
        match (command, &*args) {
            ("ls", []) => self.ls().await,
            ("new", [name]) => self.create(name, &flags).await,
            ("rm", [name]) => self.remove(name, flags.has("force")).await,
            ("start" | "stop" | "restart", [name]) => self.power(command, name).await,
            ("rename", [old, new]) => self.rename(old, new).await,
            ("cp", [source, target]) => self.copy(source, target).await,
            ("resize", [name]) => self.resize(name, &flags).await,
            ("port", [name, port]) => {
                let Ok(port @ 1..) = port.parse::<u16>() else {
                    bail!("port: {port:?} is not a port between 1 and 65535");
                };
                self.act(name, "port", json!({ "port": port })).await?;
                self.say(format!("port: the default HTTP port of {name} is now {port}")).await
            }
            ("visibility", [name, level @ ("off" | "private" | "public")]) => {
                self.set_visibility(name, level).await
            }
            ("share", [name]) if flags.has("everyone") => self.share(name, None, &flags).await,
            ("share", [name]) if !flags.has("revoke") => self.shares(name).await,
            ("share", [name, user]) if !flags.has("everyone") => {
                self.share(name, Some(user), &flags).await
            }
            ("images", []) => self.images().await,
            ("ssh-key", [] | ["list"]) => self.keys().await,
            ("ssh-key", ["add", key @ ..]) => self.add_key(&key.join(" ")).await,
            ("ssh-key", ["remove", id]) => {
                let id: i64 = id.parse().map_err(|_| {
                    anyhow!("ssh-key: {id:?} is not a key id; find the id with: ssh-key list")
                })?;
                self.client
                    .call(self.user, Method::DELETE, &format!("/api/ssh-keys/{id}"), Value::Null)
                    .await?;
                self.say(format!("ssh-key: removed key {id}")).await
            }
            ("whoami", []) => self.whoami().await,
            _ if COMMANDS.iter().any(|(usage, _)| usage.split(' ').next() == Some(command)) => {
                Err(usage(command))
            }
            _ => Err(UsageError(format!(
                "bento: unknown command {command:?}; run \"help\" for the command list"
            ))
            .into()),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.client.get(self.user, path).await
    }

    async fn say(&self, line: String) -> Result<()> {
        self.console.out(&line).await;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<Listed>> {
        let mut answer: Value = self.get("/api/instances").await?;
        Ok(serde_json::from_value(answer["instances"].take())?)
    }

    async fn find(&self, name: &str) -> Result<Vm> {
        let found = self.list().await?.into_iter().find(|listed| listed.vm.name == name);
        Ok(found.with_context(|| format!("no such instance or no access: {name}"))?.vm)
    }

    /// Does something to a VM by name.
    async fn act(&self, name: &str, action: &str, body: Value) -> Result<Value> {
        let vm = self.find(name).await?;
        self.client.post(self.user, &format!("/api/instances/{}/{action}", vm.uuid), body).await
    }

    async fn ls(&self) -> Result<()> {
        let (own, shared): (Vec<_>, Vec<_>) =
            self.list().await?.into_iter().partition(|listed| listed.access == Access::Owner);
        let mut text = String::new();
        if own.is_empty() {
            text.push_str("no instances; create one with: new <name>\n");
        } else {
            let row = |listed: &Listed| {
                let vm = &listed.vm;
                [
                    vm.name.clone(),
                    vm.state.to_string(),
                    vm.address.to_string(),
                    vm.image.clone(),
                    vm.arch.to_string(),
                    vm.visibility.to_string(),
                    ago(vm.last_seen_at),
                ]
            };
            let header = ["NAME", "STATE", "ADDRESS", "IMAGE", "ARCH", "VISIBILITY", "LAST USE"];
            text.push_str(&table(header, own.iter().map(row)));
            for vm in own
                .iter()
                .map(|listed| &listed.vm)
                .filter(|vm| vm.hardware == Hardware::RestartPending)
            {
                let _ = writeln!(
                    text,
                    "{0} runs with its old size until you run: restart {0}",
                    vm.name
                );
            }
        }
        if !shared.is_empty() {
            let row = |listed: &Listed| {
                let vm = &listed.vm;
                [
                    vm.name.clone(),
                    vm.state.to_string(),
                    vm.address.to_string(),
                    vm.owner.clone(),
                    listed.access.to_string(),
                    ago(vm.last_seen_at),
                ]
            };
            let header = ["NAME", "STATE", "ADDRESS", "OWNER", "ACCESS", "LAST USE"];
            let _ = write!(text, "\nshared with you:\n{}", table(header, shared.iter().map(row)));
        }
        self.console.write(&text).await;
        Ok(())
    }

    async fn create(&self, name: &str, flags: &Flags) -> Result<()> {
        let body = json!({
            "name": name,
            "image": flags.value("image").unwrap_or_default(),
            "arch": flags.value("arch").map(str::parse::<Arch>).transpose()?,
            "vcpu": flags.cpu()?,
            "memory_mib": flags.memory()?,
            "disk_gib": flags.disk()?,
            "nested": flags.has("nested"),
            "ksm": !flags.has("no-ksm"),
        });
        let created = self.client.post(self.user, "/api/instances", body).await?;
        let vm: Vm = serde_json::from_value(created)?;
        let who: Value = self.get("/api/whoami").await?;
        self.say(format!(
            "created {}: image {} ({}), {} vCPU, {} MiB memory, {} GiB disk\naddress {}\n\
             connect with: ssh {}@{}",
            vm.name,
            vm.image,
            vm.arch,
            vm.vcpu,
            vm.memory_mib,
            vm.disk_gib,
            vm.address,
            vm.name,
            who["base_domain"].as_str().unwrap_or("bento")
        ))
        .await
    }

    async fn remove(&mut self, name: &str, force: bool) -> Result<()> {
        let vm = self.find(name).await?;
        let question = format!("delete instance {name:?}? this destroys its disk.");
        if !force && !self.console.confirm(&question).await {
            bail!("rm: aborted");
        }
        let path = format!("/api/instances/{}", vm.uuid);
        self.client.call(self.user, Method::DELETE, &path, Value::Null).await?;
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
        if vm.visibility == crate::types::Visibility::Public {
            let question = format!(
                "rename: {old:?} is public. Every link to it stops working, and there is no redirect.\n\
                 rename {old:?} to {new:?}?"
            );
            if !self.console.confirm(&question).await {
                bail!("rename: aborted");
            }
        }
        self.act(old, "rename", json!({ "new_name": new })).await?;
        self.say(format!("rename: {old} is now {new}; nobody else can take {old:?} for a while"))
            .await
    }

    async fn copy(&self, source: &str, target: &str) -> Result<()> {
        let copy: Vm =
            serde_json::from_value(self.act(source, "copy", json!({ "name": target })).await?)?;
        self.say(format!("cp: created {} from {source}, address {}", copy.name, copy.address)).await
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
        let restart = flags.has("restart");
        let body = json!({
            "vcpu": vcpu, "memory_mib": memory, "disk_gib": disk, "nested": nested, "restart": restart,
        });
        let vm: Vm = serde_json::from_value(self.act(name, "resize", body).await?)?;
        self.say(match vm.hardware {
            Hardware::Current => format!("resize: {name} updated"),
            Hardware::RestartPending => {
                format!(
                    "resize: {name} updated; it keeps its old size until you run: restart {name}"
                )
            }
        })
        .await
    }

    async fn set_visibility(&self, name: &str, level: &str) -> Result<()> {
        self.act(name, "visibility", json!({ "visibility": level })).await?;
        let who: Value = self.get("/api/whoami").await?;
        let url =
            format!("https://{name}.{}/", who["instance_domain"].as_str().unwrap_or_default());
        let effect = match level {
            "off" => format!("{url} returns 404"),
            "private" => format!("{url} requires a login"),
            _ => format!("anyone can reach {url}"),
        };
        self.say(format!("visibility: {name} is now {level}; {effect}")).await
    }

    async fn share(&self, name: &str, with: Option<&str>, flags: &Flags) -> Result<()> {
        let revoke = flags.has("revoke");
        let level = flags.value("level").unwrap_or("connect");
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
                let body = json!({ "level": (!revoke).then_some(level) });
                self.client.call(self.user, Method::PUT, &format!("{base}/everyone"), body).await?;
            }
            Some(user) if revoke => {
                let path = format!("{base}/shares/{user}");
                self.client.call(self.user, Method::DELETE, &path, Value::Null).await?;
            }
            Some(user) => {
                let body = json!({ "user": user, "level": level });
                self.client.post(self.user, &format!("{base}/shares"), body).await?;
            }
        }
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
        let path = format!("/api/instances/{}/shares", self.find(name).await?.uuid);
        let shares: Shares = self.get(&path).await?;
        let everyone =
            shares.everyone.map(|level| ["(everyone)".into(), level.to_string(), "-".into()]);
        let users = shares.users.into_iter().map(|share| {
            [share.user, share.level.to_string(), share.created_at.0.date().to_string()]
        });
        let rows: Vec<_> = everyone.into_iter().chain(users).collect();
        if rows.is_empty() {
            return self.say(format!("share: {name} is shared with nobody")).await;
        }
        self.console.write(&table(["USER", "LEVEL", "SINCE"], rows)).await;
        Ok(())
    }

    async fn images(&self) -> Result<()> {
        let images: Vec<ImageStatus> = self.get("/api/images").await?;
        self.console.write(&image_table(&images)).await;
        Ok(())
    }

    async fn keys(&self) -> Result<()> {
        let keys: Vec<SshKey> = self.get("/api/ssh-keys").await?;
        if keys.is_empty() {
            return self.say("no keys; add one with: ssh-key add <public key>".into()).await;
        }
        let rows = keys.into_iter().map(|key| {
            [key.id.to_string(), key.fingerprint, key.comment, key.created_at.0.date().to_string()]
        });
        self.console.write(&table(["ID", "FINGERPRINT", "COMMENT", "ADDED"], rows)).await;
        Ok(())
    }

    async fn add_key(&mut self, argument: &str) -> Result<()> {
        let key = match argument {
            "" => self.console.read_until(|_| false).await,
            key => key.to_owned(),
        };
        let added =
            self.client.post(self.user, "/api/ssh-keys", json!({ "public_key": key })).await?;
        self.say(format!("ssh-key: added {}", added["fingerprint"].as_str().unwrap_or_default()))
            .await
    }

    async fn whoami(&self) -> Result<()> {
        let mut answer: Value = self.get("/api/whoami").await?;
        let user: User = serde_json::from_value(answer["user"].take())?;
        self.say(format!("name    {}\nemail   {}\nsubnet  {}", user.name, user.email, user.subnet))
            .await
    }
}

/// The image list, for `images` here and `bentod images`.
pub fn image_table(images: &[ImageStatus]) -> String {
    let short = |text: String| text.chars().take(14).collect::<String>();
    let mut rows = Vec::new();
    for image in images {
        if image.retired {
            rows.push([&*image.name, "-", "retired", "-", "-", "-"].map(str::to_owned));
        }
        for arch in &image.arches {
            let holders = arch
                .holders
                .iter()
                .map(|holder| format!("{} {}", holder.host, short(holder.checksum.to_string())));
            rows.push([
                image.name.clone(),
                arch.source.arch.to_string(),
                arch.source.url.clone(),
                arch.source.pinned.as_ref().map_or("no".into(), |pin| short(pin.to_string())),
                if arch.holders.is_empty() {
                    "none".into()
                } else {
                    holders.collect::<Vec<_>>().join(", ")
                },
                arch.older_instances.to_string(),
            ]);
        }
    }
    table(["IMAGE", "ARCH", "SOURCE", "PIN", "HOLDERS", "OLDER"], rows)
}

/// Aligns rows in columns, two spaces apart.
pub fn table<const N: usize>(
    header: [&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> String {
    let rows: Vec<[String; N]> = std::iter::once(header.map(str::to_owned)).chain(rows).collect();
    let mut text = String::new();
    for row in &rows {
        for (column, cell) in row.iter().enumerate() {
            let width = rows.iter().map(|row| row[column].chars().count()).max().unwrap_or(0);
            let last = column + 1 == N;
            let _ = if last { write!(text, "{cell}") } else { write!(text, "{cell:<width$}  ") };
        }
        text.push('\n');
    }
    text
}

fn ago(then: Option<Time>) -> String {
    let Some(then) = then else { return "never".into() };
    match (Time::now().0 - then.0).whole_minutes() {
        ..1 => "just now".into(),
        minutes @ 1..60 => format!("{minutes}m ago"),
        minutes @ 60..1440 => format!("{}h ago", minutes / 60),
        minutes => format!("{}d ago", minutes / 1440),
    }
}

// --------------------------------------------------------------- parsing

#[derive(Debug, Default)]
struct Flags {
    args: Vec<String>,
    /// A switch has an empty value.
    flags: HashMap<String, String>,
}

impl Flags {
    /// Flags can stand anywhere, as `--name value` or `--name=value`.
    fn parse(words: &[String], values: &[&str], switches: &[&str]) -> Result<Self> {
        let wrong = |message: String| -> anyhow::Error { UsageError(message).into() };
        let mut parsed = Self::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            let Some(flag) = word.strip_prefix("--") else {
                parsed.args.push(word.clone());
                continue;
            };
            let (name, inline) =
                flag.split_once('=').map_or((flag, None), |(name, v)| (name, Some(v)));
            let value = if switches.contains(&name) && inline.is_none() {
                String::new()
            } else if values.contains(&name) {
                let next = inline.or_else(|| words.next().map(String::as_str));
                next.ok_or_else(|| wrong(format!("--{name} needs a value")))?.to_owned()
            } else {
                return Err(wrong(format!("unknown flag --{flag}")));
            };
            parsed.flags.insert(name.to_owned(), value);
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
        let Some(text) = self.value("cpu") else { return Ok(0) };
        text.parse()
            .ok()
            .filter(|count| *count > 0)
            .with_context(|| format!("invalid value {text:?} for --cpu"))
    }
    /// In MiB, which is also the unit when none is given.
    fn memory(&self) -> Result<u64> {
        self.size("memory", |unit| match unit {
            "" | "M" | "MB" | "MIB" => Some(1),
            "G" | "GB" | "GIB" => Some(1024),
            _ => None,
        })
    }
    /// In GiB, which is also the unit when none is given.
    fn disk(&self) -> Result<u64> {
        self.size("disk", |unit| matches!(unit, "" | "G" | "GB" | "GIB").then_some(1))
    }

    fn size(&self, name: &str, unit: impl Fn(&str) -> Option<u64>) -> Result<u64> {
        let Some(text) = self.value(name) else { return Ok(0) };
        let upper = text.trim().to_ascii_uppercase();
        let digits = upper.find(|c: char| !c.is_ascii_digit()).unwrap_or(upper.len());
        let (number, suffix) = upper.split_at(digits);
        let size = number.parse::<u64>().ok().filter(|number| *number > 0);
        size.zip(unit(suffix.trim()))
            .and_then(|(number, unit)| number.checked_mul(unit))
            .with_context(|| {
                format!("invalid {name} size {text:?} (use a whole number of MiB or GiB)")
            })
    }
}

/// Splits a command into words as a shell does. SSH sends it as one string.
fn split_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), close) if open == close => quote = None,
            (None, '\'' | '"') => {
                quote = Some(character);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => word.get_or_insert_default().extend(characters.next()),
            (None, space) if space.is_whitespace() => words.extend(word.take()),
            (_, other) => word.get_or_insert_default().push(other),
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
        let flags = Flags::parse(
            &words("--cpu=4 web --nested --memory 2G"),
            &["cpu", "memory"],
            &["nested"],
        );
        let flags = flags.unwrap();
        assert_eq!(flags.args, ["web"]);
        assert_eq!((flags.cpu().unwrap(), flags.memory().unwrap()), (4, 2048));
        assert!(flags.has("nested") && !flags.has("force"));
        assert!(Flags::parse(&words("--what"), &[], &[]).is_err());
        assert!(Flags::parse(&words("--cpu"), &["cpu"], &[]).is_err());
    }

    #[test]
    fn sizes_take_units_and_refuse_nonsense() {
        let flags = |text: &str| Flags::parse(&words(text), &["memory", "disk"], &[]).unwrap();
        for (text, mib) in [("512", 512), ("512MiB", 512), ("4g", 4096), ("'2 GiB'", 2048)] {
            assert_eq!(flags(&format!("--memory {text}")).memory().unwrap(), mib);
        }
        for bad in ["0", "1.5G", "-1", "4T", "x", "99999999999999999999"] {
            assert!(flags(&format!("--memory={bad}")).memory().is_err(), "{bad}");
        }
        assert_eq!(flags("--disk 30G").disk().unwrap(), 30);
        assert!(flags("--disk 30M").disk().is_err());
    }

    #[test]
    fn tables_align() {
        let rows = [["a".to_owned(), "1".to_owned()], ["long".to_owned(), "2".to_owned()]];
        assert_eq!(table(["N", "V"], rows), "N     V\na     1\nlong  2\n");
    }
}
