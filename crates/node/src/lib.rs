//! # changepacks-node
//!
//! Node.js project support for changepacks.
//!
//! Implements project discovery, version management, and workspace detection for package.json
//! files. Automatically detects the package manager (npm, pnpm, yarn, bun) by looking for
//! lock files and provides appropriate publish commands for each.

pub mod finder;
pub mod package;
pub mod workspace;

pub use finder::NodeProjectFinder;

use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use changepacks_core::{Config, Language, UpdateType, is_regular_file, manifest_parent_dir};
use changepacks_utils::{detect_indent_str, read_and_parse, write_finalized};
use serde::Serialize;

#[cfg(test)]
pub(crate) mod test_util {
    use anyhow::Result;
    use changepacks_core::Config;
    use std::path::{Path, PathBuf};

    pub(crate) fn marker_command(marker_name: &str) -> String {
        if cfg!(target_os = "windows") {
            format!("echo invoked>{marker_name}")
        } else {
            format!("printf invoked > {marker_name}")
        }
    }

    pub(crate) fn denied_metadata(_path: &Path) -> std::io::Result<bool> {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "deterministic metadata failure",
        ))
    }

    /// Assert that a failing `node_modules/.bin` PATH probe aborts the publish
    /// (or dry-run publish) flow BEFORE the configured command runs: the
    /// fixture points the relevant config map at a command that would create a
    /// marker file, then forces [`denied_metadata`]. `NodePackage` and
    /// `NodeWorkspace` share the `run_publish_for_path` /
    /// `run_dry_run_publish_for_path` tail, so `run` — which builds the
    /// caller's own project type and awaits its publish method — is the only
    /// part that differs.
    pub(crate) async fn assert_collection_failure_prevents_command<F, Fut>(dry_run: bool, run: F)
    where
        F: FnOnce(PathBuf, Config) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        std::fs::write(&package_json, "{}").unwrap();

        let marker_name = if dry_run {
            "dry-run-command-invoked"
        } else {
            "publish-command-invoked"
        };
        let marker = temp_dir.path().join(marker_name);
        let mut config = Config::default();
        let commands = if dry_run {
            &mut config.publish_dry_run
        } else {
            &mut config.publish
        };
        commands.insert("package.json".to_string(), marker_command(marker_name));

        let result =
            crate::with_test_metadata_probe(denied_metadata, run(package_json, config)).await;
        let error = result.expect_err("PATH collection must fail before command execution");
        let chain = format!("{error:#}");
        assert!(
            chain.contains("node_modules\\.bin") || chain.contains("node_modules/.bin"),
            "error should name the candidate .bin path, got: {chain}"
        );
        assert!(chain.contains("deterministic metadata failure"));
        assert!(!marker.exists(), "configured command must not be invoked");
    }
}

#[cfg(test)]
type MetadataProbe = fn(&Path) -> std::io::Result<bool>;

#[cfg(test)]
tokio::task_local! {
    static TEST_METADATA_PROBE: MetadataProbe;
}

#[cfg(test)]
pub(crate) async fn with_test_metadata_probe<F>(probe: MetadataProbe, future: F) -> F::Output
where
    F: std::future::Future,
{
    TEST_METADATA_PROBE.scope(probe, future).await
}

/// Read and parse a `package.json` file, returning both the raw content and
/// the parsed JSON value.
///
/// Used by both `write_package_json_version` and `NodeProjectFinder::visit`
/// to consolidate the "read file, parse JSON, attach context" sequence into
/// a single source of truth.
///
/// The sequence itself lives in [`changepacks_utils::read_and_parse`] — the
/// mirror of [`write_finalized`] — so only the `package.json` label and the
/// `serde_json` parser stay here.
///
/// # Errors
/// Returns error if the file cannot be read or is not valid JSON.
pub(crate) async fn read_and_parse_package_json(
    path: &Path,
) -> Result<(String, serde_json::Value)> {
    read_and_parse(path, "package.json", |raw| serde_json::from_str(raw)).await
}

fn serialize_package_json<F: serde_json::ser::Formatter>(
    value: &serde_json::Value,
    formatter: F,
    capacity: usize,
    path: &Path,
) -> Result<Vec<u8>> {
    let mut ser = serde_json::Serializer::with_formatter(Vec::with_capacity(capacity), formatter);
    value
        .serialize(&mut ser)
        .with_context(|| format!("Failed to serialize package.json {}", path.display()))?;
    Ok(ser.into_inner())
}

/// Update `package.json` at `path` to set its `version` field to `new_version`,
/// preserving the file's original indent size (via `detect_indent`) and its
/// complete trailing-whitespace shape (via `write_finalized`).
///
/// Shared by `NodePackage::update_version` and `NodeWorkspace::update_version`
/// so both paths emit byte-identical output.
///
/// # Errors
/// Returns error if the file cannot be read, is not valid JSON, or the write
/// fails.
pub(crate) async fn write_package_json_version(path: &Path, new_version: &str) -> Result<()> {
    let (package_json_raw, mut package_json) = read_and_parse_package_json(path).await?;
    let Some(obj) = package_json.as_object_mut() else {
        anyhow::bail!(
            "package.json {} does not have a top-level JSON object",
            path.display()
        );
    };
    let new_value = serde_json::Value::String(new_version.to_string());
    if let Some(v) = obj.get_mut("version") {
        *v = new_value;
    } else {
        obj.insert("version".to_string(), new_value);
    }
    write_package_json(path, &package_json_raw, &package_json).await
}

async fn write_package_json(
    path: &Path,
    package_json_raw: &str,
    package_json: &serde_json::Value,
) -> Result<()> {
    let compact = !package_json_raw
        .trim_end()
        .bytes()
        .any(|byte| matches!(byte, b'\r' | b'\n'));
    let serialized = if compact {
        serialize_package_json(
            package_json,
            serde_json::ser::CompactFormatter,
            package_json_raw.len(),
            path,
        )?
    } else {
        serialize_package_json(
            package_json,
            serde_json::ser::PrettyFormatter::with_indent(
                detect_indent_str(package_json_raw).as_bytes(),
            ),
            package_json_raw.len(),
            path,
        )?
    };
    write_finalized(
        path,
        String::from_utf8(serialized).with_context(|| {
            format!(
                "Serialized package.json {} is not valid UTF-8",
                path.display()
            )
        })?,
        package_json_raw,
        "package.json",
    )
    .await
}

