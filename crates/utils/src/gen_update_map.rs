use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use changepacks_core::{
    ChangePackLog, ChangePackResultLog, Config, Project, UpdateType, normalize_path_separators,
    normalize_path_separators_of,
};
use glob::Pattern;

use crate::{
    apply_reverse_dependencies::{
        ReverseDependencyContext, apply_reverse_dependencies_with_provenance,
    },
    collect_changepack_log_paths, file_name_has_ascii_prefix,
    project_names::compare_paths,
    read_log_bodies,
};

type UpdateEntry = (UpdateType, Vec<ChangePackResultLog>);
type UpdateMap = HashMap<PathBuf, UpdateEntry>;

/// Reserved prefix for generated carry-forward changepack logs.
pub const CARRY_FORWARD_LOG_PREFIX: &str = "changepack_log_carry_forward_";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneratedState {
    Fresh,
    Persisted,
}

#[derive(Debug)]
enum UpdateProvenance {
    Explicit,
    Generated {
        notes: Vec<String>,
        state: GeneratedState,
    },
}

impl UpdateProvenance {
    fn fresh(note: String) -> Self {
        Self::Generated {
            notes: vec![note],
            state: GeneratedState::Fresh,
        }
    }
}

/// Planned updates together with their explicit or generated origin.
#[derive(Debug)]
pub struct UpdatePlan {
    updates: UpdateMap,
    provenance: HashMap<PathBuf, UpdateProvenance>,
    expansion_seeds: HashSet<PathBuf>,
}

impl UpdatePlan {
    fn record_generated(&mut self, generated: impl IntoIterator<Item = (PathBuf, String)>) {
        for (path, note) in generated {
            self.provenance.insert(path, UpdateProvenance::fresh(note));
        }
    }

    /// Apply reverse-dependency expansion while retaining generated provenance.
    ///
    /// # Errors
    /// Returns an error when project names are ambiguous or a project path is outside the repo.
    pub fn apply_reverse_dependencies(
        &mut self,
        projects: &[&Project],
        repo_root_path: &Path,
    ) -> Result<()> {
        apply_reverse_dependencies_with_provenance(
            &mut self.updates,
            projects,
            ReverseDependencyContext {
                repo_root_path,
                expansion_seeds: Some(&self.expansion_seeds),
            },
            &mut |path, note| {
                self.provenance
                    .insert(path.to_owned(), UpdateProvenance::fresh(note.to_owned()));
            },
        )
    }

    /// Fold source provenance into the workspace paths that own their bumps.
    pub fn merge_provenance(&mut self, merged_pairs: &[(PathBuf, PathBuf)]) {
        for (source_path, target_path) in merged_pairs {
            if self.expansion_seeds.remove(source_path) {
                self.expansion_seeds.insert(target_path.clone());
            }
            let Some(source) = self.provenance.remove(source_path) else {
                continue;
            };
            // Probe by borrow before allocating: `HashMap::entry` takes the key
            // BY VALUE, so `entry(target_path.clone())` allocates a `PathBuf`
            // that is dropped whenever the target is already present — the
            // common case here, because `merge_provenance` folds many member
            // paths onto the same workspace-root target. The same probe-before-
            // allocate policy is already applied to `provenance`, `update_map`,
            // and `expansion_seeds` in `gen_update_map` below.
            if let Some(slot) = self.provenance.get_mut(target_path) {
                match (slot, source) {
                    (
                        UpdateProvenance::Explicit,
                        UpdateProvenance::Explicit | UpdateProvenance::Generated { .. },
                    ) => {}
                    (target @ UpdateProvenance::Generated { .. }, UpdateProvenance::Explicit) => {
                        *target = UpdateProvenance::Explicit;
                    }
                    (
                        UpdateProvenance::Generated {
                            notes: target_notes,
                            state: target_state,
                        },
                        UpdateProvenance::Generated {
                            notes: mut source_notes,
                            state: source_state,
                        },
                    ) => {
                        target_notes.append(&mut source_notes);
                        if source_state == GeneratedState::Persisted {
                            *target_state = GeneratedState::Persisted;
                        }
                    }
                }
            } else {
                self.provenance.insert(target_path.clone(), source);
            }
        }
    }

    /// Retain selected updates and return changepack logs for excluded generated updates.
    pub fn retain_updates(&mut self, mut retain: impl FnMut(&Path) -> bool) -> Vec<ChangePackLog> {
        // Only fresh generated updates need a carry-forward log. Take ownership
        // of excluded keys directly and sort just the entries that will be written.
        let mut pending = Vec::new();
        for (path, (update_type, _)) in self.updates.extract_if(|path, _| !retain(path)) {
            if let Some(UpdateProvenance::Generated {
                notes,
                state: GeneratedState::Fresh,
            }) = self.provenance.remove(&path)
            {
                pending.push((path, update_type, notes));
            }
        }
        pending.sort_unstable_by(|left, right| compare_paths(&left.0, &right.0));

        let mut carry_forward = Vec::with_capacity(pending.len());
        for (path, update_type, notes) in pending {
            carry_forward.extend(notes.into_iter().map(|note| {
                ChangePackLog::new(BTreeMap::from([(path.clone(), update_type)]), note)
            }));
        }
        carry_forward
    }
}

impl Deref for UpdatePlan {
    type Target = UpdateMap;

    fn deref(&self) -> &Self::Target {
        &self.updates
    }
}

impl DerefMut for UpdatePlan {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.updates
    }
}

