use anyhow::{Context, Result};
use changepacks_core::{
    Config, Project, ProjectFinder, contains_changepacks_component, has_extension_ignore_ascii_case,
};
use gix::{ThreadSafeRepository, bstr::ByteSlice, progress};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::{Path, PathBuf};

/// Resolve a git ref (local or remote) to the commit it ultimately names.
fn peel_to_commit_id(mut reference: gix::Reference<'_>) -> Result<gix::ObjectId> {
    Ok(reference.peel_to_commit()?.id)
}

/// Whether any entry of `project_files` claims `path` (whose file name is the
/// already-decoded `file_name`).
///
/// This is the ONLY place that understands both forms
/// [`ProjectFinder::project_files`] may return:
///
/// - a bare **file name** (`"package.json"`, `"Cargo.toml"`, ...), compared
///   byte-for-byte against `file_name`; and
/// - a leading-dot **extension** (`".csproj"`, returned only by
///   `CSharpProjectFinder`), compared case-insensitively against the path's
///   extension so `App.CSPROJ` is claimed alongside `App.csproj`.
///
/// The extension form exists solely for the dispatch decision here. The
/// defaulted [`ProjectFinder::matches_project_file`] implements only the
/// file-name form, so it can never match an extension entry — an
/// extension-based finder must therefore re-check the extension itself inside
/// `visit()` (see `CSharpProjectFinder::visit`), because being dispatched here
/// is not the same as being validated there.
fn project_files_can_visit_path(project_files: &[&str], path: &Path, file_name: &str) -> bool {
    project_files.iter().any(|project_file| {
        if *project_file == file_name {
            return true;
        }

        let Some(extension) = project_file.strip_prefix('.') else {
            return false;
        };

        has_extension_ignore_ascii_case(path, extension)
    })
}

fn build_config_gitignore(git_root_path: &Path, config: &Config) -> Result<Option<Gitignore>> {
    if config.ignore.is_empty() {
        return Ok(None);
    }

    let mut builder = GitignoreBuilder::new(git_root_path);
    for pattern in &config.ignore {
        builder
            .add_line(None, pattern)
            .with_context(|| format!("Invalid ignore pattern in config: {pattern}"))?;
    }

    Ok(Some(builder.build().context(
        "Failed to build ignore matcher from config patterns",
    )?))
}

fn config_ignores_path(gitignore: Option<&Gitignore>, path: &Path) -> bool {
    // Match the file first so a negated child overrides an ignored directory.
    gitignore.is_some_and(|rules| rules.matched_path_or_any_parents(path, false).is_ignore())
}

fn should_dispatch_change(gitignore: Option<&Gitignore>, path: &Path) -> bool {
    !contains_changepacks_component(path) && !config_ignores_path(gitignore, path)
}

fn append_changed_paths(
    out: &mut Vec<PathBuf>,
    paths: impl IntoIterator<Item = Result<PathBuf>>,
    error_context: &'static str,
) -> Result<()> {
    for path in paths {
        out.push(path.context(error_context)?);
    }
    Ok(())
}

async fn manifest_in_worktree(
    path: &Path,
    root: &Path,
    indexed_link: bool,
) -> std::io::Result<bool> {
    // With core.symlinks=false Git checks out the link target as plain text.
    if indexed_link && !tokio::fs::symlink_metadata(path).await?.is_symlink() {
        return Ok(false);
    }
    // A tracked file or any parent can be replaced by a link or junction.
    Ok(tokio::fs::canonicalize(path).await?.starts_with(root))
}

async fn visit_manifest_batch(
    finder: &mut dyn ProjectFinder,
    root: &Path,
    batch: &mut Vec<(PathBuf, PathBuf, bool)>,
) -> Result<()> {
    let checks = futures_util::future::join_all(
        batch
            .iter()
            .map(|(path, _, link)| manifest_in_worktree(path, root, *link)),
    )
    .await;
    let mut manifests = Vec::with_capacity(batch.len());
    for ((path, relative, _), check) in batch.drain(..).zip(checks) {
        match check {
            Ok(true) => manifests.push((path, relative)),
            Ok(false) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                // An earlier parse error takes precedence over this path error.
                finder.visit_batch(&manifests).await?;
                return Err(err)
                    .with_context(|| format!("Failed to resolve manifest {}", path.display()));
            }
        }
    }
    finder.visit_batch(&manifests).await
}

async fn discover_project_dirs_with_gitignore(
    repo: gix::Repository,
    index: gix::worktree::Index,
    project_finders: &mut [Box<dyn ProjectFinder>],
    git_root_path: &Path,
    gitignore: Option<&Gitignore>,
) -> Result<()> {
    // Each path can queue several Tokio filesystem operations. Keep the batch
    // small to limit contention in the blocking pool on cached worktrees.
    const BATCH_SIZE: usize = 4;
    let root = tokio::fs::canonicalize(git_root_path)
        .await
        .with_context(|| format!("Failed to resolve worktree {}", git_root_path.display()))?;
    let mut batch = Vec::new();
    let mut current = 0;
    for entry in index.entries() {
        let relative = entry.path(&index).to_str_lossy();
        let path = Path::new(relative.as_ref());
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let mut claimed = false;
        for i in 0..project_finders.len() {
            if !project_files_can_visit_path(project_finders[i].project_files(), path, file_name) {
                continue;
            }
            // Only test ignore rules for paths a finder can use, and only
            // once even if several finders claim the same manifest.
            if !claimed && config_ignores_path(gitignore, path) {
                break;
            }
            claimed = true;
            if !batch.is_empty() && (current != i || batch.len() == BATCH_SIZE) {
                visit_manifest_batch(&mut *project_finders[current], &root, &mut batch).await?;
            }
            current = i;
            batch.push((
                git_root_path.join(path),
                path.to_path_buf(),
                entry.mode == gix::index::entry::Mode::SYMLINK,
            ));
        }
    }
    if !batch.is_empty() {
        visit_manifest_batch(&mut *project_finders[current], &root, &mut batch).await?;
    }

    // Post-visit finalization (resolves deferred state like workspace-inherited versions)
    for finder in project_finders.iter_mut() {
        finder.finalize().await?;
    }

    // Fallback: set git repo name for projects with no name
    // Priority: remote origin repo name > directory name
    //
    // Collect `targets` FIRST — a cheap immutable walk over finders — and
    // defer the entire `repo_name` computation until we know at least one
    // no-name project actually needs it. On the dominant case (every
    // package.json / Cargo.toml / pyproject.toml carries a `name` field),
    // `targets` is empty and we skip the `try_find_remote("origin")` git
    // config walk + URL parsing chain entirely.
    //
    // `extend_projects_mut` drains each finder straight into the shared
    // buffer, so the throwaway `Vec<&mut Project>` that
    // `flat_map(|f| f.projects_mut())` allocated per finder — six per CLI run —
    // is never built. Order is unchanged (`HashMap::values_mut()` either way),
    // and the no-name filter simply moves from the iterator to a `retain` over
    // the merged buffer.
    let mut targets: Vec<&mut Project> = Vec::new();
    for finder in project_finders.iter_mut() {
        finder.extend_projects_mut(&mut targets);
    }
    targets.retain(|p| p.name().is_none());
    if !targets.is_empty() {
        let repo_name = repo
            .try_find_remote("origin")
            .and_then(std::result::Result::ok)
            .and_then(|remote| {
                let url = remote.url(gix::remote::Direction::Fetch)?;
                let path = url.path.to_str_lossy();
                let name = path.rsplit('/').next()?;
                let name = name.strip_suffix(".git").unwrap_or(name);
                if name.is_empty() {
                    None
                } else {
                    Some(name.to_string())
                }
            })
            .or_else(|| {
                git_root_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from)
            });
        // Move the owned `String` into the LAST no-name project instead of
        // cloning it for every no-name project. On repos where multiple
        // projects lack an explicit name (Node workspaces without `"name"`
        // fields at the root), this saves one `String::clone` per invocation.
        // Behavior is byte-identical: every no-name project still ends up
        // with the same `repo_name` string; only the last one moves rather
        // than clones.
        if let Some(repo_name) = repo_name
            && let Some((last, rest)) = targets.split_last_mut()
        {
            for project in rest {
                project.set_name(repo_name.clone());
            }
            last.set_name(repo_name);
        }
    }

    Ok(())
}