/// Bump `version` in place for the `package.json` at `path` and write the
/// result back, preserving the file's original formatting.
///
/// This is the whole body of both `NodePackage::update_version` and
/// `NodeWorkspace::update_version`, which were previously
/// character-for-character identical. Both trait impls keep their
/// hand-written `async fn update_version` signature and delegate here, so
/// the version-bump semantics live in exactly one place.
///
/// Deliberately a plain function rather than a `macro_rules!` helper:
/// `async_trait` rewrites the impl block before a macro body would expand,
/// so a macro-emitted `async fn` would not match the desugared trait
/// signature (E0195). A call inside the existing hand-written `async fn` has
/// no such interaction.
///
/// # Errors
/// Returns an error if the current version cannot be parsed, or if the
/// `package.json` cannot be read, parsed, or written.
pub(crate) async fn bump_package_json_version(
    version: &mut Option<String>,
    path: &Path,
    update_type: UpdateType,
) -> Result<()> {
    changepacks_utils::bump_version_with(version, path, update_type, async |new| {
        crate::write_package_json_version(path, new).await
    })
    .await
}

/// Expand to the identical `default_publish_command` /
/// `default_dry_run_publish_command` pair used by both `NodePackage` and
/// `NodeWorkspace`.
///
/// Node cannot use `changepacks_core::impl_const_publish_commands!()`
/// because its publish command is selected from package-manager state cached
/// when the project is constructed.
///
/// PATH wiring for lifecycle hooks — prepending `node_modules/.bin` so
/// `husky` and friends resolve during `bun publish` / `bun pm pack`
/// (working around oven-sh/bun#16071, #18055, #23594) — is deliberately
/// NOT part of this macro. `NodePackage` / `NodeWorkspace` override
/// `publish` / `dry_run_publish` wholesale and inject those dirs through
/// the async `run_publish_for_path` / `run_dry_run_publish_for_path` path
/// (`node_modules_bin_dirs_async`), so the `core` trait-default publish
/// flow (which passes no extra PATH dirs) is never reached for Node.
///
/// Invoked from inside an `impl Package for NodePackage` or `impl
/// Workspace for NodeWorkspace` block. It expands to cached-state accessors:
///
/// ```ignore
/// fn default_publish_command(&self) -> String {
///     self.package_manager.publish_command().to_string()
/// }
/// fn default_dry_run_publish_command(&self) -> Option<String> {
///     Some(self.package_manager.dry_run_publish_command().to_string())
/// }
/// ```
///
/// Fully-qualified `::std::string::String` and
/// `::std::option::Option` make the macro hygienic — callers do not need
/// those types in scope at the invocation site.
///
/// Consumer requirement: the struct must have a `package_manager` field. Both
/// `NodePackage` and `NodeWorkspace` satisfy this — the only two intended
/// callers.
macro_rules! impl_node_publish_wiring {
    () => {
        fn default_publish_command(&self) -> ::std::string::String {
            self.package_manager.publish_command().to_string()
        }
        fn default_dry_run_publish_command(&self) -> ::std::option::Option<::std::string::String> {
            ::std::option::Option::Some(self.package_manager.dry_run_publish_command().to_string())
        }
    };
}

pub(crate) use impl_node_publish_wiring;

/// Expand to the identical `new` / `new_discovered` constructor pair used by
/// both `NodePackage` and `NodeWorkspace`.
///
/// Node cannot use `changepacks_core::impl_discovered_new!()` because both
/// Node structs carry an extra `package_manager` field that the core macro
/// knows nothing about. Field-init shorthand keeps the expansion independent
/// of each struct's field *declaration* order, which is the only way the two
/// original hand-written bodies differed.
///
/// Invoked from inside an inherent `impl NodePackage` / `impl NodeWorkspace`
/// block. `new` keeps the public, package-manager-agnostic shape (defaulting
/// to `PackageManager::Npm` and publishable-by-default); `new_discovered` is
/// the crate-internal constructor the finder uses to thread a detected
/// package manager and a discovered publishability flag through.
///
/// Fully-qualified `::std::` paths make the macro hygienic — callers do not
/// need `Option`, `String`, `PathBuf`, `bool` or `HashSet` in scope at the
/// invocation site.
///
/// Consumer requirement: the struct must have exactly the fields `name`,
/// `version`, `path`, `relative_path`, `is_changed`, `publishable_by_default`,
/// `dependencies` and `package_manager`. Both `NodePackage` and
/// `NodeWorkspace` satisfy this — the only two intended callers.
macro_rules! impl_node_discovered_new {
    () => {
        #[must_use]
        pub fn new(
            name: ::std::option::Option<::std::string::String>,
            version: ::std::option::Option<::std::string::String>,
            path: ::std::path::PathBuf,
            relative_path: ::std::path::PathBuf,
        ) -> Self {
            Self::new_discovered(
                name,
                version,
                path,
                relative_path,
                crate::PackageManager::Npm,
                true,
            )
        }

        #[must_use]
        pub(crate) fn new_discovered(
            name: ::std::option::Option<::std::string::String>,
            version: ::std::option::Option<::std::string::String>,
            path: ::std::path::PathBuf,
            relative_path: ::std::path::PathBuf,
            package_manager: crate::PackageManager,
            publishable_by_default: ::std::primitive::bool,
        ) -> Self {
            Self {
                name,
                version,
                path,
                relative_path,
                is_changed: false,
                publishable_by_default,
                dependencies: ::std::collections::HashSet::new(),
                package_manager,
            }
        }
    };
}

pub(crate) use impl_node_discovered_new;

