use std::path::{Path, PathBuf};

/// Rewrite distinct manifests concurrently in bounded batches.
/// The callback can skip a manifest by returning `None`.
///
/// # Errors
/// Return the first failure after draining its whole batch, so no pending
/// write can race with the caller's rollback.
pub async fn sync_reference_manifests<'a, F, T>(
    paths: &'a [PathBuf],
    write: impl Fn(&'a Path) -> Option<F>,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<T>>,
{
    // Bound the number of open files and parsed manifests held at once.
    for batch in paths.chunks(32) {
        let writes = batch.iter().filter_map(|path| write(path));
        for result in futures_util::future::join_all(writes).await {
            result?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drains_the_failing_batch_only() {
        let paths: Vec<_> = (0..65).map(|i| PathBuf::from(i.to_string())).collect();
        let completed = std::cell::Cell::new(0);
        let result = sync_reference_manifests(&paths, |path| {
            let completed = &completed;
            Some(async move {
                completed.set(completed.get() + 1);
                anyhow::ensure!(path != Path::new("32"), "second batch");
                Ok(())
            })
        })
        .await;
        assert_eq!(result.unwrap_err().to_string(), "second batch");
        assert_eq!(completed.get(), 64);
    }
}
