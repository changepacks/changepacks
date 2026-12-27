use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use changepacks_core::{
    ChangePackLog, ChangePackResultLog, Config, Language, Package, Project, ProjectFinder,
    UpdateType, Workspace,
};
use changepacks_utils::{
    CARRY_FORWARD_LOG_PREFIX, UpdatePlan, clear_applied_update_logs, clear_update_logs,
    collect_changepack_log_paths, display_update, gen_update_map, get_relative_path,
    get_relative_path_ref,
};
use clap::Args;

use crate::{
    CommandContext,
    commands::{changepack_log_id, changepack_result_json, join_display, writeln_stdout},
    finders::{collect_projects, collect_projects_mut},
    options::{CliLanguage, FormatOptions, language_slice_contains},
    prompter::{InquirePrompter, Prompter},
};

type UpdateProjectMut<'a> = (&'a mut Project, UpdateType);
type WorkspaceRef<'a> = &'a dyn Workspace;

#[derive(Args, Debug)]
#[command(about = "Update project versions from changepack logs")]
pub struct UpdateArgs {
    #[arg(short, long)]
    pub dry_run: bool,

    #[arg(short, long)]
    pub yes: bool,

    #[arg(long, default_value = "stdout")]
    pub format: FormatOptions,

    #[arg(short, long)]
    pub remote: bool,

    /// Filter projects by language. Can be specified multiple times to include multiple languages.
    #[arg(short, long, value_enum)]
    pub language: Vec<CliLanguage>,
}

/// Update project version
///
/// # Errors
/// Returns error if command context creation or version update fails.
pub async fn handle_update(args: &UpdateArgs) -> Result<()> {
    handle_update_with_prompter(args, &InquirePrompter).await
}

/// # Errors
/// Returns error if reading changepack logs, updating versions, or writing results fails.
pub async fn handle_update_with_prompter(args: &UpdateArgs, prompter: &dyn Prompter) -> Result<()> {
    let ctx = CommandContext::for_versioning(args.remote).await?;
    // Moved out of `ctx` before the plan is prepared so `prepare_update` can
    // borrow the finders it hands back `projects` from, while this function
    // keeps the `&mut` access it needs further down. The move itself is a
    // compile-time transfer of the `Vec` header only — no discovery, I/O, or
    // allocation runs here — so it is observationally inert at this point.
    let mut project_finders = ctx.project_finders;

    let Some(PreparedUpdate {
        projects,
        update_map,
        merged_pairs,
        carry_forward_logs,
        language_filter_active,
    }) = prepare_update(
        args,
        &ctx.changepacks_dir,
        &ctx.config,
        &ctx.repo_root_path,
        &project_finders,
    )
    .await?
    else {
        return Ok(());
    };

    // The --language filter can empty the map (e.g. `update -l dart` with only
    // Rust logs pending); mirror the unfiltered empty case inside
    // `prepare_update` instead of printing an "Updates found:" banner over
    // nothing and prompting.
    if update_map.is_empty() {
        args.format.print("No updates found")?;
        return Ok(());
    }

    if let FormatOptions::Stdout = args.format {
        writeln_stdout(format_args!("Updates found:"))?;
    }

    // Snapshot applied paths before gen_changepack_result_map drains update_map.
    let applied_paths =
        language_filter_active.then(|| borrowed_applied_paths(&update_map, &merged_pairs));

    // In --dry-run mode, preview_and_confirm returns Ok(false) and the handler returns
    // early (line ~202-204), so json_output is never printed. Skip the expensive
    // gen_changepack_result_map walk and serde_json::to_string_pretty serialization.
    let json_output = if !args.dry_run && matches!(args.format, FormatOptions::Json) {
        let output = changepack_result_json(projects.as_slice(), &ctx.repo_root_path, &update_map)?;
        Some(output)
    } else {
        None
    };

    // Capture filtered workspace paths before taking the mutable project borrow
    // so the transaction snapshots every in-scope manifest before the first write.
    //
    // Filters the `projects` slice collected above instead of building a
    // second `Vec<WorkspaceRef>` through `collect_workspace_projects`, whose
    // workspace subset is already reachable from the projects in hand. Order
    // is byte-identical: that helper walks the same `collect_projects` output
    // in the same finder-then-`projects()` order and keeps only the
    // `Workspace` arm. This is also the last use of `projects`, so its
    // immutable borrow of `project_finders` ends here, before the mutable
    // borrow taken below.
    let mut extra_manifest_paths = Vec::new();
    if !args.dry_run {
        extra_manifest_paths.extend(projects.iter().filter_map(|project| match project {
            Project::Workspace(workspace) => Some(workspace.path().to_path_buf()),
            Project::Package(_) => None,
        }));

        // Plan once before taking snapshots. The post-bump reference writers use
        // the same finders, so they cannot widen the set after the first write.
        for finder in &mut project_finders {
            finder.plan_dependency_references(&|path| update_map.contains_key(path));
        }
        extra_manifest_paths.extend(collect_dependency_reference_manifests(&project_finders));
    }

    let mut update_projects =
        collect_update_project_muts(&mut project_finders, &update_map, &ctx.repo_root_path)?;
    validate_update_project_paths(&update_map, &update_projects, &ctx.repo_root_path)?;

    if !preview_and_confirm(args, prompter, &update_projects)? {
        return Ok(());
    }

    let manifest_paths = collect_update_snapshot_paths(&update_projects, extra_manifest_paths);

    let snapshots = snapshot_update_state(manifest_paths, &ctx.changepacks_dir).await?;
    let project_result = apply_project_version_updates(&mut update_projects).await;
    drop(update_projects);

    // Every write past the snapshot belongs to one all-or-nothing transaction:
    // the first failure must skip the remaining steps and hand the error to
    // `rollback_update_error` below. Expressing that as one `async` block lets
    // `?` do the short-circuiting, instead of three nested `match`es whose
    // `Err` arms were pure `Err(error) => Err(error)` forwarding. Step order is
    // unchanged: version writes, then workspace dependency rewrites, then
    // carry-forward logs, then log cleanup.
    let transaction_result: Result<()> = async {
        project_result?;

        // Re-collect the projects once the mutable borrow is released, then
        // share that one slice with both workspace helpers. Each of them used
        // to take the finder slice and run its own `collect_projects` merge
        // over all six language finders, so every `changepacks update` with at
        // least one workspace paid for two full six-finder merges (two
        // `total_project_count` sums plus two pre-sized `Vec<&Project>`
        // allocations) to read the same discovery result twice. Order is
        // byte-identical: both helpers already walked `collect_projects`
        // output in finder-then-`projects()` order and merely selected
        // different `Project` arms.
        let transaction_projects = collect_projects(&project_finders);
        let packages =
            collect_update_packages(&transaction_projects, &update_map, &ctx.repo_root_path)?;
        let workspace_projects = collect_workspace_projects(&transaction_projects);
        if !workspace_projects.is_empty() {
            apply_workspace_dependency_updates(&workspace_projects, &packages).await?;
        }
        // Second half of the dependency-reference rewrite: the manifests no
        // discovered `Project` owns, chiefly an `ignore`d Cargo workspace root
        // whose `[workspace.dependencies]` pins the members just bumped. The
        // two passes write disjoint path sets by construction — see
        // `ProjectFinder::dependency_reference_manifests`.
        apply_dependency_reference_updates(&project_finders, &packages).await?;

        persist_carry_forward_logs(&ctx.changepacks_dir, &carry_forward_logs).await?;

        match applied_paths {
            Some(applied) => clear_applied_update_logs(&ctx.changepacks_dir, &applied).await,
            None => clear_update_logs(&ctx.changepacks_dir).await,
        }
    }
    .await;
    if let Err(error) = transaction_result {
        return rollback_update_error(&snapshots, error).await;
    }

    if let Some(json_output) = json_output {
        // Most-piped write of the command (`changepacks update --format json | jq`).
        writeln_stdout(format_args!("{json_output}"))?;
    }

    Ok(())
}

/// Everything [`prepare_update`] hands back to the update transaction: the
/// discovered projects, the fully expanded plan, the workspace-inheritance
/// folds that produced it, and the carry-forward logs the `--language` filter
/// set aside.
///
/// `projects` borrows the caller's finders, which is why the whole struct
/// carries `'a`. The caller destructures it immediately so that borrow ends at
/// the last use of `projects` and the `&mut` finder access taken later in
/// `handle_update_with_prompter` is still legal.
struct PreparedUpdate<'a> {
    /// Every discovered project, in `collect_projects` (finder-then-`projects()`) order.
    projects: Vec<&'a Project>,
    /// The expanded plan: changepack logs, reverse dependencies, `updateOn`
    /// rules, workspace folds, and the `--language` filter already applied.
    update_map: UpdatePlan,
    /// `(member, workspace-root)` pairs folded by
    /// [`merge_workspace_inherited_updates`].
    merged_pairs: Vec<(PathBuf, PathBuf)>,
    /// Changepack logs the `--language` filter deferred to a later run.
    carry_forward_logs: Vec<ChangePackLog>,
    /// Whether `--language` was passed, which decides between the
    /// filtered (`clear_applied_update_logs`) and unfiltered
    /// (`clear_update_logs`) cleanup path.
    language_filter_active: bool,
}

/// Build the update plan: read the changepack logs, expand them across the
/// dependency graph, fold workspace-inherited members into their workspace
/// roots, and apply the `--language` filter.
///
/// Split out of `handle_update_with_prompter` so the transaction tail
/// (snapshot -> version writes -> log cleanup -> rollback) is not interleaved
/// with plan construction and the transaction boundary is visible at a glance.
/// This is a pure extraction: statement order, the emitted messages, and the
/// early-return behaviour are unchanged.
///
/// Returns `Ok(None)` when there is nothing to update, after printing the
/// user-facing message — the caller then simply returns `Ok(())`.
///
/// # Errors
/// Returns an error if reading the changepack logs or resolving reverse
/// dependencies fails.
async fn prepare_update<'a>(
    args: &UpdateArgs,
    changepacks_dir: &Path,
    config: &Config,
    repo_root_path: &Path,
    project_finders: &'a [Box<dyn ProjectFinder>],
) -> Result<Option<PreparedUpdate<'a>>> {
    let mut update_map = gen_update_map(changepacks_dir, config).await?;

    // Early return if no updates: `apply_update_on_rules` already ran inside
    // `gen_update_map`; `apply_reverse_dependencies` has an `is_empty()` fast-path;
    // `merge_workspace_inherited_updates` only mutates on `contains_key` hits —
    // an empty map cannot become non-empty downstream. Skip project collection
    // and dependency-graph processing.
    if update_map.is_empty() {
        args.format.print("No updates found")?;
        return Ok(None);
    }

    // Ignore boundaries apply to graph expansion as well as direct mutation:
    // dependents excluded during CommandContext discovery must not be scheduled.
    let projects = collect_projects(project_finders);
    update_map.apply_reverse_dependencies(&projects, repo_root_path)?;

    // Merge workspace-inherited package updates into workspace entries. The
    // returned (member, workspace-root) pairs let the language-filtered
    // `applied_paths` snapshot in the caller clear a folded member's changepack
    // log in lock-step with its workspace root.
    let merged_pairs =
        merge_workspace_inherited_updates(&mut update_map, &projects, repo_root_path);
    update_map.merge_provenance(&merged_pairs);

    // Filter update_map by language if specified.
    let language_filter_active = !args.language.is_empty();
    let carry_forward_logs = if language_filter_active {
        filter_update_map_by_language(&mut update_map, &projects, repo_root_path, &args.language)
    } else {
        Vec::new()
    };

    Ok(Some(PreparedUpdate {
        projects,
        update_map,
        merged_pairs,
        carry_forward_logs,
        language_filter_active,
    }))
}