/// Declare a Node project struct plus its shared inherent constructors.
///
/// `NodePackage` and `NodeWorkspace` carry exactly the same eight fields —
/// previously declared in two different orders — and each followed the
/// declaration with an inherent impl containing
/// [`impl_node_discovered_new!`], which already hard-codes those field
/// names. Canonicalizing the layout here keeps the two in lockstep; the
/// expansion's struct literal uses field-init shorthand, so the former order
/// difference was cosmetic. Node cannot use
/// `changepacks_core::declare_discovered_project!`: it carries the extra
/// `package_manager` field that the core macro knows nothing about. Outer
/// attributes (including doc comments) pass through; other inherent methods
/// and every trait impl stay in separate blocks beside the invocation.
macro_rules! declare_node_project {
    ($(#[$meta:meta])* pub struct $name:ident) => {
        $(#[$meta])*
        #[derive(::std::fmt::Debug)]
        pub struct $name {
            name: ::std::option::Option<::std::string::String>,
            version: ::std::option::Option<::std::string::String>,
            path: ::std::path::PathBuf,
            relative_path: ::std::path::PathBuf,
            is_changed: ::std::primitive::bool,
            publishable_by_default: ::std::primitive::bool,
            dependencies: ::std::collections::HashSet<::std::string::String>,
            pub(crate) package_manager: crate::PackageManager,
        }

        impl $name {
            crate::impl_node_discovered_new!();
        }
    };
}

pub(crate) use declare_node_project;

/// Represents the detected Node.js package manager
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Npm,
    Yarn,
    Pnpm,
    Bun,
}

impl PackageManager {
    /// Returns the publish command for this package manager.
    ///
    /// `PackageManager` is `#[derive(Clone, Copy)]`, so this takes `self`
    /// by value (not `&self`) — matching the sibling
    /// [`changepacks_core::Language::publish_key`] const accessor's
    /// `const fn (self)` shape. Making this `const fn` unlocks
    /// compile-time evaluation and is a pure code-quality gain: every
    /// call site already owns a `PackageManager` value on the stack.
    #[must_use]
    pub const fn publish_command(self) -> &'static str {
        match self {
            Self::Npm => "npm publish",
            Self::Yarn => "yarn npm publish",
            Self::Pnpm => "pnpm publish",
            Self::Bun => "bun publish",
        }
    }

    /// Returns the dry-run publish command for this package manager.
    ///
    /// All four supported managers natively support `--dry-run`, so this
    /// always returns `Some`. The flag placement matches each tool's CLI:
    /// - `npm publish --dry-run`
    /// - `yarn npm publish --dry-run`
    /// - `pnpm publish --dry-run`
    /// - `bun publish --dry-run`
    ///
    /// `PackageManager` is `#[derive(Clone, Copy)]`, so this takes `self`
    /// by value (not `&self`) — matching the sibling
    /// [`changepacks_core::Language::publish_key`] const accessor's
    /// `const fn (self)` shape. See [`Self::publish_command`] for the
    /// rationale.
    #[must_use]
    pub const fn dry_run_publish_command(self) -> &'static str {
        match self {
            Self::Npm => "npm publish --dry-run",
            Self::Yarn => "yarn npm publish --dry-run",
            Self::Pnpm => "pnpm publish --dry-run",
            Self::Bun => "bun publish --dry-run",
        }
    }
}

/// Collect the existing `node_modules/.bin` directories from `start_dir`
/// upward, nearest first.
///
/// The walk is BOUNDED to the repository root via `max_depth` — the number of
/// directories inspected, starting at `start_dir`. Callers pass
/// `relative_path.components().count()` (the count from the manifest's parent
/// dir up to and INCLUDING the repo root), the same convention as
/// `detect_package_manager_recursive`, so a `node_modules/.bin` ABOVE the git
/// root (e.g. one in the user's home dir) can no longer be prepended to the
/// publish child process's `PATH`.
///
/// npm, yarn, pnpm, and `bun install` all prepend these directories to `PATH`
/// when running package scripts, but `bun publish` / `bun pm pack` do not
/// (oven-sh/bun#16071, #18055, #23594). changepacks runs the publish command
/// itself, so the publish / dry-run flow (`run_publish_for_path` /
/// `run_dry_run_publish_for_path`) replicates that behaviour to keep
/// `prepare` / `prepack` hooks such as `husky` resolving during publish and
/// dry-run.
///
/// The probes are order-INDEPENDENT, so all `max_depth` candidates are
/// resolved concurrently with `join_all` instead of one `await` per ancestor:
/// the whole walk now costs one metadata round-trip rather than `max_depth`
/// of them, on every publish and `publish --dry-run` for a Node project.
/// Concurrency is an implementation detail — the *results* are consumed in
/// ancestor index order, which keeps both observable invariants exactly as
/// the previous serial loop had them:
/// - `dirs` stays in ancestor order (nearest first), and
/// - a reported error is the FIRST failing ancestor by index, not whichever
///   probe happened to fail first in wall-clock time.
///
/// # Errors
/// Returns an error when a candidate directory cannot be inspected for a
/// reason other than it not existing. The error includes the candidate path.
pub(crate) async fn node_modules_bin_dirs_async(
    start_dir: &Path,
    max_depth: usize,
) -> Result<Vec<PathBuf>> {
    let candidates: Vec<PathBuf> = start_dir
        .ancestors()
        .take(max_depth)
        .map(|dir| dir.join("node_modules").join(".bin"))
        .collect();
    let probes =
        futures_util::future::join_all(candidates.iter().map(|bin| metadata_is_directory(bin)))
            .await;

    let mut dirs = Vec::new();
    for (bin, probe) in candidates.into_iter().zip(probes) {
        match probe {
            Ok(true) => dirs.push(bin),
            Ok(false) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to inspect Node lifecycle PATH directory {}",
                        bin.display()
                    )
                });
            }
        }
    }
    Ok(dirs)
}

async fn metadata_is_directory(path: &Path) -> std::io::Result<bool> {
    #[cfg(test)]
    if let Ok(result) = TEST_METADATA_PROBE.try_with(|probe| probe(path)) {
        return result;
    }

    tokio::fs::metadata(path)
        .await
        .map(|metadata| metadata.is_dir())
}

/// Select a package manager from async lockfile probe results.
#[must_use]
const fn package_manager_from_lockfile_probes(
    bun_lockb: bool,
    bun_lock: bool,
    pnpm_lock: bool,
    yarn_lock: bool,
) -> PackageManager {
    if bun_lockb || bun_lock {
        PackageManager::Bun
    } else if pnpm_lock {
        PackageManager::Pnpm
    } else if yarn_lock {
        PackageManager::Yarn
    } else {
        PackageManager::Npm
    }
}

/// Detects the package manager asynchronously for publish flows.
///
/// # Errors
/// Returns an error when lockfile metadata cannot be read for a reason other
/// than the lockfile not existing.
pub(crate) async fn detect_package_manager_async(dir: &Path) -> Result<PackageManager> {
    let bun_lockb_path = dir.join("bun.lockb");
    let bun_lock_path = dir.join("bun.lock");
    let pnpm_lock_path = dir.join("pnpm-lock.yaml");
    let yarn_lock_path = dir.join("yarn.lock");
    let (bun_lockb, bun_lock, pnpm_lock, yarn_lock) = tokio::try_join!(
        is_regular_file(&bun_lockb_path),
        is_regular_file(&bun_lock_path),
        is_regular_file(&pnpm_lock_path),
        is_regular_file(&yarn_lock_path),
    )?;

    Ok(package_manager_from_lockfile_probes(
        bun_lockb, bun_lock, pnpm_lock, yarn_lock,
    ))
}

async fn probe_decisive_package_manager(dir: &Path) -> Result<Option<PackageManager>> {
    // The npm-lock probe joins the same concurrent batch as the four lockfile
    // stats inside `detect_package_manager_async`, instead of running after it.
    // Trade-off: a directory that turns out to hold a bun/pnpm/yarn lockfile now
    // pays one stat it does not need, but that stat runs concurrently with the
    // others (no added latency) and such a directory ends the ancestor walk, so
    // it happens at most once per chain. In exchange every non-decisive ancestor
    // -- the common case in `resolve_from_ancestors` -- loses a whole serialized
    // round-trip.
    let npm_lock_path = dir.join("package-lock.json");
    let (pm, has_npm_lock) = tokio::try_join!(
        detect_package_manager_async(dir),
        is_regular_file(&npm_lock_path),
    )?;

    Ok((pm != PackageManager::Npm || has_npm_lock).then_some(pm))
}

