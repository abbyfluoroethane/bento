//! The command line served over the SSH frontend (SPEC 18.1).
//!
//! The form is `ssh bento.example.org <command> [arguments]`. Every
//! command receives an already-authenticated user and explicit I/O handles;
//! this crate never reads the local process argument vector.

mod backend;
mod info;
mod instance;
mod parse;

pub use backend::{BackendError, CreateRequest, Lifecycle, ReadWrite, ResizeRequest, Store};

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use bento_store::Error as StoreError;
use bento_types::{Clock, Instance, SystemClock, User};

use parse::format_cooldown;

/// Configuration for the command line.
#[derive(Clone)]
pub struct Options {
    /// The control plane's domain, for example `bento.foid.space`. It
    /// appears in help text, rename confirmations, and SSH hints.
    pub domain: Option<String>,
    /// The domain an instance publishes under, for example `foid.space`.
    /// Instance URLs in command output use this (SPEC 10.1).
    pub instance_domain: String,
    /// Names an instance may not take (SPEC 10.4).
    pub reserved_names: Vec<String>,
    /// The image `new` uses when `--image` is absent. `None` makes the flag
    /// mandatory.
    pub default_image: Option<String>,
    /// Default vCPU count for `new` when its flag is absent.
    pub default_vcpu: u32,
    /// Default memory for `new` when its flag is absent.
    pub default_memory_mib: u64,
    /// Default disk size for `new` when its flag is absent.
    pub default_disk_gib: u64,
    /// The operator cooldown setting (SPEC 10.2), used in messages only; the
    /// store enforces it. Zero means no cooldown.
    pub name_cooldown: Duration,
    /// Time source for last-use formatting.
    /// Time source for last-use rendering; tests fix it.
    pub clock: Arc<dyn Clock>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            domain: None,
            instance_domain: String::new(),
            reserved_names: Vec::new(),
            default_image: None,
            default_vcpu: bento_config::defaults::VCPU,
            default_memory_mib: bento_config::defaults::MEMORY_MIB,
            default_disk_gib: bento_config::defaults::DISK_GIB,
            name_cooldown: bento_config::defaults::NAME_COOLDOWN,
            clock: Arc::new(SystemClock),
        }
    }
}

/// Every command of SPEC 18.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Ls,
    New,
    Rm,
    Start,
    Stop,
    Restart,
    Rename,
    Cp,
    Resize,
    Console,
    Port,
    Visibility,
    Share,
    Images,
    SshKey,
    Whoami,
}

impl Command {
    /// In help-screen order.
    const ALL: [Command; 16] = [
        Self::Ls,
        Self::New,
        Self::Rm,
        Self::Start,
        Self::Stop,
        Self::Restart,
        Self::Rename,
        Self::Cp,
        Self::Resize,
        Self::Console,
        Self::Port,
        Self::Visibility,
        Self::Share,
        Self::Images,
        Self::SshKey,
        Self::Whoami,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Ls => "ls",
            Self::New => "new",
            Self::Rm => "rm",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Rename => "rename",
            Self::Cp => "cp",
            Self::Resize => "resize",
            Self::Console => "console",
            Self::Port => "port",
            Self::Visibility => "visibility",
            Self::Share => "share",
            Self::Images => "images",
            Self::SshKey => "ssh-key",
            Self::Whoami => "whoami",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.name() == name)
    }

    /// The help line: usage and description.
    fn help(self) -> (&'static str, &'static str) {
        match self {
            Self::Ls => ("ls", "list your instances"),
            Self::New => (
                "new <name> [--image --arch --memory --cpu --disk --nested --no-ksm]",
                "create an instance",
            ),
            Self::Rm => ("rm <name> [--force]", "delete an instance"),
            Self::Start => ("start <name>", "start a stopped instance"),
            Self::Stop => ("stop <name>", "stop a running instance"),
            Self::Restart => ("restart <name>", "restart an instance"),
            Self::Rename => ("rename <old> <new>", "rename an instance"),
            Self::Cp => ("cp <source> <target>", "copy a stopped instance"),
            Self::Resize => (
                "resize <name> [--memory --cpu --disk --nested|--no-nested] [--restart]",
                "change instance resources",
            ),
            Self::Console => ("console <name>", "attach to the serial console"),
            Self::Port => ("port <name> <port>", "set the default HTTP port"),
            Self::Visibility => (
                "visibility <name> <off|private|public>",
                "set who can reach the instance URL",
            ),
            Self::Share => (
                "share [--revoke] [--everyone] [--level <visit|connect|manage>] <name> [<user>]",
                "grant, revoke, or list access",
            ),
            Self::Images => ("images", "list the allowed images"),
            Self::SshKey => ("ssh-key [add|list|remove]", "manage your SSH keys"),
            Self::Whoami => ("whoami", "show your account"),
        }
    }
}