/// Drop every planned update whose project language is outside `languages`,
/// returning the carry-forward changepack logs `retain_updates` emits for the
/// generated updates it removed.
///
/// Prebuild `path_to_language` once so `retain` does O(1) lookups instead
/// of the previous O(N×M) `any()` closure that re-computed a `PathBuf` per
/// (map entry × project) pair — dropping allocations from `M × N` to
/// `N` (one `PathBuf` per project) plus `M` `HashMap` lookups.
///
/// Preallocate: `HashMap::from_iter` (via `collect`) does NOT use
/// `size_hint` to reserve capacity (unlike `Vec`), so on a
/// language-filtered `changepacks update -l rust` against a large
/// monorepo the map hits geometric-doubling reallocations.
/// `projects.len()` yields a tight upper bound (the loop below can only
/// shrink it when a project path lies outside the repo root). Matches
/// the preallocation policy already applied in `sort_by_dep.rs` and
/// `find_project_dirs.rs`.
///
/// Iterates the `projects` slice collected by the caller instead of re-running
/// `flat_map(|finder| finder.projects())`, which rebuilt one throwaway
/// `Vec<&Project>` per finder. `projects` is `collect_projects(&project_finders)`
/// over the same, still-unmutated finders, so the visited set and its
/// order are identical.
fn filter_update_map_by_language(
    update_map: &mut UpdatePlan,
    projects: &[&Project],
    repo_root_path: &Path,
    languages: &[CliLanguage],
) -> Vec<ChangePackLog> {
    let mut path_to_language: HashMap<&Path, Language> = HashMap::with_capacity(projects.len());
    for project in projects {
        if let Ok(rel) = get_relative_path_ref(repo_root_path, project.path()) {
            path_to_language.insert(rel, project.language());
        }
    }
    // Filter through the shared `language_slice_contains` predicate — the
    // same match rule `retain_by_language` uses in
    // `options/language_options.rs`, so the "does this language match the
    // `--language` selection" rule has one definition across both filter
    // shells. Byte-identical filtering (short-circuits on the first match,
    // iterates `languages` in order).
    update_map.retain_updates(|path| {
        path_to_language
            .get(path)
            .is_some_and(|lang| language_slice_contains(languages, *lang))
    })
}

/// Snapshot the paths whose changepack logs the language-filtered run may clear.
///
/// A workspace-inherited member folded by `merge_workspace_inherited_updates`
/// is no longer a key in `update_map` (its bump is owned by the workspace
/// root, whose path IS a key). Without re-adding the member path here,
/// `clear_applied_update_logs` would retain the member's changepack log and
/// re-apply it (double-bump) on the next `update`. Re-add each folded member
/// path IFF its workspace root actually survived the language filter (its
/// path is still in the applied set), so logs clear in lock-step with the
/// bump that satisfied them.
///
/// The set BORROWS its keys (`HashSet<&Path>`): `clear_applied_update_logs`
/// only probes membership with `&Path`, and both sources outlive that call —
/// `update_map` is not mutated after `retain_updates` and is last read
/// when the transaction runs, `merged_pairs` is never mutated after it is
/// built. So the owned copies this used to make (one `PathBuf` clone per
/// update-map key plus one per folded workspace member) are pure waste.
fn borrowed_applied_paths<'a>(
    update_map: &'a UpdatePlan,
    merged_pairs: &'a [(PathBuf, PathBuf)],
) -> HashSet<&'a Path> {
    let mut set: HashSet<&Path> = HashSet::with_capacity(update_map.len() + merged_pairs.len());
    set.extend(update_map.keys().map(PathBuf::as_path));
    for (pkg_path, ws_path) in merged_pairs {
        if set.contains(ws_path.as_path()) {
            set.insert(pkg_path.as_path());
        }
    }
    set
}

/// Display the pending updates, then apply the dry-run / confirmation gate.
///
/// Returns `Ok(false)` when the caller must stop without applying anything —
/// either `--dry-run` was set or the user declined the confirmation. In both
/// cases the user-facing message is already printed here, so the caller simply
/// returns `Ok(())` and prints nothing more. Returns `Ok(true)` to proceed.
///
/// Keeps the preview, dry-run, and confirmation gate together. Takes the
/// `&mut Project`-pair slice directly and reborrows each project as shared
/// (`&**project`) inside the display loop, so callers need no intermediate
/// shared-reference vec.
fn preview_and_confirm(
    args: &UpdateArgs,
    prompter: &dyn Prompter,
    projects: &[UpdateProjectMut<'_>],
) -> Result<bool> {
    if let FormatOptions::Stdout = args.format {
        // Acquire the stdout lock once for the whole preview instead of
        // re-locking (and re-flushing) per project as `println!` does. The
        // explicit `writeln!` also surfaces a broken-pipe / full-disk write
        // failure as an `anyhow` error through the existing `Result<bool>`
        // signature, where `println!` would panic.
        use std::io::Write as _;

        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        for (project, update_type) in projects {
            writeln!(
                out,
                "{} {}",
                **project,
                display_update(project.version(), *update_type)?
            )?;
        }
    }

    if args.dry_run {
        args.format.print("Dry run, no updates will be made")?;
        return Ok(false);
    }

    // confirm
    let confirm =
        prompter.confirm_unless(args.yes, "Are you sure you want to update the projects?")?;

    if !confirm {
        args.format.print("Update cancelled")?;
        return Ok(false);
    }

    Ok(true)
}

/// Mutable half of the changepack-log -> project join: every project held by
/// `project_finders` whose repo-relative manifest path is a key of
/// `update_map`, paired with its [`UpdateType`], sorted.
///
/// Merges through [`collect_projects_mut`] — which drives
/// [`ProjectFinder::extend_projects_mut`] into one pre-sized buffer — instead
/// of the nested `for finder in .. { for project in finder.projects_mut() }`
/// shape this used to carry, which allocated and immediately dropped one
/// intermediate `Vec<&mut Project>` per finder (six per `changepacks update`).
/// Order is unchanged: `collect_projects_mut` walks finders in `get_finders()`
/// order and each finder appends in its own `projects_mut()` order, so the
/// merged sequence is exactly the nesting the loops produced.
///
/// The result buffer is reserved against `update_map.len()` rather than the
/// merged project count: the filter keeps at most one project per changepack
/// entry, and a repo typically logs updates for a small subset of its
/// packages.
fn collect_update_project_muts<'a>(
    project_finders: &'a mut [Box<dyn ProjectFinder>],
    update_map: &HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    repo_root_path: &Path,
) -> Result<Vec<UpdateProjectMut<'a>>> {
    let mut update_projects = filter_projects_by_update_map(
        collect_projects_mut(project_finders),
        update_map,
        repo_root_path,
    )?;
    update_projects.sort();
    Ok(update_projects)
}

/// The changepack-log -> project join behind [`collect_update_project_muts`]:
/// keep every project whose repo-relative manifest path is a key of
/// `update_map`, paired with its [`UpdateType`].
///
/// Takes and returns the mutable borrows its only caller threads through:
/// `Vec<&mut Project>` in, `Vec<UpdateProjectMut>` out. It used to be generic
/// over `P: Borrow<Project>` to also serve a shared-borrow caller, but that
/// caller — the pair-collecting predecessor of [`collect_update_packages`] —
/// was folded into a single pass, so the bound had one monomorphization left.
/// Ordering is inherited from the caller's input order; neither the filter nor
/// the pairing reorders, so the mutable wrapper's `sort()` stays exactly where
/// it was.
///
/// The result buffer is reserved against `update_map.len()` rather than the
/// merged project count: the filter keeps at most one project per changepack
/// entry, and a repo typically logs updates for a small subset of its packages.
fn filter_projects_by_update_map<'a>(
    projects: Vec<&'a mut Project>,
    update_map: &HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    repo_root_path: &Path,
) -> Result<Vec<UpdateProjectMut<'a>>> {
    let mut update_projects = Vec::with_capacity(update_map.len());
    for project in projects {
        if let Some((update_type, _)) =
            update_map.get(get_relative_path_ref(repo_root_path, project.path())?)
        {
            update_projects.push((project, *update_type));
        }
    }
    Ok(update_projects)
}

fn validate_update_project_paths(
    update_map: &HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    update_projects: &[UpdateProjectMut<'_>],
    repo_root_path: &Path,
) -> Result<()> {
    let mut project_paths = HashSet::with_capacity(update_projects.len());
    for (project, _) in update_projects {
        project_paths.insert(get_relative_path_ref(repo_root_path, project.path())?);
    }

    let mut unresolved_paths: Vec<&Path> = update_map
        .keys()
        .map(PathBuf::as_path)
        .filter(|path| !project_paths.contains(path))
        .collect();
    unresolved_paths.sort_unstable();

    if unresolved_paths.is_empty() {
        return Ok(());
    }

    // `Path::display()` is a `Display` adapter, so `join_display` writes it
    // straight into the buffer and no per-element `to_string` is needed.
    let rendered_paths = join_display(unresolved_paths.iter().map(|path| path.display()), ", ");

    bail!("unresolved changepack update paths: {rendered_paths}")
}

/// Shared-borrow counterpart of [`collect_update_project_muts`], narrowed to
/// what the workspace-dependency rewrite actually consumes: the updated
/// [`Project::Package`] entries as `&dyn Package`.
///
/// Single pass on purpose. The previous shape collected
/// `Vec<(&Project, UpdateType)>` and then re-walked it to drop the
/// `UpdateType` half — which the only caller never read — and to narrow to
/// packages, so every `changepacks update` with at least one workspace built
/// and threw away one intermediate `Vec` of pairs. The join and the narrowing
/// now happen in the same loop.
///
/// The result buffer is reserved against `update_map.len()`, the same bound
/// [`collect_update_project_muts`] uses: the filter keeps at most one project
/// per changepack entry, and the `Project::Workspace` arm can only shrink it
/// further.
///
/// The result is intentionally left unsorted, exactly as the pair-producing
/// predecessor was: `projects` arrives in [`collect_projects`] order — finders
/// in `get_finders()` order, each finder in its own `projects()` order — and
/// [`Workspace::update_workspace_dependencies`] treats this slice as an
/// unordered lookup set.
///
/// Takes the already-collected projects rather than the finder slice. Running
/// its own [`collect_projects`] merge made the caller pay for a second full
/// six-finder walk right beside [`collect_workspace_projects`]; the caller now
/// collects once and lends the same slice to both.
fn collect_update_packages<'a>(
    projects: &[&'a Project],
    update_map: &HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    repo_root_path: &Path,
) -> Result<Vec<&'a dyn Package>> {
    let mut packages: Vec<&'a dyn Package> = Vec::with_capacity(update_map.len());
    for &project in projects {
        if !update_map.contains_key(get_relative_path_ref(repo_root_path, project.path())?) {
            continue;
        }
        if let Project::Package(package) = project {
            packages.push(package.as_ref());
        }
    }
    Ok(packages)
}

