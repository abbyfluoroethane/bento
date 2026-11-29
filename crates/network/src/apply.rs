use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::{Result, Ruleset};

/// The one table Bento owns (SPEC 6.3).
const BENTO_TABLE: &str = "bento";

/// A failed `nft`, `ip`, or `sysctl` invocation.
#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("run {command}")]
    Io {
        command: String,
        #[source]
        source: std::io::Error,
    },
    #[error("write to {command}: {source}: {output}")]
    Write {
        command: String,
        output: String,
        source: std::io::Error,
    },
    #[error("{command} failed ({status}): {output}")]
    Failed {
        command: String,
        status: String,
        output: String,
    },
}

/// Applies a complete nftables ruleset atomically. The real one runs
/// `nft`; tests use a fake.
#[async_trait]
pub trait Applier: Send + Sync {
    async fn apply_ruleset(&self, ruleset: &str) -> std::result::Result<(), ApplyError>;
}

/// Feeds the ruleset to `nft -f -`. The text deletes and redefines the
/// Bento table, and nft applies a file as one transaction, so the reload
/// is atomic (SPEC 6.3).
#[derive(Debug, Clone)]
pub struct NftApplier {
    pub program: PathBuf,
}

impl Default for NftApplier {
    fn default() -> Self {
        Self {
            program: "nft".into(),
        }
    }
}

#[async_trait]
impl Applier for NftApplier {
    async fn apply_ruleset(&self, ruleset: &str) -> std::result::Result<(), ApplyError> {
        run_program(&self.program, &["-f", "-"], Some(ruleset.as_bytes())).await?;
        Ok(())
    }
}

impl NftApplier {
    /// Names the other tables' forward-hook base chains.
    ///
    /// A packet meets every base chain at a hook and a `drop` anywhere is
    /// final, so Bento's table cannot pass what another table rejects.
    /// Across machines (MULTI-NODE 8.4) that looks exactly like a missing
    /// route; naming the table gives the operator something to act on.
    pub async fn foreign_forward_filters(&self) -> Result<Vec<String>> {
        let output = run_program(&self.program, &["-j", "list", "chains"], None).await?;
        Ok(parse_forward_filters(&String::from_utf8_lossy(&output)))
    }
}