/// Indent of every command line on the help screen.
const HELP_INDENT: &str = "  ";

/// Width of the usage column, so descriptions line up at one column.
const HELP_USAGE_WIDTH: usize = 35;

/// Executes commands for one authenticated user at a time.
pub struct Cli {
    store: Arc<dyn Store>,
    lifecycle: Arc<dyn Lifecycle>,
    options: Options,
}

impl Cli {
    /// Builds a CLI over the data layer and lifecycle actions.
    pub fn new(store: Arc<dyn Store>, lifecycle: Arc<dyn Lifecycle>, options: Options) -> Self {
        Self {
            store,
            lifecycle,
            options,
        }
    }

    /// Executes one SSH command line and returns `0` on success, `1` on
    /// failure, or `2` on a usage error.
    pub async fn run(
        &self,
        user: User,
        args: &[String],
        stdin: &mut (dyn Read + Send),
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> i32 {
        let Some((name, rest)) = args.split_first().filter(|(name, _)| *name != "help") else {
            self.help(stdout);
            return 0;
        };
        let mut env = Env {
            user,
            args: rest,
            input: stdin,
            out: stdout,
            err: stderr,
        };
        let Some(command) = Command::parse(name) else {
            let _ = writeln!(
                env.err,
                "bento: unknown command {name:?}; run \"help\" for the command list"
            );
            return 2;
        };
        match command {
            Command::Ls => self.ls(&mut env).await,
            Command::New => self.new_command(&mut env).await,
            Command::Rm => self.rm(&mut env).await,
            Command::Start => self.start(&mut env).await,
            Command::Stop => self.stop(&mut env).await,
            Command::Restart => self.restart(&mut env).await,
            Command::Rename => self.rename(&mut env).await,
            Command::Cp => self.copy(&mut env).await,
            Command::Resize => self.resize(&mut env).await,
            Command::Console => self.console(&mut env).await,
            Command::Port => self.port(&mut env).await,
            Command::Visibility => self.visibility(&mut env).await,
            Command::Share => self.share(&mut env).await,
            Command::Images => self.images(&mut env).await,
            Command::SshKey => self.ssh_key(&mut env).await,
            Command::Whoami => self.whoami(&mut env).await,
        }
    }

    fn help(&self, writer: &mut dyn Write) {
        let host = self.ssh_host();
        let _ = write!(
            writer,
            "bento — usage: ssh {host} <command> [arguments]\n\n"
        );
        let width = HELP_USAGE_WIDTH;
        for (usage, description) in Command::ALL.map(Command::help) {
            if usage.len() <= width {
                let _ = writeln!(writer, "{HELP_INDENT}{usage:<width$}{description}");
            } else {
                // Too wide for the column, so the description goes on its own
                // line, kept at the same column as every other one.
                let _ = writeln!(writer, "{HELP_INDENT}{usage}");
                let _ = writeln!(writer, "{HELP_INDENT}{:<width$}{description}", "");
            }
        }
    }

    async fn resolve(&self, env: &mut Env<'_>, name: &str) -> Option<Instance> {
        let instance = match self.store.instance_by_name(name).await {
            Ok(instance) => instance,
            Err(_) => {
                env.access_denied(name);
                return None;
            }
        };
        if instance.owner_id == env.user.id {
            return Some(instance);
        }
        match self.store.has_access(instance.uuid, env.user.id).await {
            Ok(true) => Some(instance),
            Ok(false) => {
                env.access_denied(name);
                None
            }
            Err(error) => {
                env.fail(error);
                None
            }
        }
    }

    /// Resolves an instance the user may change: the owner, or a user with
    /// a `manage` share (SPEC 13.6). A user who can only connect is told
    /// what is missing.
    async fn resolve_managed(&self, env: &mut Env<'_>, name: &str) -> Option<Instance> {
        let instance = self.resolve(env, name).await?;
        if instance.owner_id == env.user.id {
            return Some(instance);
        }
        match self.store.access_for(instance.uuid, env.user.id).await {
            Ok(Some(bento_types::Access::Manage)) => Some(instance),
            Ok(_) => {
                let _ = writeln!(
                    env.err,
                    "bento: you need manage access to {name} to run this command"
                );
                None
            }
            Err(error) => {
                env.fail(error);
                None
            }
        }
    }

    /// Resolves an instance for what only its owner may do: delete it and
    /// change its shares (SPEC 13.6).
    async fn resolve_owned(&self, env: &mut Env<'_>, name: &str) -> Option<Instance> {
        let instance = self.resolve(env, name).await?;
        if instance.owner_id != env.user.id {
            let _ = writeln!(
                env.err,
                "bento: only the owner of {name} may run this command"
            );
            return None;
        }
        Some(instance)
    }

    fn ssh_host(&self) -> &str {
        self.options.domain.as_deref().unwrap_or("bento")
    }

    /// The published URL of an instance. This follows the instance domain,
    /// not the control plane's own domain (SPEC 10.1): `ssh_host` is the one
    /// that stays on `base_domain`.
    fn instance_url(&self, name: &str) -> String {
        format!("https://{name}.{}/", self.options.instance_domain)
    }
}

struct Env<'a> {
    user: User,
    args: &'a [String],
    input: &'a mut (dyn Read + Send),
    out: &'a mut (dyn Write + Send),
    err: &'a mut (dyn Write + Send),
}