fn committed_changes(
    repo: &gix::Repository,
    config: &Config,
    remote: bool,
) -> Result<(gix::ObjectId, Vec<PathBuf>)> {
    let base_commit_id = if remote {
        peel_to_commit_id(
            repo.find_remote("origin")
                .context(
                    "Git remote 'origin' is not configured; --remote requires an 'origin' remote",
                )?
                .repo()
                .find_reference(&format!("refs/remotes/origin/{}", config.base_branch))
                .with_context(|| {
                    format!(
                        "remote base branch 'origin/{}' not found. Did you fetch first?",
                        config.base_branch
                    )
                })?,
        )?
    } else {
        peel_to_commit_id(
            repo.find_reference(&format!("refs/heads/{}", config.base_branch))
                .with_context(|| {
                    format!(
                        "base branch '{0}' not found in local refs. Check baseBranch in \
                         .changepacks/config.json or use --remote if origin/{0} exists.",
                        config.base_branch
                    )
                })?,
        )?
    };
    let head_commit = repo.head_commit()?;
    let head_tree_id = head_commit.tree_id()?.detach();
    let mut paths = Vec::new();
    if base_commit_id == head_commit.id {
        return Ok((head_tree_id, paths));
    }
    let merge_base = repo
        .merge_base(base_commit_id, head_commit.id)?
        .context("HEAD and the base branch have no common ancestor")?;
    if merge_base == head_commit.id {
        return Ok((head_tree_id, paths));
    }
    let head_tree = head_commit.tree()?;
    let comparison_tree = merge_base.object()?.try_into_commit()?.tree()?;
    append_changed_paths(
        &mut paths,
        repo.diff_tree_to_tree(
            Some(&head_tree),
            Some(&comparison_tree),
            gix::diff::Options::default(),
        )
        .context("Failed to enumerate changed tree")?
        .into_iter()
        // gix reports ancestor tree entries alongside their changed leaves.
        // Dispatch only changes with a leaf on either side so file-specific
        // ignore patterns cannot be bypassed by an unmatched parent directory.
        .filter(|change| {
            change.entry_mode().is_no_tree() || change.source_entry_mode_and_id().0.is_no_tree()
        })
        .map(|change| {
            Ok(change
                .location()
                .to_path()
                .context("Failed to convert changed tree path")?
                .to_path_buf())
        }),
        "Failed to enumerate changed tree paths",
    )?;
    Ok((head_tree_id, paths))
}