/// Reads `nft -j list chains` and returns `family table chain` for every
/// forward-hook base chain outside Bento's own table. Unreadable output
/// names nothing: the check is advice and must not stop an apply.
fn parse_forward_filters(json: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let items = value
        .get("nftables")
        .and_then(|v| v.as_array())
        .map_or(&[][..], Vec::as_slice);
    let mut found: Vec<String> = items
        .iter()
        .filter_map(|item| item.get("chain"))
        .filter(|chain| chain.get("hook").and_then(|v| v.as_str()) == Some("forward"))
        .filter_map(|chain| {
            let field = |key| chain.get(key).and_then(|v| v.as_str()).unwrap_or("");
            (field("table") != BENTO_TABLE)
                .then(|| format!("{} {} {}", field("family"), field("table"), field("name")))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Renders the ruleset and applies it as one atomic full-table reload
/// (SPEC 6.3). Call it on every policy change; a partial update leaves a
/// window with the wrong policy.
pub async fn reload<A: Applier + ?Sized>(applier: &A, ruleset: &Ruleset) -> Result<()> {
    let text = ruleset.render()?;
    applier.apply_ruleset(&text).await?;
    Ok(())
}

/// Runs a program to completion and returns its stdout. Failure carries
/// the combined output so the operator sees nft's or ip's own message.
pub(crate) async fn run_program(
    program: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> std::result::Result<Vec<u8>, ApplyError> {
    let command = format!("{} {}", program.display(), args.join(" "));
    let io_error = |source| ApplyError::Io {
        command: command.clone(),
        source,
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(io_error)?;

    let written = match (stdin, child.stdin.take()) {
        (Some(bytes), Some(mut pipe)) => {
            let result = pipe.write_all(bytes).await;
            match result {
                Ok(()) => pipe.shutdown().await,
                Err(error) => Err(error),
            }
        }
        _ => Ok(()),
    };
    let output = child.wait_with_output().await.map_err(io_error)?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if let Err(source) = written {
        return Err(ApplyError::Write {
            command,
            output: combined.trim().to_owned(),
            source,
        });
    }
    if !output.status.success() {
        return Err(ApplyError::Failed {
            command,
            status: output.status.to_string(),
            output: combined.trim().to_owned(),
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::nftables::tests::two_user_ruleset;

    #[derive(Default)]
    struct FakeApplier {
        applied: Mutex<Vec<String>>,
        fail: bool,
    }

    #[async_trait]
    impl Applier for FakeApplier {
        async fn apply_ruleset(&self, ruleset: &str) -> std::result::Result<(), ApplyError> {
            self.applied.lock().unwrap().push(ruleset.to_owned());
            if self.fail {
                Err(ApplyError::Failed {
                    command: "nft".into(),
                    status: "exit status: 1".into(),
                    output: "nft exploded".into(),
                })
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn foreign_forward_chains_are_named_and_bentos_own_is_not() {
        // From a Fedora machine running firewalld and libvirt.
        let json = r#"{"nftables":[
          {"metainfo":{"version":"1.1.1"}},
          {"chain":{"family":"ip","table":"libvirt_network","name":"forward",
                    "handle":1,"type":"filter","hook":"forward","prio":0,"policy":"accept"}},
          {"chain":{"family":"ip","table":"filter","name":"FORWARD",
                    "handle":2,"type":"filter","hook":"forward","prio":0,"policy":"accept"}},
          {"chain":{"family":"inet","table":"bento","name":"forward",
                    "handle":3,"type":"filter","hook":"forward","prio":0,"policy":"drop"}},
          {"chain":{"family":"inet","table":"bento","name":"output",
                    "handle":4,"type":"filter","hook":"output","prio":0,"policy":"accept"}},
          {"chain":{"family":"inet","table":"firewalld","name":"filter_FORWARD",
                    "handle":5,"type":"filter","hook":"forward","prio":10,"policy":"accept"}}
        ]}"#;
        assert_eq!(
            parse_forward_filters(json),
            [
                "inet firewalld filter_FORWARD",
                "ip filter FORWARD",
                "ip libvirt_network forward",
            ]
        );
    }

    #[test]
    fn unreadable_chain_output_names_nothing() {
        for text in ["", "not json", "{}", r#"{"nftables":{}}"#] {
            assert!(parse_forward_filters(text).is_empty(), "{text:?}");
        }
    }

    #[tokio::test]
    async fn reload_applies_the_rendered_text() {
        let fake = FakeApplier::default();
        reload(&fake, &two_user_ruleset()).await.unwrap();
        assert_eq!(
            *fake.applied.lock().unwrap(),
            [two_user_ruleset().render().unwrap()]
        );
    }

    #[tokio::test]
    async fn a_render_error_never_reaches_the_applier() {
        let mut bad = two_user_ruleset();
        bad.users[0].network.bridge = "no good".to_owned();
        let fake = FakeApplier::default();
        assert!(reload(&fake, &bad).await.is_err());
        assert!(fake.applied.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_applier_error_is_returned() {
        let fake = FakeApplier {
            fail: true,
            ..Default::default()
        };
        let error = reload(&fake, &two_user_ruleset()).await.unwrap_err();
        assert!(matches!(error, crate::Error::Apply(_)), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nft_applier_feeds_stdin_and_reports_stderr() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let ok = script("nft-ok", "#!/bin/sh\ncat > \"$0.stdin\"\n");
        let applier = NftApplier {
            program: ok.clone(),
        };
        applier
            .apply_ruleset("table inet bento {\n}\n")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{}.stdin", ok.display())).unwrap(),
            "table inet bento {\n}\n"
        );

        let fail = script("nft-fail", "#!/bin/sh\necho 'syntax error' >&2\nexit 1\n");
        let error = NftApplier { program: fail }
            .apply_ruleset("bogus")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("syntax error"), "{error}");
    }
}