impl Env<'_> {
    fn usage(&mut self, message: &str) -> i32 {
        let _ = writeln!(self.err, "usage: {message}");
        2
    }

    fn fail(&mut self, error: BackendError) -> i32 {
        if let BackendError::Store(error) = &error {
            match error {
                StoreError::NameCooldown { name, remaining } => {
                    let _ = writeln!(
                        self.err,
                        "bento: the name {name:?} was released by another user and is in cooldown; try again in {}",
                        format_cooldown(*remaining)
                    );
                    return 1;
                }
                StoreError::Capacity {
                    resource,
                    used,
                    requested,
                    limit,
                } => {
                    let _ = writeln!(
                        self.err,
                        "bento: the host has no room: the {resource} limit is {limit}, {used} provisioned, {requested} requested"
                    );
                    return 1;
                }
                StoreError::SshKeyTaken => {
                    let _ = writeln!(self.err, "bento: that SSH key is already registered");
                    return 1;
                }
                StoreError::NameTaken => {
                    let _ = writeln!(
                        self.err,
                        "bento: that name is taken by an existing instance"
                    );
                    return 1;
                }
                _ => {}
            }
        }
        let _ = writeln!(self.err, "bento: {}", bento_types::error_chain(&error));
        1
    }

    /// Reports a refusal that has no error type behind it.
    fn fail_message(&mut self, message: impl fmt::Display) -> i32 {
        let _ = writeln!(self.err, "bento: {message}");
        1
    }

    fn access_denied(&mut self, name: &str) -> i32 {
        let _ = writeln!(self.err, "bento: no such instance or no access: {name}");
        1
    }
}

fn is_not_found(error: &BackendError) -> bool {
    matches!(error, BackendError::Store(StoreError::NotFound))
}

fn confirm(input: &mut dyn Read, out: &mut dyn Write, prompt: &str) -> bool {
    let _ = write!(out, "{prompt}");
    let mut line = String::new();
    let _ = BufReader::new(input).read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn render_table(writer: &mut dyn Write, rows: &[Vec<String>]) {
    if rows.is_empty() {
        return;
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0; columns];
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            let _ = write!(writer, "{cell}");
            if index + 1 < row.len() {
                let padding = widths[index] - cell.chars().count() + 2;
                let _ = write!(writer, "{}", " ".repeat(padding));
            }
        }
        let _ = writeln!(writer);
    }
}

#[cfg(test)]
mod tests;
