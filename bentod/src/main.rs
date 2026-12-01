//! The Bento binary. One binary holds every process as a subcommand
//! (SPEC 3): the control plane (`serve`), the HTTP proxy (`proxy`),
//! and the SSH frontend (`sshd`), plus the operator commands from SPEC 18.1.

mod adapters;
mod check;
mod firewall;
mod keys;
mod metrics;
mod netstate;
mod ops;
mod proxyd;
mod runnerd;
mod runners;
mod serve;
mod setup;
mod sshd;

#[cfg(test)]
mod test_fixtures;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

const DEFAULT_CONFIG_PATH: &str = "/etc/bento/bento.toml";

const COMMANDS: [(&str, &str); 12] = [
    (
        "serve",
        "run the control plane: database, policy, dashboard",
    ),
    ("runner", "run the host runner service on the underlay"),
    (
        "proxy",
        "run the HTTP proxy behind the TLS terminator: main port and 3000-9999",
    ),
    ("sshd", "run the SSH frontend on port 22"),
    (
        "fetch-images",
        "download, verify, and store allowlisted images",
    ),
    (
        "sync-images",
        "pull current allowlisted images onto every enabled runner",
    ),
    (
        "reconcile",
        "report disagreements between libvirt and the database",
    ),
    (
        "dump-db",
        "write a consistent database copy with the backup API",
    ),
    (
        "restore-db",
        "replace the database from a copy, keeping one of what it replaced",
    ),
    (
        "slots",
        "show runner slots, change the slot prefix, or give a slot away",
    ),
    (
        "images",
        "list images, current checksums, and stale instance counts",
    ),
    (
        "check",
        "list what this host needs before Bento runs, with a fix for each",
    ),
];

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_target(false)
        .init();
    std::process::exit(run(std::env::args_os().skip(1).collect()).await);
}

async fn run(args: Vec<OsString>) -> i32 {
    let (config_path, rest) = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            if error != UsageError::Help {
                eprintln!("bentod: {error}");
            }
            usage(&mut io::stderr());
            return 2;
        }
    };
    let Some((name, command_args)) = rest.split_first() else {
        usage(&mut io::stderr());
        return 2;
    };
    let Some(name) = name.to_str() else {
        eprintln!("bentod: command is not valid UTF-8");
        return 2;
    };
    let result = match name {
        "check" => return check::run_check(&config_path, command_args).await,
        "serve" => serve::run_serve(&config_path, command_args).await,
        "runner" => runnerd::run_runner(&config_path, command_args).await,
        "proxy" => proxyd::run_proxy(&config_path, command_args).await,
        "sshd" => sshd::run_sshd(&config_path, command_args).await,
        "fetch-images" => ops::run_fetch_images(&config_path, command_args).await,
        "sync-images" => ops::run_sync_images(&config_path, command_args).await,
        "reconcile" => ops::run_reconcile(&config_path, command_args).await,
        "dump-db" => ops::run_dump_db(&config_path, command_args).await,
        "restore-db" => ops::run_restore_db(&config_path, command_args).await,
        "images" => ops::run_images(&config_path, command_args).await,
        "slots" => ops::run_slots(&config_path, command_args).await,
        _ => {
            eprintln!("bentod: unknown command {name:?}\n");
            usage(&mut io::stderr());
            return 2;
        }
    };
    if let Err(error) = result {
        eprintln!("bentod {name}: {error:#}");
        1
    } else {
        0
    }
}

/// Why the command line did not parse.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum UsageError {
    /// `-h` or `--help`: print usage, no complaint.
    #[error("help requested")]
    Help,
    #[error("{0} needs a value")]
    MissingValue(String),
    #[error("unknown flag {0}")]
    UnknownFlag(String),
}

/// Reads the global flags that come before the command. `-config` is the
/// spelling installed systemd units use, so it stays an alias of `--config`.
fn parse_args(args: Vec<OsString>) -> Result<(PathBuf, Vec<OsString>), UsageError> {
    let mut config = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut rest = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        if text == "-h" || text == "--help" {
            return Err(UsageError::Help);
        }
        if text == "-config" || text == "--config" {
            config = iter
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| UsageError::MissingValue(text.to_string()))?;
            continue;
        }
        if let Some(value) = text
            .strip_prefix("--config=")
            .or_else(|| text.strip_prefix("-config="))
        {
            config = PathBuf::from(value);
            continue;
        }
        if text.starts_with('-') {
            return Err(UsageError::UnknownFlag(text.to_string()));
        }
        rest.push(arg);
        rest.extend(iter);
        break;
    }
    Ok((config, rest))
}

fn usage(writer: &mut dyn Write) {
    let _ = writeln!(
        writer,
        "Usage: bentod [--config PATH] <command> [arguments]"
    );
    let _ = writeln!(writer, "\nCommands:");
    for (name, summary) in COMMANDS {
        let _ = writeln!(writer, "  {name:<14} {summary}");
    }
    let _ = writeln!(
        writer,
        "\nFlags:\n  --config PATH  the configuration file (default {DEFAULT_CONFIG_PATH}); -config also works"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatch_exit_codes() {
        for (args, expected) in [
            (vec![], 2),
            (vec!["frobnicate"], 2),
            (vec!["serve"], 1),
            (vec!["runner"], 1),
            (vec!["proxy"], 1),
            (vec!["sshd"], 1),
            (vec!["fetch-images"], 1),
            (vec!["sync-images"], 1),
            (vec!["reconcile"], 1),
            (vec!["dump-db"], 1),
            (vec!["restore-db"], 1),
            (vec!["images"], 1),
            (vec!["-config", "/nonexistent/x.toml", "check"], 1),
            (vec!["--config", "/nonexistent/x.toml", "check"], 1),
            (vec!["--config=/nonexistent/x.toml", "check", "-x"], 2),
            (vec!["--config", "/nonexistent/x.toml", "serve"], 1),
            (vec!["--config"], 2),
            (vec!["-nope"], 2),
        ] {
            assert_eq!(
                run(args.into_iter().map(OsString::from).collect()).await,
                expected
            );
        }
    }

    #[test]
    fn both_config_spellings_name_the_path() {
        for flag in ["-config", "--config"] {
            let args = [flag, "/srv/b.toml", "serve", "-x"]
                .map(OsString::from)
                .to_vec();
            let (path, rest) = parse_args(args).unwrap();
            assert_eq!(path, PathBuf::from("/srv/b.toml"));
            assert_eq!(rest, [OsString::from("serve"), OsString::from("-x")]);
        }
    }

    #[test]
    fn rustls_provider_supports_the_production_client_path() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let _client = reqwest::Client::new();
        let _images_client = bento_images::ReqwestClient::default();
    }
}
