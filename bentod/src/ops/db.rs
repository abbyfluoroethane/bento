//! `dump-db` and `restore-db` (SPEC 16.3, 16.4).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Result;
use time::macros::format_description;

use crate::setup::App;

/// A UTC timestamp for file names.
fn stamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .expect("fixed UTC timestamp format")
}

/// Writes a consistent database copy with SQLite's backup API (SPEC 16.3).
/// A direct file copy of a WAL database is unsafe.
pub(crate) async fn run_dump_db(config: &Path, args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let destination = args.first().map_or_else(
        || PathBuf::from(format!("bento-{}.db", stamp())),
        PathBuf::from,
    );
    let result = app.store.dump_db(&destination).await.map_err(Into::into);
    if result.is_ok() {
        println!(
            "wrote a consistent copy of {} to {}",
            app.cfg.db_path,
            destination.display()
        );
    }
    app.close().await;
    result
}

/// Replaces the database from a copy (SPEC 16.4).
pub(crate) async fn run_restore_db(config: &Path, args: &[OsString]) -> Result<()> {
    let Some(source) = args.first().map(PathBuf::from) else {
        anyhow::bail!("restore-db needs the database to restore from");
    };
    let app = App::new(config).await?;
    let result = restore(&app, &source).await;
    app.close().await;
    result
}

/// Copies the live database aside, then replaces it (SPEC 16.4). A restore
/// throws data away, so the safety copy comes first.
async fn restore(app: &App, source: &Path) -> Result<()> {
    let aside = PathBuf::from(format!("{}.before-restore-{}", app.cfg.db_path, stamp()));
    app.store.dump_db(&aside).await?;
    println!("copied {} to {}", app.cfg.db_path, aside.display());

    app.store.restore_db(source).await?;
    println!("restored {} from {}", app.cfg.db_path, source.display());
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
