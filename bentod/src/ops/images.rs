//! Image commands: fetch, sync to runners, and list (SPEC 7, 18.1).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use bento_types::{Image, ImageSource};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::runners::{ImageSync, LeaseSource};
use crate::setup::{App, shutdown_signal};

const IMAGE_SYNC_LEASE_TTL: Duration = Duration::from_secs(31 * 60);

/// Makes the stored allowlist equal the configured one (SPEC 7.1).
pub(crate) async fn sync_image_allowlist(app: &App) -> Result<()> {
    for entry in app.cfg.images.iter().filter(|entry| entry.legacy_form) {
        tracing::warn!(
            image = %entry.name,
            "url and pinned_checksum are deprecated; move them under [[images.sources]] with an arch"
        );
    }
    let images = app
        .cfg
        .images
        .iter()
        .map(|entry| Image {
            name: entry.name.clone(),
            sources: entry
                .sources
                .iter()
                .map(|source| ImageSource {
                    arch: source.arch,
                    url: source.url.clone(),
                    pinned: source.pinned.clone(),
                })
                .collect(),
        })
        .collect();
    app.store
        .sync_allowlist(images)
        .await
        .context("sync the image allowlist")
}

/// Downloads, verifies, and stores each allowlisted image for this machine's
/// architecture, then collects unreferenced versions (SPEC 7.3, 7.5).
pub(crate) async fn run_fetch_images(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = async {
        sync_image_allowlist(&app).await?;
        let host = app.local_host().await?;
        let arch =
            bento_types::Arch::host().context("this machine's architecture is not supported")?;
        let images = app.image_store(host.id);
        tokio::select! {
            result = images.fetch_images(arch) => Ok(result?),
            () = shutdown_signal() => Ok(()),
        }
    }
    .await;
    app.close().await;
    result
}

/// Pulls what each allowlist source serves now on every enabled runner.
pub(crate) async fn run_sync_images(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = sync_images(&app).await;
    app.close().await;
    result
}

async fn sync_images(app: &App) -> Result<()> {
    sync_image_allowlist(app).await?;
    app.register_runners().await?;

    // A running `serve` holds the lease. Speak under it, as `sshd` does,
    // rather than take a second one and raise the epoch (SPEC 15.4).
    let held = app
        .store
        .lease()
        .await?
        .filter(|lease| lease.expires_at > time::OffsetDateTime::now_utc());
    if held.is_some() {
        let source = LeaseSource::Current(app.store.clone());
        return tokio::select! {
            result = sync_images_with_lease(app, source) => result,
            () = shutdown_signal() => Ok(()),
        };
    }

    let holder_id = bento_types::InstanceId::random().to_string();
    let lease = app
        .store
        .acquire_lease(holder_id.clone(), IMAGE_SYNC_LEASE_TTL)
        .await
        .context("acquire the controller lease for image sync")?;
    let (_, lease_receiver) = watch::channel(lease);
    let result = tokio::select! {
        result = sync_images_with_lease(app, LeaseSource::Held(lease_receiver)) => result,
        () = shutdown_signal() => Ok(()),
    };
    let release = app.store.release_lease(holder_id).await;
    result?;
    release.context("release the controller lease after image sync")?;
    Ok(())
}

async fn sync_images_with_lease(app: &App, lease: LeaseSource) -> Result<()> {
    let hosts = app
        .store
        .hosts()
        .await?
        .into_iter()
        .filter(|host| host.enabled && host.endpoint.is_some())
        .collect::<Vec<_>>();
    let images = app.store.images().await?;
    let sync = ImageSync::new(app.store.clone(), lease);
    let mut tasks = JoinSet::new();
    for image in &images {
        for host in &hosts {
            let (sync, image, host) = (sync.clone(), image.clone(), host.clone());
            tasks.spawn(async move {
                // `None` makes the runner fetch the source again: the operator's
                // update action (SPEC 7.3).
                let result = sync.ensure(&host, &image, None).await;
                (image.name, host.name, result)
            });
        }
    }

    // Image, then machine, to what it answered.
    let mut reports = BTreeMap::<String, BTreeMap<String, Option<bento_types::Checksum>>>::new();
    let mut failures = Vec::new();
    while let Some(task) = tasks.join_next().await {
        match task {
            Ok((image_name, host_name, Ok(report))) => {
                reports
                    .entry(image_name)
                    .or_default()
                    .insert(host_name, report.map(|report| report.checksum));
            }
            Ok((image_name, host_name, Err(error))) => {
                failures.push(format!("{image_name} on {host_name}: {error}"));
            }
            Err(error) => failures.push(format!("image sync task: {error}")),
        }
    }

    for image in &images {
        println!("{}", image.name);
        let answers = reports.get(&image.name);
        for host in &hosts {
            let arch = app
                .store
                .host_observation(host.id)
                .await?
                .and_then(|seen| seen.arch)
                .map_or_else(|| "unknown arch".to_owned(), |arch| arch.to_string());
            let answer = match answers.and_then(|rows| rows.get(&host.name)) {
                Some(Some(checksum)) => checksum.to_string(),
                Some(None) => "(no source for this architecture)".to_owned(),
                None => "(not ready)".to_owned(),
            };
            println!("  {}  {arch}  {answer}", host.name);
        }
    }

    if !failures.is_empty() {
        anyhow::bail!("image sync failed: {}", failures.join("; "));
    }
    Ok(())
}

/// Lists each image by architecture with the versions machines hold and
/// the instances on an older one (SPEC 18.1).
pub(crate) async fn run_images(config: &Path, _args: &[OsString]) -> Result<()> {
    let app = App::new(config).await?;
    let result = async {
        sync_image_allowlist(&app).await?;
        let mut rows = Vec::new();
        for image in app.store.image_status().await? {
            if image.arches.is_empty() {
                rows.push((
                    image.name.clone(),
                    String::new(),
                    "(retired)".to_owned(),
                    String::new(),
                ));
            }
            for arch in image.arches {
                let held = arch
                    .holders
                    .iter()
                    .map(|holder| holder.checksum.to_string())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join(", ");
                let held = if held.is_empty() {
                    "(not fetched; run bentod fetch-images)".to_owned()
                } else {
                    held
                };
                rows.push((
                    image.name.clone(),
                    arch.arch.to_string(),
                    held,
                    arch.older_instances.to_string(),
                ));
            }
        }
        let width = |column: fn(&(String, String, String, String)) -> usize, title: &str| {
            rows.iter().map(column).max().unwrap_or(0).max(title.len())
        };
        let (image_width, arch_width, held_width) = (
            width(|row| row.0.len(), "IMAGE"),
            width(|row| row.1.len(), "ARCH"),
            width(|row| row.2.len(), "CURRENT CHECKSUM"),
        );
        println!(
            "{:<image_width$}  {:<arch_width$}  {:<held_width$}  OLDER INSTANCES",
            "IMAGE", "ARCH", "CURRENT CHECKSUM"
        );
        for (name, arch, held, older) in rows {
            println!("{name:<image_width$}  {arch:<arch_width$}  {held:<held_width$}  {older}");
        }
        Ok(())
    }
    .await;
    app.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::test_support::write_test_config;

    #[tokio::test]
    async fn images_command() {
        let (_dir, config) = write_test_config();
        run_images(&config, &[]).await.unwrap();
    }
}