/// Generate update map from changepack logs
///
/// # Errors
/// Returns error if reading changepacks, parsing JSON, or validating `updateOn` rules fails.
pub async fn gen_update_map(changepacks_dir: &Path, config: &Config) -> Result<UpdatePlan> {
    // Two-phase reader (mirrors `clear_update_logs`):
    //   Phase 1: single directory walk to collect the paths of every matching
    //            `changepack_log_*.json` entry — pure name filtering, no IO body.
    //   Phase 2: the shared `read_log_bodies` helper reads every body
    //            concurrently via `try_join_all`, collapsing N sequential
    //            `read_to_string` round-trips into one parallel batch on
    //            IO-bound systems.
    //   Phase 3: the existing sequential parse+merge loop is unchanged. Final
    //            output ordering was never derived from filesystem order — the
    //            `ret.0 = ret.0.min(*update_type)` merge is driven by
    //            `UpdateType::Ord` and already collapses duplicates across files
    //            — so parallelizing the reads is deterministic and cannot change
    //            the observable update_map for any input.
    let paths = collect_changepack_log_paths(changepacks_dir).await?;
    // Preallocate against `paths.len()` — a tight lower bound because each
    // changepack log's `changes` map usually names one or more distinct
    // project paths. Matches the preallocation policy already applied in
    // `sort_by_dep.rs`, `find_project_dirs.rs`, and
    // `apply_reverse_dependencies`. Eliminates the first geometric-doubling
    // reallocation on any repo with more than one changepack log; byte-
    // identical map contents.
    let mut update_map = HashMap::with_capacity(paths.len());
    let mut provenance = HashMap::with_capacity(paths.len());
    let mut expansion_seeds = HashSet::with_capacity(paths.len());
    let bodies = read_log_bodies(&paths, "changepack log").await?;
    // Zip `paths` with `bodies` so a malformed `changepack_log_*.json`
    // surfaces WHICH file failed rather than a bare `serde_json` error.
    // Users then jump straight to the offender instead of grepping every
    // changepack log. Matches the `with_context` pattern already applied
    // in `get_changepacks_config.rs` and `find_project_dirs.rs`, and
    // costs zero on the happy path (the closure is only invoked on the
    // error path). `try_join_all` above already guarantees `bodies.len()
    // == paths.len()` so the zip is in-lockstep.
    for (path, body) in paths.iter().zip(bodies) {
        let file_json: ChangePackLog = serde_json::from_str(&body)
            .with_context(|| format!("Failed to parse changepack log {}", path.display()))?;
        // Both `.changepacks` filename gates run through the ONE shared
        // encoded-bytes policy owned by `file_name_has_ascii_prefix`, so neither
        // can drift from the other. See that helper for why the encoded-bytes
        // form accepts exactly the same names as a lossy `&str` view.
        let is_carry_forward = path.file_name().is_some_and(|file_name| {
            file_name_has_ascii_prefix(file_name, CARRY_FORWARD_LOG_PREFIX)
        });
        for (project_path, update_type) in file_json.changes() {
            if is_carry_forward {
                // Probe by borrow before allocating, exactly as the explicit
                // branch and the `update_map` fast-path below already do. The
                // carry-forward loop revisits the same project path across
                // logs, so `entry(project_path.clone())` would allocate a
                // `PathBuf` the occupied arm immediately drops.
                if let Some(slot) = provenance.get_mut(project_path) {
                    match slot {
                        UpdateProvenance::Explicit => {}
                        UpdateProvenance::Generated { notes, state } => {
                            notes.push(file_json.note().to_string());
                            *state = GeneratedState::Persisted;
                        }
                    }
                } else {
                    provenance.insert(
                        project_path.clone(),
                        UpdateProvenance::Generated {
                            notes: vec![file_json.note().to_string()],
                            state: GeneratedState::Persisted,
                        },
                    );
                }
            } else {
                // Probe by borrow before allocating, exactly as the `update_map`
                // fast-path below and `apply_update_on_rules_from` already do.
                // Overwrite semantics are preserved: an explicit log still
                // REPLACES an existing `Generated` provenance, the write just
                // reuses the key already stored in the map instead of cloning a
                // second `PathBuf` the insert would immediately drop.
                if let Some(slot) = provenance.get_mut(project_path) {
                    *slot = UpdateProvenance::Explicit;
                } else {
                    provenance.insert(project_path.clone(), UpdateProvenance::Explicit);
                }
                if !expansion_seeds.contains(project_path.as_path()) {
                    expansion_seeds.insert(project_path.clone());
                }
            }
            // Fast-path: `HashMap::get_mut` on an existing key is zero-alloc,
            // whereas `entry(project_path.clone()).or_insert(...)` unconditionally
            // clones the `PathBuf` even when the entry already exists. On repos
            // with many changepack logs mentioning the same package paths (common
            // in active monorepos), this saves N `PathBuf` allocations per hot
            // invocation. Semantics are byte-identical: both branches produce the
            // same mutable reference for the same input. The same probe-before-
            // allocate policy now covers all three containers built by this loop:
            // `update_map`, `provenance`, and `expansion_seeds`.
            let ret = if let Some(existing) = update_map.get_mut(project_path) {
                existing
            } else {
                update_map
                    .entry(project_path.clone())
                    .or_insert((*update_type, vec![]))
            };
            ret.1.push(ChangePackResultLog::new(
                *update_type,
                file_json.note().to_string(),
            ));
            // `UpdateType` orders `Major < Minor < Patch`, so the minimum is the
            // most severe bump requested for this project across all logs.
            ret.0 = ret.0.min(*update_type);
        }
    }

    // Apply updateOn rules: if any updated package matches a trigger pattern,
    // add dependent packages as PATCH updates
    let generated = apply_update_on_rules_from(&mut update_map, config, &mut expansion_seeds)?;

    let mut plan = UpdatePlan {
        updates: update_map,
        provenance,
        expansion_seeds,
    };
    plan.record_generated(generated);
    Ok(plan)
}