/// Discover tracked manifests and mark projects affected since the merge base.
///
/// # Errors
/// Returns an error if Git operations, ignore parsing or project discovery fail.
pub async fn find_project_dirs(
    repo: &ThreadSafeRepository,
    project_finders: &mut [Box<dyn ProjectFinder>],
    config: &Config,
    remote: bool,
) -> Result<()> {
    let git_root_path = repo.work_dir().context("Not a working directory")?;
    let gitignore = build_config_gitignore(git_root_path, config)?;
    let repo = repo.to_thread_local();
    let index = repo
        .index()
        .context("Failed to get index, Please add files to git")?;
    let (head_tree, mut paths) = committed_changes(&repo, config, remote)?;

    // Start gix's workers before reading manifests, using the same index snapshot.
    // Report both sides of staged moves and individual untracked files so that
    // file-level ignore rules and negations apply even inside new directories.
    let status = repo
        .status(progress::Discard)
        .context("Failed to prepare repository status")?
        .index(index.clone().into())
        .head_tree(head_tree)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .untracked_files(gix::status::UntrackedFiles::Files)
        .into_iter(Vec::new())
        .context("Failed to enumerate index and worktree changes")?;

    discover_project_dirs_with_gitignore(
        repo,
        index,
        project_finders,
        git_root_path,
        gitignore.as_ref(),
    )
    .await?;

    append_changed_paths(
        &mut paths,
        status.map(|entry| {
            let entry = entry.context("Failed to enumerate worktree status entry")?;
            Ok(entry
                .location()
                .to_path()
                .context("Failed to convert worktree status path")?
                .to_path_buf())
        }),
        "Failed to enumerate worktree status paths",
    )?;

    // Sort once for all finders. A path can appear in the committed diff,
    // staged changes and worktree, but only needs one ignore check and join.
    paths.sort_unstable();
    paths.dedup();
    let abs_paths: Vec<_> = paths
        .into_iter()
        .filter(|path| should_dispatch_change(gitignore.as_ref(), path))
        .map(|path| git_root_path.join(path))
        .collect();
    for finder in project_finders.iter_mut() {
        finder.check_changed_many(&abs_paths)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{discover_repo, git_add_and_commit, init_git_repo, run_git};
    use changepacks_core::normalize_path_separators_of;
    use changepacks_node::finder::NodeProjectFinder;
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tempfile::TempDir;
    use tokio::fs;

    /// Shared recording of every `check_changed_many` batch a finder observed.
    type ChangedBatches = Arc<Mutex<Vec<Vec<PathBuf>>>>;

    #[derive(Debug)]
    struct RecordingNodeFinder {
        inner: NodeProjectFinder,
        visits: Arc<AtomicUsize>,
        finalizations: Arc<AtomicUsize>,
        changed_batches: ChangedBatches,
    }

    impl RecordingNodeFinder {
        fn new(
            visits: Arc<AtomicUsize>,
            finalizations: Arc<AtomicUsize>,
            changed_batches: ChangedBatches,
        ) -> Self {
            Self {
                inner: NodeProjectFinder::new(),
                visits,
                finalizations,
                changed_batches,
            }
        }
    }

    impl ProjectFinder for RecordingNodeFinder {
        fn projects(&self) -> Vec<&Project> {
            self.inner.projects()
        }

        fn projects_mut(&mut self) -> Vec<&mut Project> {
            self.inner.projects_mut()
        }

        fn project_count(&self) -> usize {
            self.inner.project_count()
        }

        fn project_files(&self) -> &[&str] {
            self.inner.project_files()
        }

        fn visit<'life0, 'life1, 'life2, 'async_trait>(
            &'life0 mut self,
            path: &'life1 Path,
            relative_path: &'life2 Path,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            Self: 'async_trait,
        {
            self.visits.fetch_add(1, Ordering::SeqCst);
            Box::pin(self.inner.visit(path, relative_path))
        }

        fn check_changed_many(&mut self, paths: &[PathBuf]) -> Result<()> {
            self.changed_batches.lock().unwrap().push(paths.to_vec());
            self.inner.check_changed_many(paths)
        }

        fn finalize<'life0, 'async_trait>(
            &'life0 mut self,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            self.finalizations.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    fn recording_node_finders() -> (Vec<Box<dyn ProjectFinder>>, ChangedBatches) {
        let changed_batches = Arc::new(Mutex::new(Vec::new()));
        let finder = RecordingNodeFinder::new(
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::clone(&changed_batches),
        );

        (vec![Box::new(finder)], changed_batches)
    }

    #[test]
    fn discovery_entry_points_are_included_in_coverage() {
        let source = include_str!("find_project_dirs.rs");
        let find_marker = "#[cfg(not(tarpaulin_include))]\npub async fn find_project_dirs";

        assert!(!source.contains(find_marker));
    }

    #[tokio::test]
    async fn find_dispatches_negated_manifest_and_invokes_finalizer() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("kept")).await.unwrap();
        fs::create_dir_all(temp_path.join("ignored")).await.unwrap();
        fs::write(
            temp_path.join("kept/package.json"),
            r#"{"name":"kept","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        fs::write(
            temp_path.join("ignored/package.json"),
            r#"{"name":"ignored","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        fs::write(temp_path.join("kept/index.js"), "export {};")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");

        let visits = Arc::new(AtomicUsize::new(0));
        let finalizations = Arc::new(AtomicUsize::new(0));
        let changed_batches = Arc::new(Mutex::new(Vec::new()));
        let finder = RecordingNodeFinder::new(
            Arc::clone(&visits),
            Arc::clone(&finalizations),
            changed_batches,
        );
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(finder)];
        let config = Config {
            ignore: vec!["**/*".to_string(), "!kept/package.json".to_string()],
            ..Config::default()
        };

        find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .unwrap();

        assert_eq!(visits.load(Ordering::SeqCst), 1);
        assert_eq!(finalizations.load(Ordering::SeqCst), 1);
        let projects = finders[0].projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name(), Some("kept"));
    }

    #[tokio::test]
    async fn discovery_keeps_index_order_across_manifest_batches() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        for i in 0..10 {
            let dir = root.join(format!("p{i}"));
            fs::create_dir(&dir).await.unwrap();
            let manifest = if i < 6 {
                r#"{"name":"valid","version":"1.0.0"}"#
            } else {
                "{"
            };
            fs::write(dir.join("package.json"), manifest).await.unwrap();
        }
        git_add_and_commit(root, "Multiple invalid manifests");

        let mut finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(NodeProjectFinder::for_versioning())];
        let error = find_project_dirs(
            &discover_repo(root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap_err();
        let message = error.to_string().replace('\\', "/");
        assert!(message.contains("p6/package.json"), "{message}");
        assert_eq!(finders[0].project_count(), 6);
    }

    // A malformed `ignore` entry in `.changepacks/config.json` is the first
    // error a user hits after a typo, so the message that names the offending
    // pattern must survive refactors of `build_config_gitignore`. A reversed
    // character-class range (`[z-a]`) is rejected by
    // `GitignoreBuilder::add_line`, which drives the `with_context` arm.
    // (An unterminated `[` is NOT rejected — globset accepts it as a literal.)
    #[tokio::test]
    async fn find_project_dirs_reports_invalid_ignore_pattern_from_config() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::write(
            temp_path.join("package.json"),
            r#"{"name":"root","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        git_add_and_commit(temp_path, "Initial commit");

        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];
        let config = Config {
            ignore: vec!["packages/[z-a]*.js".to_string()],
            ..Config::default()
        };

        let error = find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .expect_err("malformed ignore pattern must abort discovery");
        let message = format!("{error:#}");

        assert!(
            message.contains("Invalid ignore pattern in config: packages/[z-a]*.js"),
            "unexpected error context: {message}"
        );

        temp_dir.close().unwrap();
    }

    // A freshly `git init`-ed repository has no `.git/index` until something is
    // staged, which is the only way to reach the `repo.index()` error arm in
    // `discover_project_dirs_with_gitignore`. Pin the actionable context so the
    // "add files to git" hint cannot silently disappear.
    #[tokio::test]
    async fn find_project_dirs_reports_missing_git_index() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);

        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        let error = find_project_dirs(
            &discover_repo(temp_path),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .expect_err("a repository with no index must abort discovery");
        let message = format!("{error:#}");

        assert!(
            message.contains("Failed to get index, Please add files to git"),
            "unexpected error context: {message}"
        );

        temp_dir.close().unwrap();
    }

    // The complement of the missing-index case above: the index EXISTS and is
    // populated, but not one tracked file is a recognized manifest. This is the
    // empty-workspace edge case (a docs-only or scripts-only repository), and
    // the walk must complete successfully with zero projects rather than
    // erroring or fabricating a nameless project from the repo-name fallback.
    #[tokio::test]
    async fn find_project_dirs_yields_no_projects_for_manifest_free_index() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::write(temp_path.join("README.md"), "# docs only\n")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");

        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(
            &discover_repo(temp_path),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .expect("a manifest-free index must not abort discovery");

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert!(
            projects.is_empty(),
            "a manifest-free index must yield no projects, got: {projects:?}"
        );

        temp_dir.close().unwrap();
    }

    // A bare repository is discovered successfully but exposes no work dir, so
    // it is the only way to reach the `work_dir()` -> None arm of
    // `find_project_dirs`. Pin the documented message so the branch cannot
    // silently lose its context.
    #[tokio::test]
    async fn find_project_dirs_rejects_bare_repository() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        run_git(temp_path, &["init", "--bare", "-b", "main"]);

        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        let error = find_project_dirs(
            &discover_repo(temp_path),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .expect_err("a bare repository must abort discovery");
        let message = format!("{error:#}");

        assert!(
            message.contains("Not a working directory"),
            "unexpected error context: {message}"
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn find_uses_directory_name_when_origin_is_absent() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::write(temp_path.join("package.json"), r#"{"version":"1.0.0"}"#)
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");

        let expected = temp_path.file_name().unwrap().to_str().unwrap();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];
        find_project_dirs(
            &discover_repo(temp_path),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();

        assert_eq!(finders[0].projects()[0].name(), Some(expected));
    }

    #[test]
    fn changed_path_collection_propagates_injected_status_error() {
        let status_paths = [Err(anyhow::anyhow!("injected status enumeration failure")
            .context("Failed to enumerate worktree status entry"))];

        let error = append_changed_paths(
            &mut Vec::new(),
            status_paths,
            "Failed to enumerate worktree status paths",
        )
        .expect_err("injected status error must reach the caller");

        assert!(
            format!("{error:#}").contains("Failed to enumerate worktree status paths"),
            "unexpected error context: {error:#}"
        );
        assert!(
            format!("{error:#}").contains("Failed to enumerate worktree status entry"),
            "missing status-entry context: {error:#}"
        );
    }

    #[test]
    fn changed_path_collection_propagates_injected_diff_path_error() {
        let diff_paths = [Err(anyhow::anyhow!("injected path conversion failure")
            .context("Failed to convert changed tree path"))];

        let error = append_changed_paths(
            &mut Vec::new(),
            diff_paths,
            "Failed to enumerate changed tree paths",
        )
        .expect_err("injected diff path error must reach the caller");
        let message = format!("{error:#}");

        assert!(message.contains("Failed to enumerate changed tree paths"));
        assert!(message.contains("Failed to convert changed tree path"));
    }

    #[tokio::test]
    async fn git_symlink_checked_out_as_text_is_not_a_manifest() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        fs::write(root.join("package.json"), "shared/manifest.json")
            .await
            .unwrap();
        git_add_and_commit(root, "Store link target as text");
        let repo = discover_repo(root);
        let blob = repo.to_thread_local().index().unwrap().entries()[0]
            .id
            .to_string();
        run_git(
            root,
            &[
                "update-index",
                "--cacheinfo",
                "120000",
                &blob,
                "package.json",
            ],
        );

        let (mut finders, _) = recording_node_finders();
        find_project_dirs(
            &discover_repo(root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();
        assert!(finders[0].projects().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manifest_link_loop_reports_the_path_after_visiting_earlier_manifests() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        fs::write(root.join("package.json"), "{}").await.unwrap();
        fs::create_dir(root.join("sub")).await.unwrap();
        let link = root.join("sub/package.json");
        fs::symlink("package.json", &link).await.unwrap();
        git_add_and_commit(root, "Track a self-referential manifest link");

        let (mut finders, _) = recording_node_finders();
        let error = find_project_dirs(
            &discover_repo(root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Failed to resolve manifest {}", link.display())
        );
        assert!(finders[0].contains_project(&root.join("package.json")));
    }

    #[tokio::test]
    async fn manifest_links_stay_within_the_worktree() {
        #[cfg(unix)]
        use tokio::fs::{symlink as symlink_file, symlink as symlink_dir};
        #[cfg(windows)]
        use tokio::fs::{symlink_dir, symlink_file};

        let temp = TempDir::new().unwrap();
        let root = temp.path().join("repo");
        let outside = temp.path().join("repo-other");
        fs::create_dir(&root).await.unwrap();
        fs::create_dir(&outside).await.unwrap();
        init_git_repo(&root);
        for name in ["internal", "external", "parent", "missing"] {
            let dir = root.join(name);
            fs::create_dir(&dir).await.unwrap();
            fs::write(dir.join("package.json"), "{}").await.unwrap();
        }
        git_add_and_commit(&root, "Regular manifests");
        for name in ["internal", "external", "parent", "missing"] {
            fs::remove_file(root.join(name).join("package.json"))
                .await
                .unwrap();
        }
        fs::remove_dir(root.join("parent")).await.unwrap();
        fs::write(root.join("manifest.json"), r#"{"name":"internal"}"#)
            .await
            .unwrap();
        fs::write(outside.join("package.json"), "must not be parsed")
            .await
            .unwrap();

        let link = symlink_file(
            root.join("manifest.json"),
            root.join("internal/package.json"),
        )
        .await;
        #[cfg(windows)]
        if link.as_ref().is_err_and(|e| e.raw_os_error() == Some(1314)) {
            // Windows without Developer Mode may require SeCreateSymbolicLinkPrivilege.
            return;
        }
        link.unwrap();
        symlink_file(
            outside.join("package.json"),
            root.join("external/package.json"),
        )
        .await
        .unwrap();
        symlink_file(root.join("gone"), root.join("missing/package.json"))
            .await
            .unwrap();
        symlink_dir(&outside, root.join("parent")).await.unwrap();

        let (mut finders, _) = recording_node_finders();
        find_project_dirs(
            &discover_repo(&root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();
        let projects = finders[0].projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name(), Some("internal"));
    }

    #[tokio::test]
    async fn staged_move_marks_both_packages_and_their_workspaces() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        for dir in ["", "apps", "apps/a", "apps/b", "apps/b-extra"] {
            fs::create_dir_all(root.join(dir)).await.unwrap();
            let body = if dir.contains('/') {
                r#"{"name":"package"}"#
            } else {
                r#"{"name":"workspace","workspaces":["*"]}"#
            };
            fs::write(root.join(dir).join("package.json"), body)
                .await
                .unwrap();
        }
        fs::write(root.join("apps/a/file.js"), "export {};")
            .await
            .unwrap();
        git_add_and_commit(root, "Initial commit");
        run_git(root, &["mv", "apps/a/file.js", "apps/b/file.js"]);

        let (mut finders, batches) = recording_node_finders();
        find_project_dirs(
            &discover_repo(root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            batches.lock().unwrap()[0],
            [root.join("apps/a/file.js"), root.join("apps/b/file.js")]
        );
        let projects = finders[0].projects();
        assert_eq!(projects.len(), 5);
        for project in projects {
            assert_eq!(
                project.is_changed(),
                !project.relative_path().starts_with("apps/b-extra"),
                "{}",
                project.relative_path().display()
            );
        }
    }

    #[rstest::rstest]
    #[case("generated")]
    #[case("generated/")]
    #[case("generated/**")]
    #[tokio::test]
    async fn new_untracked_directory_respects_file_level_ignore_exceptions(#[case] pattern: &str) {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        fs::write(root.join("package.json"), "{}").await.unwrap();
        git_add_and_commit(root, "Initial commit");
        fs::create_dir(root.join("generated")).await.unwrap();
        let keep = root.join("generated/keep.js");
        fs::write(root.join("generated/skip.js"), "skip")
            .await
            .unwrap();

        let mut config = Config {
            ignore: vec![pattern.into()],
            ..Config::default()
        };
        let (mut finders, batches) = recording_node_finders();
        find_project_dirs(&discover_repo(root), &mut finders, &config, false)
            .await
            .unwrap();
        assert!(batches.lock().unwrap()[0].is_empty());
        assert!(!finders[0].projects()[0].is_changed());

        config.ignore.push("!generated/keep.js".into());
        fs::write(&keep, "keep").await.unwrap();
        let (mut finders, batches) = recording_node_finders();
        find_project_dirs(&discover_repo(root), &mut finders, &config, false)
            .await
            .unwrap();
        assert_eq!(batches.lock().unwrap()[0], [keep]);
        assert!(finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn find_deduplicates_base_diff_and_index_worktree_change() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name":"core","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        let source = temp_path.join("packages/core/index.js");
        fs::write(&source, "export const value = 0;").await.unwrap();
        git_add_and_commit(temp_path, "Initial commit");
        run_git(temp_path, &["checkout", "-b", "feature"]);
        fs::write(&source, "export const value = 1;").await.unwrap();
        git_add_and_commit(temp_path, "Feature commit");
        fs::write(&source, "export const value = 2;").await.unwrap();
        run_git(temp_path, &["add", "packages/core/index.js"]);
        fs::write(&source, "export const value = 3;").await.unwrap();

        let visits = Arc::new(AtomicUsize::new(0));
        let finalizations = Arc::new(AtomicUsize::new(0));
        let changed_batches = Arc::new(Mutex::new(Vec::new()));
        let finder = RecordingNodeFinder::new(visits, finalizations, Arc::clone(&changed_batches));
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(finder)];

        find_project_dirs(
            &discover_repo(temp_path),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();

        let batches = changed_batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].iter().filter(|path| *path == &source).count(), 1);
        assert!(finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn find_project_dirs_honors_ignore_for_tracked_base_branch_diff() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name":"core","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        let ignored = temp_path.join("packages/core/ignored.js");
        fs::write(&ignored, "export const value = 0;")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");
        run_git(temp_path, &["checkout", "-b", "feature"]);
        fs::write(&ignored, "export const value = 1;")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Ignored feature change");

        let (mut finders, changed_batches) = recording_node_finders();
        let config = Config {
            ignore: vec!["packages/core/ignored*.js".to_string()],
            ..Config::default()
        };

        find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .unwrap();

        let batches = changed_batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0].is_empty(),
            "ignored base diff was dispatched: {:?}",
            batches[0]
        );
        assert!(!finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn find_project_dirs_honors_ignore_for_staged_and_unstaged_status() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name":"core","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        let staged = temp_path.join("packages/core/staged.js");
        let unstaged = temp_path.join("packages/core/unstaged.js");
        fs::write(&staged, "export const staged = 0;")
            .await
            .unwrap();
        fs::write(&unstaged, "export const unstaged = 0;")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");
        fs::write(&staged, "export const staged = 1;")
            .await
            .unwrap();
        run_git(temp_path, &["add", "packages/core/staged.js"]);
        fs::write(&unstaged, "export const unstaged = 1;")
            .await
            .unwrap();

        let (mut finders, changed_batches) = recording_node_finders();
        let config = Config {
            ignore: vec!["packages/core/*.js".to_string()],
            ..Config::default()
        };

        find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .unwrap();

        let batches = changed_batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0].is_empty(),
            "ignored staged or unstaged path was dispatched"
        );
        assert!(!finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn find_project_dirs_honors_ignore_for_untracked_status() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name":"core","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        git_add_and_commit(temp_path, "Initial commit");
        fs::write(
            temp_path.join("packages/core/ignored-untracked.js"),
            "export const value = 1;",
        )
        .await
        .unwrap();

        let (mut finders, changed_batches) = recording_node_finders();
        let config = Config {
            ignore: vec!["packages/core/ignored-*.js".to_string()],
            ..Config::default()
        };

        find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .unwrap();

        let batches = changed_batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert!(
            batches[0].is_empty(),
            "ignored untracked path was dispatched"
        );
        assert!(!finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn find_project_dirs_honors_ignore_negation_for_reincluded_child() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        init_git_repo(temp_path);
        fs::create_dir_all(temp_path.join("packages/core/generated"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name":"core","version":"1.0.0"}"#,
        )
        .await
        .unwrap();
        let ignored = temp_path.join("packages/core/generated/ignored.js");
        let reincluded = temp_path.join("packages/core/generated/reincluded.js");
        fs::write(&ignored, "export const ignored = 0;")
            .await
            .unwrap();
        fs::write(&reincluded, "export const reincluded = 0;")
            .await
            .unwrap();
        git_add_and_commit(temp_path, "Initial commit");
        fs::write(&ignored, "export const ignored = 1;")
            .await
            .unwrap();
        fs::write(&reincluded, "export const reincluded = 1;")
            .await
            .unwrap();

        let (mut finders, changed_batches) = recording_node_finders();
        let config = Config {
            ignore: vec![
                "packages/core/generated/**".to_string(),
                "!packages/core/generated/reincluded.js".to_string(),
            ],
            ..Config::default()
        };

        find_project_dirs(&discover_repo(temp_path), &mut finders, &config, false)
            .await
            .unwrap();

        let batches = changed_batches.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0], vec![reincluded]);
        assert!(finders[0].projects()[0].is_changed());
    }

    #[test]
    fn test_finder_can_visit_path_matches_manifest_name() {
        let finder = NodeProjectFinder::new();

        assert!(project_files_can_visit_path(
            finder.project_files(),
            Path::new("apps/a/package.json"),
            "package.json"
        ));
        assert!(!project_files_can_visit_path(
            finder.project_files(),
            Path::new("apps/a/index.ts"),
            "index.ts"
        ));
    }

    #[test]
    fn test_finder_can_visit_path_matches_csharp_extension_case_insensitive() {
        let project_files = [".csproj"];

        assert!(project_files_can_visit_path(
            &project_files,
            Path::new("src/App.csproj"),
            "App.csproj"
        ));
        assert!(project_files_can_visit_path(
            &project_files,
            Path::new("src/App.CSPROJ"),
            "App.CSPROJ"
        ));
        assert!(project_files_can_visit_path(
            &project_files,
            Path::new("src/App.CsProj"),
            "App.CsProj"
        ));
        assert!(!project_files_can_visit_path(
            &project_files,
            Path::new("src/App.sln"),
            "App.sln"
        ));
    }

    // The extension form is scoped to the extension: it must NOT sweep up an
    // unrelated manifest that another finder owns. If it did, the C# finder
    // would be dispatched every `package.json` in the tree.
    #[test]
    fn test_finder_can_visit_path_extension_entry_ignores_other_manifest_names() {
        let project_files = [".csproj"];

        for (path, file_name) in [
            ("apps/a/package.json", "package.json"),
            ("crates/a/Cargo.toml", "Cargo.toml"),
            ("src/csproj", "csproj"),
        ] {
            assert!(
                !project_files_can_visit_path(&project_files, Path::new(path), file_name),
                "extension entry \".csproj\" must not claim {path}"
            );
        }
    }

    // The bare-file-name form is an exact, case-sensitive whole-name compare —
    // never a suffix or extension match. `settings.package.json` shares the
    // extension and ends with the manifest name, yet is not a manifest.
    #[test]
    fn test_finder_can_visit_path_plain_name_entry_matches_only_exact_name() {
        let project_files = ["package.json"];

        assert!(project_files_can_visit_path(
            &project_files,
            Path::new("apps/a/package.json"),
            "package.json"
        ));

        for (path, file_name) in [
            ("apps/a/settings.package.json", "settings.package.json"),
            ("apps/a/package.json.bak", "package.json.bak"),
            ("apps/a/tsconfig.json", "tsconfig.json"),
            ("apps/a/Package.json", "Package.json"),
        ] {
            assert!(
                !project_files_can_visit_path(&project_files, Path::new(path), file_name),
                "file-name entry \"package.json\" must not claim {path}"
            );
        }
    }

    #[tokio::test]
    async fn test_find_project_dirs_basic() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Create a package.json file
        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "test", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name(), Some("test"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_with_ignore() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Create packages
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name": "core", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        fs::create_dir_all(temp_path.join("packages/ignored"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/ignored/package.json"),
            r#"{"name": "ignored", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config {
            ignore: vec!["packages/ignored/**".to_string()],
            ..Default::default()
        };
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name(), Some("core"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_with_changed_files() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Create a package.json file
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name": "core", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();
        fs::write(
            temp_path.join("packages/core/index.js"),
            "console.log('hello');",
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        // Modify a file (unstaged change)
        fs::write(
            temp_path.join("packages/core/index.js"),
            "console.log('modified');",
        )
        .await
        .unwrap();

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        // The project should be marked as changed
        assert!(projects[0].is_changed());

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_empty_ignore() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "test", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        // Empty ignore list
        let config = Config {
            ignore: vec![],
            ..Default::default()
        };
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_multiple_packages() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Create multiple packages
        for name in ["core", "utils", "cli"] {
            fs::create_dir_all(temp_path.join(format!("packages/{name}")))
                .await
                .unwrap();
            fs::write(
                temp_path.join(format!("packages/{name}/package.json")),
                format!(r#"{{"name": "{name}", "version": "1.0.0"}}"#),
            )
            .await
            .unwrap();
        }

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 3);

        let names: Vec<_> = projects.iter().filter_map(|p| p.name()).collect();
        assert!(names.contains(&"core"));
        assert!(names.contains(&"utils"));
        assert!(names.contains(&"cli"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_diff_from_main() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Create initial package
        fs::create_dir_all(temp_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            temp_path.join("packages/core/package.json"),
            r#"{"name": "core", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();
        fs::write(
            temp_path.join("packages/core/index.js"),
            "console.log('initial');",
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        // Create a feature branch and make changes
        run_git(temp_path, &["checkout", "-b", "feature"]);

        fs::write(
            temp_path.join("packages/core/index.js"),
            "console.log('feature change');",
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Feature commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        // The project should be marked as changed (diff from main)
        assert!(projects[0].is_changed());

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn branch_behind_base_only_dispatches_local_changes() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        fs::write(root.join("package.json"), "{}").await.unwrap();
        git_add_and_commit(root, "Common ancestor");
        run_git(root, &["branch", "feature"]);
        fs::write(root.join("upstream.js"), "upstream")
            .await
            .unwrap();
        git_add_and_commit(root, "Base branch advances");
        run_git(root, &["checkout", "feature"]);
        let local = root.join("local.js");
        fs::write(&local, "local").await.unwrap();

        let (mut finders, batches) = recording_node_finders();
        find_project_dirs(
            &discover_repo(root),
            &mut finders,
            &Config::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(batches.lock().unwrap()[0], [local]);
        assert!(finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn test_find_project_dirs_local_divergent_history_uses_merge_base() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);
        for name in ["a", "b", "uncommitted"] {
            let package_dir = temp_path.join(format!("packages/{name}"));
            fs::create_dir_all(&package_dir).await.unwrap();
            fs::write(
                package_dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
            )
            .await
            .unwrap();
            fs::write(package_dir.join("index.js"), "export const value = 0;")
                .await
                .unwrap();
        }
        git_add_and_commit(temp_path, "Common ancestor");

        run_git(temp_path, &["checkout", "-b", "feature"]);
        fs::write(
            temp_path.join("packages/a/index.js"),
            "export const value = 'feature';",
        )
        .await
        .unwrap();
        git_add_and_commit(temp_path, "Feature-only package A change");

        run_git(temp_path, &["checkout", "main"]);
        fs::write(
            temp_path.join("packages/b/index.js"),
            "export const value = 'upstream';",
        )
        .await
        .unwrap();
        git_add_and_commit(temp_path, "Upstream-only package B change");

        run_git(temp_path, &["checkout", "feature"]);
        fs::write(
            temp_path.join("packages/uncommitted/index.js"),
            "export const value = 'working tree';",
        )
        .await
        .unwrap();

        let repo = discover_repo(temp_path);
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &Config::default(), false)
            .await
            .unwrap();

        let projects: Vec<_> = finders
            .iter()
            .flat_map(|finder| finder.projects())
            .collect();
        let is_changed = |name: &str| {
            projects
                .iter()
                .find(|project| project.name() == Some(name))
                .unwrap_or_else(|| panic!("project {name} was not discovered"))
                .is_changed()
        };
        assert!(is_changed("a"), "feature-only package A was excluded");
        assert!(
            !is_changed("b"),
            "upstream-only package B was included in the feature diff"
        );
        assert!(
            is_changed("uncommitted"),
            "uncommitted worktree change was excluded"
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn remote_only_base_requires_explicit_remote_flag() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        init_git_repo(root);
        fs::write(root.join("package.json"), "{}").await.unwrap();
        git_add_and_commit(root, "Initial commit");
        run_git(root, &["remote", "add", "origin", "."]);
        run_git(root, &["update-ref", "refs/remotes/origin/release", "HEAD"]);
        let config = Config {
            base_branch: "release".into(),
            ..Config::default()
        };
        let repo = discover_repo(root);
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];
        let error = find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("base branch 'release' not found in local refs"));
        assert!(error.contains("--remote") && error.contains("origin/release"));
        assert_eq!(finders[0].project_count(), 0);
        find_project_dirs(&repo, &mut finders, &config, true)
            .await
            .unwrap();
        assert_eq!(finders[0].project_count(), 1);
        assert!(!finders[0].projects()[0].is_changed());
    }

    #[tokio::test]
    async fn test_find_project_dirs_remote_branch() {
        // Create a "remote" repository
        let remote_dir = TempDir::new().unwrap();
        let remote_path = remote_dir.path();

        init_git_repo(remote_path);

        fs::create_dir_all(remote_path.join("packages/core"))
            .await
            .unwrap();
        fs::write(
            remote_path.join("packages/core/package.json"),
            r#"{"name": "core", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();
        fs::write(
            remote_path.join("packages/core/index.js"),
            "console.log('initial');",
        )
        .await
        .unwrap();

        git_add_and_commit(remote_path, "Initial commit");

        // Create a local clone
        let local_dir = TempDir::new().unwrap();
        let local_path = local_dir.path();

        run_git(local_path, &["clone", remote_path.to_str().unwrap(), "."]);

        // Configure git user for the local clone
        run_git(local_path, &["config", "user.email", "test@test.com"]);
        run_git(local_path, &["config", "user.name", "Test"]);

        // Create a feature branch with changes
        run_git(local_path, &["checkout", "-b", "feature"]);

        fs::write(
            local_path.join("packages/core/index.js"),
            "console.log('feature change');",
        )
        .await
        .unwrap();

        git_add_and_commit(local_path, "Feature commit");

        let repo = discover_repo(local_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        // Test with remote=true to hit lines 88-90
        find_project_dirs(&repo, &mut finders, &config, true)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        assert!(projects[0].is_changed());

        local_dir.close().unwrap();
        remote_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_remote_divergent_history_uses_merge_base() {
        let remote_dir = TempDir::new().unwrap();
        let remote_path = remote_dir.path();

        init_git_repo(remote_path);
        for name in ["a", "b", "uncommitted"] {
            let package_dir = remote_path.join(format!("packages/{name}"));
            fs::create_dir_all(&package_dir).await.unwrap();
            fs::write(
                package_dir.join("package.json"),
                format!(r#"{{"name":"{name}","version":"1.0.0"}}"#),
            )
            .await
            .unwrap();
            fs::write(package_dir.join("index.js"), "export const value = 0;")
                .await
                .unwrap();
        }
        git_add_and_commit(remote_path, "Common ancestor");

        let local_dir = TempDir::new().unwrap();
        let local_path = local_dir.path();
        run_git(local_path, &["clone", remote_path.to_str().unwrap(), "."]);
        run_git(local_path, &["config", "user.email", "test@test.com"]);
        run_git(local_path, &["config", "user.name", "Test"]);
        run_git(local_path, &["checkout", "-b", "feature"]);
        fs::write(
            local_path.join("packages/a/index.js"),
            "export const value = 'feature';",
        )
        .await
        .unwrap();
        git_add_and_commit(local_path, "Feature-only package A change");

        fs::write(
            remote_path.join("packages/b/index.js"),
            "export const value = 'upstream';",
        )
        .await
        .unwrap();
        git_add_and_commit(remote_path, "Upstream-only package B change");
        run_git(local_path, &["fetch", "origin"]);

        fs::write(
            local_path.join("packages/uncommitted/index.js"),
            "export const value = 'working tree';",
        )
        .await
        .unwrap();

        let repo = discover_repo(local_path);
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &Config::default(), true)
            .await
            .unwrap();

        let projects: Vec<_> = finders
            .iter()
            .flat_map(|finder| finder.projects())
            .collect();
        let is_changed = |name: &str| {
            projects
                .iter()
                .find(|project| project.name() == Some(name))
                .unwrap_or_else(|| panic!("project {name} was not discovered"))
                .is_changed()
        };
        assert!(is_changed("a"), "feature-only package A was excluded");
        assert!(
            !is_changed("b"),
            "upstream-only package B was included in the feature diff"
        );
        assert!(
            is_changed("uncommitted"),
            "uncommitted worktree change was excluded"
        );

        local_dir.close().unwrap();
        remote_dir.close().unwrap();
    }

    // Symmetry gate for the local vs. remote base-branch error message.
    // The local (`refs/heads/<base>`) arm already wraps its `find_reference`
    // with `.with_context(|| ...)` so users get "base branch 'main' not
    // found in local refs". Historically the remote arm surfaced the raw
    // gix error and left users guessing whether they simply forgot to
    // `git fetch`. This test locks in the mirrored context on the remote
    // arm: a repo that has an `origin` remote configured but no
    // `refs/remotes/origin/<base>` ref (never fetched) MUST surface an
    // anyhow error chain whose text contains both "remote base branch" and
    // the base branch name so `--remote` failures are self-diagnosing.
    #[tokio::test]
    async fn test_find_project_dirs_remote_branch_missing_ref_has_context() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Add an origin remote URL but never fetch — so refs/remotes/origin/main
        // stays absent and the `find_reference` call is the failure surface.
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/no-such-repo.git",
            ],
        );

        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "test", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default(); // base_branch defaults to "main"
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        let result = find_project_dirs(&repo, &mut finders, &config, true).await;
        let err = result.expect_err("expected remote base branch lookup to fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("remote base branch"),
            "expected error to mention 'remote base branch', got: {msg}"
        );
        assert!(
            msg.contains(&config.base_branch),
            "expected error to mention the base branch name '{}', got: {msg}",
            config.base_branch
        );

        temp_dir.close().unwrap();
    }

    // Exact-wording gate for the same arm the substring test above guards.
    // That test only asserts the fragment "remote base branch" plus the base
    // branch name, so the remediation hint ("Did you fetch first?") and the
    // `origin/<base>` interpolation could both be dropped without failing it.
    // Pinning the whole sentence — against a NON-default `base_branch` so a
    // hardcoded "main" cannot satisfy it — makes the message the assertion,
    // matching how the sibling messages on this same ladder ("base branch
    // '<b>' not found in local refs", "Git remote 'origin' is not
    // configured; ...") are already pinned verbatim.
    #[tokio::test]
    async fn test_find_project_dirs_remote_missing_ref_pins_fetch_hint_message() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // `origin` exists, so `find_remote("origin")` succeeds and the failure
        // surface is the `refs/remotes/origin/release` lookup: the ref is never
        // created because nothing is ever fetched.
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/no-such-repo.git",
            ],
        );

        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "test", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let config = Config {
            base_branch: "release".to_string(),
            ..Config::default()
        };
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        let err = find_project_dirs(&discover_repo(temp_path), &mut finders, &config, true)
            .await
            .expect_err("a missing remote base-branch ref must abort discovery");
        let msg = format!("{err:#}");

        assert!(
            msg.contains("remote base branch 'origin/release' not found. Did you fetch first?"),
            "expected the verbatim remote base-branch context sentence, got: {msg}"
        );

        temp_dir.close().unwrap();
    }

    // Sibling gate to the missing-ref test above. When `--remote` is used in a
    // repo that has NO `origin` remote configured at all, the `find_remote`
    // call itself is the failure surface (not `find_reference`). Historically
    // it surfaced the raw gix "remote not found" error, leaving users unsure
    // why `--remote` failed. This test locks in the anyhow context so the error
    // chain names the missing "origin" remote.
    //
    // The assertion pins the FULL context sentence, not just the word
    // "origin": the underlying gix error already contains "origin" on its
    // own, so a substring check for "origin" alone passes even when the
    // `.context(..)` at the `find_remote("origin")` call site is deleted
    // outright. Only the exact-sentence assertion actually exercises that
    // context string and its `--remote` remediation hint.
    #[tokio::test]
    async fn test_find_project_dirs_remote_missing_origin_has_context() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Deliberately do NOT add an `origin` remote, so `find_remote("origin")`
        // is the failure surface when `remote=true`.
        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "test", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        let result = find_project_dirs(&repo, &mut finders, &config, true).await;
        let err = result.expect_err("expected missing origin remote lookup to fail");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(
                "Git remote 'origin' is not configured; --remote requires an 'origin' remote"
            ),
            "expected the missing-origin context sentence, got: {msg}"
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_find_project_dirs_sets_name_from_remote_origin() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Add origin remote with a URL containing the repo name
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/testuser/my-cool-repo.git",
            ],
        );

        // Create a package.json WITHOUT a name field
        fs::write(temp_path.join("package.json"), r#"{"version": "1.0.0"}"#)
            .await
            .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        // Name should be extracted from the remote origin URL
        assert_eq!(projects[0].name(), Some("my-cool-repo"));
    }

    // The origin-derived fallback strips a trailing `.git` from the last URL
    // path segment and maps an EMPTY result back to `None` so the
    // `git_root_path.file_name()` fallback wins. Every other origin test uses a
    // URL with a real repository segment, so that empty-name arm never runs:
    // deleting it (returning `Some(name)` unconditionally) leaves the whole
    // suite green while every no-name project silently gets `Some("")`.
    //
    // An origin URL whose path is just `/` produces exactly that empty tail, so
    // this test pins the fallback to the repository directory name instead.
    #[tokio::test]
    async fn test_find_project_dirs_empty_remote_name_falls_back_to_dir_name() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Origin URL with no repository segment: the path is `/`, so the last
        // segment is empty even before the `.git` strip.
        run_git(
            temp_path,
            &["remote", "add", "origin", "https://example.com/"],
        );

        // Create a package.json WITHOUT a name field.
        fs::write(temp_path.join("package.json"), r#"{"version": "1.0.0"}"#)
            .await
            .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let expected = temp_path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("temp dir must have a UTF-8 file name");

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].name(),
            Some(expected),
            "an empty origin-derived name must fall back to the repository directory name"
        );
    }

    #[tokio::test]
    async fn test_find_project_dirs_sets_name_from_ssh_remote() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Add origin remote with SSH URL
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:testuser/ssh-repo.git",
            ],
        );

        // Create a package.json WITHOUT a name field
        fs::write(temp_path.join("package.json"), r#"{"version": "1.0.0"}"#)
            .await
            .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        // Name should be extracted from the SSH remote URL
        assert_eq!(projects[0].name(), Some("ssh-repo"));
    }

    #[tokio::test]
    async fn test_find_project_dirs_name_not_overwritten_by_remote() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);

        // Add origin remote
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/testuser/remote-name.git",
            ],
        );

        // Create a package.json WITH a name field
        fs::write(
            temp_path.join("package.json"),
            r#"{"name": "explicit-name", "version": "1.0.0"}"#,
        )
        .await
        .unwrap();

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        let projects: Vec<_> = finders.iter().flat_map(|f| f.projects()).collect();
        assert_eq!(projects.len(), 1);
        // Explicit name should NOT be overwritten by remote repo name
        assert_eq!(projects[0].name(), Some("explicit-name"));
    }

    // Every other no-name fallback test commits exactly ONE name-less manifest,
    // so `targets.split_last_mut()` yields an empty `rest` and only the
    // move-into-`last` arm ever runs. This case commits TWO name-less
    // manifests, which is the only way to execute the `for project in rest`
    // clone loop: with the loop removed, `a/package.json` keeps `name() ==
    // None` while `b/package.json` still gets the remote-derived name.
    #[tokio::test]
    async fn test_find_project_dirs_sets_remote_name_on_every_no_name_project() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        init_git_repo(temp_path);
        run_git(
            temp_path,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/testuser/shared-repo-name.git",
            ],
        );

        // Two manifests in different directories, BOTH without a name field.
        for dir in ["a", "b"] {
            fs::create_dir_all(temp_path.join(dir)).await.unwrap();
            fs::write(
                temp_path.join(dir).join("package.json"),
                r#"{"version": "1.0.0"}"#,
            )
            .await
            .unwrap();
        }

        git_add_and_commit(temp_path, "Initial commit");

        let repo = discover_repo(temp_path);
        let config = Config::default();
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(NodeProjectFinder::new())];

        find_project_dirs(&repo, &mut finders, &config, false)
            .await
            .unwrap();

        // `projects()` is HashMap-ordered, so key by relative path instead of
        // index to keep the assertion deterministic.
        let mut named: Vec<(String, Option<String>)> = finders
            .iter()
            .flat_map(|f| f.projects())
            .map(|project| {
                (
                    normalize_path_separators_of(project.relative_path()).into_owned(),
                    project.name().map(String::from),
                )
            })
            .collect();
        named.sort();

        assert_eq!(
            named,
            vec![
                (
                    "a/package.json".to_string(),
                    Some("shared-repo-name".to_string())
                ),
                (
                    "b/package.json".to_string(),
                    Some("shared-repo-name".to_string())
                ),
            ],
            "every no-name project must receive the repo-derived name"
        );
    }
}
