use std::path::{Path, PathBuf};

use anyhow::Result;
use changepacks_core::{Project, ProjectFinder};

// Each path can queue several Tokio filesystem operations. Keep the batch
// small to limit contention in the blocking pool on cached worktrees.
pub(crate) const BATCH_SIZE: usize = 4;

/// Read independent manifests concurrently and insert their projects in order.
/// Only for file-name based finders using [`ProjectFinder::should_visit_manifest`].
///
/// # Errors
/// Returns the first visitation error in input order, retaining earlier projects.
pub async fn visit_project_batch<'a, Finder, Fut>(
    finder: &mut Finder,
    manifests: &'a [(PathBuf, PathBuf)],
    read: impl Fn(&'a Path, &'a Path) -> Fut,
    insert: impl Fn(&mut Finder, Project),
) -> Result<()>
where
    Finder: ProjectFinder,
    Fut: Future<Output = Result<Project>>,
{
    for batch in manifests.chunks(BATCH_SIZE) {
        if let [(path, relative)] = batch {
            finder.visit(path, relative).await?;
            continue;
        }
        let reads = batch.iter().enumerate().map(|(index, (path, relative))| {
            let finder = &*finder;
            let read = &read;
            async move {
                // A sequential visit would already have inserted the first
                // occurrence. Keep its relative path even for alias inputs.
                if !finder.should_visit_manifest(path).await?
                    || batch[..index].iter().any(|(seen, _)| seen == path)
                {
                    return Ok(None);
                }
                read(path, relative).await.map(Some)
            }
        });
        for result in futures_util::future::join_all(reads).await {
            if let Some(project) = result? {
                insert(finder, project);
            }
        }
    }
    Ok(())
}