fn apply_update_on_rules_from(
    update_map: &mut HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
    config: &Config,
    expansion_seeds: &mut HashSet<PathBuf>,
) -> Result<Vec<(PathBuf, String)>> {
    if config.update_on.is_empty() {
        return Ok(Vec::new());
    }

    // Exact paths and literal directory prefixes can fire once by lookup.
    // Keep backslashes with the globs because Windows treats both separator
    // spellings alike. Validate every glob even when there are no updates.
    let mut literals = HashMap::new();
    let mut directories = HashMap::new();
    let mut patterns = Vec::new();
    for (trigger, dependents) in &config.update_on {
        let key = trigger.as_str();
        let directory = key.strip_suffix("/*");
        // A single rule has no follow-up rules to search. Scan the seeds
        // once and stop at the first match without building an index.
        if config.update_on.len() == 1 || directory.unwrap_or(key).contains(['*', '?', '[', '\\']) {
            let pattern = Pattern::new(key)
                .with_context(|| format!("invalid glob pattern in updateOn config: {key}"))?;
            patterns.push((key, pattern, dependents.as_slice()));
        } else if let Some(prefix) = directory {
            directories.insert(prefix, (key, dependents.as_slice()));
        } else {
            literals.insert(key, dependents.as_slice());
        }
    }

    if update_map.is_empty() || expansion_seeds.is_empty() {
        return Ok(Vec::new());
    }

    let mut generated = Vec::new();
    // The seed set grows during expansion, so own the first batch. Later
    // batches can borrow forward-slash paths directly from the configuration.
    let mut current: Vec<Cow<'_, str>> = expansion_seeds
        .iter()
        .map(|path| Cow::Owned(normalize_path_separators_of(path).into_owned()))
        .collect();
    let mut next = Vec::new();

    let mut matched = Vec::new();
    while !current.is_empty() {
        for path in &current {
            if literals.is_empty() && directories.is_empty() {
                break;
            }
            if let Some(rule) = literals.remove_entry(path.as_ref()) {
                matched.push(rule);
            }
            // With Pattern::matches defaults, '*' also spans separators,
            // so "dir/*" matches every descendant, including nested files.
            if !directories.is_empty() {
                for (offset, _) in path.match_indices('/') {
                    if let Some(rule) = directories.remove(&path[..offset]) {
                        matched.push(rule);
                    }
                }
            }
        }
        patterns.retain(|(key, pattern, dependents)| {
            if current.iter().any(|path| pattern.matches(path)) {
                matched.push((*key, *dependents));
                false
            } else {
                true
            }
        });

        // Seed order is arbitrary. Restore BTreeMap order within this round
        // before assigning notes to targets shared by multiple triggers.
        matched.sort_unstable_by_key(|(key, _)| *key);
        for (trigger_pattern, dependents) in matched.drain(..) {
            for dependent in dependents {
                let path = Path::new(dependent);
                if !update_map.contains_key(path) {
                    let note = format!("Auto-update triggered by updateOn rule: {trigger_pattern}");
                    update_map.insert(
                        path.to_owned(),
                        (
                            UpdateType::Patch,
                            vec![ChangePackResultLog::new(UpdateType::Patch, note.clone())],
                        ),
                    );
                    generated.push((path.to_owned(), note));
                }
                // A persisted update may already exist without being a seed.
                if !expansion_seeds.contains(path) {
                    expansion_seeds.insert(path.to_owned());
                    next.push(normalize_path_separators(dependent));
                }
            }
        }

        std::mem::swap(&mut current, &mut next);
        next.clear();
    }

    Ok(generated)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use changepacks_core::Config;
    use tempfile::TempDir;
    use tokio::fs;

    use super::*;

    use crate::test_support::create_project;

    /// Test shim over `apply_update_on_rules_from` that treats every
    /// `update_map` key as an expansion seed.
    fn apply_update_on_rules(
        update_map: &mut HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)>,
        config: &Config,
    ) -> Result<Vec<(PathBuf, String)>> {
        let mut expansion_seeds = update_map.keys().cloned().collect();
        apply_update_on_rules_from(update_map, config, &mut expansion_seeds)
    }

    /// Create a `.changepacks` directory inside `temp_dir` and return its path.
    async fn provenance_fixture_dir(temp_dir: &TempDir) -> PathBuf {
        let changepacks_dir = temp_dir.path().join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();
        changepacks_dir
    }

    /// Write one changepack log naming a single project path.
    ///
    /// `file_name` decides which provenance `gen_update_map` records: a name
    /// starting with [`CARRY_FORWARD_LOG_PREFIX`] produces
    /// `Generated { state: Persisted }`, any other `changepack_log_*.json`
    /// produces `Explicit` and seeds expansion. `Generated { state: Fresh }` has
    /// no on-disk representation at all — it only ever arises from an `updateOn`
    /// rule or reverse-dependency expansion, so the tests below mint it through
    /// `Config::update_on`.
    async fn write_provenance_log(
        changepacks_dir: &Path,
        file_name: &str,
        project_path: &str,
        update_type: UpdateType,
        note: &str,
    ) {
        let log = ChangePackLog::new(
            BTreeMap::from([(PathBuf::from(project_path), update_type)]),
            note.to_string(),
        );
        fs::write(
            changepacks_dir.join(file_name),
            serde_json::to_vec(&log).unwrap(),
        )
        .await
        .unwrap();
    }

    fn update_on_note(trigger: &str) -> String {
        format!("Auto-update triggered by updateOn rule: {trigger}")
    }

    /// Drop `excluded` from `plan` and project the resulting carry-forward logs
    /// down to `(project path, note)` pairs.
    ///
    /// [`UpdatePlan::retain_updates`] is the only public observer of provenance:
    /// an excluded path emits one log per recorded note when — and only when —
    /// its provenance is `Generated { state: Fresh }`. `Explicit`,
    /// `Generated { state: Persisted }`, and absent provenance all emit nothing.
    /// So the returned vector distinguishes every state `merge_provenance` can
    /// leave a path in, and its order mirrors the stored note order.
    fn carry_forward_for(plan: &mut UpdatePlan, excluded: &[&str]) -> Vec<(PathBuf, String)> {
        plan.retain_updates(|path| {
            !excluded
                .iter()
                .any(|candidate| path == Path::new(candidate))
        })
        .iter()
        .map(|log| {
            let (path, _) = log
                .changes()
                .iter()
                .next()
                .expect("a carry-forward log names exactly one project path");
            (path.clone(), log.note().to_string())
        })
        .collect()
    }

    #[tokio::test]
    async fn test_gen_update_map() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        let config = Config::default();

        // Initialize git repository
        crate::test_support::init_git_repo(temp_path);
        // Create .changepacks directory
        let changepacks_dir = temp_path.join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();

        {
            assert!(
                gen_update_map(&changepacks_dir, &config)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        {
            fs::write(
                changepacks_dir.join("config.json"),
                serde_json::to_string(&Config::default()).unwrap(),
            )
            .await
            .unwrap();
            assert!(
                gen_update_map(&changepacks_dir, &config)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        {
            fs::write(changepacks_dir.join("wrong.file"), "{}")
                .await
                .unwrap();
            assert!(
                gen_update_map(&changepacks_dir, &config)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        {
            let mut map = BTreeMap::new();
            map.insert(temp_path.join("package"), UpdateType::Patch);
            let changepack_log = ChangePackLog::new(map, String::new());

            fs::write(
                changepacks_dir.join("changepack_log_1.json"),
                serde_json::to_string(&changepack_log).unwrap(),
            )
            .await
            .unwrap();
            let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();
            assert_eq!(update_map.len(), 1);
            assert!(update_map.contains_key(&temp_path.join("package")));
            assert_eq!(update_map[&temp_path.join("package")].0, UpdateType::Patch);
        }

        {
            let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();
            assert_eq!(update_map.len(), 1);

            let mut map = BTreeMap::new();
            map.insert(temp_path.join("package"), UpdateType::Minor);
            let changepack_log = ChangePackLog::new(map, String::new());

            fs::write(
                changepacks_dir.join("changepack_log_2.json"),
                serde_json::to_string(&changepack_log).unwrap(),
            )
            .await
            .unwrap();
            let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();
            assert_eq!(update_map.len(), 1);
            assert!(update_map.contains_key(&temp_path.join("package")));
            // overwrite the previous update type
            assert_eq!(update_map[&temp_path.join("package")].0, UpdateType::Minor);
        }
        {
            let mut map = BTreeMap::new();
            map.insert(temp_path.join("package2"), UpdateType::Major);
            let changepack_log = ChangePackLog::new(map, String::new());

            fs::write(
                changepacks_dir.join("changepack_log_3.json"),
                serde_json::to_string(&changepack_log).unwrap(),
            )
            .await
            .unwrap();
            let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();
            assert_eq!(update_map.len(), 2);
            assert!(update_map.contains_key(&temp_path.join("package2")));
            assert_eq!(update_map[&temp_path.join("package2")].0, UpdateType::Major);
        }
        {
            let mut map = BTreeMap::new();
            map.insert(temp_path.join("package2"), UpdateType::Patch);
            let changepack_log = ChangePackLog::new(map, String::new());

            fs::write(
                changepacks_dir.join("changepack_log_4.json"),
                serde_json::to_string(&changepack_log).unwrap(),
            )
            .await
            .unwrap();
            let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();
            assert_eq!(update_map.len(), 2);
            assert!(update_map.contains_key(&temp_path.join("package2")));
            // remain
            assert_eq!(update_map[&temp_path.join("package2")].0, UpdateType::Major);
        }
        temp_dir.close().unwrap();
    }

    // A well-formed changepack log whose `changes` map is EMPTY is valid JSON
    // that deserializes cleanly, so it reaches the merge loop in
    // `gen_update_map` — unlike a missing directory, a malformed body, a
    // non-matching filename, or a JSON-named directory, all of which are
    // rejected earlier and are already covered by the sibling tests. The
    // `for (project_path, update_type) in file_json.changes()` loop then runs
    // zero iterations, so such a log must contribute nothing to ANY of the
    // three `UpdatePlan` containers: no update, no provenance, and no
    // expansion seed. That last one is load-bearing — an empty
    // `expansion_seeds` is exactly what keeps the
    // `expansion_seeds.is_empty()` early return in
    // `apply_update_on_rules_from` reachable, so a regression that seeded
    // expansion from an empty log would silently start expanding `updateOn`
    // rules from nothing.
    #[tokio::test]
    async fn test_gen_update_map_ignores_log_with_empty_changes() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;

        // Same on-disk format as every other changepack log in this suite
        // (`ChangePackLog::new` + `serde_json::to_vec`), so the only thing that
        // differs from a populated fixture is the empty `changes` map. `note`
        // and `date` are populated exactly as `ChangePackLog::new` writes them.
        let empty_log = ChangePackLog::new(BTreeMap::new(), "no packages touched".to_string());
        fs::write(
            changepacks_dir.join("changepack_log_empty.json"),
            serde_json::to_vec(&empty_log).unwrap(),
        )
        .await
        .unwrap();

        let plan = gen_update_map(&changepacks_dir, &Config::default())
            .await
            .expect("a well-formed log with empty changes must parse cleanly");

        assert!(
            plan.is_empty(),
            "an empty changes map must schedule no update, got {:?}",
            plan.keys().collect::<Vec<_>>()
        );
        assert!(
            plan.provenance.is_empty(),
            "an empty changes map must record no provenance, got {:?}",
            plan.provenance
        );
        assert!(
            plan.expansion_seeds.is_empty(),
            "an empty changes map must seed no expansion, got {:?}",
            plan.expansion_seeds
        );

        temp_dir.close().unwrap();
    }

    // Regression: a malformed `changepack_log_*.json` must surface WHICH
    // file failed to parse rather than a bare `serde_json` error, so users
    // can jump straight to the offender instead of grepping every
    // changepack log. Locks in the `.with_context(|| format!("Failed to
    // parse changepack log {}", path.display()))` wrapper on the
    // `serde_json::from_str` call above.
    #[tokio::test]
    async fn test_gen_update_map_reports_bad_log_path() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        let config = Config::default();

        crate::test_support::init_git_repo(temp_path);

        let changepacks_dir = temp_path.join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();

        // Drop a malformed log into the changepacks dir. `not valid json`
        // fails the `serde_json::from_str` step deterministically.
        let bad_log_path = changepacks_dir.join("changepack_log_bad.json");
        fs::write(&bad_log_path, "not valid json").await.unwrap();

        let err = gen_update_map(&changepacks_dir, &config)
            .await
            .expect_err("malformed changepack log must surface as an error");
        // `{err:#}` renders the anyhow chain, so the wrapping
        // `with_context` message is included alongside the inner
        // `serde_json` error.
        let msg = format!("{err:#}");
        assert!(
            msg.contains("changepack_log_bad.json"),
            "expected path in error message, got: {msg}"
        );
        assert!(
            msg.contains("Failed to parse changepack log"),
            "expected context prefix in error message, got: {msg}"
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_gen_update_map_reads_only_named_changepack_logs() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        let changepacks_dir = temp_path.join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();

        let valid_path = temp_path.join("packages/valid");
        let ignored_path = temp_path.join("packages/notes");
        let valid_log = ChangePackLog::new(
            BTreeMap::from([(valid_path.clone(), UpdateType::Minor)]),
            "valid".to_string(),
        );
        let notes = ChangePackLog::new(
            BTreeMap::from([(ignored_path.clone(), UpdateType::Major)]),
            "user notes".to_string(),
        );
        fs::write(
            changepacks_dir.join("changepack_log_valid.JSON"),
            serde_json::to_vec(&valid_log).unwrap(),
        )
        .await
        .unwrap();
        fs::write(
            changepacks_dir.join("notes.json"),
            serde_json::to_vec(&notes).unwrap(),
        )
        .await
        .unwrap();

        let update_map = gen_update_map(&changepacks_dir, &Config::default())
            .await
            .unwrap();

        assert_eq!(update_map.len(), 1);
        assert_eq!(update_map[&valid_path].0, UpdateType::Minor);
        assert!(!update_map.contains_key(&ignored_path));
    }

    #[tokio::test]
    async fn test_gen_update_map_ignores_json_directory() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();
        let config = Config::default();

        crate::test_support::init_git_repo(temp_path);

        let changepacks_dir = temp_path.join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();

        let json_dir_path = changepacks_dir.join("changepack_log_directory.json");
        fs::create_dir(&json_dir_path).await.unwrap();

        let update_map = gen_update_map(&changepacks_dir, &config)
            .await
            .expect("JSON-named directory must be ignored");
        assert!(update_map.is_empty());
        assert!(
            json_dir_path.is_dir(),
            "JSON-named directory must be preserved"
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_update_on_rules() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path();

        // Initialize git repository
        crate::test_support::init_git_repo(temp_path);

        // Create .changepacks directory
        let changepacks_dir = temp_path.join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();

        // Create config with updateOn rule
        let mut update_on = BTreeMap::new();
        update_on.insert(
            "crates/*".to_string(),
            vec!["bridge/node".to_string(), "bridge/python".to_string()],
        );
        let config = Config {
            update_on,
            ..Default::default()
        };

        // Create a changepack log for crates/core
        let mut map = BTreeMap::new();
        map.insert(PathBuf::from("crates/core"), UpdateType::Minor);
        let changepack_log = ChangePackLog::new(map, "Update core".to_string());

        fs::write(
            changepacks_dir.join("changepack_log_update_on.json"),
            serde_json::to_string(&changepack_log).unwrap(),
        )
        .await
        .unwrap();

        let update_map = gen_update_map(&changepacks_dir, &config).await.unwrap();

        // Should have 3 entries: crates/core (Minor), bridge/node (Patch), bridge/python (Patch)
        assert_eq!(update_map.len(), 3);
        assert!(update_map.contains_key(&PathBuf::from("crates/core")));
        assert!(update_map.contains_key(&PathBuf::from("bridge/node")));
        assert!(update_map.contains_key(&PathBuf::from("bridge/python")));

        // Original update should remain Minor
        assert_eq!(
            update_map[&PathBuf::from("crates/core")].0,
            UpdateType::Minor
        );
        // Dependent updates should be Patch
        assert_eq!(
            update_map[&PathBuf::from("bridge/node")].0,
            UpdateType::Patch
        );
        assert_eq!(
            update_map[&PathBuf::from("bridge/python")].0,
            UpdateType::Patch
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn persisted_carry_plan_does_not_seed_update_on_or_reverse_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = temp_dir.path().join(".changepacks");
        fs::create_dir(&changepacks_dir).await.unwrap();
        let carry = ChangePackLog::new(
            BTreeMap::from([(PathBuf::from("core/package.json"), UpdateType::Patch)]),
            "persisted generated core".to_string(),
        );
        fs::write(
            changepacks_dir.join(format!("{CARRY_FORWARD_LOG_PREFIX}test.json")),
            serde_json::to_vec(&carry).unwrap(),
        )
        .await
        .unwrap();
        let config = Config {
            update_on: BTreeMap::from([(
                "core/package.json".to_string(),
                vec!["update-on/package.json".to_string()],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        let core = create_project("core", vec![]);
        let cli = create_project("cli", vec!["core"]);

        plan.apply_reverse_dependencies(&[&core, &cli], Path::new("/test"))
            .unwrap();

        assert_eq!(plan.len(), 1);
        assert!(plan.contains_key(Path::new("core/package.json")));
        assert!(!plan.contains_key(Path::new("update-on/package.json")));
        assert!(!plan.contains_key(Path::new("cli/package.json")));
    }

    #[tokio::test]
    async fn explicit_log_dominates_persisted_carry_for_fresh_expansion() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = temp_dir.path().join(".changepacks");
        fs::create_dir(&changepacks_dir).await.unwrap();
        let path = PathBuf::from("core/package.json");
        let carry = ChangePackLog::new(
            BTreeMap::from([(path.clone(), UpdateType::Patch)]),
            "persisted generated core".to_string(),
        );
        let explicit = ChangePackLog::new(
            BTreeMap::from([(path.clone(), UpdateType::Minor)]),
            "fresh explicit core".to_string(),
        );
        fs::write(
            changepacks_dir.join(format!("{CARRY_FORWARD_LOG_PREFIX}test.json")),
            serde_json::to_vec(&carry).unwrap(),
        )
        .await
        .unwrap();
        fs::write(
            changepacks_dir.join("changepack_log_explicit.json"),
            serde_json::to_vec(&explicit).unwrap(),
        )
        .await
        .unwrap();
        let generated_path = PathBuf::from("bridge/node/package.json");
        let config = Config {
            update_on: BTreeMap::from([(
                "core/package.json".to_string(),
                vec![generated_path.to_string_lossy().into_owned()],
            )]),
            ..Default::default()
        };

        let plan = gen_update_map(&changepacks_dir, &config).await.unwrap();

        assert_eq!(plan[&path].0, UpdateType::Minor);
        assert_eq!(plan[&generated_path].0, UpdateType::Patch);
    }

    // Pins the `is_carry_forward` filename gate in `gen_update_map` — the one that
    // reads `OsStr::as_encoded_bytes` in lock-step with the sibling `.changepacks`
    // gate in `is_changepack_log.rs` — directly at the provenance level: a
    // `changepack_log_carry_forward_*.json` must record
    // `Generated { state: Persisted }`, while a plain `changepack_log_*.json`
    // sitting in the SAME directory must record `Explicit` and seed expansion.
    // Both names share the `changepack_log_` stem, so a gate that stopped
    // discriminating would collapse one into the other and either re-emit
    // already-carried notes or drop a fresh explicit bump out of
    // `updateOn`/reverse-dependency expansion.
    #[tokio::test]
    async fn carry_forward_filename_gate_discriminates_provenance() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}gate.json"),
            "carried/package.json",
            UpdateType::Patch,
            "carried note",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_gate.json",
            "explicit/package.json",
            UpdateType::Minor,
            "explicit note",
        )
        .await;

        let plan = gen_update_map(&changepacks_dir, &Config::default())
            .await
            .unwrap();

        let carried = PathBuf::from("carried/package.json");
        let explicit = PathBuf::from("explicit/package.json");
        let Some(UpdateProvenance::Generated { notes, state }) = plan.provenance.get(&carried)
        else {
            panic!(
                "a {CARRY_FORWARD_LOG_PREFIX}*.json log must record generated provenance, got {:?}",
                plan.provenance.get(&carried)
            );
        };
        assert_eq!(*state, GeneratedState::Persisted);
        assert_eq!(notes.as_slice(), ["carried note"]);
        assert!(
            matches!(
                plan.provenance.get(&explicit),
                Some(UpdateProvenance::Explicit)
            ),
            "a plain changepack_log_*.json log must record explicit provenance, got {:?}",
            plan.provenance.get(&explicit)
        );
        assert!(
            plan.expansion_seeds.contains(&explicit),
            "an explicit log must seed expansion"
        );
        assert!(
            !plan.expansion_seeds.contains(&carried),
            "a persisted carry-forward log must not seed expansion"
        );
    }

    // `merge_provenance` skips any pair whose SOURCE has no recorded
    // provenance (the `let ... else { continue }` guard). The target must be
    // left byte-for-byte as it was — still generated, still fresh, still
    // holding its single note.
    #[tokio::test]
    async fn merge_provenance_skips_source_without_provenance() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["target/package.json".to_string()],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();

        // `ghost/package.json` appears in no log and no rule, so it has no
        // provenance entry to fold anywhere.
        plan.merge_provenance(&[(
            PathBuf::from("ghost/package.json"),
            PathBuf::from("target/package.json"),
        )]);

        assert_eq!(
            carry_forward_for(&mut plan, &["target/package.json"]),
            vec![(
                PathBuf::from("target/package.json"),
                update_on_note("seed/package.json")
            )]
        );
    }

    // A target with no provenance of its own adopts the source's verbatim.
    // This is the shape `changepacks update` actually produces:
    // `merge_workspace_inherited_updates` writes the workspace root straight
    // into the update map (through `DerefMut`), so the root reaches
    // `merge_provenance` with a vacant provenance slot.
    #[tokio::test]
    async fn merge_provenance_vacant_target_adopts_source() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["member/Cargo.toml".to_string()],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        plan.insert(
            PathBuf::from("workspace/Cargo.toml"),
            (UpdateType::Patch, vec![]),
        );

        plan.merge_provenance(&[(
            PathBuf::from("member/Cargo.toml"),
            PathBuf::from("workspace/Cargo.toml"),
        )]);

        // Only the workspace root carries forward: the member's provenance was
        // moved out, so excluding it emits nothing.
        assert_eq!(
            carry_forward_for(&mut plan, &["member/Cargo.toml", "workspace/Cargo.toml"]),
            vec![(
                PathBuf::from("workspace/Cargo.toml"),
                update_on_note("seed/package.json")
            )]
        );
    }

    // An `Explicit` target outranks a `Generated` source and is left untouched:
    // a user-authored bump must never be downgraded into a carry-forward
    // candidate by a folded member.
    #[tokio::test]
    async fn merge_provenance_keeps_explicit_target_over_generated_source() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_target.json",
            "target/package.json",
            UpdateType::Minor,
            "explicit target",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["source/package.json".to_string()],
            )]),
            ..Default::default()
        };

        // Control: without the merge the source alone would carry forward, so
        // the empty result below is the merge's doing and not an inert fixture.
        let mut control = gen_update_map(&changepacks_dir, &config).await.unwrap();
        assert_eq!(
            carry_forward_for(
                &mut control,
                &["source/package.json", "target/package.json"]
            ),
            vec![(
                PathBuf::from("source/package.json"),
                update_on_note("seed/package.json")
            )]
        );

        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        plan.merge_provenance(&[(
            PathBuf::from("source/package.json"),
            PathBuf::from("target/package.json"),
        )]);

        assert!(
            carry_forward_for(&mut plan, &["source/package.json", "target/package.json"])
                .is_empty()
        );
    }

    // The mirror image: an `Explicit` source PROMOTES a `Generated` target, so
    // the folded bump stops being a carry-forward candidate.
    #[tokio::test]
    async fn merge_provenance_explicit_source_promotes_generated_target() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_source.json",
            "source/package.json",
            UpdateType::Minor,
            "explicit source",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["target/package.json".to_string()],
            )]),
            ..Default::default()
        };

        // Control: the un-merged target is generated + fresh, so it carries forward.
        let mut control = gen_update_map(&changepacks_dir, &config).await.unwrap();
        assert_eq!(
            carry_forward_for(&mut control, &["target/package.json"]),
            vec![(
                PathBuf::from("target/package.json"),
                update_on_note("seed/package.json")
            )]
        );

        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        plan.merge_provenance(&[(
            PathBuf::from("source/package.json"),
            PathBuf::from("target/package.json"),
        )]);

        assert!(carry_forward_for(&mut plan, &["target/package.json"]).is_empty());
    }

    // Two `Generated` entries concatenate their notes, target's first, and stay
    // fresh when neither side is persisted — so the excluded target replays
    // BOTH auto-update reasons on the next run.
    #[tokio::test]
    async fn merge_provenance_appends_generated_notes_in_target_order() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_a.json",
            "a/package.json",
            UpdateType::Minor,
            "explicit a",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_b.json",
            "b/package.json",
            UpdateType::Minor,
            "explicit b",
        )
        .await;
        // Distinct triggers give the two generated entries distinguishable notes.
        let config = Config {
            update_on: BTreeMap::from([
                (
                    "a/package.json".to_string(),
                    vec!["target/package.json".to_string()],
                ),
                (
                    "b/package.json".to_string(),
                    vec!["source/package.json".to_string()],
                ),
            ]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();

        plan.merge_provenance(&[(
            PathBuf::from("source/package.json"),
            PathBuf::from("target/package.json"),
        )]);

        assert_eq!(
            carry_forward_for(&mut plan, &["source/package.json", "target/package.json"]),
            vec![
                (
                    PathBuf::from("target/package.json"),
                    update_on_note("a/package.json")
                ),
                (
                    PathBuf::from("target/package.json"),
                    update_on_note("b/package.json")
                ),
            ]
        );
    }

    // A persisted `Generated` source promotes a fresh `Generated` target to
    // persisted, which suppresses carry-forward entirely: the notes are already
    // on disk in a `changepack_log_carry_forward_*.json`, so re-emitting them
    // would duplicate the log.
    #[tokio::test]
    async fn merge_provenance_persisted_source_promotes_fresh_target() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}source.json"),
            "source/package.json",
            UpdateType::Patch,
            "persisted generated source",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["target/package.json".to_string()],
            )]),
            ..Default::default()
        };

        // Control: the target alone is fresh-generated and does carry forward.
        let mut control = gen_update_map(&changepacks_dir, &config).await.unwrap();
        assert_eq!(
            carry_forward_for(
                &mut control,
                &["source/package.json", "target/package.json"]
            ),
            vec![(
                PathBuf::from("target/package.json"),
                update_on_note("seed/package.json")
            )]
        );

        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        plan.merge_provenance(&[(
            PathBuf::from("source/package.json"),
            PathBuf::from("target/package.json"),
        )]);

        assert!(
            carry_forward_for(&mut plan, &["source/package.json", "target/package.json"])
                .is_empty()
        );
    }

    // The seed half of `merge_provenance`: the source's expansion-seed
    // membership moves to the target, so reverse-dependency expansion now
    // starts from the workspace root that owns the bump and no longer from the
    // folded member. Complements
    // `persisted_carry_plan_does_not_seed_update_on_or_reverse_dependencies`,
    // which pins that a non-seed path expands nothing.
    #[tokio::test]
    async fn merge_provenance_rekeys_expansion_seed_to_target() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        // Explicit -> `member/package.json` is an expansion seed.
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_member.json",
            "member/package.json",
            UpdateType::Minor,
            "explicit member",
        )
        .await;
        // Carry-forward -> `core/package.json` is scheduled but NOT a seed.
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}core.json"),
            "core/package.json",
            UpdateType::Patch,
            "persisted generated core",
        )
        .await;
        let config = Config::default();
        let core = create_project("core", vec![]);
        let member = create_project("member", vec![]);
        let core_dependent = create_project("core-dependent", vec!["core"]);
        let member_dependent = create_project("member-dependent", vec!["member"]);
        let projects: Vec<&Project> = vec![&core, &member, &core_dependent, &member_dependent];

        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        plan.merge_provenance(&[(
            PathBuf::from("member/package.json"),
            PathBuf::from("core/package.json"),
        )]);
        plan.apply_reverse_dependencies(&projects, Path::new("/test"))
            .unwrap();

        // The seed moved: `core` now expands, `member` no longer does.
        assert!(plan.contains_key(Path::new("core-dependent/package.json")));
        assert!(!plan.contains_key(Path::new("member-dependent/package.json")));
    }

    // `retain_updates` is the plan's only pruning entry point (`changepacks
    // update` calls it to drop the projects the user deselected). Its first
    // contract is plain map surgery: every excluded key leaves the `Deref`'d
    // update map, and every retained key survives with its update type and
    // accumulated result logs untouched.
    #[tokio::test]
    async fn retain_updates_removes_excluded_and_keeps_retained_entries() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_keep.json",
            "keep/package.json",
            UpdateType::Minor,
            "explicit keep",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_drop.json",
            "drop/package.json",
            UpdateType::Major,
            "explicit drop",
        )
        .await;
        let mut plan = gen_update_map(&changepacks_dir, &Config::default())
            .await
            .unwrap();
        assert_eq!(plan.len(), 2);

        plan.retain_updates(|path| path == Path::new("keep/package.json"));

        assert_eq!(plan.len(), 1);
        assert!(!plan.contains_key(Path::new("drop/package.json")));
        let (update_type, logs) = &plan[Path::new("keep/package.json")];
        assert_eq!(*update_type, UpdateType::Minor);
        assert_eq!(logs.len(), 1);
    }

    // Provenance alone decides emission, and only `Generated { Fresh }` qualifies.
    // An `Explicit` bump belongs to a changepack log the user still owns, so
    // re-emitting it would double-count that bump on the next run; a
    // `Generated { Persisted }` bump already lives on disk as a
    // `changepack_log_carry_forward_*.json`, so re-emitting it would duplicate
    // the log. Dropping either filter silently double-applies a pending bump.
    #[tokio::test]
    async fn retain_updates_emits_carry_forward_only_for_fresh_generated_provenance() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_explicit.json",
            "explicit/package.json",
            UpdateType::Minor,
            "explicit bump",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}persisted.json"),
            "persisted/package.json",
            UpdateType::Patch,
            "persisted generated bump",
        )
        .await;
        // The updateOn rule is the only way to mint `Generated { Fresh }`: it has
        // no on-disk representation.
        let config = Config {
            update_on: BTreeMap::from([(
                "explicit/package.json".to_string(),
                vec!["fresh/package.json".to_string()],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        assert_eq!(plan.len(), 3);

        assert_eq!(
            carry_forward_for(
                &mut plan,
                &[
                    "explicit/package.json",
                    "fresh/package.json",
                    "persisted/package.json",
                ],
            ),
            vec![(
                PathBuf::from("fresh/package.json"),
                update_on_note("explicit/package.json"),
            )]
        );
        // All three were excluded, so the pruning half ran for every provenance.
        assert!(plan.is_empty());
    }

    // Each emitted log names exactly the removed path, mapped to the update type
    // the plan HELD for it — not the `Patch` the updateOn rule originally minted.
    // A later `DerefMut` write (what `merge_workspace_inherited_updates` does
    // when a workspace root absorbs a member's bump) must therefore be reflected,
    // or the carried-forward bump would silently downgrade on the next run.
    #[tokio::test]
    async fn retain_updates_carry_forward_log_names_only_the_removed_path_and_type() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec!["fresh/package.json".to_string()],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();
        let fresh = PathBuf::from("fresh/package.json");
        assert_eq!(plan[&fresh].0, UpdateType::Patch);
        plan.get_mut(&fresh)
            .expect("the updateOn rule scheduled the dependent")
            .0 = UpdateType::Major;

        let logs = plan.retain_updates(|path| path != fresh.as_path());

        assert_eq!(logs.len(), 1);
        assert_eq!(
            *logs[0].changes(),
            BTreeMap::from([(fresh.clone(), UpdateType::Major)])
        );
        assert_eq!(logs[0].note(), update_on_note("seed/package.json"));
        // The retained seed keeps its own bump and emits nothing.
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[Path::new("seed/package.json")].0, UpdateType::Minor);
    }

    // Multiple exclusions are emitted in `compare_paths` order, which normalizes
    // backslashes before comparing. `zz\alpha/...` therefore precedes
    // `zz/beta/...`, the opposite of raw byte order ('/' is 0x2F, '\' is 0x5C) —
    // so a lost normalization or a lost sort reorders this vector.
    #[tokio::test]
    async fn retain_updates_emits_carry_forward_logs_in_compare_paths_order() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_seed.json",
            "seed/package.json",
            UpdateType::Minor,
            "explicit seed",
        )
        .await;
        let config = Config {
            update_on: BTreeMap::from([(
                "seed/package.json".to_string(),
                vec![
                    "zz/beta/package.json".to_string(),
                    "zz\\alpha/package.json".to_string(),
                    "aa/gamma/package.json".to_string(),
                ],
            )]),
            ..Default::default()
        };
        let mut plan = gen_update_map(&changepacks_dir, &config).await.unwrap();

        let note = update_on_note("seed/package.json");
        assert_eq!(
            carry_forward_for(
                &mut plan,
                &[
                    "zz/beta/package.json",
                    "zz\\alpha/package.json",
                    "aa/gamma/package.json",
                ],
            ),
            vec![
                (PathBuf::from("aa/gamma/package.json"), note.clone()),
                (PathBuf::from("zz\\alpha/package.json"), note.clone()),
                (PathBuf::from("zz/beta/package.json"), note),
            ]
        );
    }

    // Locks in the fast-path added to `apply_update_on_rules`: an empty
    // `update_map` combined with a non-empty `updateOn` config must remain
    // empty (no side effect). A future refactor that reorders the two
    // guards — or drops the `update_map.is_empty()` check — would flip
    // this test red immediately. Companion to the existing "no match" /
    // "invalid pattern" cases below.
    #[test]
    fn test_apply_update_on_rules_empty_update_map_is_noop() {
        let mut update_on = BTreeMap::new();
        update_on.insert("crates/*".to_string(), vec!["bridge/node".to_string()]);
        let config = Config {
            update_on,
            ..Default::default()
        };

        let mut update_map: HashMap<PathBuf, (UpdateType, Vec<ChangePackResultLog>)> =
            HashMap::new();

        apply_update_on_rules(&mut update_map, &config).unwrap();

        assert!(
            update_map.is_empty(),
            "empty update_map + non-empty updateOn config must stay empty (fast-path violated)"
        );
    }

    #[tokio::test]
    async fn test_gen_update_map_invalid_update_on_pattern_is_error() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = temp_dir.path().join(".changepacks");
        fs::create_dir_all(&changepacks_dir).await.unwrap();
        let mut update_on = BTreeMap::new();
        update_on.insert("[invalid".to_string(), vec!["bridge/node".to_string()]);
        let config = Config {
            update_on,
            ..Default::default()
        };

        let error = gen_update_map(&changepacks_dir, &config)
            .await
            .expect_err("invalid updateOn patterns must be rejected");

        assert!(
            error
                .to_string()
                .contains("invalid glob pattern in updateOn config: [invalid")
        );
    }

    #[test]
    fn test_apply_update_on_rules_normalizes_candidate_separators() {
        assert_eq!(
            normalize_path_separators_of(Path::new("crates/core/Cargo.toml")),
            "crates/core/Cargo.toml"
        );
        assert_eq!(
            normalize_path_separators_of(Path::new(r"crates\core\Cargo.toml")),
            "crates/core/Cargo.toml"
        );

        let config = Config {
            update_on: BTreeMap::from([
                (
                    "bridge/*".to_string(),
                    vec!["release/Cargo.toml".to_string()],
                ),
                (
                    "crates/*".to_string(),
                    vec!["bridge/node/Cargo.toml".to_string()],
                ),
            ]),
            ..Default::default()
        };

        for candidate in ["crates/core/Cargo.toml", r"crates\core\Cargo.toml"] {
            let candidate_path = PathBuf::from(candidate);
            let unrelated_path = PathBuf::from("docs/guide.md");
            let mut update_map = HashMap::from([
                (candidate_path.clone(), (UpdateType::Minor, vec![])),
                (unrelated_path.clone(), (UpdateType::Major, vec![])),
            ]);

            apply_update_on_rules(&mut update_map, &config).unwrap();

            assert_eq!(update_map.len(), 4, "candidate: {candidate}");
            assert!(
                update_map.contains_key(&candidate_path),
                "native candidate key must remain unchanged: {candidate}"
            );
            assert_eq!(
                update_map[&unrelated_path].0,
                UpdateType::Major,
                "unrelated paths must remain unmatched: {candidate}"
            );
            assert!(
                update_map[&unrelated_path].1.is_empty(),
                "unrelated paths must not receive updateOn notes: {candidate}"
            );
            assert_eq!(
                update_map[Path::new("bridge/node/Cargo.toml")].0,
                UpdateType::Patch,
                "candidate: {candidate}"
            );
            assert_eq!(
                update_map[Path::new("release/Cargo.toml")].0,
                UpdateType::Patch,
                "transitive rules must converge: {candidate}"
            );
        }
    }

    #[test]
    fn update_on_normalizes_configured_targets_only_for_matching() {
        let target = r"bridge\node\package.json";
        let config = Config {
            update_on: BTreeMap::from([
                ("source".into(), vec![target.into()]),
                ("bridge/node/*".into(), vec!["release".into()]),
            ]),
            ..Default::default()
        };
        let mut updates = HashMap::from([(PathBuf::from("source"), (UpdateType::Major, vec![]))]);

        let generated = apply_update_on_rules(&mut updates, &config).unwrap();

        assert_eq!(generated[0].0.as_os_str(), target);
        assert_eq!(
            generated[1],
            (PathBuf::from("release"), update_on_note("bridge/node/*"))
        );
    }

    #[test]
    fn test_apply_update_on_rules_no_match() {
        // Test when no package matches the trigger pattern
        let mut update_on = BTreeMap::new();
        update_on.insert("other/*".to_string(), vec!["bridge/node".to_string()]);
        let config = Config {
            update_on,
            ..Default::default()
        };

        let mut update_map = HashMap::new();
        update_map.insert(
            PathBuf::from("crates/core"),
            (
                UpdateType::Minor,
                vec![ChangePackResultLog::new(
                    UpdateType::Minor,
                    "Update core".to_string(),
                )],
            ),
        );

        apply_update_on_rules(&mut update_map, &config).unwrap();

        // Should still have only the original entry (no match)
        assert_eq!(update_map.len(), 1);
    }

    #[test]
    fn test_apply_update_on_rules_dependent_already_exists() {
        // Test when dependent package is already in update_map
        let mut update_on = BTreeMap::new();
        update_on.insert("crates/*".to_string(), vec!["bridge/node".to_string()]);
        let config = Config {
            update_on,
            ..Default::default()
        };

        let mut update_map = HashMap::new();
        update_map.insert(
            PathBuf::from("crates/core"),
            (
                UpdateType::Minor,
                vec![ChangePackResultLog::new(
                    UpdateType::Minor,
                    "Update core".to_string(),
                )],
            ),
        );
        update_map.insert(
            PathBuf::from("bridge/node"),
            (
                UpdateType::Major,
                vec![ChangePackResultLog::new(
                    UpdateType::Major,
                    "Update bridge".to_string(),
                )],
            ),
        );

        apply_update_on_rules(&mut update_map, &config).unwrap();

        // bridge/node should remain Major (not overwritten to Patch)
        assert_eq!(update_map.len(), 2);
        assert_eq!(
            update_map[&PathBuf::from("bridge/node")].0,
            UpdateType::Major
        );
    }

    // Two updateOn triggers whose globs BOTH match the same updated package
    // ("crates/core") and BOTH list the same dependent ("bridge/node"). With a
    // BTreeMap-backed `update_on`, `apply_update_on_rules` iterates triggers in
    // sorted key order and inserts the dependent exactly once — on the FIRST
    // matching trigger — so the auto-update note deterministically names the
    // lexicographically-smallest trigger key. Under the previous HashMap the
    // winning trigger (and thus the note text) was nondeterministic per run.
    #[test]
    fn test_apply_update_on_rules_names_lexicographically_first_trigger() {
        // Both "crates/*" and "crates/core" match "crates/core"; byte-wise
        // '*' (0x2A) < 'c' (0x63), so "crates/*" is the smaller key and must
        // be the one named in the note.
        let mut update_on = BTreeMap::new();
        update_on.insert("crates/core".to_string(), vec!["bridge/node".to_string()]);
        update_on.insert("crates/*".to_string(), vec!["bridge/node".to_string()]);
        let config = Config {
            update_on,
            ..Default::default()
        };

        let mut update_map = HashMap::new();
        update_map.insert(
            PathBuf::from("crates/core"),
            (
                UpdateType::Minor,
                vec![ChangePackResultLog::new(
                    UpdateType::Minor,
                    "Update core".to_string(),
                )],
            ),
        );

        apply_update_on_rules(&mut update_map, &config).unwrap();

        // The dependent is added exactly once despite two matching triggers.
        assert_eq!(update_map.len(), 2);
        let dependent = &update_map[&PathBuf::from("bridge/node")];
        assert_eq!(dependent.0, UpdateType::Patch);
        assert_eq!(dependent.1.len(), 1);

        // The note names the lexicographically-first trigger key, which is
        // exactly `update_on`'s first key under BTreeMap ordering.
        let first_trigger = config.update_on.keys().next().unwrap();
        assert_eq!(first_trigger, "crates/*");
        let note_json = serde_json::to_value(&dependent.1[0]).unwrap();
        assert_eq!(
            note_json["note"],
            format!("Auto-update triggered by updateOn rule: {first_trigger}")
        );
    }

    #[test]
    fn mixed_update_on_rules_merge_by_key_before_expanding_the_next_round() {
        let config = Config {
            update_on: BTreeMap::from([
                ("src/1".into(), vec!["shared".into(), r"next\app".into()]),
                ("src/2".into(), vec!["second".into()]),
                ("src/?".into(), vec!["shared".into(), "single".into()]),
                ("src/[12]".into(), vec!["class".into()]),
                ("next/app".into(), vec!["shared".into(), "release".into()]),
            ]),
            ..Default::default()
        };
        let mut updates = HashMap::from([
            (PathBuf::from("src/2"), (UpdateType::Minor, vec![])),
            (PathBuf::from(r"src\1"), (UpdateType::Major, vec![])),
        ]);

        assert_eq!(
            apply_update_on_rules(&mut updates, &config).unwrap(),
            [
                (PathBuf::from("shared"), update_on_note("src/1")),
                (PathBuf::from(r"next\app"), update_on_note("src/1")),
                (PathBuf::from("second"), update_on_note("src/2")),
                (PathBuf::from("single"), update_on_note("src/?")),
                (PathBuf::from("class"), update_on_note("src/[12]")),
                (PathBuf::from("release"), update_on_note("next/app")),
            ]
        );
    }

    #[test]
    fn directory_triggers_match_glob_for_each_path_boundary() {
        for key in ["src/*", "src/core/*", "src/*/*", "src/**", "src/[ab]/*"] {
            let pattern = Pattern::new(key).unwrap();
            let config = Config {
                update_on: BTreeMap::from([
                    (key.into(), vec!["release".into()]),
                    ("unrelated".into(), vec![]),
                ]),
                ..Default::default()
            };
            for seed in [
                "src",
                "src/",
                "src/abc",
                "src/.hidden",
                "src/core/file",
                r"src\a\file",
                "src-other/file",
                "Src/a",
                "src/한글/a",
            ] {
                let mut updates =
                    HashMap::from([(PathBuf::from(seed), (UpdateType::Minor, vec![]))]);
                apply_update_on_rules(&mut updates, &config).unwrap();
                assert_eq!(
                    updates.contains_key(Path::new("release")),
                    pattern.matches(&normalize_path_separators(seed)),
                    "{key} against {seed}"
                );
            }
        }
    }

    #[test]
    fn literal_backslash_trigger_follows_platform_separator_rules() {
        let config = Config {
            update_on: BTreeMap::from([
                (r"src\app".into(), vec!["release".into()]),
                ("unrelated".into(), vec![]),
            ]),
            ..Default::default()
        };
        let mut updates = HashMap::from([(PathBuf::from("src/app"), (UpdateType::Patch, vec![]))]);
        apply_update_on_rules(&mut updates, &config).unwrap();
        assert_eq!(updates.contains_key(Path::new("release")), cfg!(windows));
    }

    #[test]
    fn update_on_multiple_matches_preserve_rule_and_batch_precedence() {
        let config = Config {
            update_on: BTreeMap::from([
                ("*/z".into(), vec!["shared".into()]),
                ("bridge/*".into(), vec!["common".into(), "release".into()]),
                (
                    "src/*".into(),
                    vec![
                        "shared".into(),
                        "bridge/carried".into(),
                        "src/next".into(),
                        "common".into(),
                    ],
                ),
            ]),
            ..Default::default()
        };
        let mut seeds = HashSet::from([PathBuf::from("src/a"), PathBuf::from("src/z")]);
        let mut updates = HashMap::from([
            (PathBuf::from("src/a"), (UpdateType::Minor, vec![])),
            (PathBuf::from("src/z"), (UpdateType::Minor, vec![])),
            (PathBuf::from("bridge/carried"), (UpdateType::Major, vec![])),
        ]);

        let generated = apply_update_on_rules_from(&mut updates, &config, &mut seeds).unwrap();

        // The first rule wins even though only the last source matches it.
        // An existing, unseeded update can activate rules in the next batch.
        assert_eq!(
            generated,
            [
                (PathBuf::from("shared"), update_on_note("*/z")),
                (PathBuf::from("src/next"), update_on_note("src/*")),
                (PathBuf::from("common"), update_on_note("src/*")),
                (PathBuf::from("release"), update_on_note("bridge/*")),
            ]
        );
        assert_eq!(updates[Path::new("bridge/carried")].0, UpdateType::Major);
        assert_eq!(seeds.len(), updates.len());
    }

    #[test]
    fn test_apply_update_on_rules_reaches_chained_rules() {
        let config = Config {
            update_on: BTreeMap::from([
                ("packages/a".to_string(), vec!["packages/b".to_string()]),
                ("packages/b".to_string(), vec!["packages/c".to_string()]),
            ]),
            ..Default::default()
        };
        let mut update_map =
            HashMap::from([(PathBuf::from("packages/a"), (UpdateType::Minor, vec![]))]);

        apply_update_on_rules(&mut update_map, &config).unwrap();

        assert_eq!(update_map.len(), 3);
        assert_eq!(update_map[Path::new("packages/b")].0, UpdateType::Patch);
        assert_eq!(update_map[Path::new("packages/c")].0, UpdateType::Patch);
    }

    #[test]
    fn test_apply_update_on_rules_reaches_diamond_once() {
        let config = Config {
            update_on: BTreeMap::from([
                (
                    "packages/a".to_string(),
                    vec!["packages/b".to_string(), "packages/c".to_string()],
                ),
                ("packages/b".to_string(), vec!["packages/d".to_string()]),
                ("packages/c".to_string(), vec!["packages/d".to_string()]),
            ]),
            ..Default::default()
        };
        let mut update_map =
            HashMap::from([(PathBuf::from("packages/a"), (UpdateType::Minor, vec![]))]);

        apply_update_on_rules(&mut update_map, &config).unwrap();

        assert_eq!(update_map.len(), 4);
        let diamond = &update_map[Path::new("packages/d")];
        assert_eq!(diamond.1.len(), 1);
        assert_eq!(
            serde_json::to_value(&diamond.1[0]).unwrap()["note"],
            "Auto-update triggered by updateOn rule: packages/b"
        );
    }

    #[test]
    fn test_apply_update_on_rules_terminates_cycles() {
        let config = Config {
            update_on: BTreeMap::from([
                ("packages/a".to_string(), vec!["packages/b".to_string()]),
                ("packages/b".to_string(), vec!["packages/a".to_string()]),
            ]),
            ..Default::default()
        };
        let mut update_map =
            HashMap::from([(PathBuf::from("packages/a"), (UpdateType::Minor, vec![]))]);

        apply_update_on_rules(&mut update_map, &config).unwrap();

        assert_eq!(update_map.len(), 2);
        assert_eq!(update_map[Path::new("packages/a")].0, UpdateType::Minor);
        assert_eq!(update_map[Path::new("packages/b")].0, UpdateType::Patch);
    }

    #[test]
    fn test_apply_update_on_rules_propagates_from_already_present_dependent() {
        let config = Config {
            update_on: BTreeMap::from([
                ("packages/a".to_string(), vec!["packages/b".to_string()]),
                ("packages/b".to_string(), vec!["packages/c".to_string()]),
            ]),
            ..Default::default()
        };
        let mut update_map = HashMap::from([
            (PathBuf::from("packages/a"), (UpdateType::Minor, vec![])),
            (PathBuf::from("packages/b"), (UpdateType::Major, vec![])),
        ]);

        apply_update_on_rules(&mut update_map, &config).unwrap();

        assert_eq!(update_map.len(), 3);
        assert_eq!(update_map[Path::new("packages/b")].0, UpdateType::Major);
        assert_eq!(update_map[Path::new("packages/c")].0, UpdateType::Patch);
    }

    // Pins the carry-forward provenance MERGE arm: the `provenance.get_mut(..)`
    // probe that runs when a `changepack_log_carry_forward_*.json` names a
    // project path some EARLIER log already recorded. Every sibling test only
    // ever reaches the vacant `insert`, because no two of their logs share a
    // path.
    //
    // `collect_changepack_log_paths` sorts its result, so the four logs below
    // are consumed in file-name order and each arm is reached deterministically:
    //
    // 1. `changepack_log_a_explicit.json` records `shared` as `Explicit`
    //    ('a' sorts before the 'c' of the carry-forward prefix).
    // 2. `changepack_log_carry_forward_1.json` names `shared` again and takes
    //    the `Explicit => {}` arm — a carried note must never demote a bump the
    //    user still owns back into a carry-forward candidate.
    // 3. `changepack_log_carry_forward_2.json` inserts `carried` fresh.
    // 4. `changepack_log_carry_forward_3.json` names `carried` again and takes
    //    the `Generated { .. }` arm, appending its note to the existing entry.
    #[tokio::test]
    async fn carry_forward_log_merges_into_generated_and_yields_to_explicit() {
        let temp_dir = TempDir::new().unwrap();
        let changepacks_dir = provenance_fixture_dir(&temp_dir).await;
        write_provenance_log(
            &changepacks_dir,
            "changepack_log_a_explicit.json",
            "shared/package.json",
            UpdateType::Minor,
            "explicit shared",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}1.json"),
            "shared/package.json",
            UpdateType::Patch,
            "carried shared",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}2.json"),
            "carried/package.json",
            UpdateType::Patch,
            "first carried note",
        )
        .await;
        write_provenance_log(
            &changepacks_dir,
            &format!("{CARRY_FORWARD_LOG_PREFIX}3.json"),
            "carried/package.json",
            UpdateType::Patch,
            "second carried note",
        )
        .await;

        let plan = gen_update_map(&changepacks_dir, &Config::default())
            .await
            .unwrap();

        let shared = PathBuf::from("shared/package.json");
        let carried = PathBuf::from("carried/package.json");

        // The carry-forward log for `shared` WAS consumed — both notes reached
        // the update map — yet the provenance stayed explicit and the path is
        // still an expansion seed.
        assert_eq!(plan[&shared].0, UpdateType::Minor);
        assert_eq!(plan[&shared].1.len(), 2);
        assert!(
            matches!(
                plan.provenance.get(&shared),
                Some(UpdateProvenance::Explicit)
            ),
            "a carried note must not demote explicit provenance, got {:?}",
            plan.provenance.get(&shared)
        );
        assert!(
            plan.expansion_seeds.contains(&shared),
            "the explicit bump must keep seeding expansion"
        );

        // The second carry-forward note for `carried` was APPENDED to the
        // entry the first one created rather than replacing it, and the entry
        // stays persisted so `retain_updates` will not re-emit either note.
        let Some(UpdateProvenance::Generated { notes, state }) = plan.provenance.get(&carried)
        else {
            panic!(
                "two carry-forward logs must merge into one generated entry, got {:?}",
                plan.provenance.get(&carried)
            );
        };
        assert_eq!(
            notes.as_slice(),
            ["first carried note", "second carried note"]
        );
        assert_eq!(*state, GeneratedState::Persisted);
        assert_eq!(plan[&carried].0, UpdateType::Patch);
        assert_eq!(plan[&carried].1.len(), 2);
        assert!(
            !plan.expansion_seeds.contains(&carried),
            "a purely carried path must never seed expansion"
        );

        temp_dir.close().unwrap();
    }
}
