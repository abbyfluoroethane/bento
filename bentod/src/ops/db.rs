//! `dump-db` and `restore-db`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use bento_store::{Replaced, Store, restore_file};
use time::macros::format_description;

use crate::setup::load_config;

/// A UTC timestamp for file names.
fn stamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .expect("fixed UTC timestamp format")
}

/// Writes a consistent database copy with SQLite's backup API.
/// A direct file copy of a WAL database is unsafe.
///
/// It never migrates the live database. An install makes its copy while the
/// old `serve` still runs, and the binary that makes it can be newer than
/// that `serve`.
pub(crate) async fn run_dump_db(config: &Path, args: &[OsString]) -> Result<()> {
    let cfg = load_config(config)?;
    let destination = args.first().map_or_else(
        || PathBuf::from(format!("bento-{}.db", stamp())),
        PathBuf::from,
    );
    let store = if Path::new(&cfg.db_path).exists() {
        Store::open_read_only(&cfg.db_path).await
    } else {
        // Installed and never started. An empty database is the honest copy.
        Store::open(&cfg.db_path).await
    }
    .with_context(|| format!("open database {}", cfg.db_path))?;
    let result = store.dump_db(&destination).await.map_err(Into::into);
    if result.is_ok() {
        println!(
            "wrote a consistent copy of {} to {}",
            cfg.db_path,
            destination.display()
        );
    }
    if let Err(error) = store.close().await {
        tracing::warn!(%error, "closing database");
    }
    result
}

/// Replaces the database from a copy and keeps what it
/// replaces. It does not open the live database as this build's own, so it
/// also works on one that a newer build migrated, as in a rollback, and on
/// a damaged one.
pub(crate) async fn run_restore_db(config: &Path, args: &[OsString]) -> Result<()> {
    let Some(source) = args.first().map(PathBuf::from) else {
        anyhow::bail!("restore-db needs the database to restore from");
    };
    let cfg = load_config(config)?;
    let aside = PathBuf::from(format!("{}.before-restore-{}", cfg.db_path, stamp()));
    let replaced = restore_file(&cfg.db_path, &source, &aside).await?;
    match replaced {
        Replaced::Copied => println!("copied {} to {}", cfg.db_path, aside.display()),
        Replaced::MovedAside => println!(
            "{} is damaged; moved it to {}",
            cfg.db_path,
            aside.display()
        ),
        Replaced::Missing => println!("there was no database at {}", cfg.db_path),
    }
    println!("restored {} from {}", cfg.db_path, source.display());
    println!("stop the bentod units before a restore and start them after it");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::test_support::write_test_config;

    #[tokio::test]
    async fn dump_db_command() {
        let (dir, config) = write_test_config();
        let destination = dir.path().join("backup.db");
        run_dump_db(&config, &[destination.clone().into_os_string()])
            .await
            .unwrap();
        assert!(std::fs::metadata(&destination).unwrap().len() > 0);
        assert!(
            run_dump_db(&config, &[destination.into_os_string()])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn restore_db_command() {
        let (_dir, config) = write_test_config();
        let output_directory = tempfile::tempdir().unwrap();
        let backup = output_directory.path().join("backup.db");
        run_dump_db(&config, &[backup.clone().into_os_string()])
            .await
            .unwrap();

        run_restore_db(&config, &[backup.into_os_string()])
            .await
            .unwrap();
        // The copy the restore took of what it replaced.
        let db = std::fs::read_to_string(&config)
            .unwrap()
            .lines()
            .find_map(|line| {
                line.split_once('=')
                    .filter(|(key, _)| key.trim() == "db_path")
                    .map(|(_, value)| value.trim().trim_matches('\"').to_owned())
            })
            .expect("db_path");
        let parent = Path::new(&db).parent().unwrap();
        let aside = std::fs::read_dir(parent)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".before-restore-")
            });
        assert!(aside, "a restore keeps a copy of what it replaced");

        assert!(run_restore_db(&config, &[]).await.is_err());
    }
}