/// Detects the package manager by searching asynchronously from a path upward.
///
/// The walk is BOUNDED to the repository root via `max_depth` — the number of
/// directories inspected, starting at the manifest's directory. The ancestor
/// walk is bounded to the repository root.
///
/// # Errors
/// Returns an error when manifest or lockfile metadata cannot be read for a
/// reason other than the path not existing.
pub(crate) async fn detect_package_manager_recursive_async(
    path: &Path,
    max_depth: usize,
) -> Result<PackageManager> {
    // Only a filesystem root or the empty path lacks a parent component, and
    // neither is a regular file, so a manifest always resolves to a containing
    // directory. `manifest_parent_dir` keeps that total through the shared
    // "Parent not found" context instead of a fallback arm no input can reach.
    let start = if is_regular_file(path).await? {
        manifest_parent_dir(path)?
    } else {
        path
    };

    detect_package_manager_in_ancestors(start, max_depth).await
}

/// Walks ancestors of `start` (at most `max_depth` directories) and returns the
/// first decisive package manager, falling back to [`PackageManager::Npm`].
///
/// When `cache` is `Some`, every directory probe (including a negative one) is
/// memoized so repeated lookups issue no further filesystem stats. When it is
/// `None`, no map is touched and the walk allocates nothing.
async fn resolve_from_ancestors(
    start: &Path,
    max_depth: usize,
    mut cache: Option<&mut HashMap<PathBuf, Option<PackageManager>>>,
) -> Result<PackageManager> {
    for dir in start.ancestors().take(max_depth) {
        let decisive = match cache.as_deref_mut() {
            Some(cache) => {
                if let Some(decisive) = cache.get(dir).copied() {
                    decisive
                } else {
                    let decisive = probe_decisive_package_manager(dir).await?;
                    cache.insert(dir.to_path_buf(), decisive);
                    decisive
                }
            }
            None => probe_decisive_package_manager(dir).await?,
        };
        if let Some(pm) = decisive {
            return Ok(pm);
        }
    }

    Ok(PackageManager::Npm)
}

/// Detects the package manager by searching asynchronously from a known directory upward.
///
/// # Errors
/// Returns an error when lockfile metadata cannot be read for a reason other
/// than the path not existing.
pub(crate) async fn detect_package_manager_in_ancestors(
    start: &Path,
    max_depth: usize,
) -> Result<PackageManager> {
    resolve_from_ancestors(start, max_depth, None).await
}

/// Detects the package manager from a known directory upward while caching each directory probe.
///
/// # Errors
/// Returns an error when lockfile metadata cannot be read for a reason other
/// than the path not existing.
pub(crate) async fn detect_package_manager_in_ancestors_cached(
    start: &Path,
    max_depth: usize,
    cache: &mut HashMap<PathBuf, Option<PackageManager>>,
) -> Result<PackageManager> {
    resolve_from_ancestors(start, max_depth, Some(cache)).await
}

/// Shared helper for resolving publish commands by config or detected package manager.
///
/// Checks the provided config map first; if no match, detects the package manager
/// recursively and calls the provided accessor function to get the default command.
///
/// The default command is a compile-time constant, so it is returned borrowed
/// (`Cow::Borrowed`) and only a configured override allocates.
async fn command_for_path(
    path: &Path,
    relative_path: &Path,
    map: &std::collections::BTreeMap<String, String>,
    default_fn: fn(PackageManager) -> &'static str,
) -> Result<Cow<'static, str>> {
    if let Some(command) =
        changepacks_core::publish::lookup_by_path_or_language(map, relative_path, Language::Node)
    {
        return Ok(Cow::Owned(command.clone()));
    }
    Ok(Cow::Borrowed(default_fn(
        detect_package_manager_recursive_async(path, relative_path.components().count()).await?,
    )))
}

pub(crate) async fn publish_command_for_path(
    path: &Path,
    relative_path: &Path,
    config: &Config,
) -> Result<Cow<'static, str>> {
    command_for_path(
        path,
        relative_path,
        &config.publish,
        PackageManager::publish_command,
    )
    .await
}

pub(crate) async fn dry_run_publish_command_for_path(
    path: &Path,
    relative_path: &Path,
    config: &Config,
) -> Result<Cow<'static, str>> {
    command_for_path(
        path,
        relative_path,
        &config.publish_dry_run,
        PackageManager::dry_run_publish_command,
    )
    .await
}

async fn publish_path_dirs_for_path(path: &Path, relative_path: &Path) -> Result<Vec<PathBuf>> {
    match path.parent() {
        Some(parent) => {
            node_modules_bin_dirs_async(parent, relative_path.components().count()).await
        }
        None => Ok(Vec::new()),
    }
}

/// Shared tail for publish and dry-run publish flows.
///
/// Resolving the publish command (an ancestor lockfile-stat walk via
/// `detect_package_manager_recursive_async`) and collecting the
/// `node_modules/.bin` PATH dirs (a second, independent ancestor walk via
/// `node_modules_bin_dirs_async`) share no data, so `command` is taken as an
/// unawaited future and both walks are driven concurrently under
/// `tokio::try_join!` instead of back to back. The publish command itself is
/// still only spawned once BOTH succeed: `try_join!` short-circuits on the
/// first error, so a failing PATH probe keeps aborting the flow before any
/// child process starts.
async fn run_flow_with_path_dirs<F>(
    command: F,
    path: &Path,
    relative_path: &Path,
    missing_dir_message: &'static str,
) -> Result<changepacks_core::publish::PublishOutput>
where
    F: Future<Output = Result<Cow<'static, str>>>,
{
    let (command, path_dirs) =
        tokio::try_join!(command, publish_path_dirs_for_path(path, relative_path))?;
    changepacks_core::publish::run_publish_flow(&command, path, &path_dirs, missing_dir_message)
        .await
}

pub(crate) async fn run_publish_for_path(
    path: &Path,
    relative_path: &Path,
    config: &Config,
    missing_dir_message: &'static str,
) -> Result<changepacks_core::publish::PublishOutput> {
    run_flow_with_path_dirs(
        publish_command_for_path(path, relative_path, config),
        path,
        relative_path,
        missing_dir_message,
    )
    .await
}

