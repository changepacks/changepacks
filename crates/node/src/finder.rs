use anyhow::Result;
use async_trait::async_trait;
use changepacks_core::{Language, Package, Project, ProjectFinder, manifest_parent_dir};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    PackageManager, detect_package_manager_in_ancestors_cached, package::NodePackage,
    read_and_parse_package_json, workspace::NodeWorkspace,
};

/// Manifest filenames this finder recognizes. Static because the list is
/// compile-time constant — no per-instance heap `Vec` is needed and the
/// `ProjectFinder::project_files` return type (`&[&str]`) already accepts
/// a `&'static [&'static str]`.
const PROJECT_FILES: &[&str] = &["package.json"];

/// Dependency sections in package.json scanned for local workspace dependencies.
const PACKAGE_JSON_DEPENDENCY_SECTIONS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

/// Look up a field in the `package.json` manifest as an owned string, mirroring the
/// `doc.get(field).and_then(|v| v.as_str()).map(ToString::to_string)` chain that
/// used to be open-coded twice inside `visit` (once for `version`, once for `name`).
/// Extracted so a future manifest shape change only needs to be adapted in one place —
/// the JSON counterpart of `changepacks_utils::toml_item_str`, the shared
/// manifest-field read the `changepacks-python` finder now uses for `[project]`.
fn package_json_str(doc: &serde_json::Value, field: &str) -> Option<String> {
    doc.get(field)
        .and_then(|v| v.as_str())
        .map(std::string::ToString::to_string)
}

#[derive(Debug, Default)]
pub struct NodeProjectFinder {
    projects: HashMap<PathBuf, Project>,
    pinned_manifests: Vec<PathBuf>,
    package_manager_probe_cache: HashMap<PathBuf, Option<PackageManager>>,
    skip_publish_defaults: bool,
}

impl NodeProjectFinder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// For versioning commands that never use default publish commands.
    /// Skips lockfile probes, leaving the npm default on discovered projects.
    #[must_use]
    pub fn for_versioning() -> Self {
        Self {
            skip_publish_defaults: true,
            ..Self::default()
        }
    }

    fn insert_project(&mut self, project: Project, has_pins: bool) {
        // Only duplicate batch entries need a second check. An earlier
        // read of this path may have seen a manifest without pins.
        if has_pins
            && (!self.projects.contains_key(project.path())
                || !self
                    .pinned_manifests
                    .iter()
                    .any(|path| path == project.path()))
        {
            self.pinned_manifests.push(project.path().to_owned());
        }
        self.projects.insert(project.path().to_owned(), project);
    }

    fn workspace_for(&self, manifest: &Path) -> Option<&Path> {
        manifest.ancestors().skip(1).find_map(|dir| {
            self.projects
                .get(&dir.join("package.json"))
                .filter(|project| matches!(project, Project::Workspace(_)))
                .map(Project::path)
        })
    }
}

// Keep shorthand (workspace:*, workspace:^, workspace:~), aliases, paths and
// compound ranges intact. Only explicit versions can be retargeted safely.
fn workspace_pin_prefix(spec: &str) -> Option<&str> {
    let (prefix, version) = changepacks_utils::split_version(spec.strip_prefix("workspace:")?);
    let prefix = prefix.unwrap_or_default();
    let mut parts = version.split('.');
    (matches!(prefix, "" | "=" | "^" | "~")
        && parts.clone().count() == 3
        && parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())))
    .then_some(prefix)
}

fn add_workspace_dependencies(project: &mut Project, package_json: &serde_json::Value) -> bool {
    let mut has_pins = false;
    for section in PACKAGE_JSON_DEPENDENCY_SECTIONS {
        let Some(deps) = package_json.get(*section).and_then(|deps| deps.as_object()) else {
            continue;
        };
        for (dep_name, spec) in deps {
            project.add_dependency(dep_name);
            has_pins |= spec.as_str().and_then(workspace_pin_prefix).is_some();
        }
    }
    has_pins
}

