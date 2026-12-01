use std::path::Path;

/// Removes a file; one already gone counts as removed.
pub(crate) async fn remove_file(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Copies to a fresh UUID path. An existing destination is a logic error
/// and is never overwritten. Disk files are private to the daemon.
pub(crate) async fn copy_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    let mut input = tokio::fs::File::open(source).await?;
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let mut output = options.open(destination).await?;
    let result = async {
        tokio::io::copy(&mut input, &mut output).await?;
        tokio::io::AsyncWriteExt::flush(&mut output).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(destination).await;
    }
    result
}