/// Run the dry-run publish command for a Node package.
///
/// Node package managers (npm, yarn, pnpm) always support `--dry-run`, so this
/// always returns `Ok(Some(output))` on success (never `Ok(None)`).
pub(crate) async fn run_dry_run_publish_for_path(
    path: &Path,
    relative_path: &Path,
    config: &Config,
    missing_dir_message: &'static str,
) -> Result<Option<changepacks_core::publish::PublishOutput>> {
    run_flow_with_path_dirs(
        dry_run_publish_command_for_path(path, relative_path, config),
        path,
        relative_path,
        missing_dir_message,
    )
    .await
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::denied_metadata;
    use changepacks_utils::test_support;
    use rstest::rstest;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_package_manager_from_lockfile_probes_uses_priority() {
        assert_eq!(
            package_manager_from_lockfile_probes(true, false, true, true),
            PackageManager::Bun
        );
        assert_eq!(
            package_manager_from_lockfile_probes(false, false, true, true),
            PackageManager::Pnpm
        );
        assert_eq!(
            package_manager_from_lockfile_probes(false, false, false, true),
            PackageManager::Yarn
        );
        assert_eq!(
            package_manager_from_lockfile_probes(false, false, false, false),
            PackageManager::Npm
        );
    }

    #[rstest]
    #[case(PackageManager::Npm, "npm publish")]
    #[case(PackageManager::Yarn, "yarn npm publish")]
    #[case(PackageManager::Pnpm, "pnpm publish")]
    #[case(PackageManager::Bun, "bun publish")]
    fn test_publish_commands(#[case] pm: PackageManager, #[case] expected: &str) {
        assert_eq!(pm.publish_command(), expected);
    }

    // All four supported package managers natively support `--dry-run`.
    // Source: official CLI docs for npm, pnpm, yarn berry (`yarn npm
    // publish -n/--dry-run`) and bun publish.
    #[rstest]
    #[case(PackageManager::Npm, "npm publish --dry-run")]
    #[case(PackageManager::Yarn, "yarn npm publish --dry-run")]
    #[case(PackageManager::Pnpm, "pnpm publish --dry-run")]
    #[case(PackageManager::Bun, "bun publish --dry-run")]
    fn test_dry_run_publish_commands(#[case] pm: PackageManager, #[case] expected: &str) {
        assert_eq!(pm.dry_run_publish_command(), expected);
    }

    #[tokio::test]
    async fn test_node_modules_bin_dirs_collects_ancestors_nearest_first() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let root_bin = root.join("node_modules").join(".bin");
        fs::create_dir_all(&root_bin).unwrap();
        let pkg_dir = root.join("packages").join("app");
        let pkg_bin = pkg_dir.join("node_modules").join(".bin");
        fs::create_dir_all(&pkg_bin).unwrap();

        // depth 3 simulates the relative path `packages/app/package.json`
        // (3 components), covering `packages/app` .. `root` inclusive.
        let dirs = node_modules_bin_dirs_async(&pkg_dir, 3).await.unwrap();
        // Nearest (package-level) bin dir comes first, ancestor (root) after.
        assert_eq!(dirs.first(), Some(&pkg_bin));
        assert!(dirs.contains(&root_bin));
    }

    /// Decoy: a `node_modules/.bin` ABOVE the repo root must never reach the
    /// publish child process's `PATH`. Mirrors the package-manager detector's
    /// repository-boundary contract.
    ///
    /// Fixture: `<tmp>/outer/node_modules/.bin` (decoy, ABOVE the repo root) +
    /// repo root `<tmp>/outer/repo`, package dir `<tmp>/outer/repo/pkg` (with
    /// its own `node_modules/.bin`). `relative_path` is repo-root-relative with
    /// 2 components (`pkg/package.json`) → depth 2: the walk scans
    /// `<tmp>/outer/repo/pkg` and `<tmp>/outer/repo` only — never `<tmp>/outer`.
    #[tokio::test]
    async fn test_node_modules_bin_dirs_ignores_bin_above_repo_root() {
        let temp_dir = TempDir::new().unwrap();
        let outer = temp_dir.path().join("outer");
        // Decoy bin ABOVE the repo root — must be ignored.
        let outer_bin = outer.join("node_modules").join(".bin");
        fs::create_dir_all(&outer_bin).unwrap();

        let repo_root = outer.join("repo");
        let pkg_dir = repo_root.join("pkg");
        let pkg_bin = pkg_dir.join("node_modules").join(".bin");
        fs::create_dir_all(&pkg_bin).unwrap();

        // depth 2 == `pkg/package.json`.components().count(): scans `pkg` and
        // the repo root, never the parent that holds the decoy bin.
        let dirs = node_modules_bin_dirs_async(&pkg_dir, 2).await.unwrap();
        assert!(
            !dirs.contains(&outer_bin),
            "expected a node_modules/.bin above the repo root to be ignored"
        );
        // The package's own bin is still collected, nearest-first.
        assert_eq!(dirs.first(), Some(&pkg_bin));
    }

    #[tokio::test]
    async fn test_node_modules_bin_dirs_empty_when_absent() {
        let temp_dir = TempDir::new().unwrap();
        // depth 1 inspects only the package dir itself — no bin here, and the
        // bound keeps a stray ancestor `node_modules/.bin` from leaking in.
        assert!(
            node_modules_bin_dirs_async(temp_dir.path(), 1)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_node_modules_bin_dirs_skips_non_directory_candidate() {
        let temp_dir = TempDir::new().unwrap();
        let bin = temp_dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "not a directory").unwrap();

        assert!(
            node_modules_bin_dirs_async(temp_dir.path(), 1)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn test_node_modules_bin_dirs_propagates_probe_error_with_candidate_path() {
        let start = PathBuf::from("repo/packages/app");
        let expected = start.join("node_modules").join(".bin");

        let error =
            with_test_metadata_probe(denied_metadata, node_modules_bin_dirs_async(&start, 1))
                .await
                .expect_err("permission errors must propagate");

        let chain = format!("{error:#}");
        assert!(
            chain.contains(&expected.display().to_string()),
            "error chain should name the candidate path, got: {chain}"
        );
    }

    /// Probe that fails for TWO distinct ancestors with distinguishable
    /// messages: the `<...>/a` candidate (ancestor index 1) and the
    /// `<...>/repo` candidate (ancestor index 2). The start dir's own
    /// candidate (index 0) reports "not a directory" so the walk reaches the
    /// failing ancestors at all.
    ///
    /// `path` is always `<ancestor>/node_modules/.bin`, so two `parent()`
    /// hops recover the ancestor directory being probed.
    fn fails_for_two_ancestors(path: &Path) -> std::io::Result<bool> {
        match path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
        {
            Some("a") => Err(std::io::Error::other("first failing ancestor")),
            Some("repo") => Err(std::io::Error::other("later failing ancestor")),
            _ => Ok(false),
        }
    }

    /// The probes now resolve concurrently, so "which error is reported" must
    /// stay pinned to ANCESTOR INDEX order rather than to whichever probe
    /// failed first in wall-clock time. With `repo/a/b` at depth 3 the walk
    /// covers `repo/a/b` (index 0, no hit), `repo/a` (index 1, fails) and
    /// `repo` (index 2, also fails); the surfaced error must be index 1's.
    #[tokio::test]
    async fn test_node_modules_bin_dirs_reports_first_failing_ancestor_by_index() {
        let start = PathBuf::from("repo").join("a").join("b");
        let first_failing = start
            .parent()
            .unwrap()
            .join("node_modules")
            .join(".bin")
            .display()
            .to_string();
        let later_failing = PathBuf::from("repo")
            .join("node_modules")
            .join(".bin")
            .display()
            .to_string();

        let error = with_test_metadata_probe(
            fails_for_two_ancestors,
            node_modules_bin_dirs_async(&start, 3),
        )
        .await
        .expect_err("a failing ancestor probe must propagate");

        let chain = format!("{error:#}");
        assert!(
            chain.contains(&first_failing) && chain.contains("first failing ancestor"),
            "error must name the first failing ancestor by index, got: {chain}"
        );
        assert!(
            !chain.contains(&later_failing) && !chain.contains("later failing ancestor"),
            "the later failing ancestor must not win the race, got: {chain}"
        );
    }

    /// Mixed hits with a GAP: only the deepest dir and the root carry a
    /// `node_modules/.bin`, the dir between them does not. Locks that batching
    /// the probes keeps `dirs` in ancestor order (nearest first) and drops the
    /// misses rather than reordering around them.
    #[tokio::test]
    async fn test_node_modules_bin_dirs_keeps_ancestor_order_with_gaps() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let root_bin = root.join("node_modules").join(".bin");
        fs::create_dir_all(&root_bin).unwrap();

        // Middle ancestor deliberately has NO node_modules/.bin.
        let middle = root.join("packages");
        let pkg_dir = middle.join("app");
        let pkg_bin = pkg_dir.join("node_modules").join(".bin");
        fs::create_dir_all(&pkg_bin).unwrap();

        // depth 3 covers `packages/app`, `packages` and the root.
        let dirs = node_modules_bin_dirs_async(&pkg_dir, 3).await.unwrap();
        assert_eq!(dirs, vec![pkg_bin, root_bin]);
    }

    /// The lifecycle PATH walk starts at the manifest's PARENT directory. A
    /// manifest path that terminates in a filesystem root (or a Windows drive
    /// prefix) has no parent, so there is nothing to walk: the flow must
    /// contribute an empty PATH-dir list rather than erroring or falling back
    /// to walking the manifest path itself, which would probe
    /// `<root>/node_modules/.bin` outside any repository.
    #[tokio::test]
    async fn test_publish_path_dirs_for_path_without_parent_contributes_no_dirs() {
        let rootless_manifest = if cfg!(target_os = "windows") {
            Path::new(r"C:\")
        } else {
            Path::new("/")
        };
        assert!(
            rootless_manifest.parent().is_none(),
            "fixture must be a path with no parent"
        );

        let dirs = publish_path_dirs_for_path(rootless_manifest, Path::new("package.json"))
            .await
            .expect("a parentless manifest must not fail the publish flow");

        assert!(dirs.is_empty(), "expected no PATH dirs, got: {dirs:?}");
    }

    #[tokio::test]
    async fn test_injected_path_resolves_bare_binary() {
        // End-to-end reproduction of the husky failure: a bare command name is
        // only resolvable because `node_modules/.bin` was prepended to PATH.
        // Without the injection, `bun publish` reports "husky: command not
        // found" (exit 127); this asserts changepacks' injection fixes it.
        let temp_dir = TempDir::new().unwrap();
        let bin = temp_dir.path().join("node_modules").join(".bin");
        fs::create_dir_all(&bin).unwrap();

        let hook = bin.join(if cfg!(target_os = "windows") {
            "cphook.cmd"
        } else {
            "cphook"
        });
        if cfg!(target_os = "windows") {
            fs::write(&hook, "@echo hook-ran\r\n").unwrap();
        } else {
            fs::write(&hook, "#!/bin/sh\necho hook-ran\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        // depth 1 covers the package dir, where `node_modules/.bin` lives.
        let dirs = node_modules_bin_dirs_async(temp_dir.path(), 1)
            .await
            .unwrap();
        assert!(dirs.contains(&bin));

        // Bare command name; resolvable only via the injected PATH entry.
        let output = changepacks_core::publish::run_publish_command_with_path_dirs(
            "cphook",
            temp_dir.path(),
            &dirs,
        )
        .await
        .unwrap();
        assert!(output.success, "stderr: {}", output.stderr);
        assert!(output.stdout.contains("hook-ran"));
    }

    /// Regression: a failed `package.json` WRITE must name the manifest path
    /// in the error chain — locking the `.with_context(...)` added to
    /// `write_package_json_version` so a write failure reads as clearly as the
    /// read/parse contexts already in this file. Marks the file readonly (the
    /// cross-platform lever that also denies the write-open on Windows, where
    /// this suite runs) so the write is REJECTED, then asserts the formatted
    /// error chain contains the manifest path.
    #[tokio::test]
    async fn test_write_package_json_version_error_includes_path() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(&package_json, "{\n  \"version\": \"1.0.0\"\n}\n").unwrap();

        // The read succeeds (readonly still permits reads); it is the
        // write-back that must fail, so flip the readonly bit after seeding.
        test_support::set_readonly(&package_json, true);

        // A NEW version guarantees the write is actually attempted against the
        // readonly file rather than being short-circuited as an unchanged no-op.
        let result = write_package_json_version(&package_json, "2.0.0").await;

        // Restore write permission BEFORE asserting so `TempDir` cleanup
        // succeeds even if an assertion panics.
        test_support::set_readonly(&package_json, false);

        let err = result.expect_err("write to a readonly package.json must fail");
        let chain = format!("{err:#}");
        assert!(
            chain.contains(&package_json.display().to_string()),
            "error chain should name the manifest path, got: {chain}"
        );
    }

    /// Regression: a non-object root in `package.json` must fail with an error
    /// that names the manifest path, rather than panicking via `serde_json`'s
    /// `IndexMut`. A `[]` root is valid JSON but degenerate — the error must
    /// clearly indicate the problem and include the file path.
    #[tokio::test]
    async fn test_write_package_json_version_errors_on_non_object_root() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(&package_json, "[]").unwrap();

        let result = write_package_json_version(&package_json, "1.0.0").await;

        let err = result.expect_err("non-object root must fail");
        let chain = format!("{err:#}");
        assert!(
            chain.contains(&package_json.display().to_string()),
            "error chain should name the manifest path, got: {chain}"
        );
        assert!(
            chain.contains("does not have a top-level JSON object"),
            "error chain should describe the problem, got: {chain}"
        );
    }

    #[rstest]
    #[case(
        r#"{"name":"example","version":"1.0.0","dependencies":{"alpha":"^1.0.0"}}"#,
        r#"{"name":"example","version":"2.0.0","dependencies":{"alpha":"^1.0.0"}}"#
    )]
    #[case(
        "{\"name\":\"example\",\"version\":\"1.0.0\",\"dependencies\":{\"alpha\":\"^1.0.0\"}}\n",
        "{\"name\":\"example\",\"version\":\"2.0.0\",\"dependencies\":{\"alpha\":\"^1.0.0\"}}\n"
    )]
    #[case(
        "{\n  \"name\": \"example\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {\n    \"alpha\": \"^1.0.0\"\n  }\n}\n",
        "{\n  \"name\": \"example\",\n  \"version\": \"2.0.0\",\n  \"dependencies\": {\n    \"alpha\": \"^1.0.0\"\n  }\n}\n"
    )]
    #[case(
        "{\n    \"name\": \"example\",\n    \"version\": \"1.0.0\",\n    \"dependencies\": {\n        \"alpha\": \"^1.0.0\"\n    }\n}",
        "{\n    \"name\": \"example\",\n    \"version\": \"2.0.0\",\n    \"dependencies\": {\n        \"alpha\": \"^1.0.0\"\n    }\n}"
    )]
    #[case(
        "{\n\t\"name\": \"example\",\n\t\"version\": \"1.0.0\",\n\t\"dependencies\": {\n\t\t\"alpha\": \"^1.0.0\"\n\t}\n}\n",
        "{\n\t\"name\": \"example\",\n\t\"version\": \"2.0.0\",\n\t\"dependencies\": {\n\t\t\"alpha\": \"^1.0.0\"\n\t}\n}\n"
    )]
    #[tokio::test]
    async fn test_write_package_json_version_preserves_exact_format(
        #[case] input: &str,
        #[case] expected: &str,
    ) {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        fs::write(&package_json, input).unwrap();

        write_package_json_version(&package_json, "2.0.0")
            .await
            .unwrap();

        assert_eq!(fs::read(&package_json).unwrap(), expected.as_bytes());
    }

    #[tokio::test]
    async fn test_write_package_json_version_preserves_complete_trailing_whitespace() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        let suffix = " \t\r\n \n";
        fs::write(
            &package_json,
            format!("{{\n  \"version\": \"1.0.0\"\n}}{suffix}"),
        )
        .unwrap();

        write_package_json_version(&package_json, "2.0.0")
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(&package_json).unwrap(),
            format!("{{\n  \"version\": \"2.0.0\"\n}}{suffix}")
        );
    }

    #[tokio::test]
    async fn test_write_compact_package_json_preserves_body_and_complete_trailing_whitespace() {
        let temp_dir = TempDir::new().unwrap();
        let package_json = temp_dir.path().join("package.json");
        let suffix = " \t\r\n \n";
        fs::write(&package_json, format!(r#"{{"version":"1.0.0"}}{suffix}"#)).unwrap();

        write_package_json_version(&package_json, "2.0.0")
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(&package_json).unwrap(),
            format!(r#"{{"version":"2.0.0"}}{suffix}"#)
        );
    }

    // Lock-file priority and default behavior through the production async
    // filesystem probe path.
    #[rstest]
    #[case(&["bun.lockb"], PackageManager::Bun)]
    #[case(&["bun.lock"], PackageManager::Bun)]
    #[case(&["pnpm-lock.yaml"], PackageManager::Pnpm)]
    #[case(&["yarn.lock"], PackageManager::Yarn)]
    #[case(&["package-lock.json"], PackageManager::Npm)]
    #[case(&[], PackageManager::Npm)]
    #[case(&["bun.lockb", "pnpm-lock.yaml", "yarn.lock"], PackageManager::Bun)]
    #[case(&["pnpm-lock.yaml", "yarn.lock"], PackageManager::Pnpm)]
    #[tokio::test]
    async fn test_detect_package_manager_async(
        #[case] lock_files: &[&str],
        #[case] expected: PackageManager,
    ) {
        let temp_dir = TempDir::new().unwrap();
        for f in lock_files {
            fs::write(temp_dir.path().join(f), "").unwrap();
        }
        assert_eq!(
            detect_package_manager_async(temp_dir.path()).await.unwrap(),
            expected
        );
    }

    /// Regression lock: the ancestor walk stops at the first non-npm hit, so a
    /// nearer lockfile wins over a different manager's ancestor lockfile.
    #[tokio::test]
    async fn test_detect_package_manager_recursive_async_nearer_lockfile_wins_over_ancestor() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let pkg_dir = root.join("pkg");
        let sub_dir = pkg_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();

        // Ancestor lockfile (further from the manifest).
        fs::write(root.join("bun.lock"), "").unwrap();
        // Nearer lockfile (should win).
        fs::write(pkg_dir.join("pnpm-lock.yaml"), "").unwrap();
        fs::write(sub_dir.join("package.json"), "{}").unwrap();

        // Manifest `pkg/sub/package.json` is repo-root-relative with 3
        // components → depth 3: the walk scans `pkg/sub`, `pkg` (nearer
        // pnpm-lock.yaml), then the root (ancestor bun.lock).
        assert_eq!(
            detect_package_manager_recursive_async(&sub_dir.join("package.json"), 3)
                .await
                .unwrap(),
            PackageManager::Pnpm,
            "expected the nearer pnpm-lock.yaml to beat the ancestor bun.lock"
        );
    }

    #[tokio::test]
    async fn test_detect_package_manager_in_ancestors_starts_at_known_directory() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("pkg");
        fs::create_dir(&package_dir).unwrap();
        fs::write(package_dir.join("pnpm-lock.yaml"), "").unwrap();

        assert_eq!(
            detect_package_manager_in_ancestors(&package_dir, 1)
                .await
                .unwrap(),
            PackageManager::Pnpm
        );
    }

    #[tokio::test]
    async fn test_cached_package_manager_detection_matches_recursive_for_nested_manifests() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();

        let relative_manifests = [
            PathBuf::from("packages/app/package.json"),
            PathBuf::from("packages/tools/cli/package.json"),
        ];
        for relative_manifest in &relative_manifests {
            let manifest = root.join(relative_manifest);
            fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            fs::write(&manifest, "{}").unwrap();
        }

        let mut cache = std::collections::HashMap::new();
        for relative_manifest in &relative_manifests {
            let manifest = root.join(relative_manifest);
            let max_depth = relative_manifest.components().count();
            let expected = detect_package_manager_recursive_async(&manifest, max_depth)
                .await
                .unwrap();
            let actual = detect_package_manager_in_ancestors_cached(
                manifest.parent().unwrap(),
                max_depth,
                &mut cache,
            )
            .await
            .unwrap();

            assert_eq!(actual, expected);
        }
    }

    /// Regression lock: the cached walk must memoize NEGATIVE probes, not only
    /// decisive ones. A lockfile created in a directory that was already probed
    /// and cached as undecided must not be observed by a later lookup, proving
    /// the second walk issued no filesystem probe for that directory.
    #[tokio::test]
    async fn test_cached_package_manager_detection_memoizes_negative_probes() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        let nested = root.join("packages").join("app");
        fs::create_dir_all(&nested).unwrap();

        let mut cache = std::collections::HashMap::new();
        assert_eq!(
            detect_package_manager_in_ancestors_cached(&nested, 3, &mut cache)
                .await
                .unwrap(),
            PackageManager::Pnpm
        );

        // `nested` was cached as undecided; a new lockfile there must be invisible.
        fs::write(nested.join("bun.lock"), "").unwrap();
        assert_eq!(
            detect_package_manager_in_ancestors_cached(&nested, 3, &mut cache)
                .await
                .unwrap(),
            PackageManager::Pnpm
        );

        // The uncached walk has no memo, so it does see the new lockfile.
        assert_eq!(
            detect_package_manager_in_ancestors(&nested, 3)
                .await
                .unwrap(),
            PackageManager::Bun
        );
    }

    /// Regression lock: a decoy lockfile ABOVE the repo root must not flip the
    /// detector's result now that its walk is bounded by `max_depth`.
    #[tokio::test]
    async fn test_detect_package_manager_recursive_async_ignores_lockfile_above_repo_root() {
        let temp_dir = TempDir::new().unwrap();
        // Decoy lockfile ABOVE the repo root — must be ignored.
        fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();

        let repo_root = temp_dir.path().join("repo");
        let sub_dir = repo_root.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("package.json"), "{}").unwrap();

        // `sub/package.json` → 2 components → depth 2: the walk scans
        // `<tmp>/repo/sub` and `<tmp>/repo` only — never `<tmp>`.
        assert_eq!(
            detect_package_manager_recursive_async(&sub_dir.join("package.json"), 2)
                .await
                .unwrap(),
            PackageManager::Npm,
            "expected a decoy pnpm-lock.yaml above the repo root to be ignored"
        );
    }

    // ── publish_command_for_path / dry_run_publish_command_for_path precedence ──
    //
    // The resolution ladder (highest → lowest priority):
    //   1. per-path entry in config.publish / config.publish_dry_run
    //   2. per-language "node" entry in the same map
    //   3. detected package manager (lockfile walk) → default command string
    //
    // Tests (a)–(d) below pin each rung of that ladder for both the publish
    // and dry-run variants, mirroring the tempdir/lockfile fixture style used
    // by the existing tests above.

    /// (a) Per-path entry in `config.publish` wins over everything else,
    /// including a `pnpm-lock.yaml` that would otherwise select pnpm.
    /// The dry-run variant is covered by the separate `publish_dry_run` map.
    #[tokio::test]
    async fn test_publish_command_per_path_wins() {
        let temp_dir = TempDir::new().unwrap();
        // A pnpm lockfile is present — without the per-path override it would
        // resolve to "pnpm publish".
        fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        // relative_path key must match what lookup_by_path_or_language uses:
        // relative_path.to_string_lossy().
        let relative_path = PathBuf::from("package.json");
        let mut config = Config::default();
        config
            .publish
            .insert("package.json".to_string(), "custom-publish".to_string());

        let cmd = publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "custom-publish");
    }

    /// (a-dry) Per-path entry in `config.publish_dry_run` wins over the
    /// lockfile-detected default dry-run command.
    #[tokio::test]
    async fn test_dry_run_publish_command_per_path_wins() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let mut config = Config::default();
        config
            .publish_dry_run
            .insert("package.json".to_string(), "custom-dry-run".to_string());

        let cmd = dry_run_publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "custom-dry-run");
    }

    /// (b) Per-language "node" entry in `config.publish` wins when no per-path
    /// entry exists, even when a lockfile would otherwise select a different
    /// package manager.
    #[tokio::test]
    async fn test_publish_command_per_language_wins_over_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        // bun.lock would normally resolve to "bun publish".
        fs::write(temp_dir.path().join("bun.lock"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let mut config = Config::default();
        config
            .publish
            .insert("node".to_string(), "node-lang-publish".to_string());

        let cmd = publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "node-lang-publish");
    }

    /// (b-dry) Per-language "node" entry in `config.publish_dry_run` wins
    /// when no per-path entry exists.
    #[tokio::test]
    async fn test_dry_run_publish_command_per_language_wins_over_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("bun.lock"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let mut config = Config::default();
        config
            .publish_dry_run
            .insert("node".to_string(), "node-lang-dry-run".to_string());

        let cmd = dry_run_publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "node-lang-dry-run");
    }

    /// (b-precedence) Per-path entry beats the per-language "node" entry when
    /// both are present in the same config map.
    #[tokio::test]
    async fn test_publish_command_per_path_beats_per_language() {
        let temp_dir = TempDir::new().unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let mut config = Config::default();
        config
            .publish
            .insert("node".to_string(), "node-lang-publish".to_string());
        config
            .publish
            .insert("package.json".to_string(), "path-publish".to_string());

        let cmd = publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "path-publish");
    }

    /// (c) Empty config + `pnpm-lock.yaml` in the tempdir → `"pnpm publish"`.
    #[tokio::test]
    async fn test_publish_command_detects_pnpm_from_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        // relative_path with 1 component → depth 1: only the manifest's own
        // directory is scanned, which is where pnpm-lock.yaml lives.
        let relative_path = PathBuf::from("package.json");
        let config = Config::default();

        let cmd = publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "pnpm publish");
    }

    /// (c-dry) Empty config + `pnpm-lock.yaml` → `"pnpm publish --dry-run"`.
    #[tokio::test]
    async fn test_dry_run_publish_command_detects_pnpm_from_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(temp_dir.path().join("pnpm-lock.yaml"), "").unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let config = Config::default();

        let cmd = dry_run_publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "pnpm publish --dry-run");
    }

    /// (d) Empty config + no lockfile in tempdir → `"npm publish"` (default).
    #[tokio::test]
    async fn test_publish_command_defaults_to_npm_when_no_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let config = Config::default();

        let cmd = publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "npm publish");
    }

    /// (d-dry) Empty config + no lockfile → `"npm publish --dry-run"`.
    #[tokio::test]
    async fn test_dry_run_publish_command_defaults_to_npm_when_no_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        let manifest = temp_dir.path().join("package.json");
        fs::write(&manifest, "{}").unwrap();

        let relative_path = PathBuf::from("package.json");
        let config = Config::default();

        let cmd = dry_run_publish_command_for_path(&manifest, &relative_path, &config)
            .await
            .unwrap();
        assert_eq!(cmd, "npm publish --dry-run");
    }
}