async fn sync_workspace_pins(path: &Path, versions: &HashMap<&str, &str>) -> Result<()> {
    let (raw, mut document) = read_and_parse_package_json(path).await?;
    let mut changed = false;
    for section in PACKAGE_JSON_DEPENDENCY_SECTIONS {
        let Some(deps) = document
            .get_mut(*section)
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        for (name, spec) in deps {
            if let Some(version) = versions.get(name.as_str())
                && let Some(prefix) = spec.as_str().and_then(workspace_pin_prefix)
            {
                *spec = serde_json::Value::String(format!("workspace:{prefix}{version}"));
                changed = true;
            }
        }
    }
    if changed {
        crate::write_package_json(path, &raw, &document).await?;
    }
    Ok(())
}

/// Decide whether the manifest at `path` describes a Node workspace.
///
/// Workspace detection is short-circuited: a valid `workspaces`
/// array or object in `package.json` (npm / yarn / bun monorepos —
/// the common case) is enough on its own, so only fall back to a
/// `pnpm-workspace.yaml` stat when that field is absent. Shared with the Dart finder via
/// `changepacks_utils::is_workspace_by_sibling` — the one source of
/// truth for the "declared field OR fixed sibling file" policy
/// (missing/directory marker → not-a-workspace; other metadata errors
/// propagate; all file ops via `tokio::fs`).
///
/// The absent/valid/invalid triage itself is
/// `changepacks_utils::ensure_declared_shape`, shared verbatim with the
/// Dart and Python finders; only the shape predicate stays here because
/// it is the one part that speaks `serde_json::Value`.
///
/// Extracted from `visit` to mirror `detect_dart_workspace` in
/// `crates/dart/src/finder.rs`, so the workspace triage is a named call site
/// beside `add_workspace_dependencies` in every `HashMap`-backed finder.
/// Pure extraction: the `ensure_declared_shape` arguments, the resulting
/// error message template, and the `is_workspace_by_sibling` call and its
/// error propagation are unchanged.
async fn detect_node_workspace(package_json: &serde_json::Value, path: &Path) -> Result<bool> {
    let has_workspace_declaration = changepacks_utils::ensure_declared_shape(
        package_json
            .get("workspaces")
            .map(|workspaces| workspaces.is_array() || workspaces.is_object()),
        path,
        "workspaces",
        "an array or object",
    )?;
    changepacks_utils::is_workspace_by_sibling(
        has_workspace_declaration,
        path,
        "pnpm-workspace.yaml",
    )
    .await
}

#[async_trait]
impl ProjectFinder for NodeProjectFinder {
    // `projects()` / `projects_mut()` share their byte-identical body with
    // the Python and Dart finders (all three use a
    // `HashMap<PathBuf, Project>` backing store). Consolidated via the
    // `impl_projects_hashmap_accessors!()` macro in `changepacks-core` so
    // future accessor tweaks land in one place — expansion is byte-
    // identical to the previous hand-rolled bodies.
    changepacks_core::impl_projects_hashmap_accessors!(directory_changes);

    fn project_files(&self) -> &[&str] {
        PROJECT_FILES
    }

    async fn visit(&mut self, path: &Path, relative_path: &Path) -> Result<()> {
        if self.should_visit_manifest(path).await? {
            let cache =
                (!self.skip_publish_defaults).then_some(&mut self.package_manager_probe_cache);
            let (project, has_pins) = read_project(path, relative_path, cache).await?;
            self.insert_project(project, has_pins);
        }
        Ok(())
    }

    async fn visit_batch(&mut self, manifests: &[(PathBuf, PathBuf)]) -> Result<()> {
        if !self.skip_publish_defaults {
            // The publish path shares a mutable cache of ancestor lockfiles.
            for (path, relative) in manifests {
                self.visit(path, relative).await?;
            }
            return Ok(());
        }
        // join_all retains input order, including when multiple manifests fail.
        let reads = manifests.iter().map(|(path, relative)| async {
            if !self.should_visit_manifest(path).await? {
                return Ok(None);
            }
            read_project(path, relative, None).await.map(Some)
        });
        for result in futures_util::future::join_all(reads).await {
            if let Some((project, has_pins)) = result? {
                self.insert_project(project, has_pins);
            }
        }
        Ok(())
    }

