use changepacks_core::{ChangePackLog, Project, UpdateType};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};
use tokio::fs::{create_dir_all, write};

use changepacks_utils::{get_relative_path, get_relative_path_ref};

use anyhow::{Context, Result};

use crate::{
    CommandContext,
    commands::{changepack_log_id, writeln_stdout},
    finders::collect_projects,
    options::{CliLanguage, FilterOptions, retain_by_filters},
    prompter::{InquirePrompter, Prompter},
};

#[derive(Debug)]
pub struct ChangepackArgs {
    pub filter: Option<FilterOptions>,
    pub remote: bool,
    pub yes: bool,
    pub message: Option<String>,
    pub update_type: Option<UpdateType>,
    pub language: Vec<CliLanguage>,
}

/// # Errors
/// Returns error if command context creation or changepack creation fails.
pub async fn handle_changepack(args: &ChangepackArgs) -> Result<()> {
    handle_changepack_with_prompter(args, &InquirePrompter).await
}

/// Resolve each path once, before the first prompt, so an invalid project
/// fails in display order. Only selected paths need an owned key.
fn prompt_for_updates(
    projects: Vec<&Project>,
    repo_root_path: &Path,
    update_type: Option<UpdateType>,
    prompter: &dyn Prompter,
) -> Result<BTreeMap<PathBuf, UpdateType>> {
    let mut entries = Vec::with_capacity(projects.len());
    for project in projects {
        entries.push((
            project,
            get_relative_path_ref(repo_root_path, project.path())?,
        ));
    }

    let mut updates = BTreeMap::new();
    let update_types = if let Some(ref kind) = update_type {
        std::slice::from_ref(kind)
    } else {
        &[UpdateType::Major, UpdateType::Minor, UpdateType::Patch]
    };
    for &kind in update_types {
        if entries.is_empty() {
            break;
        }
        if kind == UpdateType::Patch
            && let [(_, path)] = entries.as_slice()
        {
            updates.insert(path.to_path_buf(), kind);
            break;
        }

        let mut options = Vec::with_capacity(entries.len());
        let mut defaults = Vec::with_capacity(entries.len());
        for (index, &(project, _)) in entries.iter().enumerate() {
            options.push(project);
            if project.is_changed() {
                defaults.push(index);
            }
        }
        let message = format!("Select projects to update for {kind}");
        let selected = prompter.multi_select(&message, options, defaults)?;
        if selected.is_empty() {
            continue;
        }

        // Match the exact project references returned by the prompt and keep
        // the remaining projects in their original order for the next turn.
        let selected: HashSet<_> = selected.into_iter().map(std::ptr::from_ref).collect();
        entries.retain(|&(project, path)| {
            let picked = selected.contains(&std::ptr::from_ref(project));
            if picked {
                updates.insert(path.to_path_buf(), kind);
            }
            !picked
        });
    }
    Ok(updates)
}

/// Select projects and resolve the changepack notes without performing git or file I/O.
///
/// # Errors
/// Returns an error if a project path is outside the repository root, writing the
/// project count to stdout fails, or prompting fails.
fn select_changepack(
    mut projects: Vec<&Project>,
    repo_root_path: &Path,
    args: &ChangepackArgs,
    prompter: &dyn Prompter,
) -> Result<(BTreeMap<PathBuf, UpdateType>, String)> {
    // Hide packages that inherit their version from workspace root.
    // They are updated automatically when the workspace version bumps.
    projects.retain(|p| !matches!(p, Project::Package(pkg) if pkg.inherits_workspace_version()));

    retain_by_filters(&mut projects, args.filter, &args.language);

    writeln_stdout(format_args!("Found {} projects", projects.len()))?;
    // workspace first
    projects.sort();

    let update_map = if args.yes {
        // --yes selects everything on the first turn, which defaults to Major.
        let kind = args.update_type.unwrap_or(UpdateType::Major);
        let mut updates = BTreeMap::new();
        for project in projects {
            updates.insert(get_relative_path(repo_root_path, project.path())?, kind);
        }
        updates
    } else {
        prompt_for_updates(projects, repo_root_path, args.update_type, prompter)?
    };

    if update_map.is_empty() {
        return Ok((update_map, String::new()));
    }

    let notes = if let Some(message) = &args.message {
        message.clone()
    } else {
        prompter.text("write notes here")?
    };

    Ok((update_map, notes))
}

/// # Errors
/// Returns error if project discovery, prompting, or changepack file creation fails.
pub async fn handle_changepack_with_prompter(
    args: &ChangepackArgs,
    prompter: &dyn Prompter,
) -> Result<()> {
    handle_changepack_selection(args, false, prompter).await
}

