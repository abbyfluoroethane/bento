//! Operator commands (SPEC 18.2).

mod db;
mod images;
mod slots;

use std::ffi::OsString;
use std::path::Path;

use anyhow::Result;

use crate::setup::{App, shutdown_signal};

pub(crate) use db::{run_dump_db, run_restore_db};
pub(crate) use images::{run_fetch_images, run_images, run_sync_images, sync_image_allowlist};
pub(crate) use slots::run_slots;

/// Reports disagreement between libvirt and the database (SPEC 8.3). It
/// changes nothing; an operator corrects the discrepancy by hand.
pub(crate) async fn run_reconcile(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = async {
        let hypervisor = app.connect_libvirt().await?;
        // Compare local libvirt with only this machine's rows (SPEC 8.3).
        let host = app.local_host().await?;
        let manager = app.manager(hypervisor.clone(), host.id)?;
        let report = tokio::select! {
            report = manager.reconcile() => report?,
            () = shutdown_signal() => return Ok(()),
        };
        if report.is_empty() {
            println!("libvirt and the database agree");
        }
        if !report.domains_without_rows.is_empty() {
            println!("domains without a database row:");
            for domain in report.domains_without_rows {
                println!("  {} ({}, {})", domain.name, domain.uuid, domain.state);
            }
        }
        if !report.rows_without_domains.is_empty() {
            println!("database rows without a libvirt domain:");
            for instance in report.rows_without_domains {
                println!(
                    "  {} ({}, desired {})",
                    instance.name, instance.uuid, instance.desired_state
                );
            }
        }
        hypervisor.close().await?;
        Ok(())
    }
    .await;
    app.close().await;
    result
}

#[cfg(test)]
mod test_support {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    pub(crate) fn write_test_config() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        for child in ["images", "storage"] {
            std::fs::create_dir(dir.path().join(child)).unwrap();
        }
        let path = dir.path().join("bento.toml");
        std::fs::write(
            &path,
            format!(
                "base_domain = \"bento.example.org\"\n\
                 db_path = {:?}\nimage_dir = {:?}\nstorage_dir = {:?}\nkey_dir = {:?}\n\
                 [[images]]\nname = \"debian-13\"\nurl = \"https://example.test/debian-13.qcow2\"\n",
                dir.path().join("bento.db"),
                dir.path().join("images"),
                dir.path().join("storage"),
                dir.path().join("keys")
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        (dir, path)
    }
}