    fn plan_dependency_references(&mut self, will_update: &dyn Fn(&Path) -> bool) {
        if self.pinned_manifests.is_empty() {
            return;
        }
        // A package can acquire its first version during the update. Only
        // name, path and workspace identity are stable before the bump.
        let mut pins = std::mem::take(&mut self.pinned_manifests);
        let mut targets = HashMap::<&Path, HashSet<&str>>::new();
        for project in self.projects.values() {
            if let Project::Package(package) = project
                && will_update(package.relative_path())
                && let Some(name) = package.name()
                && let Some(root) = self.workspace_for(package.path())
            {
                targets.entry(root).or_default().insert(name);
            }
        }
        if targets.is_empty() {
            return;
        }
        // All four dependency sections feed Project::dependencies. It is a
        // conservative superset of the explicit pins the writer can change.
        pins.retain(|path| {
            self.workspace_for(path)
                .and_then(|root| targets.get(root))
                .is_some_and(|names| {
                    self.projects[path]
                        .dependencies()
                        .iter()
                        .any(|dep| names.contains(dep.as_str()))
                })
        });
        self.pinned_manifests = pins;
    }

    fn dependency_reference_manifests(&self) -> Vec<PathBuf> {
        self.pinned_manifests.clone()
    }

    async fn sync_dependency_references(&self, packages: &[&dyn Package]) -> Result<()> {
        if self.pinned_manifests.is_empty() {
            return Ok(());
        }
        let mut by_workspace = HashMap::<&Path, HashMap<&str, &str>>::new();
        for package in packages {
            if package.language() == Language::Node
                && let (Some(name), Some(version)) = (package.name(), package.version())
                && let Some(root) = self.workspace_for(package.path())
            {
                by_workspace.entry(root).or_default().insert(name, version);
            }
        }
        changepacks_utils::sync_reference_manifests(&self.pinned_manifests, |path| {
            let versions = by_workspace.get(self.workspace_for(path)?)?;
            Some(sync_workspace_pins(path, versions))
        })
        .await
    }
}