/// Narrow `projects` to its workspace roots, preserving the incoming
/// [`collect_projects`] order: finders in `get_finders()` order and, within a
/// finder, `projects()` order.
///
/// Takes the already-collected projects rather than the finder slice. Merging
/// through [`collect_projects`] in here meant `handle_update_with_prompter`
/// ran that six-finder merge twice per invocation, once for this call and
/// once inside [`collect_update_packages`] on the very next line; the caller
/// now collects once and lends the same slice to both.
///
/// The result buffer is reserved against the number of [`Project::Workspace`]
/// entries rather than the project count: a monorepo holds O(1) workspace
/// roots among O(N) packages, so inheriting the project-count hint
/// over-reserved one never-written slot per package on every `changepacks
/// update`. Counting the workspaces first costs one cheap pass over borrows
/// already in cache and reserves exactly what the loop writes.
///
/// `handle_update_with_prompter` calls this once per invocation, after the
/// mutable project borrow is released, where a fresh shared borrow of the
/// finders is genuinely required. The earlier `workspace_manifest_paths`
/// capture filters its own `projects` vector directly instead of calling in
/// here.
fn collect_workspace_projects<'a>(projects: &[&'a Project]) -> Vec<WorkspaceRef<'a>> {
    let workspace_count = projects
        .iter()
        .filter(|project| matches!(project, Project::Workspace(_)))
        .count();
    let mut workspace_projects = Vec::with_capacity(workspace_count);

    for &project in projects {
        if let Project::Workspace(workspace) = project {
            workspace_projects.push(workspace.as_ref());
        }
    }

    workspace_projects
}

