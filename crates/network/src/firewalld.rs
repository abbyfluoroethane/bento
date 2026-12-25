//! The firewalld settings that let guest traffic cross between machines.
//!
//! A packet meets every base chain at a hook, and a reject anywhere is
//! final. firewalld rejects forwarded traffic by default, so on a machine
//! that runs it Bento's own table cannot admit a guest of another machine.
//! These settings make firewalld stand aside for the guest range. Bento's
//! table still decides which of that traffic passes.
//!
//! They name no interface, so a new user bridge needs no change here, and a
//! bridge that libvirt destroys and recreates loses nothing.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::apply::run_program;
use crate::{ApplyError, Ipv4Prefix, Result};

/// Holds the guest range as a source. firewalld then finds the policy for a
/// packet whose interfaces are in no zone. Its services are what the
/// `input` chain of Bento's table admits from a guest.
const ZONE: &str = "bento";
/// Admits forwarded packets only. Traffic to the host itself belongs to the
/// `HOST` zone, which `ANY` does not include.
const POLICY: &str = "bento-forward";
const SERVICES: [&str; 2] = ["http", "https"];

/// What [`Firewalld::ensure`] found or did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirewalldOutcome {
    /// firewalld is not installed or not running; there is nothing to do.
    NotRunning,
    Unchanged,
    /// The settings were written and firewalld was reloaded.
    Changed,
    /// An earlier attempt failed. A reload on every poll would drop the
    /// operator's runtime rules again and again, so there is one attempt
    /// for each start of the process.
    GaveUp,
}

/// Converges firewalld through `firewall-cmd`.
#[derive(Debug)]
pub struct Firewalld {
    pub program: PathBuf,
    failed: AtomicBool,
}

impl Default for Firewalld {
    fn default() -> Self {
        Self::new("firewall-cmd")
    }
}

impl Firewalld {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            failed: AtomicBool::new(false),
        }
    }

    /// Makes firewalld pass forwarded traffic of the guest range. When the
    /// running settings are already right it only reads.
    pub async fn ensure(&self, range: Ipv4Prefix) -> Result<FirewalldOutcome> {
        // Not installed, or installed and stopped.
        if self.run(&["--state"]).await.is_err() {
            return Ok(FirewalldOutcome::NotRunning);
        }
        if self.in_effect(range).await {
            self.failed.store(false, Ordering::Relaxed);
            return Ok(FirewalldOutcome::Unchanged);
        }
        if self.failed.swap(true, Ordering::Relaxed) {
            return Ok(FirewalldOutcome::GaveUp);
        }
        self.write(range).await?;
        if !self.in_effect(range).await {
            return Err(ApplyError::Failed {
                command: format!("{} --reload", self.program.display()),
                status: "exit status: 0".to_owned(),
                output: format!("the {ZONE} zone or the {POLICY} policy is not in effect"),
            }
            .into());
        }
        self.failed.store(false, Ordering::Relaxed);
        Ok(FirewalldOutcome::Changed)
    }

    /// Whether the running firewalld, not only its files, has the settings.
    async fn in_effect(&self, range: Ipv4Prefix) -> bool {
        let zone = self.run(&["--zone", ZONE, "--list-all"]).await;
        let policy = self.run(&["--policy", POLICY, "--list-all"]).await;
        let (Ok(zone), Ok(policy)) = (zone, policy) else {
            return false;
        };
        let range_text = range.to_string();
        has_words(&zone, "target", &["default"])
            && has_words(&zone, "sources", &[&range_text])
            && has_words(&zone, "services", &SERVICES)
            && has_words(&policy, "ingress-zones", &["ANY"])
            && has_words(&policy, "egress-zones", &["ANY"])
            && rules(range)
                .iter()
                .all(|rule| policy.lines().any(|line| line.trim() == rule))
    }

    /// Writes the permanent settings and reloads. A zone or a policy can
    /// only be created in the permanent settings, so a reload is the one way
    /// to put a new one in effect. Adding what is there already succeeds.
    async fn write(&self, range: Ipv4Prefix) -> Result<()> {
        let zones = self.run(&["--permanent", "--get-zones"]).await?;
        if !zones.split_whitespace().any(|zone| zone == ZONE) {
            self.run(&["--permanent", "--new-zone", ZONE]).await?;
        }
        let zone = ["--permanent", "--zone", ZONE];
        // An older DEPLOYING.md gave this zone the target ACCEPT, which
        // opened every port of the host to a source in the guest range.
        self.run_with(&zone, &["--set-target", "default"]).await?;
        self.run_with(&zone, &["--add-source", &range.to_string()])
            .await?;
        for service in SERVICES {
            self.run_with(&zone, &["--add-service", service]).await?;
        }

        let policies = self.run(&["--permanent", "--get-policies"]).await?;
        if !policies.split_whitespace().any(|policy| policy == POLICY) {
            self.run(&["--permanent", "--new-policy", POLICY]).await?;
        }
        let policy = ["--permanent", "--policy", POLICY];
        self.run_with(&policy, &["--add-ingress-zone", "ANY"])
            .await?;
        self.run_with(&policy, &["--add-egress-zone", "ANY"])
            .await?;
        // Before the zones, whose own target rejects.
        self.run_with(&policy, &["--set-priority", "-100"]).await?;
        for rule in rules(range) {
            self.run_with(&policy, &["--add-rich-rule", &rule]).await?;
        }
        self.run(&["--reload"]).await?;
        Ok(())
    }

    async fn run_with(&self, target: &[&str], change: &[&str]) -> Result<String> {
        self.run(&[target, change].concat()).await
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        // `--option=value`: a value that starts with a dash, such as a
        // priority, does not parse as a separate argument.
        let mut joined: Vec<String> = Vec::with_capacity(args.len());
        for arg in args {
            match joined.last_mut() {
                Some(last) if !arg.starts_with("--") => {
                    last.push('=');
                    last.push_str(arg);
                }
                _ => joined.push((*arg).to_owned()),
            }
        }
        let args: Vec<&str> = joined.iter().map(String::as_str).collect();
        let output = run_program(&self.program, &args, None).await?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }
}