async fn read_project(
    path: &Path,
    relative_path: &Path,
    cache: Option<&mut HashMap<PathBuf, Option<PackageManager>>>,
) -> Result<(Project, bool)> {
    let (_, package_json) = read_and_parse_package_json(path).await?;
    let publishable_by_default = !matches!(
        package_json.get("private"),
        Some(serde_json::Value::Bool(true))
    );
    let version = package_json_str(&package_json, "version");
    let name = package_json_str(&package_json, "name");
    let workspace = detect_node_workspace(&package_json, path);
    let (package_manager, is_workspace) = if let Some(cache) = cache {
        tokio::try_join!(
            detect_package_manager_in_ancestors_cached(
                manifest_parent_dir(path)?,
                relative_path.components().count(),
                cache,
            ),
            workspace,
        )?
    } else {
        (PackageManager::Npm, workspace.await?)
    };
    let mut project = changepacks_core::discovered_project!(
        is_workspace,
        NodeWorkspace::new_discovered,
        NodePackage::new_discovered,
        name,
        version,
        path.to_path_buf(),
        relative_path.to_path_buf(),
        package_manager,
        publishable_by_default,
    );

    let has_pins = add_workspace_dependencies(&mut project, &package_json);
    Ok((project, has_pins))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::fs;
    use tempfile::TempDir;

    #[tokio::test]
    async fn duplicate_batch_records_a_late_pin_once() {
        let repo = TempDir::new().unwrap();
        let relative = Path::new("package.json");
        let path = repo.path().join(relative);
        let mut finder = NodeProjectFinder::for_versioning();
        // Model two reads in one batch observing different contents.
        let pinned = r#"{"dependencies":{"lib":"workspace:1.0.0"}}"#;
        for body in ["{}", pinned, pinned] {
            fs::write(&path, body).unwrap();
            let (project, has_pins) = read_project(&path, relative, None).await.unwrap();
            finder.insert_project(project, has_pins);
        }
        assert_eq!(finder.dependency_reference_manifests(), [path]);
    }

    #[rstest]
    #[case("packages/leaf/package.json")]
    #[case("other/Cargo.toml")]
    #[tokio::test]
    async fn unrelated_pins_are_neither_snapshotted_nor_reread(#[case] selected: &str) {
        let repo = TempDir::new().unwrap();
        let mut finder = NodeProjectFinder::for_versioning();
        for (relative, json) in [
            ("package.json", r#"{"workspaces":["packages/*"]}"#),
            (
                "packages/leaf/package.json",
                r#"{"name":"leaf","version":"1.0.0"}"#,
            ),
            (
                "packages/app/package.json",
                r#"{"dependencies":{"base":"workspace:1.0.0"}}"#,
            ),
        ] {
            let path = repo.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, json).unwrap();
            finder.visit(&path, Path::new(relative)).await.unwrap();
        }
        let consumer = repo.path().join("packages/app/package.json");
        assert_eq!(
            finder.dependency_reference_manifests(),
            std::slice::from_ref(&consumer)
        );
        finder.plan_dependency_references(&|path| path == Path::new(selected));
        assert!(finder.dependency_reference_manifests().is_empty());

        // A second read of the untouched manifest would now fail to parse.
        fs::write(consumer, "invalid").unwrap();
        let leaf = repo.path().join("packages/leaf/package.json");
        finder
            .sync_dependency_references(&[finder.projects[&leaf].expect_package()])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn syncs_explicit_pins_only_inside_the_bumped_workspace() {
        let repo = TempDir::new().unwrap();
        let consumer = concat!(
            "{\r\n",
            "  \"name\": \"app\",\r\n",
            "  \"dependencies\": {\"lib\":\"workspace:1.0.0\",\"other\":\"workspace:1.0.0\"},\r\n",
            "  \"devDependencies\": {\"lib\":\"workspace:~1.0.0\"},\r\n",
            "  \"optionalDependencies\": {\"lib\":\"workspace:=1.0.0\"},\r\n",
            "  \"peerDependencies\": {\"lib\":\"workspace:^1.0.0\"}\r\n",
            "}\r\n",
        );
        let mut finder = NodeProjectFinder::for_versioning();
        let mut batch = Vec::new();
        for (relative, json) in [
            ("package.json", r#"{"workspaces":["packages/*"]}"#),
            (
                "packages/lib/package.json",
                r#"{"name":"lib","version":"1.0.0"}"#,
            ),
            ("packages/app/package.json", consumer),
            (
                "packages/shorthand/package.json",
                r#"{"dependencies":{"lib":"workspace:*"}}"#,
            ),
            (
                "packages/untouched/package.json",
                r#"{"dependencies":{"other":"workspace:1.0.0","lib":"2.0.0"}}"#,
            ),
            ("nested/package.json", r#"{"workspaces":["*"]}"#),
            ("nested/app/package.json", consumer),
        ] {
            let path = repo.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, json).unwrap();
            batch.push((path, PathBuf::from(relative)));
        }
        let app = repo.path().join("packages/app/package.json");
        batch.push((app.clone(), PathBuf::from("packages/app/package.json")));
        finder.visit_batch(&batch).await.unwrap();
        let lib = repo.path().join("packages/lib/package.json");
        let snapshots = finder.dependency_reference_manifests();
        assert_eq!(snapshots.len(), 3);
        assert!(snapshots.contains(&app));
        finder.plan_dependency_references(&|path| path == Path::new("packages/lib/package.json"));
        let planned = finder.dependency_reference_manifests();
        assert!(planned.contains(&app));
        assert!(!planned.contains(&repo.path().join("nested/app/package.json")));
        finder
            .projects
            .get_mut(&lib)
            .unwrap()
            .update_version(changepacks_core::UpdateType::Major)
            .await
            .unwrap();
        finder
            .sync_dependency_references(&[finder.projects[&lib].expect_package()])
            .await
            .unwrap();
        let (raw, doc) = read_and_parse_package_json(&app).await.unwrap();
        assert!(raw.ends_with("\r\n"));
        assert_eq!(doc["dependencies"]["lib"], "workspace:2.0.0");
        assert_eq!(doc["dependencies"]["other"], "workspace:1.0.0");
        assert_eq!(doc["devDependencies"]["lib"], "workspace:~2.0.0");
        assert_eq!(doc["peerDependencies"]["lib"], "workspace:^2.0.0");
        assert_eq!(doc["optionalDependencies"]["lib"], "workspace:=2.0.0");
        assert_eq!(
            fs::read_to_string(repo.path().join("nested/app/package.json")).unwrap(),
            consumer
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("packages/untouched/package.json")).unwrap(),
            r#"{"dependencies":{"other":"workspace:1.0.0","lib":"2.0.0"}}"#
        );
    }

    #[test]
    fn leaves_workspace_shorthand_paths_aliases_and_ranges_alone() {
        for spec in [
            "workspace:*",
            "workspace:^",
            "workspace:~",
            "workspace:lib@1.0.0",
            "workspace:../lib",
            "workspace:1.2.x",
            "workspace:>=1.0.0",
            "workspace:1.2.3 || 2.0.0",
            "workspace:1..3",
            "^1.2.3",
        ] {
            assert_eq!(workspace_pin_prefix(spec), None, "{spec}");
        }
    }

    fn package_json_with_private(name: &str, private: Option<&str>, workspace: bool) -> String {
        let workspaces = if workspace {
            r#", "workspaces": []"#
        } else {
            ""
        };
        let private = private.map_or_else(String::new, |value| format!(r#", "private": {value}"#));
        format!(r#"{{"name": "{name}", "version": "1.0.0"{workspaces}{private}}}"#)
    }

    // Both `NodeProjectFinder::new()` and `NodeProjectFinder::default()` must
    // yield the same empty, `package.json`-scoped finder.
    #[rstest]
    #[case(NodeProjectFinder::new())]
    #[case(NodeProjectFinder::default())]
    fn test_node_project_finder_construction(#[case] finder: NodeProjectFinder) {
        assert_eq!(finder.project_files(), &["package.json"]);
        assert_eq!(finder.projects().len(), 0);
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_package() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        let pkg = projects[0].expect_package();
        assert_eq!(pkg.name(), Some("test-package"));
        assert_eq!(pkg.version(), Some("1.0.0"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_package_without_name() {
        // Regression: a package.json without a `name` field is legitimate for
        // private/unpublished packages, and the resulting `None` name is what
        // later drives the repo-name fallback in
        // `changepacks_utils::find_project_dirs`. Every other fixture in this
        // module goes through `package_json_with_private`, which always emits a
        // name, so this shape would otherwise never be exercised. Mirrors the
        // Python equivalent `test_python_project_finder_visit_package_without_project_section`.
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(&package_json, r#"{"version": "1.0.0"}"#).unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        assert_eq!(finder.project_count(), 1);
        let projects = finder.projects();
        let pkg = projects[0].expect_package();
        assert_eq!(pkg.name(), None);
        assert_eq!(pkg.version(), Some("1.0.0"));

        temp_dir.close().unwrap();
    }

    #[rstest]
    #[case(Some("true"), false)]
    #[case(Some("false"), true)]
    #[case(None, true)]
    #[case(Some(r#""true""#), true)]
    #[tokio::test]
    async fn test_node_package_private_field_controls_default_publishability(
        #[case] private: Option<&str>,
        #[case] expected: bool,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            package_json_with_private("test-package", private, false),
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].expect_package().is_publishable_by_default(),
            expected
        );
    }

    #[tokio::test]
    async fn versioning_batch_preserves_workspace_and_dependency_detection_without_lockfile_probes()
    {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("app")).unwrap();
        fs::write(root.join("package.json"), r#"{"name":"root"}"#).unwrap();
        fs::write(root.join("pnpm-workspace.yaml"), "packages: [app]").unwrap();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        fs::write(
            root.join("app/package.json"),
            r#"{"name":"app","private":true,"dependencies":{"lib":"workspace:*"}}"#,
        )
        .unwrap();
        let manifests = ["app/package.json", "missing/package.json", "package.json"]
            .map(|path| (root.join(path), PathBuf::from(path)));

        let mut versioning = NodeProjectFinder::for_versioning();
        versioning.visit_batch(&manifests).await.unwrap();
        assert!(versioning.package_manager_probe_cache.is_empty());
        assert_eq!(versioning.project_count(), 2);
        assert!(matches!(
            versioning.projects[&root.join("package.json")],
            Project::Workspace(_)
        ));
        let app = versioning.projects[&root.join("app/package.json")].expect_package();
        assert!(app.dependencies().contains("lib"));
        assert!(!app.is_publishable_by_default());

        let mut publishing = NodeProjectFinder::new();
        publishing.visit_batch(&manifests).await.unwrap();
        let app = publishing.projects[&root.join("app/package.json")].expect_package();
        assert_eq!(app.default_publish_command(), "pnpm publish");
    }

    #[tokio::test]
    async fn versioning_batch_reports_first_error_in_index_order() {
        let temp = TempDir::new().unwrap();
        let manifests = ["a", "b", "c"].map(|dir| {
            let path = PathBuf::from(dir).join("package.json");
            fs::create_dir(temp.path().join(dir)).unwrap();
            fs::write(temp.path().join(&path), if dir == "a" { "{}" } else { "{" }).unwrap();
            (temp.path().join(&path), path)
        });
        let mut finder = NodeProjectFinder::for_versioning();
        let err = finder.visit_batch(&manifests).await.unwrap_err();
        assert!(
            err.to_string()
                .contains(&manifests[1].0.display().to_string())
        );
        assert_eq!(finder.project_count(), 1);
        assert!(finder.contains_project(&manifests[0].0));
    }

    #[tokio::test]
    async fn test_visit_caches_async_package_manager_detection() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        let lockfile = temp_dir.path().join("pnpm-lock.yaml");
        fs::write(
            &package_json,
            r#"{"name":"test-package","version":"1.0.0"}"#,
        )
        .unwrap();
        fs::write(&lockfile, "").unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();
        fs::remove_file(lockfile).unwrap();

        let package = finder.projects()[0].expect_package();
        assert_eq!(package.default_publish_command(), "pnpm publish");
        assert_eq!(
            package.default_dry_run_publish_command().as_deref(),
            Some("pnpm publish --dry-run")
        );
    }

    #[rstest]
    #[case(r#"["packages/*"]"#)]
    #[case(r#"{"packages":["packages/*"]}"#)]
    #[case("[]")]
    #[case("{}")]
    #[tokio::test]
    async fn test_node_project_finder_visit_workspace_with_valid_workspaces(
        #[case] workspaces: &str,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            format!(
                r#"{{
  "name": "test-workspace",
  "version": "1.0.0",
  "workspaces": {workspaces}
}}
"#
            ),
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        let ws = projects[0].expect_workspace();
        assert_eq!(ws.name(), Some("test-workspace"));
        assert_eq!(ws.version(), Some("1.0.0"));

        temp_dir.close().unwrap();
    }

    #[rstest]
    #[case(Some("true"), false)]
    #[case(Some("false"), true)]
    #[case(None, true)]
    #[case(Some(r#""true""#), true)]
    #[tokio::test]
    async fn test_node_workspace_private_field_controls_default_publishability(
        #[case] private: Option<&str>,
        #[case] expected: bool,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            package_json_with_private("test-workspace", private, true),
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].expect_workspace().is_publishable_by_default(),
            expected
        );
    }

    #[rstest]
    #[case("null")]
    #[case(r#""packages/*""#)]
    #[case("true")]
    #[case("42")]
    #[tokio::test]
    async fn test_node_project_finder_rejects_invalid_workspaces_declaration(
        #[case] workspaces: &str,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            format!(
                r#"{{
  "name": "test-package",
  "version": "1.0.0",
  "workspaces": {workspaces}
}}
"#
            ),
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        let result = finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await;

        let error_msg = result
            .expect_err("invalid workspaces declaration should fail")
            .to_string();
        assert!(
            error_msg.contains("Invalid `workspaces` declaration"),
            "error message should explain the invalid declaration, got: {error_msg}"
        );
        assert!(
            error_msg.contains(package_json.to_string_lossy().as_ref()),
            "error message should contain the manifest path, got: {error_msg}"
        );
        assert!(finder.projects().is_empty());

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_workspace_with_pnpm_workspace() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-workspace",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        // Create pnpm-workspace.yaml
        let pnpm_workspace = temp_dir.path().join("pnpm-workspace.yaml");
        fs::write(&pnpm_workspace, "packages:\n  - 'packages/*'\n").unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        let ws = projects[0].expect_workspace();
        assert_eq!(ws.name(), Some("test-workspace"));
        assert_eq!(ws.version(), Some("1.0.0"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_workspace_without_version() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-workspace",
  "workspaces": ["packages/*"]
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);
        let ws = projects[0].expect_workspace();
        assert_eq!(ws.name(), Some("test-workspace"));
        assert_eq!(ws.version(), None);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_non_package_file() {
        let temp_dir = TempDir::new().unwrap();
        let other_file = temp_dir.path().join("other.txt");
        fs::write(&other_file, "some content").unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&other_file, &PathBuf::from("other.txt"))
            .await
            .unwrap();

        assert_eq!(finder.projects().len(), 0);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_directory() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        // Pass directory instead of file
        finder
            .visit(temp_dir.path(), &PathBuf::from("."))
            .await
            .unwrap();

        assert_eq!(finder.projects().len(), 0);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_duplicate() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        assert_eq!(finder.projects().len(), 1);

        // Visit again - should not add duplicate
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        assert_eq!(finder.projects().len(), 1);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_multiple_packages() {
        let temp_dir = TempDir::new().unwrap();
        let package_json1 = temp_dir.path().join("package1").join("package.json");
        fs::create_dir_all(package_json1.parent().unwrap()).unwrap();
        fs::write(
            &package_json1,
            r#"{
  "name": "package1",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        let package_json2 = temp_dir.path().join("package2").join("package.json");
        fs::create_dir_all(package_json2.parent().unwrap()).unwrap();
        fs::write(
            &package_json2,
            r#"{
  "name": "package2",
  "version": "2.0.0"
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json1, &PathBuf::from("package1/package.json"))
            .await
            .unwrap();
        finder
            .visit(&package_json2, &PathBuf::from("package2/package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 2);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_projects_mut() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0"
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let mut_projects = finder.projects_mut();
        assert_eq!(mut_projects.len(), 1);

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_package_with_workspace_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0",
  "dependencies": {
    "core": "workspace:*",
    "utils": "workspace:^",
    "cli": "workspace:~",
    "api": "workspace:^1.2.3",
    "external": "^1.0.0"
  },
  "devDependencies": {
    "test-utils": "workspace:*"
  },
  "peerDependencies": {
    "plugin-api": "workspace:*"
  },
  "peerDependenciesMeta": {
    "plugin-api": {
      "optional": true
    }
  },
  "optionalDependencies": {
    "native-addon": "workspace:*",
    "native-external": "^2.0.0"
  }
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);

        let project = projects.first().unwrap();
        let deps = project.dependencies();
        assert_eq!(deps.len(), 9);
        assert!(deps.contains("core"));
        assert!(deps.contains("utils"));
        assert!(deps.contains("cli"));
        assert!(deps.contains("api"));
        assert!(deps.contains("test-utils"));
        assert!(deps.contains("plugin-api"));
        assert!(deps.contains("native-addon"));
        assert!(deps.contains("external"));
        assert!(deps.contains("native-external"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_package_with_file_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0",
  "dependencies": {
    "foo": "file:../foo",
    "bar": "^1.0.0"
  }
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);

        let deps = projects.first().unwrap().dependencies();
        assert_eq!(deps.len(), 2);
        assert!(deps.contains("foo"));
        assert!(deps.contains("bar"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_package_with_link_and_portal_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(
            &package_json,
            r#"{
  "name": "test-package",
  "version": "1.0.0",
  "dependencies": {
    "linked-pkg": "link:../x",
    "portaled-pkg": "portal:../y",
    "lodash": "^4.0.0"
  }
}
"#,
        )
        .unwrap();

        let mut finder = NodeProjectFinder::new();
        finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await
            .unwrap();

        let projects = finder.projects();
        assert_eq!(projects.len(), 1);

        let deps = projects.first().unwrap().dependencies();
        assert_eq!(deps.len(), 3);
        assert!(deps.contains("linked-pkg"));
        assert!(deps.contains("portaled-pkg"));
        assert!(deps.contains("lodash"));

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_semver_dependencies_feed_local_graphs_and_ignore_unmatched_names() {
        use changepacks_core::{ChangePackResultLog, UpdateType};
        use changepacks_utils::{apply_reverse_dependencies, sort_by_dependencies};
        use std::collections::HashMap;

        let temp_dir = TempDir::new().unwrap();
        let manifests = [
            (
                "core",
                r#"{
  "name": "core",
  "version": "1.0.0"
}
"#,
            ),
            (
                "app",
                r#"{
  "name": "app",
  "version": "1.0.0",
  "dependencies": {
    "core": "^1.0.0",
    "unmatched-external": "^9.0.0"
  }
}
"#,
            ),
        ];

        let mut finder = NodeProjectFinder::new();
        for (directory, contents) in manifests {
            let path = temp_dir.path().join(directory).join("package.json");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
            finder
                .visit(&path, &PathBuf::from(directory).join("package.json"))
                .await
                .unwrap();
        }

        let projects = finder.projects();
        let by_name = |name: &str| {
            *projects
                .iter()
                .find(|project| project.name() == Some(name))
                .unwrap()
        };
        let app = by_name("app");
        assert_eq!(app.dependencies().len(), 2);
        assert!(app.dependencies().contains("core"));
        assert!(app.dependencies().contains("unmatched-external"));

        let sorted =
            sort_by_dependencies(vec![app, by_name("core")]).expect("fixture graph is a DAG");
        assert_eq!(sorted[0].name(), Some("core"));
        assert_eq!(sorted[1].name(), Some("app"));

        let mut update_map = HashMap::new();
        update_map.insert(
            PathBuf::from("core").join("package.json"),
            (
                UpdateType::Minor,
                vec![ChangePackResultLog::new(
                    UpdateType::Minor,
                    "Update core".to_string(),
                )],
            ),
        );
        apply_reverse_dependencies(&mut update_map, &projects, temp_dir.path()).unwrap();
        assert_eq!(
            update_map[&PathBuf::from("app").join("package.json")].0,
            UpdateType::Patch
        );

        temp_dir.close().unwrap();
    }

    #[tokio::test]
    async fn test_node_project_finder_visit_malformed_package_json() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(&package_json, r#"{ "name": "test", invalid json }"#).unwrap();

        let mut finder = NodeProjectFinder::new();
        let result = finder
            .visit(&package_json, &PathBuf::from("package.json"))
            .await;

        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("Failed to parse package.json"));
        assert!(error_msg.contains(package_json.to_string_lossy().as_ref()));

        temp_dir.close().unwrap();
    }
}