// Keep CLI-only filters separate so callers can still construct ChangepackArgs
// with the existing public fields.
pub(crate) async fn handle_changepack_selection(
    args: &ChangepackArgs,
    changed_only: bool,
    prompter: &dyn Prompter,
) -> Result<()> {
    let ctx = CommandContext::for_versioning(args.remote).await?;
    let mut projects = collect_projects(&ctx.project_finders);
    if changed_only {
        projects.retain(|project| project.is_changed());
    }
    let (update_map, notes) = select_changepack(projects, &ctx.repo_root_path, args, prompter)?;

    if update_map.is_empty() {
        writeln_stdout(format_args!("No projects selected"))?;
        return Ok(());
    }

    if notes.is_empty() {
        writeln_stdout(format_args!("Notes are empty"))?;
        return Ok(());
    }
    let changepack_log = ChangePackLog::new(update_map, notes);
    let changepack_log_file = ctx
        .changepacks_dir
        .join(format!("changepack_log_{}.json", changepack_log_id()?));
    create_dir_all(&ctx.changepacks_dir)
        .await
        .with_context(|| {
            format!(
                "Failed to create changepacks directory {}",
                ctx.changepacks_dir.display()
            )
        })?;
    write(
        &changepack_log_file,
        serde_json::to_string_pretty(&changepack_log)?,
    )
    .await
    .with_context(|| {
        format!(
            "Failed to write changepack log {}",
            changepack_log_file.display()
        )
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompter::MockPrompter;
    use changepacks_core::{
        Language,
        test_support::{MockPackage, MockWorkspace},
    };
    use changepacks_rust::package::RustPackage;

    fn args() -> ChangepackArgs {
        ChangepackArgs {
            filter: None,
            remote: false,
            yes: true,
            message: Some("release note".to_string()),
            update_type: Some(UpdateType::Patch),
            language: vec![],
        }
    }

    fn package(root: &str, name: &str, language: Language) -> Project {
        let path = format!("{root}/{name}/manifest");
        Project::Package(Box::new(MockPackage::with_all(
            Some(name),
            Some("1.0.0"),
            &path,
            &format!("{name}/manifest"),
            language,
        )))
    }

    fn workspace(root: &str, name: &str, language: Language) -> Project {
        let path = format!("{root}/{name}/manifest");
        Project::Workspace(Box::new(MockWorkspace::with_all(
            Some(name),
            Some("1.0.0"),
            &path,
            &format!("{name}/manifest"),
            language,
        )))
    }

    #[test]
    fn select_changepack_applies_project_filter_with_mock_prompter() {
        let root = PathBuf::from("repo");
        let projects = [
            workspace("repo", "workspace", Language::Node),
            package("repo", "package", Language::Node),
        ];
        let mut args = args();
        args.filter = Some(FilterOptions::Package);

        let (updates, message) = select_changepack(
            projects.iter().collect(),
            &root,
            &args,
            &MockPrompter::default(),
        )
        .unwrap();

        assert_eq!(
            updates,
            BTreeMap::from([(PathBuf::from("package/manifest"), UpdateType::Patch)])
        );
        assert_eq!(message, "release note");
    }

    #[test]
    fn select_changepack_applies_language_gate() {
        let root = PathBuf::from("repo");
        let projects = [
            package("repo", "node", Language::Node),
            package("repo", "rust", Language::Rust),
        ];
        let mut args = args();
        args.language = vec![CliLanguage::Rust];

        let (updates, _) = select_changepack(
            projects.iter().collect(),
            &root,
            &args,
            &MockPrompter::default(),
        )
        .unwrap();

        assert_eq!(
            updates,
            BTreeMap::from([(PathBuf::from("rust/manifest"), UpdateType::Patch)])
        );
    }

    #[test]
    fn select_changepack_excludes_rust_packages_with_inherited_versions() {
        let root = PathBuf::from("repo");
        let inherited = Project::Package(Box::new(RustPackage::new_with_workspace_version(
            Some("inherited".to_string()),
            Some("1.0.0".to_string()),
            root.join("inherited/Cargo.toml"),
            PathBuf::from("inherited/Cargo.toml"),
            Some(root.join("Cargo.toml")),
        )));
        let projects = [inherited, package("repo", "owned", Language::Rust)];

        let (updates, _) = select_changepack(
            projects.iter().collect(),
            &root,
            &args(),
            &MockPrompter::default(),
        )
        .unwrap();

        assert_eq!(
            updates,
            BTreeMap::from([(PathBuf::from("owned/manifest"), UpdateType::Patch)])
        );
    }

    #[test]
    fn yes_defaults_to_major_and_still_requests_missing_notes() {
        let projects = [
            package("repo", "alpha", Language::Node),
            package("repo", "beta", Language::Node),
        ];
        let args = ChangepackArgs {
            update_type: None,
            message: None,
            ..args()
        };
        let prompter = MockPrompter {
            select_all: false,
            text_value: "breaking change".into(),
            ..Default::default()
        };

        let (updates, notes) = select_changepack(
            projects.iter().collect(),
            Path::new("repo"),
            &args,
            &prompter,
        )
        .unwrap();

        assert_eq!(
            updates.values().copied().collect::<Vec<_>>(),
            [UpdateType::Major; 2]
        );
        assert_eq!(notes, "breaking change");
    }

    #[test]
    fn selection_preserves_remaining_order_and_patches_the_last_project() {
        struct PickLast;
        impl Prompter for PickLast {
            fn multi_select<'a>(
                &self,
                _: &str,
                options: Vec<&'a Project>,
                _: Vec<usize>,
            ) -> Result<Vec<&'a Project>> {
                assert!(options.len() > 1, "a single patch needs no prompt");
                Ok(vec![*options.last().unwrap()])
            }

            fn confirm(&self, _: &str) -> Result<bool> {
                panic!("unexpected confirmation")
            }

            fn text(&self, _: &str) -> Result<String> {
                panic!("notes already supplied")
            }
        }

        let projects = [
            package("repo", "beta", Language::Node),
            package("repo", "gamma", Language::Node),
            package("repo", "alpha", Language::Node),
        ];
        let args = ChangepackArgs {
            yes: false,
            update_type: None,
            ..args()
        };
        let (updates, _) = select_changepack(
            projects.iter().collect(),
            Path::new("repo"),
            &args,
            &PickLast,
        )
        .unwrap();
        assert_eq!(
            updates,
            BTreeMap::from([
                ("alpha/manifest".into(), UpdateType::Patch),
                ("beta/manifest".into(), UpdateType::Minor),
                ("gamma/manifest".into(), UpdateType::Major),
            ])
        );
    }

    #[test]
    fn select_changepack_uses_each_explicit_update_type() {
        let root = PathBuf::from("repo");
        for update_type in [UpdateType::Major, UpdateType::Minor, UpdateType::Patch] {
            let projects = [package("repo", "package", Language::Node)];
            let mut args = args();
            args.update_type = Some(update_type);

            let (updates, _) = select_changepack(
                projects.iter().collect(),
                &root,
                &args,
                &MockPrompter::default(),
            )
            .unwrap();

            assert_eq!(updates.values().copied().collect::<Vec<_>>(), [update_type]);
        }
    }

    #[test]
    fn select_changepack_returns_empty_without_notes_when_nothing_is_selected() {
        let root = PathBuf::from("repo");
        let projects = [
            package("repo", "alpha", Language::Node),
            package("repo", "beta", Language::Node),
        ];
        let mut args = args();
        args.yes = false;
        args.update_type = None;
        args.message = None;
        let prompter = MockPrompter {
            select_all: false,
            text_value: "must not be used".to_string(),
            ..Default::default()
        };

        let (updates, message) =
            select_changepack(projects.iter().collect(), &root, &args, &prompter).unwrap();

        assert!(updates.is_empty());
        assert!(message.is_empty());
    }

    #[test]
    fn select_changepack_returns_updates_in_deterministic_path_order() {
        let root = PathBuf::from("repo");
        let projects = [
            package("repo", "zeta", Language::Node),
            package("repo", "alpha", Language::Node),
            package("repo", "middle", Language::Node),
        ];

        let (updates, _) = select_changepack(
            projects.iter().collect(),
            &root,
            &args(),
            &MockPrompter::default(),
        )
        .unwrap();

        assert_eq!(
            updates.keys().cloned().collect::<Vec<_>>(),
            [
                PathBuf::from("alpha/manifest"),
                PathBuf::from("middle/manifest"),
                PathBuf::from("zeta/manifest"),
            ]
        );
    }

    #[test]
    fn test_changepack_args_debug() {
        let args = ChangepackArgs {
            filter: None,
            remote: false,
            yes: true,
            message: Some("Test".to_string()),
            update_type: Some(UpdateType::Patch),
            language: vec![],
        };

        // Test Debug trait
        let debug_str = format!("{args:?}");
        assert!(debug_str.contains("ChangepackArgs"));
    }

    #[test]
    fn test_changepack_args_with_filter() {
        let args = ChangepackArgs {
            filter: Some(FilterOptions::Package),
            remote: true,
            yes: false,
            message: None,
            update_type: None,
            language: vec![],
        };

        assert!(args.filter.is_some());
        assert!(args.remote);
        assert!(!args.yes);
        assert!(args.message.is_none());
        assert!(args.update_type.is_none());
    }

    #[test]
    fn test_changepack_args_workspace_filter() {
        let args = ChangepackArgs {
            filter: Some(FilterOptions::Workspace),
            remote: false,
            yes: true,
            message: Some("msg".to_string()),
            update_type: Some(UpdateType::Major),
            language: vec![],
        };

        assert!(matches!(args.filter, Some(FilterOptions::Workspace)));
        assert!(matches!(args.update_type, Some(UpdateType::Major)));
    }

    #[test]
    fn test_changepack_args_minor_update() {
        let args = ChangepackArgs {
            filter: None,
            remote: false,
            yes: true,
            message: Some("feature".to_string()),
            update_type: Some(UpdateType::Minor),
            language: vec![],
        };

        assert!(matches!(args.update_type, Some(UpdateType::Minor)));
    }

    #[test]
    fn test_changepack_args_with_language() {
        let args = ChangepackArgs {
            filter: None,
            remote: false,
            yes: true,
            message: None,
            update_type: None,
            language: vec![CliLanguage::Node, CliLanguage::Rust],
        };

        assert_eq!(args.language.len(), 2);
    }
}