/// To a guest, for a guest or a frontend of another machine, and from a
/// guest, for its egress and its packets to another machine. The spelling is
/// the one `--list-all` prints.
fn rules(range: Ipv4Prefix) -> [String; 2] {
    ["destination", "source"]
        .map(|side| format!("rule family=\"ipv4\" {side} address=\"{range}\" accept"))
}

/// Whether the `key: a b c` line of a `--list-all` output has every word.
fn has_words(listing: &str, key: &str, words: &[&str]) -> bool {
    listing
        .lines()
        .filter_map(|line| line.trim().split_once(':'))
        .find(|(name, _)| *name == key)
        .is_some_and(|(_, values)| {
            words
                .iter()
                .all(|word| values.split_whitespace().any(|value| value == *word))
        })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    fn range() -> Ipv4Prefix {
        "10.100.0.0/16".parse().unwrap()
    }

    /// A `firewall-cmd` that logs its arguments. It reports the settings as
    /// in effect once a reload has run, unless `broken`.
    fn fake(directory: &Path, broken: bool) -> Firewalld {
        let program = directory.join("firewall-cmd");
        let at = directory.display();
        let reload = if broken {
            "exit 0".to_owned()
        } else {
            format!("touch {at}/loaded")
        };
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
echo "$*" >> {at}/log
case "$*" in
--state) [ ! -e {at}/stopped ] ;;
--reload) {reload} ;;
"--permanent --get-zones") echo "public work" ;;
"--permanent --get-policies") echo "allow-host-ipv6" ;;
"--zone=bento --list-all")
    [ -e {at}/loaded ] || exit 112
    printf 'bento (active)\n  target: default\n  sources: 10.100.0.0/16\n  services: http https\n' ;;
"--policy=bento-forward --list-all")
    [ -e {at}/loaded ] || exit 140
    printf 'bento-forward (active)\n  ingress-zones: ANY\n  egress-zones: ANY\n  rich rules: \n'
    printf '\trule family="ipv4" destination address="10.100.0.0/16" accept\n'
    printf '\trule family="ipv4" source address="10.100.0.0/16" accept\n' ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        Firewalld::new(program)
    }

    fn log(directory: &Path) -> String {
        std::fs::read_to_string(directory.join("log")).unwrap_or_default()
    }

    #[tokio::test]
    async fn a_machine_without_firewalld_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let absent = Firewalld::new(directory.path().join("none"));
        assert_eq!(
            absent.ensure(range()).await.unwrap(),
            FirewalldOutcome::NotRunning
        );

        let stopped = fake(directory.path(), false);
        std::fs::write(directory.path().join("stopped"), "").unwrap();
        assert_eq!(
            stopped.ensure(range()).await.unwrap(),
            FirewalldOutcome::NotRunning
        );
        assert_eq!(log(directory.path()), "--state\n");
    }

    #[tokio::test]
    async fn the_settings_are_written_once_and_then_only_read() {
        let directory = tempfile::tempdir().unwrap();
        let firewalld = fake(directory.path(), false);
        assert_eq!(
            firewalld.ensure(range()).await.unwrap(),
            FirewalldOutcome::Changed
        );
        let text = log(directory.path());
        for line in [
            "--permanent --new-zone=bento",
            "--permanent --zone=bento --set-target=default",
            "--permanent --zone=bento --add-source=10.100.0.0/16",
            "--permanent --new-policy=bento-forward",
            "--permanent --policy=bento-forward --set-priority=-100",
            "--permanent --policy=bento-forward --add-rich-rule=rule family=\"ipv4\" source address=\"10.100.0.0/16\" accept",
            "--reload",
        ] {
            assert!(text.lines().any(|l| l == line), "no {line:?} in:\n{text}");
        }

        std::fs::remove_file(directory.path().join("log")).unwrap();
        assert_eq!(
            firewalld.ensure(range()).await.unwrap(),
            FirewalldOutcome::Unchanged
        );
        let text = log(directory.path());
        assert!(!text.contains("--permanent"), "{text}");
        assert!(!text.contains("--reload"), "{text}");
    }

    #[tokio::test]
    async fn a_failure_does_not_reload_on_every_poll() {
        let directory = tempfile::tempdir().unwrap();
        let firewalld = fake(directory.path(), true);
        assert!(firewalld.ensure(range()).await.is_err());
        assert_eq!(
            firewalld.ensure(range()).await.unwrap(),
            FirewalldOutcome::GaveUp
        );
        let reloads = log(directory.path())
            .lines()
            .filter(|line| *line == "--reload")
            .count();
        assert_eq!(reloads, 1);
    }

    #[test]
    fn a_listing_matches_whole_words_on_its_own_line() {
        let listing = "bento\n  target: ACCEPT\n  sources: 10.100.0.0/160\n  services: http\n";
        assert!(!has_words(listing, "target", &["default"]));
        assert!(!has_words(listing, "sources", &["10.100.0.0/16"]));
        assert!(!has_words(listing, "services", &["http", "https"]));
        assert!(has_words(listing, "services", &["http"]));
    }
}