/// Collect every path the update transaction must snapshot: one manifest per
/// updated project, the sibling `gradle.properties` for each Java project, and
/// the workspace manifests, sorted and deduplicated.
///
/// The reservation is exact, not an upper bound. Only `Language::Java`
/// projects push a second path, so the previous `update_projects.len() * 2`
/// formula over-reserved exactly one `PathBuf` slot per non-Java project —
/// never written, on the transaction path of every `changepacks update`.
/// Counting the Java entries once up front costs a single cheap pass over
/// borrows already in cache and reserves only what the common path writes,
/// the same policy `PublishLoopState` documents for its failure buffers in
/// `commands::publish`.
fn collect_update_snapshot_paths(
    update_projects: &[UpdateProjectMut<'_>],
    workspace_manifest_paths: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let java_count = update_projects
        .iter()
        .filter(|(project, _)| project.language() == Language::Java)
        .count();
    let mut paths =
        Vec::with_capacity(update_projects.len() + java_count + workspace_manifest_paths.len());
    for (project, _) in update_projects {
        let manifest_path = project.path().to_path_buf();
        if project.language() == Language::Java {
            paths.push(manifest_path.with_file_name("gradle.properties"));
        }
        paths.push(manifest_path);
    }
    paths.extend(workspace_manifest_paths);
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Write every carry-forward changepack log, concurrently.
///
/// Generate all filenames and serialize the logs before creating any files.
/// [`join_all_results`] waits for every write so rollback can safely restore
/// the entire batch on failure.
async fn persist_carry_forward_logs(changepacks_dir: &Path, logs: &[ChangePackLog]) -> Result<()> {
    let mut pending = Vec::with_capacity(logs.len());
    for log in logs {
        let path = changepacks_dir.join(format!(
            "{CARRY_FORWARD_LOG_PREFIX}{}.json",
            changepack_log_id()?
        ));
        let content = serde_json::to_string_pretty(log)?;
        pending.push((path, content));
    }

    join_all_results(pending.iter().map(|(path, content)| async move {
        tokio::fs::write(path, content)
            .await
            .with_context(|| format!("Failed to write changepack log {}", path.display()))
    }))
    .await
}

struct FileSnapshot {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

struct UpdateStateSnapshot {
    manifests: Vec<FileSnapshot>,
    changepacks_dir: PathBuf,
    logs: Vec<FileSnapshot>,
}

async fn rollback_update_error(
    snapshots: &UpdateStateSnapshot,
    update_error: anyhow::Error,
) -> Result<()> {
    match rollback_update_state(snapshots).await {
        Ok(()) => Err(update_error),
        Err(rollback_error) => Err(update_error.context(format!(
            "failed to restore update transaction after error: {rollback_error}"
        ))),
    }
}

/// Callers pass pre-canonicalized manifest paths.
async fn snapshot_update_state(
    manifest_paths: Vec<PathBuf>,
    changepacks_dir: &Path,
) -> Result<UpdateStateSnapshot> {
    // The manifest batch and the changepack-log batch touch disjoint paths and
    // have no data dependency, so overlap the two I/O batches instead of
    // finishing every manifest read before the `.changepacks` directory walk
    // even starts. The result-decoding loops below stay in their original
    // order, so a manifest failure is still the first error surfaced.
    let (manifest_reads, log_batch) = tokio::join!(
        futures_util::future::join_all(manifest_paths.iter().map(tokio::fs::read)),
        async {
            let log_paths = collect_changepack_log_paths(changepacks_dir).await?;
            let log_reads =
                futures_util::future::join_all(log_paths.iter().map(tokio::fs::read)).await;
            anyhow::Ok((log_paths, log_reads))
        }
    );

    let mut snapshots = Vec::with_capacity(manifest_paths.len());
    for (path, result) in manifest_paths.into_iter().zip(manifest_reads) {
        let bytes = match result {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to snapshot manifest {}", path.display()));
            }
        };
        snapshots.push(FileSnapshot { path, bytes });
    }

    let (log_paths, log_reads) = log_batch?;
    let mut logs = Vec::with_capacity(log_paths.len());
    for (path, result) in log_paths.into_iter().zip(log_reads) {
        let bytes = result
            .with_context(|| format!("failed to snapshot changepack log {}", path.display()))?;
        logs.push(FileSnapshot {
            path,
            bytes: Some(bytes),
        });
    }

    Ok(UpdateStateSnapshot {
        manifests: snapshots,
        changepacks_dir: changepacks_dir.to_path_buf(),
        logs,
    })
}

/// Restore every snapshot concurrently, appending one failure string per path
/// that could not be restored.
///
/// The snapshot paths within a single batch are unique (manifest paths are
/// deduplicated by [`collect_update_snapshot_paths`] and log paths come from a
/// directory listing), so no two futures touch the same file and the fan-out
/// stays race-free. Failures are collected by zipping the results back against
/// `snapshots`, which keeps the reported order (and therefore the joined error
/// message) byte-identical to a sequential restore.
async fn restore_file_snapshots(snapshots: &[FileSnapshot], failures: &mut Vec<String>) {
    let results = futures_util::future::join_all(snapshots.iter().map(|snapshot| async move {
        match &snapshot.bytes {
            Some(bytes) => tokio::fs::write(&snapshot.path, bytes).await,
            None => match tokio::fs::remove_file(&snapshot.path).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            },
        }
    }))
    .await;

    for (snapshot, result) in snapshots.iter().zip(results) {
        if let Err(error) = result {
            failures.push(format!("{}: {error}", snapshot.path.display()));
        }
    }
}

async fn rollback_update_state(snapshots: &UpdateStateSnapshot) -> Result<()> {
    let mut failures = Vec::new();

    restore_file_snapshots(&snapshots.manifests, &mut failures).await;

    let original_logs = snapshots
        .logs
        .iter()
        .map(|snapshot| snapshot.path.as_path())
        .collect::<HashSet<_>>();
    match collect_changepack_log_paths(&snapshots.changepacks_dir).await {
        Ok(current_logs) => {
            // Logs created by the failed update are distinct directory entries,
            // so their removals can overlap. "Remove this path, treat an
            // already-absent one as success, and otherwise record
            // `path: error`" is exactly the `bytes: None` contract of
            // [`restore_file_snapshots`], down to the failure ordering, so the
            // stale logs are handed to it as removal snapshots instead of the
            // policy being spelled out a second time here.
            let stale_logs = current_logs
                .into_iter()
                .filter(|path| !original_logs.contains(path.as_path()))
                .map(|path| FileSnapshot { path, bytes: None })
                .collect::<Vec<_>>();
            restore_file_snapshots(&stale_logs, &mut failures).await;
        }
        Err(error) => failures.push(format!("{}: {error}", snapshots.changepacks_dir.display())),
    }
    restore_file_snapshots(&snapshots.logs, &mut failures).await;

    if failures.is_empty() {
        Ok(())
    } else {
        bail!(failures.join("; "))
    }
}

/// Drive every future in `futures` concurrently to completion and return the
/// first error, if any.
///
/// Every future is polled to completion even when an earlier one already
/// failed: `join_all` never short-circuits, so the failure of one manifest
/// write cannot leave a sibling write half-done and unaccounted for. The
/// rollback path relies on that: it restores the snapshot of every path the
/// fan-out could have touched, not only the ones that succeeded.
async fn join_all_results<F>(futures: impl IntoIterator<Item = F>) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
{
    futures_util::future::join_all(futures)
        .await
        .into_iter()
        .collect::<Result<()>>()
}

async fn apply_project_version_updates(update_projects: &mut [UpdateProjectMut<'_>]) -> Result<()> {
    join_all_results(
        update_projects
            .iter_mut()
            .map(|(project, update_type)| project.update_version(*update_type)),
    )
    .await
}

async fn apply_workspace_dependency_updates(
    workspace_projects: &[WorkspaceRef<'_>],
    projects: &[&dyn Package],
) -> Result<()> {
    join_all_results(
        workspace_projects
            .iter()
            .map(|workspace| workspace.update_workspace_dependencies(projects)),
    )
    .await
}

/// Every manifest the finders know about that carries version references to
/// discovered packages without being a managed project itself.
///
/// See [`ProjectFinder::dependency_reference_manifests`]; the CLI only merges
/// the per-finder answers so both the transaction snapshot and the rewrite
/// step read the same set.
fn collect_dependency_reference_manifests(
    project_finders: &[Box<dyn ProjectFinder>],
) -> Vec<PathBuf> {
    project_finders
        .iter()
        .flat_map(|finder| finder.dependency_reference_manifests())
        .collect()
}

async fn apply_dependency_reference_updates(
    project_finders: &[Box<dyn ProjectFinder>],
    projects: &[&dyn Package],
) -> Result<()> {
    join_all_results(
        project_finders
            .iter()
            .map(|finder| finder.sync_dependency_references(projects)),
    )
    .await
}

/// Merge workspace-inherited package updates into workspace entries.
/// Packages with `version.workspace = true` should have their bumps promoted
/// to the workspace level (most significant bump wins). The packages are then
/// removed from the update map since their Cargo.toml doesn't need changes.
///
/// Returns the `(pkg_rel_path, ws_rel_path)` pairs that were actually folded
/// (member entry present and removed). The caller needs these to clear a folded
/// member's changepack log in lock-step with its workspace root: the member's
/// own path vanishes from `update_map` here, so a language-filtered
/// `applied_paths` snapshot must re-add it whenever its workspace root survived
/// the filter — otherwise `clear_applied_update_logs` retains the member's log
/// and it is re-applied (double-bumped) on the next `update`.
fn merge_workspace_inherited_updates(
    update_map: &mut HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    projects: &[&Project],
    repo_root_path: &Path,
) -> Vec<(PathBuf, PathBuf)> {
    // Single pass: fold each workspace-inheriting member into its workspace
    // root as soon as it is discovered, instead of staging the candidate pairs
    // in an intermediate `Vec` and re-walking it. The split was never required
    // by the borrow checker (`rel_path` borrows from `pkg.path()`, not from
    // `update_map`), and fusing is observationally equivalent: every project
    // owns a distinct manifest path, and a `Project` is either a `Package` or a
    // `Workspace` but never both, so a member's `rel_path` can never collide
    // with a workspace root path inserted earlier in the same pass. Each
    // iteration therefore only ever touches keys no other iteration reads.
    // Fusing removes one `Vec` allocation and the redundant `contains_key`
    // probe that preceded every `remove`.
    //
    // The returned pairs are the folds that actually happened, so the caller can
    // clear each member's changepack log alongside its workspace root. Only a
    // `Project::Package` that inherits its workspace version can ever push, so
    // `projects.len()` was not a tight bound: in a polyglot monorepo the
    // workspaces, the standalone packages, and every package that pins its own
    // version are all counted by it and none of them can fold, leaving a
    // two-`PathBuf` slot reserved and never written for each. Counting the
    // inheriting members once up front is a cheap pass over borrows already in
    // cache and reserves the real upper bound, the same exact-reservation
    // policy `collect_update_snapshot_paths` already applies with its
    // `java_count`.
    let inheriting_count = projects
        .iter()
        .filter(
            |project| matches!(project, Project::Package(pkg) if pkg.inherits_workspace_version()),
        )
        .count();
    let mut merged_pairs: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(inheriting_count);

    for &project in projects {
        if let Project::Package(pkg) = project
            && pkg.inherits_workspace_version()
            && let Ok(rel_path) = get_relative_path_ref(repo_root_path, pkg.path())
            && let Some(ws_root) = pkg.workspace_root_path()
            && let Ok(ws_path) = get_relative_path(repo_root_path, ws_root)
            // `remove_entry` doubles as the presence check AND yields the map's
            // own owned key: it takes ownership of the member entry (avoiding a
            // `Clone` requirement on the logs) and hands back the `PathBuf` that
            // was already allocated for the key, so no second `PathBuf` is
            // allocated per folded member.
            && let Some((owned_rel_path, (update_type, logs))) = update_map.remove_entry(rel_path)
        {
            // Fast-path: `HashMap::get_mut` on an existing key is zero-alloc,
            // whereas `entry(ws_path.clone()).or_insert(...)` unconditionally
            // clones the `PathBuf` even when the workspace root is already a
            // key — common when several workspace-inheriting members fold into
            // the same root, or the root was already directly bumped. Mirrors
            // the established idiom in `gen_update_map.rs` and
            // `apply_reverse_dependencies`; semantics are byte-identical (same
            // mutable entry for the same `ws_path`).
            let ws_entry = if let Some(existing) = update_map.get_mut(&ws_path) {
                existing
            } else {
                update_map
                    .entry(ws_path.clone())
                    .or_insert((UpdateType::Patch, vec![]))
            };
            // More significant bump wins (Major=0 < Minor=1 < Patch=2)
            if update_type < ws_entry.0 {
                ws_entry.0 = update_type;
            }
            ws_entry.1.extend(logs);
            merged_pairs.push((owned_rel_path, ws_path));
        }
    }
    merged_pairs
}

#[cfg(test)]
mod tests {
    use super::{
        FileSnapshot, UpdateArgs, UpdateProjectMut, UpdateStateSnapshot, WorkspaceRef,
        apply_project_version_updates, apply_workspace_dependency_updates, collect_projects,
        collect_update_packages, collect_update_project_muts, collect_update_snapshot_paths,
        collect_workspace_projects, merge_workspace_inherited_updates, persist_carry_forward_logs,
        preview_and_confirm, restore_file_snapshots, rollback_update_error, rollback_update_state,
        snapshot_update_state, validate_update_project_paths,
    };
    use anyhow::{Result, bail};
    use async_trait::async_trait;
    use changepacks_core::{
        ChangePackLog, ChangePackResultLog, Language, Package, Project, ProjectFinder, UpdateType,
        Workspace,
    };
    use changepacks_utils::{
        clear_update_logs, collect_changepack_log_paths,
        test_support::{DirGuard, git_add_and_commit, init_git_repo},
    };
    use clap::Parser;
    use rstest::rstest;
    use serial_test::serial;
    use std::{
        collections::{BTreeMap, HashMap, HashSet},
        future::Future,
        path::{Path, PathBuf},
    };
    use tempfile::TempDir;

    use crate::{options::FormatOptions, prompter::MockPrompter};

    #[tokio::test]
    async fn failed_pin_batch_restores_sibling_pins_and_first_version() -> Result<()> {
        let repo = TempDir::new()?;
        let logs = repo.path().join(".changepacks");
        std::fs::create_dir(&logs)?;
        let lib = PathBuf::from("packages/lib/package.json");
        let broken = repo.path().join("packages/broken/package.json");
        let consumer = repo.path().join("packages/app/package.json");
        let original = "{\r\n  \"optionalDependencies\": {\"lib\":\"workspace:^1.0.0\"}\r\n}\r\n";
        let mut finder = changepacks_node::NodeProjectFinder::for_versioning();
        for (relative, json) in [
            ("package.json", r#"{"workspaces":["packages/*"]}"#),
            ("packages/lib/package.json", r#"{"name":"lib"}"#),
            ("packages/broken/package.json", original),
            ("packages/app/package.json", original),
            (
                "packages/other/package.json",
                r#"{"dependencies":{"base":"workspace:1.0.0"}}"#,
            ),
        ] {
            let path = repo.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, json)?;
            finder.visit(&path, Path::new(relative)).await?;
        }
        let plan = HashMap::from([(lib.clone(), (UpdateType::Patch, Vec::new()))]);
        finder.plan_dependency_references(&|path| plan.contains_key(path));
        let mut finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(finder)];
        let references = super::collect_dependency_reference_manifests(&finders);
        assert_eq!(references, [broken.clone(), consumer.clone()]);
        let mut updates = collect_update_project_muts(&mut finders, &plan, repo.path())?;
        let paths = collect_update_snapshot_paths(&updates, references);
        let snapshot = snapshot_update_state(paths, &logs).await?;
        apply_project_version_updates(&mut updates).await?;
        drop(updates);

        let projects = collect_projects(&finders);
        let packages = collect_update_packages(&projects, &plan, repo.path())?;
        // The first read fails. Its sibling must still finish writing before
        // the error reaches the transaction and triggers rollback.
        std::fs::write(&broken, "invalid")?;
        super::apply_dependency_reference_updates(&finders, &packages)
            .await
            .unwrap_err();
        let bumped = packages[0].version().unwrap();
        assert!(std::fs::read_to_string(&consumer)?.contains(&format!("workspace:^{bumped}")));
        rollback_update_state(&snapshot).await?;
        assert_eq!(std::fs::read_to_string(broken)?, original);
        assert_eq!(std::fs::read_to_string(consumer)?, original);
        assert_eq!(
            std::fs::read_to_string(repo.path().join(lib))?,
            r#"{"name":"lib"}"#
        );
        Ok(())
    }

    async fn apply_updates_unchecked(
        update_projects: &mut [UpdateProjectMut<'_>],
        workspace_projects: &[WorkspaceRef<'_>],
    ) -> Result<()> {
        apply_project_version_updates(update_projects).await?;

        // Fast-path the dominant no-op case: a package-only repo has zero
        // workspaces, so the `Vec<&dyn Package>` build + walk below and the
        // trailing `join_all` over `workspace_projects` are pure no-ops. Bail
        // here to skip that allocation and walk entirely. Behavior-preserving:
        // an empty `workspace_projects` already produced an empty `join_all`,
        // and `projects` is consumed only by that call. Semantic mirror of the
        // `is_empty()` guards in `apply_reverse_dependencies`,
        // `apply_update_on_rules`, and `RustWorkspace::update_workspace_dependencies`.
        if workspace_projects.is_empty() {
            return Ok(());
        }

        let mut projects: Vec<&dyn Package> = Vec::with_capacity(update_projects.len());
        for (project, _) in &*update_projects {
            if let Project::Package(package) = &**project {
                projects.push(package.as_ref());
            }
        }

        apply_workspace_dependency_updates(workspace_projects, &projects).await?;

        Ok(())
    }

    async fn run_update_transaction(
        manifest_paths: Vec<PathBuf>,
        changepacks_dir: &Path,
        update: impl Future<Output = Result<()>>,
        cleanup: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let snapshots = snapshot_update_state(manifest_paths, changepacks_dir).await?;
        let result = match update.await {
            Ok(()) => cleanup.await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => Ok(()),
            Err(update_error) => rollback_update_error(&snapshots, update_error).await,
        }
    }

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        update: UpdateArgs,
    }

    // Field name `is_changed` matches the `impl_basic_accessors!()`
    // macro contract (see `crates/core/src/project_finder.rs`) so the
    // shared macro can generate every trivial accessor. Locks the
    // macro's field-name contract at this CLI-test surface the same way
    // the core-crate test mocks `MockPackage` / `MockWorkspace` in
    // `crates/core/src/test_support.rs` do — a future rename of the
    // macro's expected field name trips a compile error here immediately.
    // Extra fields (`inherits_ws_version`, `workspace_root`) stay put
    // — the macro is scoped to the seven basic accessors and leaves the
    // Rust-specific `inherits_workspace_version` /
    // `workspace_root_path` overrides hand-rolled below.
    #[derive(Debug)]
    struct MockInheritPackage {
        name: Option<String>,
        version: Option<String>,
        path: PathBuf,
        relative_path: PathBuf,
        language: Language,
        dependencies: HashSet<String>,
        is_changed: bool,
        inherits_ws_version: bool,
        workspace_root: Option<PathBuf>,
    }

    impl MockInheritPackage {
        fn new(
            path: &str,
            relative_path: &str,
            inherits_ws_version: bool,
            workspace_root: Option<&str>,
        ) -> Self {
            Self {
                name: Some("mock-package".to_string()),
                version: Some("1.0.0".to_string()),
                path: PathBuf::from(path),
                relative_path: PathBuf::from(relative_path),
                language: Language::Rust,
                dependencies: HashSet::new(),
                is_changed: false,
                inherits_ws_version,
                workspace_root: workspace_root.map(PathBuf::from),
            }
        }
    }

    #[async_trait]
    impl Package for MockInheritPackage {
        // Consumes the same `impl_basic_accessors!()` macro that every
        // core-crate test mock uses — collapses the seven byte-identical
        // trivial accessors (`name`, `version`, `path`, `relative_path`,
        // `is_changed`, `set_changed`, `set_name`) into one macro
        // invocation. The two Rust-specific overrides
        // (`inherits_workspace_version`, `workspace_root_path`) stay
        // hand-rolled below because the macro is scoped to the seven
        // basic accessors.
        changepacks_core::impl_basic_accessors!();

        async fn update_version(&mut self, _update_type: UpdateType) -> Result<()> {
            Ok(())
        }

        fn language(&self) -> Language {
            self.language
        }

        changepacks_core::impl_dependencies_accessors!();

        fn default_publish_command(&self) -> String {
            "echo publish".to_string()
        }
        fn default_dry_run_publish_command(&self) -> Option<String> {
            Some("echo publish --dry-run".to_string())
        }

        fn inherits_workspace_version(&self) -> bool {
            self.inherits_ws_version
        }

        fn workspace_root_path(&self) -> Option<&Path> {
            self.workspace_root.as_deref()
        }
    }

    #[derive(Debug)]
    struct FileUpdatingPackage {
        name: Option<String>,
        version: Option<String>,
        path: PathBuf,
        relative_path: PathBuf,
        language: Language,
        dependencies: HashSet<String>,
        is_changed: bool,
        updated_bytes: Vec<u8>,
    }

    #[async_trait]
    impl Package for FileUpdatingPackage {
        changepacks_core::impl_basic_accessors!();

        async fn update_version(&mut self, _update_type: UpdateType) -> Result<()> {
            tokio::fs::write(&self.path, &self.updated_bytes).await?;
            Ok(())
        }

        fn language(&self) -> Language {
            self.language
        }

        changepacks_core::impl_dependencies_accessors!();

        fn default_publish_command(&self) -> String {
            "echo publish".to_string()
        }

        fn default_dry_run_publish_command(&self) -> Option<String> {
            Some("echo publish --dry-run".to_string())
        }
    }

    #[derive(Debug)]
    struct FileUpdatingWorkspace {
        name: Option<String>,
        version: Option<String>,
        path: PathBuf,
        relative_path: PathBuf,
        language: Language,
        dependencies: HashSet<String>,
        is_changed: bool,
        updated_bytes: Vec<u8>,
        fail_dependency_update: bool,
    }

    #[async_trait]
    impl Workspace for FileUpdatingWorkspace {
        changepacks_core::impl_basic_accessors!();

        async fn update_version(&mut self, _update_type: UpdateType) -> Result<()> {
            Ok(())
        }

        fn language(&self) -> Language {
            self.language
        }

        changepacks_core::impl_dependencies_accessors!();

        fn default_publish_command(&self) -> String {
            "echo publish".to_string()
        }

        fn default_dry_run_publish_command(&self) -> Option<String> {
            Some("echo publish --dry-run".to_string())
        }

        async fn update_workspace_dependencies(&self, _packages: &[&dyn Package]) -> Result<()> {
            tokio::fs::write(&self.path, &self.updated_bytes).await?;
            if self.fail_dependency_update {
                bail!("deliberate workspace dependency failure");
            }
            Ok(())
        }
    }

    fn file_updating_project(path: PathBuf, updated_bytes: &[u8]) -> Project {
        Project::Package(Box::new(FileUpdatingPackage {
            name: Some("file-package".to_string()),
            version: Some("1.0.0".to_string()),
            relative_path: PathBuf::from("package.json"),
            path,
            language: Language::Node,
            dependencies: HashSet::new(),
            is_changed: false,
            updated_bytes: updated_bytes.to_vec(),
        }))
    }

    fn file_updating_workspace(
        path: PathBuf,
        updated_bytes: &[u8],
        fail_dependency_update: bool,
    ) -> FileUpdatingWorkspace {
        FileUpdatingWorkspace {
            name: Some("file-workspace".to_string()),
            version: Some("1.0.0".to_string()),
            relative_path: PathBuf::from("Cargo.toml"),
            path,
            language: Language::Rust,
            dependencies: HashSet::new(),
            is_changed: false,
            updated_bytes: updated_bytes.to_vec(),
            fail_dependency_update,
        }
    }

    #[derive(Debug)]
    struct MockFinder {
        projects: Vec<Project>,
    }

    impl MockFinder {
        fn new(projects: Vec<Project>) -> Self {
            Self { projects }
        }
    }

    #[async_trait]
    impl ProjectFinder for MockFinder {
        fn projects(&self) -> Vec<&Project> {
            self.projects.iter().collect()
        }

        fn projects_mut(&mut self) -> Vec<&mut Project> {
            self.projects.iter_mut().collect()
        }

        fn project_count(&self) -> usize {
            self.projects.len()
        }

        fn project_files(&self) -> &[&str] {
            &["Cargo.toml"]
        }

        async fn visit(&mut self, _path: &Path, _relative_path: &Path) -> Result<()> {
            Ok(())
        }
    }

    fn mock_package_project(
        path: &str,
        relative_path: &str,
        inherits_ws_version: bool,
        workspace_root: Option<&str>,
    ) -> Project {
        Project::Package(Box::new(MockInheritPackage::new(
            path,
            relative_path,
            inherits_ws_version,
            workspace_root,
        )))
    }

    fn mock_log(note: &str) -> ChangePackResultLog {
        ChangePackResultLog::new(UpdateType::Patch, note.to_string())
    }

    fn update_args(dry_run: bool, yes: bool, format: FormatOptions) -> UpdateArgs {
        UpdateArgs {
            dry_run,
            yes,
            format,
            remote: false,
            language: Vec::new(),
        }
    }

    async fn ignored_update_fixture(
        ignore_pattern: &str,
        changed_manifest: &str,
        files: &[(&str, &str)],
    ) -> Result<TempDir> {
        let repository = TempDir::new()?;
        init_git_repo(repository.path());

        let changepacks_dir = repository.path().join(".changepacks");
        tokio::fs::create_dir_all(&changepacks_dir).await?;
        tokio::fs::write(
            changepacks_dir.join("config.json"),
            serde_json::to_vec(&serde_json::json!({ "ignore": [ignore_pattern] }))?,
        )
        .await?;

        for (relative_path, contents) in files {
            let path = repository.path().join(relative_path);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(path, contents).await?;
        }

        let changes = BTreeMap::from([(PathBuf::from(changed_manifest), UpdateType::Minor)]);
        let log = ChangePackLog::new(changes, "visible package update".to_string());
        tokio::fs::write(
            changepacks_dir.join("changepack_log_ignore_boundary.json"),
            serde_json::to_vec(&log)?,
        )
        .await?;
        git_add_and_commit(repository.path(), "ignored update fixture");

        Ok(repository)
    }

    fn assert_no_unresolved_ignored_path(result: &Result<()>, ignored_path: &str) {
        let unresolved_ignored_path = result.as_ref().err().is_some_and(|error| {
            let message = error.to_string();
            message.contains("unresolved changepack update paths") && message.contains(ignored_path)
        });
        assert!(
            !unresolved_ignored_path,
            "update reported ignored manifest as unresolved: {}",
            result
                .as_ref()
                .expect_err("an unresolved error was expected")
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_update_does_not_expand_into_ignored_dependent() -> Result<()> {
        const VISIBLE_MANIFEST: &str = r#"{
  "name": "visible-core",
  "version": "1.0.0"
}
"#;
        const IGNORED_MANIFEST: &str = r#"{
  "name": "ignored-dependent",
  "version": "1.0.0",
  "dependencies": {
    "visible-core": "workspace:*"
  }
}
"#;
        let repository = ignored_update_fixture(
            "packages/ignored/**",
            "packages/visible/package.json",
            &[
                ("packages/visible/package.json", VISIBLE_MANIFEST),
                ("packages/ignored/package.json", IGNORED_MANIFEST),
            ],
        )
        .await?;
        let visible_path = repository.path().join("packages/visible/package.json");
        let ignored_path = repository.path().join("packages/ignored/package.json");
        let _current_dir = DirGuard::change_to(repository.path());

        let result = super::handle_update_with_prompter(
            &update_args(false, true, FormatOptions::Json),
            &MockPrompter::default(),
        )
        .await;

        assert_no_unresolved_ignored_path(&result, "packages/ignored/package.json");
        result?;
        let visible: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(visible_path).await?)?;
        assert_eq!(visible["version"], "1.1.0");
        assert_eq!(
            tokio::fs::read(ignored_path).await?,
            IGNORED_MANIFEST.as_bytes()
        );
        Ok(())
    }

    #[tokio::test]
    #[serial]
    async fn test_update_does_not_rewrite_ignored_rust_workspace_path_dependency() -> Result<()> {
        const VISIBLE_MANIFEST: &str = r#"[package]
name = "visible-core"
version = "1.0.0"
edition = "2024"
"#;
        const IGNORED_MANIFEST: &str = r#"[workspace]
members = []
resolver = "3"

[workspace.dependencies.visible-core]
version = "1.0.0"
path = "../visible"
"#;
        let repository = ignored_update_fixture(
            "ignored/**",
            "visible/Cargo.toml",
            &[
                ("visible/Cargo.toml", VISIBLE_MANIFEST),
                ("ignored/Cargo.toml", IGNORED_MANIFEST),
            ],
        )
        .await?;
        let visible_path = repository.path().join("visible/Cargo.toml");
        let ignored_path = repository.path().join("ignored/Cargo.toml");
        let _current_dir = DirGuard::change_to(repository.path());

        let result = super::handle_update_with_prompter(
            &update_args(false, true, FormatOptions::Json),
            &MockPrompter::default(),
        )
        .await;

        assert_no_unresolved_ignored_path(&result, "ignored/Cargo.toml");
        result?;
        let visible = tokio::fs::read_to_string(visible_path).await?;
        assert!(visible.contains("version = \"1.1.0\""));
        assert_eq!(
            tokio::fs::read(ignored_path).await?,
            IGNORED_MANIFEST.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn test_preview_and_confirm_dry_run_stops_before_confirmation() -> Result<()> {
        let mut project = mock_package_project("/repo/Cargo.toml", "Cargo.toml", false, None);
        let projects = vec![(&mut project, UpdateType::Patch)];
        let prompter = MockPrompter {
            confirm_value: true,
            ..Default::default()
        };

        assert!(!preview_and_confirm(
            &update_args(true, false, FormatOptions::Json),
            &prompter,
            &projects,
        )?);
        Ok(())
    }

    #[test]
    fn test_preview_and_confirm_yes_bypasses_declining_prompter() -> Result<()> {
        let mut project = mock_package_project("/repo/Cargo.toml", "Cargo.toml", false, None);
        let projects = vec![(&mut project, UpdateType::Minor)];
        let prompter = MockPrompter {
            confirm_value: false,
            ..Default::default()
        };

        assert!(preview_and_confirm(
            &update_args(false, true, FormatOptions::Json),
            &prompter,
            &projects,
        )?);
        Ok(())
    }

    #[test]
    fn test_preview_and_confirm_decline_stops_update() -> Result<()> {
        let mut project = mock_package_project("/repo/Cargo.toml", "Cargo.toml", false, None);
        let projects = vec![(&mut project, UpdateType::Major)];
        let prompter = MockPrompter {
            confirm_value: false,
            ..Default::default()
        };

        assert!(!preview_and_confirm(
            &update_args(false, false, FormatOptions::Json),
            &prompter,
            &projects,
        )?);
        Ok(())
    }

    #[test]
    fn test_preview_and_confirm_propagates_preview_error() {
        let mut package = MockInheritPackage::new("/repo/Cargo.toml", "Cargo.toml", false, None);
        package.version = Some("not-a-version".to_string());
        let mut project = Project::Package(Box::new(package));
        let projects = vec![(&mut project, UpdateType::Patch)];

        let error = preview_and_confirm(
            &update_args(false, false, FormatOptions::Stdout),
            &MockPrompter::default(),
            &projects,
        )
        .expect_err("invalid version should fail while rendering the preview");

        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn test_collect_workspace_projects_returns_only_workspaces() {
        let workspace_path = PathBuf::from("/repo/Cargo.toml");
        let finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(MockFinder::new(vec![
            mock_package_project(
                "/repo/crates/pkg/Cargo.toml",
                "crates/pkg/Cargo.toml",
                false,
                None,
            ),
            Project::Workspace(Box::new(file_updating_workspace(
                workspace_path.clone(),
                b"updated",
                false,
            ))),
        ]))];

        let projects = collect_projects(&finders);
        let workspaces = collect_workspace_projects(&projects);

        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].path(), workspace_path);
    }

    fn summarize_update_map(
        update_map: &HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    ) -> HashMap<PathBuf, (UpdateType, usize)> {
        update_map
            .iter()
            .map(|(path, (update_type, logs))| (path.clone(), (*update_type, logs.len())))
            .collect()
    }

    #[test]
    fn test_collect_update_snapshot_paths_includes_deduplicated_java_properties() {
        let project_path = PathBuf::from("/repo/java/build.gradle.kts");
        let properties_path = PathBuf::from("/repo/java/gradle.properties");
        let mut project = Project::Package(Box::new(FileUpdatingPackage {
            name: Some("java-package".to_string()),
            version: Some("1.0.0".to_string()),
            path: project_path.clone(),
            relative_path: PathBuf::from("java/build.gradle.kts"),
            language: Language::Java,
            dependencies: HashSet::new(),
            is_changed: false,
            updated_bytes: Vec::new(),
        }));
        let update_projects = vec![(&mut project, UpdateType::Patch)];

        let paths = collect_update_snapshot_paths(
            &update_projects,
            vec![project_path.clone(), project_path.clone()],
        );

        assert_eq!(paths, vec![project_path, properties_path]);
    }

    #[tokio::test]
    async fn test_failed_update_transaction_restores_manifests_and_preserves_logs() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let package_path = temp_dir.path().join("package.json");
        let workspace_path = temp_dir.path().join("Cargo.toml");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_atomic.json");
        let original_package = b"{\r\n  \"version\": \"1.0.0\"\r\n}\r\n";
        let original_workspace = b"[workspace.package]\nversion = \"1.0.0\"\n";
        let original_log = b"{\"changes\":{\"package.json\":\"patch\"}}\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&package_path, original_package).await?;
        tokio::fs::write(&workspace_path, original_workspace).await?;
        tokio::fs::write(&log_path, original_log).await?;

        let mut project = file_updating_project(package_path.clone(), b"{\"version\":\"1.0.1\"}\n");
        let workspace = file_updating_workspace(
            workspace_path.clone(),
            b"[workspace.package]\nversion = \"1.0.1\"\n",
            true,
        );
        let mut update_projects = vec![(&mut project, UpdateType::Patch)];
        let workspaces: Vec<&dyn Workspace> = vec![&workspace];

        let error = run_update_transaction(
            vec![
                package_path.clone(),
                workspace_path.clone(),
                package_path.clone(),
            ],
            &changepacks_dir,
            apply_updates_unchecked(&mut update_projects, &workspaces),
            async { Ok(()) },
        )
        .await
        .expect_err("the workspace rewrite should fail after writing");

        assert_eq!(error.to_string(), "deliberate workspace dependency failure");
        assert_eq!(tokio::fs::read(&package_path).await?, original_package);
        assert_eq!(tokio::fs::read(&workspace_path).await?, original_workspace);
        assert_eq!(tokio::fs::read(&log_path).await?, original_log);
        Ok(())
    }

    #[tokio::test]
    async fn test_later_update_failure_restores_gradle_properties_and_log() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let properties_path = temp_dir.path().join("gradle.properties");
        let later_manifest_path = temp_dir.path().join("package.json");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_java.json");
        let original_properties = b"version = 1.0.0 # exact\r\n";
        let original_manifest = b"{\"version\":\"1.0.0\"}\n";
        let original_log = b"{\"changes\":{\"build.gradle.kts\":\"Patch\"}}\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&properties_path, original_properties).await?;
        tokio::fs::write(&later_manifest_path, original_manifest).await?;
        tokio::fs::write(&log_path, original_log).await?;

        let error = run_update_transaction(
            vec![properties_path.clone(), later_manifest_path.clone()],
            &changepacks_dir,
            async {
                tokio::fs::write(&properties_path, b"version = 1.0.1 # exact\r\n").await?;
                tokio::fs::write(&later_manifest_path, b"{\"version\":\"1.0.1\"}\n").await?;
                bail!("deliberate later project update failure")
            },
            async { Ok(()) },
        )
        .await
        .expect_err("a later project update should fail after the property write");

        assert_eq!(error.to_string(), "deliberate later project update failure");
        assert_eq!(
            tokio::fs::read(&properties_path).await?,
            original_properties
        );
        assert_eq!(
            tokio::fs::read(&later_manifest_path).await?,
            original_manifest
        );
        assert_eq!(tokio::fs::read(&log_path).await?, original_log);
        Ok(())
    }

    #[tokio::test]
    async fn test_failed_update_removes_new_gradle_properties_and_preserves_log() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let properties_path = temp_dir.path().join("gradle.properties");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_java.json");
        let original_log = b"{\"changes\":{\"build.gradle\":\"Patch\"}}\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&log_path, original_log).await?;

        let error = run_update_transaction(
            vec![properties_path.clone()],
            &changepacks_dir,
            async {
                tokio::fs::write(&properties_path, b"version=1.0.1\n").await?;
                bail!("deliberate failure after creating properties")
            },
            async { Ok(()) },
        )
        .await
        .expect_err("the update should fail after creating gradle.properties");

        assert_eq!(
            error.to_string(),
            "deliberate failure after creating properties"
        );
        assert!(!tokio::fs::try_exists(&properties_path).await?);
        assert_eq!(tokio::fs::read(&log_path).await?, original_log);
        Ok(())
    }

    #[tokio::test]
    async fn test_failed_update_transaction_removes_manifest_missing_at_snapshot() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let manifest_path = temp_dir.path().join("generated.json");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        tokio::fs::create_dir(&changepacks_dir).await?;

        let error = run_update_transaction(
            vec![manifest_path.clone()],
            &changepacks_dir,
            async {
                tokio::fs::write(&manifest_path, b"generated during update\n").await?;
                bail!("deliberate update failure")
            },
            async { Ok(()) },
        )
        .await
        .expect_err("the update should fail after creating the manifest");

        assert_eq!(error.to_string(), "deliberate update failure");
        assert!(!manifest_path.exists());
        Ok(())
    }

    /// Pins the non-`NotFound` manifest arm of `snapshot_update_state`, which is
    /// the only place that distinguishes "manifest does not exist yet" (recorded
    /// as `None` so rollback deletes it) from "manifest could not be read".
    /// A manifest path that resolves to a directory makes `tokio::fs::read` fail
    /// with a kind other than `NotFound` on both Windows and Unix, so the
    /// snapshot must abort and name the offending path.
    ///
    /// The sibling `failed to snapshot changepack log` context is deliberately
    /// left without a unit test: `collect_changepack_log_paths` only yields
    /// entries whose `file_type().is_file()` holds, so the same directory trick
    /// never reaches that read, and the remaining ways to make it fail
    /// (permission bits, deletion racing the listing) are platform-specific or
    /// non-deterministic.
    #[tokio::test]
    async fn test_snapshot_update_state_reports_manifest_read_failure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let manifest_path = temp_dir.path().join("as_dir");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        tokio::fs::create_dir(&manifest_path).await?;
        tokio::fs::create_dir(&changepacks_dir).await?;

        // `UpdateStateSnapshot` is intentionally not `Debug`, so `expect_err`
        // is unavailable here and the error is destructured instead.
        let Err(error) = snapshot_update_state(vec![manifest_path.clone()], &changepacks_dir).await
        else {
            panic!("reading a directory as a manifest must fail the snapshot");
        };

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(&format!(
                "failed to snapshot manifest {}",
                manifest_path.display()
            )),
            "unexpected error: {rendered}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_cleanup_failure_transaction_restores_multiple_original_logs_and_removes_new_log()
    -> Result<()> {
        let temp_dir = TempDir::new()?;
        let manifest_path = temp_dir.path().join("package.json");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let removed_log = changepacks_dir.join("changepack_log_removed.json");
        let rewritten_log = changepacks_dir.join("changepack_log_rewritten.JSON");
        let created_log = changepacks_dir.join("changepack_log_created.json");
        let original_manifest = b"{\r\n  \"version\": \"1.0.0\"\r\n}\r\n";
        let original_removed_log = b"{\"changes\":{\"package.json\":\"Patch\"}}\n";
        let original_rewritten_log = b"{\n  \"changes\": {\"other/package.json\": \"Minor\"}\n}\n";

        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&manifest_path, original_manifest).await?;
        tokio::fs::write(&removed_log, original_removed_log).await?;
        tokio::fs::write(&rewritten_log, original_rewritten_log).await?;

        let error = run_update_transaction(
            vec![manifest_path.clone()],
            &changepacks_dir,
            async {
                tokio::fs::write(&manifest_path, b"{\"version\":\"1.0.1\"}\n").await?;
                Ok(())
            },
            async {
                tokio::fs::remove_file(&removed_log).await?;
                tokio::fs::write(&rewritten_log, b"{\"changes\":{}}\n").await?;
                tokio::fs::write(&created_log, b"new log that did not exist before\n").await?;
                bail!("deliberate mid-cleanup failure")
            },
        )
        .await
        .expect_err("cleanup should fail after partially mutating the log set");

        assert_eq!(error.to_string(), "deliberate mid-cleanup failure");
        assert_eq!(tokio::fs::read(&manifest_path).await?, original_manifest);
        assert_eq!(tokio::fs::read(&removed_log).await?, original_removed_log);
        assert_eq!(
            tokio::fs::read(&rewritten_log).await?,
            original_rewritten_log
        );
        assert!(
            !created_log.exists(),
            "rollback must remove newly created logs"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_cleanup_failure_restores_gradle_properties_and_changepack_logs() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let properties_path = temp_dir.path().join("gradle.properties");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_java.json");
        let original_properties = b"version: 3.0.0 ! exact\n";
        let original_log = b"{\"changes\":{\"build.gradle\":\"Minor\"}}\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&properties_path, original_properties).await?;
        tokio::fs::write(&log_path, original_log).await?;

        let error = run_update_transaction(
            vec![properties_path.clone()],
            &changepacks_dir,
            async {
                tokio::fs::write(&properties_path, b"version: 3.1.0 ! exact\n").await?;
                Ok(())
            },
            async {
                tokio::fs::remove_file(&log_path).await?;
                bail!("deliberate cleanup failure after removing Java log")
            },
        )
        .await
        .expect_err("cleanup should fail after the Gradle property write");

        assert_eq!(
            error.to_string(),
            "deliberate cleanup failure after removing Java log"
        );
        assert_eq!(
            tokio::fs::read(&properties_path).await?,
            original_properties
        );
        assert_eq!(tokio::fs::read(&log_path).await?, original_log);
        Ok(())
    }

    #[tokio::test]
    async fn test_post_write_failure_restores_original_log_and_removes_carry_forward_log()
    -> Result<()> {
        let temp_dir = TempDir::new()?;
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let original_log_path = changepacks_dir.join("changepack_log_original.json");
        let original_log = b"{\"changes\":{\"Cargo.toml\":\"Minor\"},\"note\":\"original\"}\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&original_log_path, original_log).await?;
        let carry_forward_log = ChangePackLog::new(
            BTreeMap::from([(PathBuf::from("bridge/node/package.json"), UpdateType::Patch)]),
            "generated bridge update".to_string(),
        );

        let error = run_update_transaction(Vec::new(), &changepacks_dir, async { Ok(()) }, async {
            persist_carry_forward_logs(&changepacks_dir, &[carry_forward_log]).await?;
            assert_eq!(
                collect_changepack_log_paths(&changepacks_dir).await?.len(),
                2
            );
            bail!("deliberate failure after carry-forward write")
        })
        .await
        .expect_err("the transaction should fail after writing the carry-forward log");

        assert_eq!(
            error.to_string(),
            "deliberate failure after carry-forward write"
        );
        assert_eq!(tokio::fs::read(&original_log_path).await?, original_log);
        assert_eq!(
            collect_changepack_log_paths(&changepacks_dir).await?,
            vec![original_log_path]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_successful_update_transaction_updates_manifests_then_clears_logs() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let package_path = temp_dir.path().join("package.json");
        let workspace_path = temp_dir.path().join("Cargo.toml");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_atomic.json");
        let updated_package = b"{\"version\":\"1.0.1\"}\n";
        let updated_workspace = b"[workspace.package]\nversion = \"1.0.1\"\n";
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&package_path, b"{\"version\":\"1.0.0\"}\n").await?;
        tokio::fs::write(&workspace_path, b"version = \"1.0.0\"\n").await?;
        tokio::fs::write(&log_path, b"{}\n").await?;

        let mut project = file_updating_project(package_path.clone(), updated_package);
        let workspace = file_updating_workspace(workspace_path.clone(), updated_workspace, false);
        let mut update_projects = vec![(&mut project, UpdateType::Patch)];
        let workspaces: Vec<&dyn Workspace> = vec![&workspace];

        run_update_transaction(
            vec![package_path.clone(), workspace_path.clone()],
            &changepacks_dir,
            apply_updates_unchecked(&mut update_projects, &workspaces),
            clear_update_logs(&changepacks_dir),
        )
        .await?;

        assert_eq!(tokio::fs::read(&package_path).await?, updated_package);
        assert_eq!(tokio::fs::read(&workspace_path).await?, updated_workspace);
        assert!(!log_path.exists());
        Ok(())
    }

    #[test]
    fn test_collect_update_packages_matches_manifest_paths_in_finder_order() -> Result<()> {
        let repo_root = Path::new("/repo");
        let project_finders: Vec<Box<dyn ProjectFinder>> = vec![
            Box::new(MockFinder::new(vec![
                mock_package_project(
                    "/repo/crates/z/Cargo.toml",
                    "crates/z/Cargo.toml",
                    false,
                    None,
                ),
                mock_package_project(
                    "/repo/crates/ignored/Cargo.toml",
                    "crates/ignored/Cargo.toml",
                    false,
                    None,
                ),
            ])),
            Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/a/Cargo.toml",
                "crates/a/Cargo.toml",
                false,
                None,
            )])),
        ];
        let update_map = HashMap::from([
            (
                PathBuf::from("crates/a/Cargo.toml"),
                (UpdateType::Minor, vec![mock_log("a update")]),
            ),
            (
                PathBuf::from("crates/z/Cargo.toml"),
                (UpdateType::Major, vec![mock_log("z update")]),
            ),
        ]);

        let projects = collect_projects(&project_finders);
        let packages = collect_update_packages(&projects, &update_map, repo_root)?;
        let actual = packages
            .iter()
            .map(|package| package.relative_path())
            .collect::<Vec<_>>();

        assert_eq!(
            actual,
            vec![
                Path::new("crates/z/Cargo.toml"),
                Path::new("crates/a/Cargo.toml"),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_validate_update_project_paths_accepts_complete_matches() -> Result<()> {
        let repo_root = Path::new("/repo");
        let mut project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/Cargo.toml",
                "Cargo.toml",
                false,
                None,
            )]))];
        let update_map = HashMap::from([(
            PathBuf::from("Cargo.toml"),
            (UpdateType::Minor, vec![mock_log("workspace update")]),
        )]);
        let update_projects =
            collect_update_project_muts(&mut project_finders, &update_map, repo_root)?;

        let result = validate_update_project_paths(&update_map, &update_projects, repo_root);

        assert!(result.is_ok());
        Ok(())
    }

    #[test]
    fn test_validate_update_project_paths_rejects_one_unresolved_key() -> Result<()> {
        let repo_root = Path::new("/repo");
        let mut project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                false,
                None,
            )]))];
        let update_map = HashMap::from([
            (
                PathBuf::from("crates/foo/Cargo.toml"),
                (UpdateType::Minor, vec![mock_log("foo update")]),
            ),
            (
                PathBuf::from("missing/Cargo.toml"),
                (UpdateType::Patch, vec![mock_log("missing update")]),
            ),
        ]);
        let update_projects =
            collect_update_project_muts(&mut project_finders, &update_map, repo_root)?;

        let error = validate_update_project_paths(&update_map, &update_projects, repo_root)
            .expect_err("the unmatched update path should be rejected");

        assert_eq!(
            error.to_string(),
            "unresolved changepack update paths: missing/Cargo.toml"
        );
        Ok(())
    }

    #[test]
    fn test_validate_update_project_paths_rejects_multiple_unresolved_keys() -> Result<()> {
        let repo_root = Path::new("/repo");
        let mut project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                false,
                None,
            )]))];
        // Seeded out of lexicographic order so the assertion below pins both the
        // `sort_unstable` ordering and the `, ` separator emitted between every
        // pair of rendered paths, including the middle element.
        let update_map = HashMap::from([
            (
                PathBuf::from("missing/zeta/Cargo.toml"),
                (UpdateType::Patch, vec![mock_log("zeta update")]),
            ),
            (
                PathBuf::from("crates/foo/Cargo.toml"),
                (UpdateType::Minor, vec![mock_log("foo update")]),
            ),
            (
                PathBuf::from("missing/alpha/Cargo.toml"),
                (UpdateType::Major, vec![mock_log("alpha update")]),
            ),
            (
                PathBuf::from("missing/mid/Cargo.toml"),
                (UpdateType::Patch, vec![mock_log("mid update")]),
            ),
        ]);
        let update_projects =
            collect_update_project_muts(&mut project_finders, &update_map, repo_root)?;

        let error = validate_update_project_paths(&update_map, &update_projects, repo_root)
            .expect_err("every unmatched update path should be rejected");

        assert_eq!(
            error.to_string(),
            "unresolved changepack update paths: missing/alpha/Cargo.toml, \
             missing/mid/Cargo.toml, missing/zeta/Cargo.toml"
        );
        Ok(())
    }

    #[test]
    fn test_validate_update_project_paths_preserves_language_filtered_logs() -> Result<()> {
        let repo_root = Path::new("/repo");
        let mut project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                false,
                None,
            )]))];
        let update_map = HashMap::from([
            (
                PathBuf::from("selected/z/Cargo.toml"),
                (UpdateType::Patch, vec![mock_log("selected z update")]),
            ),
            (
                PathBuf::from("crates/foo/Cargo.toml"),
                (UpdateType::Minor, vec![mock_log("selected foo update")]),
            ),
            (
                PathBuf::from("selected/a/Cargo.toml"),
                (UpdateType::Patch, vec![mock_log("selected a update")]),
            ),
        ]);
        let before = summarize_update_map(&update_map);
        let update_projects =
            collect_update_project_muts(&mut project_finders, &update_map, repo_root)?;

        let error = validate_update_project_paths(&update_map, &update_projects, repo_root)
            .expect_err("unresolved selected-language paths should block log clearing");

        assert_eq!(
            error.to_string(),
            "unresolved changepack update paths: selected/a/Cargo.toml, selected/z/Cargo.toml"
        );
        assert_eq!(summarize_update_map(&update_map), before);
        Ok(())
    }

    #[test]
    fn test_merge_workspace_inherited_updates_no_inherited_packages() {
        let repo_root = Path::new("/repo");
        let pkg_rel_path = PathBuf::from("crates/foo/Cargo.toml");
        let mut update_map = HashMap::from([(
            pkg_rel_path.clone(),
            (UpdateType::Minor, vec![mock_log("pkg update")]),
        )]);

        let project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                false,
                Some("/repo/Cargo.toml"),
            )]))];

        let before = summarize_update_map(&update_map);
        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert_eq!(summarize_update_map(&update_map), before);
        assert!(update_map.contains_key(&pkg_rel_path));
    }

    #[test]
    fn test_merge_workspace_inherited_updates_basic_merge() {
        let repo_root = Path::new("/repo");
        let pkg_rel_path = PathBuf::from("crates/foo/Cargo.toml");
        let ws_rel_path = PathBuf::from("Cargo.toml");
        let mut update_map = HashMap::from([(
            pkg_rel_path.clone(),
            (UpdateType::Minor, vec![mock_log("pkg update")]),
        )]);

        let project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            )]))];

        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert!(!update_map.contains_key(&pkg_rel_path));
        let (update_type, logs) = update_map
            .get(&ws_rel_path)
            .expect("workspace entry should exist");
        assert_eq!(*update_type, UpdateType::Minor);
        assert_eq!(logs.len(), 1);
    }

    #[test]
    fn test_merge_workspace_inherited_updates_most_significant_bump_wins() {
        let repo_root = Path::new("/repo");
        let pkg1_rel_path = PathBuf::from("crates/foo/Cargo.toml");
        let pkg2_rel_path = PathBuf::from("crates/bar/Cargo.toml");
        let ws_rel_path = PathBuf::from("Cargo.toml");
        let mut update_map = HashMap::from([
            (
                pkg1_rel_path.clone(),
                (UpdateType::Minor, vec![mock_log("foo update")]),
            ),
            (
                pkg2_rel_path.clone(),
                (UpdateType::Major, vec![mock_log("bar update")]),
            ),
        ]);

        let project_finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(MockFinder::new(vec![
            mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            ),
            mock_package_project(
                "/repo/crates/bar/Cargo.toml",
                "crates/bar/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            ),
        ]))];

        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert!(!update_map.contains_key(&pkg1_rel_path));
        assert!(!update_map.contains_key(&pkg2_rel_path));
        let (update_type, logs) = update_map
            .get(&ws_rel_path)
            .expect("workspace entry should exist");
        assert_eq!(*update_type, UpdateType::Major);
        assert_eq!(logs.len(), 2);
    }

    #[test]
    fn test_merge_workspace_inherited_updates_package_not_in_update_map() {
        let repo_root = Path::new("/repo");
        let mut update_map = HashMap::from([(
            PathBuf::from("crates/bar/Cargo.toml"),
            (UpdateType::Patch, vec![mock_log("bar update")]),
        )]);

        let project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            )]))];

        let before = summarize_update_map(&update_map);
        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert_eq!(summarize_update_map(&update_map), before);
        assert!(!update_map.contains_key(&PathBuf::from("Cargo.toml")));
    }

    #[test]
    fn test_merge_workspace_inherited_updates_workspace_already_in_update_map() {
        let repo_root = Path::new("/repo");
        let pkg_rel_path = PathBuf::from("crates/foo/Cargo.toml");
        let ws_rel_path = PathBuf::from("Cargo.toml");
        let mut update_map = HashMap::from([
            (
                pkg_rel_path.clone(),
                (UpdateType::Major, vec![mock_log("foo update")]),
            ),
            (
                ws_rel_path.clone(),
                (UpdateType::Minor, vec![mock_log("workspace update")]),
            ),
        ]);

        let project_finders: Vec<Box<dyn ProjectFinder>> =
            vec![Box::new(MockFinder::new(vec![mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            )]))];

        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert!(!update_map.contains_key(&pkg_rel_path));
        let (update_type, logs) = update_map
            .get(&ws_rel_path)
            .expect("workspace entry should exist");
        assert_eq!(*update_type, UpdateType::Major);
        assert_eq!(logs.len(), 2);
    }

    #[test]
    fn test_merge_workspace_inherited_updates_logs_accumulated() {
        let repo_root = Path::new("/repo");
        let pkg1_rel_path = PathBuf::from("crates/foo/Cargo.toml");
        let pkg2_rel_path = PathBuf::from("crates/bar/Cargo.toml");
        let ws_rel_path = PathBuf::from("Cargo.toml");
        let mut update_map = HashMap::from([
            (
                pkg1_rel_path.clone(),
                (
                    UpdateType::Patch,
                    vec![mock_log("foo update 1"), mock_log("foo update 2")],
                ),
            ),
            (
                pkg2_rel_path.clone(),
                (UpdateType::Patch, vec![mock_log("bar update")]),
            ),
        ]);

        let project_finders: Vec<Box<dyn ProjectFinder>> = vec![Box::new(MockFinder::new(vec![
            mock_package_project(
                "/repo/crates/foo/Cargo.toml",
                "crates/foo/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            ),
            mock_package_project(
                "/repo/crates/bar/Cargo.toml",
                "crates/bar/Cargo.toml",
                true,
                Some("/repo/Cargo.toml"),
            ),
        ]))];

        merge_workspace_inherited_updates(
            &mut update_map,
            &collect_projects(&project_finders),
            repo_root,
        );

        assert!(!update_map.contains_key(&pkg1_rel_path));
        assert!(!update_map.contains_key(&pkg2_rel_path));
        let (update_type, logs) = update_map
            .get(&ws_rel_path)
            .expect("workspace entry should exist");
        assert_eq!(*update_type, UpdateType::Patch);
        assert_eq!(logs.len(), 3);
    }

    #[test]
    fn test_update_args_default() {
        let cli = TestCli::parse_from(["test"]);
        assert!(!cli.update.dry_run);
        assert!(!cli.update.yes);
        assert!(matches!(cli.update.format, FormatOptions::Stdout));
        assert!(!cli.update.remote);
    }

    // `--dry-run` (long) and `-d` (short) both flip the `dry_run` flag.
    #[rstest]
    #[case(&["test", "--dry-run"])]
    #[case(&["test", "-d"])]
    fn test_update_args_dry_run_flag(#[case] args: &[&str]) {
        let cli = TestCli::parse_from(args);
        assert!(cli.update.dry_run);
    }

    // `--yes` (long) and `-y` (short) both flip the `yes` flag.
    #[rstest]
    #[case(&["test", "--yes"])]
    #[case(&["test", "-y"])]
    fn test_update_args_yes_flag(#[case] args: &[&str]) {
        let cli = TestCli::parse_from(args);
        assert!(cli.update.yes);
    }

    #[test]
    fn test_update_args_with_format_json() {
        let cli = TestCli::parse_from(["test", "--format", "json"]);
        assert!(matches!(cli.update.format, FormatOptions::Json));
    }

    // `--remote` (long) and `-r` (short) both flip the `remote` flag.
    #[rstest]
    #[case(&["test", "--remote"])]
    #[case(&["test", "-r"])]
    fn test_update_args_remote_flag(#[case] args: &[&str]) {
        let cli = TestCli::parse_from(args);
        assert!(cli.update.remote);
    }

    #[test]
    fn test_update_args_combined() {
        let cli =
            TestCli::parse_from(["test", "--dry-run", "--yes", "--format", "json", "--remote"]);
        assert!(cli.update.dry_run);
        assert!(cli.update.yes);
        assert!(matches!(cli.update.format, FormatOptions::Json));
        assert!(cli.update.remote);
    }

    // All three short flags together must set all three booleans; distinct
    // from the individual `*_flag` tests above because it also guards
    // against clap flag-conflict regressions.
    #[test]
    fn test_update_args_all_short_flags() {
        let cli = TestCli::parse_from(["test", "-d", "-y", "-r"]);
        assert!(cli.update.dry_run);
        assert!(cli.update.yes);
        assert!(cli.update.remote);
    }

    // `--language` / `-l` accumulate into `Vec<CliLanguage>`; the parsed
    // length must match the number of flags supplied.
    #[rstest]
    #[case(&["test", "--language", "node"], 1)]
    #[case(&["test", "-l", "rust"], 1)]
    #[case(&["test", "--language", "node", "--language", "python"], 2)]
    fn test_update_args_language_flag(#[case] args: &[&str], #[case] expected_len: usize) {
        let cli = TestCli::parse_from(args);
        assert_eq!(cli.update.language.len(), expected_len);
    }

    // A manifest that discovery accepts but the Rust writer rejects fails after
    // the transaction snapshot, so the public handler must execute rollback.
    #[tokio::test]
    #[serial]
    async fn test_update_handler_rolls_back_writer_failure() -> Result<()> {
        const INVALID_MANIFEST: &[u8] = b"package = \"not-a-table\"\n";
        let repository = TempDir::new()?;
        init_git_repo(repository.path());
        let manifest_path = repository.path().join("Cargo.toml");
        let changepacks_dir = repository.path().join(".changepacks");
        let log_path = changepacks_dir.join("changepack_log_invalid_manifest.json");
        tokio::fs::create_dir(&changepacks_dir).await?;
        tokio::fs::write(&manifest_path, INVALID_MANIFEST).await?;
        let log = ChangePackLog::new(
            BTreeMap::from([(PathBuf::from("Cargo.toml"), UpdateType::Patch)]),
            "invalid manifest rollback".to_string(),
        );
        let original_log = serde_json::to_vec(&log)?;
        tokio::fs::write(&log_path, &original_log).await?;
        git_add_and_commit(repository.path(), "invalid manifest update fixture");
        let _current_dir = DirGuard::change_to(repository.path());

        let error = super::handle_update_with_prompter(
            &update_args(false, true, FormatOptions::Json),
            &MockPrompter::default(),
        )
        .await
        .expect_err("the Rust writer must reject a non-table package item");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("package") && rendered.contains("table"),
            "writer error must explain the invalid package shape: {rendered}"
        );
        assert_eq!(tokio::fs::read(&manifest_path).await?, INVALID_MANIFEST);
        assert_eq!(tokio::fs::read(&log_path).await?, original_log);
        Ok(())
    }

    // A path absent both at snapshot time and rollback time takes the benign
    // `NotFound` removal arm and records no restore failure.
    #[tokio::test]
    async fn test_restore_file_snapshots_ignores_missing_unsnapshotted_file() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let missing_path = temp_dir.path().join("never-created.json");
        let snapshots = [FileSnapshot {
            path: missing_path.clone(),
            bytes: None,
        }];
        let mut failures = Vec::new();

        restore_file_snapshots(&snapshots, &mut failures).await;

        assert!(failures.is_empty());
        assert!(!tokio::fs::try_exists(missing_path).await?);
        Ok(())
    }

    // A directory where rollback expects to remove a newly created file takes
    // the non-`NotFound` removal arm and reports the exact offending path.
    #[tokio::test]
    async fn test_restore_file_snapshots_reports_directory_removal_failure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let directory_path = temp_dir.path().join("manifest-as-directory");
        tokio::fs::create_dir(&directory_path).await?;
        let snapshots = [FileSnapshot {
            path: directory_path.clone(),
            bytes: None,
        }];
        let mut failures = Vec::new();

        restore_file_snapshots(&snapshots, &mut failures).await;

        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains(&directory_path.display().to_string()));
        assert!(directory_path.is_dir());
        Ok(())
    }

    // A failed manifest restore must be attached to the original update error,
    // preserving both causes in the rollback error chain.
    #[tokio::test]
    async fn test_rollback_update_error_contextualizes_restore_failure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let manifest_path = temp_dir.path().join("manifest-as-directory");
        let changepacks_dir = temp_dir.path().join(".changepacks");
        tokio::fs::create_dir(&manifest_path).await?;
        tokio::fs::create_dir(&changepacks_dir).await?;
        let snapshots = UpdateStateSnapshot {
            manifests: vec![FileSnapshot {
                path: manifest_path.clone(),
                bytes: Some(b"original manifest".to_vec()),
            }],
            changepacks_dir,
            logs: Vec::new(),
        };

        let error = rollback_update_error(&snapshots, anyhow::anyhow!("original update failure"))
            .await
            .expect_err("writing file bytes over a directory must fail rollback");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("failed to restore update transaction after error"),
            "rollback context is missing: {rendered}"
        );
        assert!(
            rendered.contains("original update failure"),
            "original update error is missing: {rendered}"
        );
        assert!(
            rendered.contains(&manifest_path.display().to_string()),
            "restore failure path is missing: {rendered}"
        );
        Ok(())
    }

    // A regular file in place of `.changepacks` makes log collection fail and
    // rollback must include that directory path in its aggregated error.
    #[tokio::test]
    async fn test_rollback_update_state_reports_changepacks_directory_read_failure() -> Result<()> {
        let temp_dir = TempDir::new()?;
        let changepacks_path = temp_dir.path().join("not-a-directory");
        tokio::fs::write(&changepacks_path, b"regular file").await?;
        let snapshots = UpdateStateSnapshot {
            manifests: Vec::new(),
            changepacks_dir: changepacks_path.clone(),
            logs: Vec::new(),
        };

        let error = rollback_update_state(&snapshots)
            .await
            .expect_err("reading logs from a regular file must fail rollback");

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains(&changepacks_path.display().to_string()),
            "rollback error must name the unreadable changepacks path: {rendered}"
        );
        assert!(
            rendered.contains("Failed to read changepacks directory"),
            "rollback error must retain log collection context: {rendered}"
        );
        Ok(())
    }
}
