// Portions of this file were adapted from Jujutsu's jj-cli and jj-lib v0.47.1
// and modified for jj-archive. Jujutsu distributed the upstream code under
// the Apache License, Version 2.0. See LICENSE.txt at the root of this
// repository for the full license text.
//
// Upstream: https://github.com/jj-vcs/jj/tree/v0.47.1
// Inline comments identify the upstream routines.
//
// Copyright 2022 The Jujutsu Authors (jj-cli, src/cli_util.rs)
// Copyright 2022-2024 The Jujutsu Authors (jj-cli, src/command_error.rs)
// Copyright 2021 The Jujutsu Authors (jj-lib, src/op_heads_store.rs)
// Copyright 2020 The Jujutsu Authors (jj-lib, src/git.rs)
//
// SPDX-License-Identifier: Apache-2.0

use std::env;

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use futures::{AsyncRead, AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use jj_cli::cli_util::{print_snapshot_stats, short_operation_hash};
use jj_cli::command_error::{CommandError, print_parse_diagnostics};
use jj_cli::config::{self, ConfigEnv};
use jj_cli::revset_util::RevsetExpressionEvaluator;
use jj_cli::ui::Ui;
use jj_core::backend::{CommitId, TreeValue};
use jj_core::commit::Commit;
use jj_core::dag_walk_async;
use jj_core::matchers::{Matcher, NothingMatcher};
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::OpStoreError;
use jj_core::operation::Operation;
use jj_core::repo_path::RepoPath;
use jj_core::store::Store;
use jj_core::symbol_util::format_string;
use jj_frontend::revset_util::try_resolve_trunk_alias;
use jj_frontend::workspace_env::{WorkspaceEnvironment, WorkspaceEnvironmentDiagnostics};
use jj_lib::config::{ConfigLayer, ConfigNamePathBuf, ConfigSource};
use jj_lib::default_backend_factories::{
    default_backend_factories, default_working_copy_factories,
};
use jj_lib::fileset::{self, FilesetDiagnostics, FilesetExpression};
use jj_lib::gitignore::GitIgnoreFile;

use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::revset::{self, RevsetDiagnostics, RevsetExtensions, UserRevsetExpression};
use jj_lib::settings::{HumanByteSize, UserSettings};
use jj_lib::working_copy::{SnapshotOptions, WorkingCopyFreshness};
use jj_lib::workspace::{DefaultWorkspaceLoaderFactory, Workspace, WorkspaceLoaderFactory as _};

use crate::archive::{Entry, EntryKind, validate_archive_path, validate_member_path};

pub(crate) enum Prefix {
    Disabled,
    Fixed(String),
    FromCommit,
}

pub(crate) struct Export {
    pub(crate) ui: Ui,
    pub(crate) prefix: String,
    commit: Commit,
    pub(crate) entries: Vec<Entry>,
}

impl Export {
    pub(crate) fn timestamp(&self) -> SystemTime {
        let millis = self.commit.committer().timestamp.timestamp.0;
        let duration = Duration::from_millis(millis.unsigned_abs());
        if millis < 0 {
            UNIX_EPOCH - duration
        } else {
            UNIX_EPOCH + duration
        }
    }

    pub(crate) fn open_file(&self, entry: &Entry) -> Result<Box<dyn Read>> {
        let EntryKind::File { id, .. } = &entry.kind else {
            bail!("member {:?} is not a regular file", entry.path);
        };
        let path = RepoPath::from_internal_string(&entry.path)?;
        let reader = pollster::block_on(self.commit.store().read_file(path, id))
            .with_context(|| format!("could not read repository file {:?}", entry.path))?;
        Ok(Box::new(FileReader(reader)))
    }
}

struct FileReader(Pin<Box<dyn AsyncRead + Send>>);

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        pollster::block_on(self.0.read(buf))
    }
}

pub(crate) async fn plan_export(
    cwd: &Path,
    repository: Option<&Path>,
    revision: &str,
    ignore_working_copy: bool,
    filesets: &[&str],
    prefix: Prefix,
) -> Result<Export> {
    // Adapted from jj-cli's workspace discovery (find_workspace_dir and CliRunner::run_internal).
    let workspace_root = if let Some(path) = repository {
        dunce::canonicalize(path)
            .with_context(|| format!("could not access workspace {}", path.display()))?
    } else {
        cwd.ancestors()
            .find(|path| path.join(".jj").is_dir())
            .with_context(|| format!("no Jujutsu workspace found from {}", cwd.display()))?
            .to_owned()
    };
    let loader = DefaultWorkspaceLoaderFactory
        .create(&workspace_root)
        .with_context(|| {
            format!(
                "could not open Jujutsu workspace {}",
                workspace_root.display()
            )
        })?;

    // Adapted from jj-cli's configuration loading in CliRunner::run_internal and workspace setup.
    let mut config_env = ConfigEnv::from_environment();
    config_env.set_command_name("archive".to_owned());
    config_env.reset_repo_path(loader.repo_path());
    config_env.reset_workspace_path(loader.workspace_root());
    let mut raw_config = config::config_from_environment(config::default_config_layers());
    let mut ui = Ui::with_config(raw_config.as_ref()).map_err(cli_error)?;
    config_env.reload_system_config(&mut raw_config)?;
    config_env.reload_user_config(&mut raw_config)?;
    config_env
        .reload_repo_config(&ui, &mut raw_config)
        .map_err(cli_error)?;
    config_env
        .reload_workspace_config(&ui, &mut raw_config)
        .map_err(cli_error)?;
    let mut config = config_env.resolve_config(&raw_config)?;
    let migrations = jj_lib::config::migrate(&mut config, &config::default_config_migrations())?;
    if !ignore_working_copy && config.get::<String>("fsmonitor.backend")? == "watchman" {
        // This build has no Watchman integration. Use jj's normal full scan instead.
        let mut fallback = ConfigLayer::empty(ConfigSource::CommandArg);
        fallback.set_value("fsmonitor.backend", "none")?;
        config.add_layer(fallback);
    }
    ui.reset(&config).map_err(cli_error)?;
    for (source, description) in migrations {
        writeln!(
            ui.warning_default(),
            "Deprecated {source} config: {description}"
        )?;
    }
    let fileset_aliases = config::load_aliases_map(
        &ui,
        &config,
        &ConfigNamePathBuf::from_iter(["fileset-aliases"]),
    )
    .map_err(cli_error)?;
    let revset_aliases = config::load_aliases_map(
        &ui,
        &config,
        &ConfigNamePathBuf::from_iter(["revset-aliases"]),
    )
    .map_err(cli_error)?;
    let settings =
        UserSettings::from_config_and_home_dir(config, config_env.home_dir().map(Path::to_owned))?;
    let mut workspace = loader.load(
        &settings,
        &default_backend_factories(),
        &default_working_copy_factories(),
    )?;
    let mut diagnostics = WorkspaceEnvironmentDiagnostics::default();
    let extensions = Arc::new(RevsetExtensions::default());
    let mut workspace_env = WorkspaceEnvironment::new(
        &mut diagnostics,
        &workspace,
        cwd,
        extensions.clone(),
        fileset_aliases,
        revset_aliases,
    )?;

    let repo = load_current_repo(workspace.repo_loader()).await?;
    prepare_trunk_alias(&ui, &mut workspace_env, &repo, &mut diagnostics)?;
    print_parse_diagnostics(
        &ui,
        "In `revset-aliases.immutable_heads()`",
        &diagnostics.immutable_heads,
    )?;
    print_parse_diagnostics(
        &ui,
        "In `revsets.short-prefixes`",
        &diagnostics.short_prefixes,
    )?;
    let expression = parse_revision(&ui, &workspace_env, revision)?;
    let matcher = parse_filesets(&ui, &workspace_env, filesets)?;

    let commit = resolve_commit(&workspace_env, extensions, &repo, revision, expression).await?;
    let prefix = match prefix {
        Prefix::Disabled => String::new(),
        Prefix::Fixed(prefix) => prefix,
        Prefix::FromCommit => {
            let basename = workspace_root
                .file_name()
                .and_then(|name| name.to_str())
                .context("could not determine a UTF-8 workspace basename; specify --prefix")?;
            let id = commit.id().hex();
            let prefix = format!("{basename}-{}", &id[..id.len().min(12)]);
            validate_archive_path(&prefix)
                .context("invalid default archive prefix; specify --prefix")?;
            prefix
        }
    };
    if !ignore_working_copy {
        if workspace_env.working_copy_shared_with_git() {
            check_git_head(&workspace, &repo)?;
        }
        // at_operation() can resolve commits outside the current index. Those commits
        // cannot be the current working copy or descendants that its snapshot would rebase.
        if let Some(wc_commit_id) = repo.view().get_wc_commit_id(workspace.workspace_name())
            && repo.index().has_id(commit.id()).await?
            && repo.index().is_ancestor(wc_commit_id, commit.id()).await?
        {
            let wc_commit = repo.store().get_commit_async(wc_commit_id).await?;
            check_working_copy(
                &ui,
                &mut workspace,
                &workspace_env,
                &repo,
                &wc_commit,
                config_env.home_dir(),
            )
            .await?;
        }
    }
    let entries = plan_entries(&commit, matcher.as_ref()).await?;
    Ok(Export {
        ui,
        prefix,
        commit,
        entries,
    })
}

fn cli_error(error: CommandError) -> anyhow::Error {
    anyhow::Error::from_boxed(Box::new(error.error))
}

async fn load_current_repo(loader: &RepoLoader) -> Result<Arc<ReadonlyRepo>> {
    const RETRY_IF_CONCURRENT: &str =
        "if another jj command is running, wait for it to finish and retry";
    let mut operations =
        jj_lib::op_walk::get_current_head_ops(loader.op_store(), loader.op_heads_store().as_ref())
            .await
            .with_context(|| {
                format!("could not load Jujutsu operation heads; {RETRY_IF_CONCURRENT}")
            })?;
    if operations.len() > 1 {
        // Adapted from jj-lib's resolve_op_heads (src/op_heads_store.rs).
        // Filter out redundant ancestor heads without modifying the op-head store.
        operations = dag_walk_async::heads(
            operations,
            |op: &Operation| op.id().clone(),
            async |op: &Operation| op.parents().await,
        )
        .await?
        .into_iter()
        .collect();
    }
    match operations.as_slice() {
        [op] => Ok(loader.load_at(op).await?),
        [] => bail!("no Jujutsu operation head was visible; {RETRY_IF_CONCURRENT}"),
        _ => bail!("divergent operation heads; resolve them with jj before retrying"),
    }
}

// Adapted from jj-cli's fallback for unresolved trunk() in load_from_workspace.
fn prepare_trunk_alias(
    ui: &Ui,
    env: &mut WorkspaceEnvironment,
    repo: &ReadonlyRepo,
    diagnostics: &mut WorkspaceEnvironmentDiagnostics,
) -> Result<()> {
    if let Err(err) = try_resolve_trunk_alias(repo, &env.revset_parse_context()) {
        let fallback = "root()";
        // Copied from jj-cli's load_from_workspace diagnostics.
        writeln!(
            ui.warning_default(),
            "Failed to resolve `revset-aliases.trunk()`: {err}"
        )?;
        writeln!(
            ui.warning_no_heading(),
            "The `trunk()` alias is temporarily set to `{fallback}`."
        )?;
        writeln!(
            ui.hint_default(),
            "Use `jj config edit --repo` to adjust the `trunk()` alias."
        )?;
        env.revset_aliases_map_mut()
            .insert("trunk()", fallback.to_owned(), None)?;
        // Both expressions are reparsed; report the warnings from the final parse only.
        *diagnostics = WorkspaceEnvironmentDiagnostics::default();
        env.reload_revset_expressions(diagnostics)?;
    }
    Ok(())
}

// Adapted from jj-lib's import_head (src/git.rs); compare without importing.
fn check_git_head(workspace: &Workspace, repo: &ReadonlyRepo) -> Result<()> {
    let git_backend = jj_lib::git::get_git_backend(repo.store())?;
    let git_repo = git_backend
        .open_git_repo_at_workdir(workspace.workspace_root())
        .context("could not open the selected workspace's Git repository")?;
    let git_head = git_repo
        .head()
        .and_then(|head| head.try_into_peeled_id())
        .context(
            "could not read the selected workspace's Git HEAD; try running `jj status` in that workspace and retrying, or use `--ignore-working-copy` to export the recorded revision",
        )?
        .map(|id| CommitId::from_bytes(id.as_bytes()));
    ensure!(
        repo.view()
            .git_head(workspace.workspace_name())
            .as_resolved()
            == Some(&git_head),
        "Git HEAD differs from the one recorded by jj; run `jj status` in the selected workspace and retry, or use `--ignore-working-copy` to export the recorded revision",
    );
    Ok(())
}

// Adapted from jj-cli's snapshot_working_copy and handle_stale_working_copy.
// Recovery hints adapted from jj-cli's src/command_error.rs.
async fn check_working_copy(
    ui: &Ui,
    workspace: &mut Workspace,
    env: &WorkspaceEnvironment,
    repo: &ReadonlyRepo,
    wc_commit: &Commit,
    home: Option<&Path>,
) -> Result<()> {
    let mut locked = workspace
        .start_working_copy_mutation()
        .await
        .context("could not lock the working copy")?;
    let wc = locked.locked_wc();
    match WorkingCopyFreshness::check_stale(wc, wc_commit, repo)
        .await
        .map_err(|err| {
            let message = match &err {
                OpStoreError::ObjectNotFound { .. } => {
                    "could not read the working copy's operation; run `jj workspace update-stale` in the selected workspace and retry"
                }
                _ => "could not determine whether the working copy is stale",
            };
            anyhow::Error::new(err).context(message)
        })?
    {
        WorkingCopyFreshness::Fresh => {}
        WorkingCopyFreshness::Updated(_) => bail!(
            "the working copy was updated concurrently; wait for the other jj command to finish and retry",
        ),
        WorkingCopyFreshness::WorkingCopyStale => bail!(
            "the working copy is stale; run `jj workspace update-stale` in the selected workspace and retry, or use `--ignore-working-copy` to export the recorded revision",
        ),
        WorkingCopyFreshness::SiblingOperation => bail!(
            "the working copy is based on a different operation; retry once other jj commands have finished. If the problem persists, run `jj op integrate {}` in the selected workspace and retry",
            short_operation_hash(wc.old_operation_id()),
        ),
    }

    let options = snapshot_options(ui, env, repo.store(), home)?;
    let (tree, stats) = wc
        .snapshot(&options.options())
        .await
        .context("could not scan the working copy")?;
    // Dropping the lock without finishing leaves the working-copy metadata unchanged.
    drop(locked);
    print_snapshot_stats(ui, &stats, env.path_converter())?;
    ensure!(
        tree.tree_ids_and_labels() == wc_commit.tree().tree_ids_and_labels(),
        "the working copy has unrecorded changes; run `jj status` in the selected workspace and retry (use `-r @` for the working copy or a bookmark for a descendant instead of a fixed commit ID), or use `--ignore-working-copy` to export the last recorded version",
    );
    Ok(())
}

// Adapted from jj-cli's auto_tracking_matcher, max_new_file_size, and
// snapshot_options_with_start_tracking_matcher.
struct SnapshotConfig {
    start_tracking: Box<dyn Matcher>,
    ignores: Arc<GitIgnoreFile>,
    max_new_file_size: u64,
}

impl SnapshotConfig {
    fn options(&self) -> SnapshotOptions<'_> {
        SnapshotOptions {
            base_ignores: self.ignores.clone(),
            progress: None,
            start_tracking_matcher: self.start_tracking.as_ref(),
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: self.max_new_file_size,
        }
    }
}

fn snapshot_options(
    ui: &Ui,
    env: &WorkspaceEnvironment,
    store: &Store,
    home: Option<&Path>,
) -> Result<SnapshotConfig> {
    let mut diagnostics = FilesetDiagnostics::new();
    let pattern = env.settings().get_string("snapshot.auto-track")?;
    let expression = fileset::parse(
        &mut diagnostics,
        &pattern,
        &env.fileset_parse_context_for_config(),
    )
    .context("invalid snapshot.auto-track fileset")?;
    print_parse_diagnostics(ui, "In snapshot.auto-track", &diagnostics)?;
    let HumanByteSize(limit) = env
        .settings()
        .get_value_with("snapshot.max-new-file-size", HumanByteSize::try_from)?;
    Ok(SnapshotConfig {
        start_tracking: expression.to_matcher(),
        ignores: base_ignores(store, env.workspace_root(), home)?,
        max_new_file_size: if limit == 0 { u64::MAX } else { limit },
    })
}

// Adapted from jj-cli's WorkspaceCommandEnvironment::base_ignores.
fn base_ignores(store: &Store, root: &Path, home: Option<&Path>) -> Result<Arc<GitIgnoreFile>> {
    let excludes_path = |config: &gix::config::File| {
        if let Some(value) = config.string("core.excludesFile") {
            let value = str::from_utf8(&value).ok()?;
            Some(root.join(jj_lib::file_util::expand_home_path(value, home)))
        } else {
            env::var_os("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|path| path.join(".config")))
                .map(|path| path.join("git/ignore"))
        }
    };
    let mut ignores = GitIgnoreFile::empty();
    if let Ok(backend) = jj_lib::git::get_git_backend(store) {
        let git_repo = backend.git_repo();
        if let Some(path) = excludes_path(&git_repo.config_snapshot()) {
            ignores = ignores.chain_with_file(RepoPath::root(), path)?;
        }
        ignores = ignores.chain_with_file(
            RepoPath::root(),
            backend.git_repo_path().join("info/exclude"),
        )?;
    } else if let Ok(config) = gix::config::File::from_globals()
        && let Some(path) = excludes_path(&config)
    {
        ignores = ignores.chain_with_file(RepoPath::root(), path)?;
    }
    Ok(ignores)
}

// Adapted from jj-cli's parse_revset.
fn parse_revision(
    ui: &Ui,
    env: &WorkspaceEnvironment,
    revision: &str,
) -> Result<Arc<UserRevsetExpression>> {
    let mut diagnostics = RevsetDiagnostics::new();
    let expression = revset::parse(&mut diagnostics, revision, &env.revset_parse_context())
        .with_context(|| format!("invalid revision {revision:?}"))?;
    print_parse_diagnostics(ui, "In revset expression", &diagnostics)?;
    Ok(expression)
}

// Adapted from jj-cli's resolve_single_rev and attach_revset_evaluator.
async fn resolve_commit(
    env: &WorkspaceEnvironment,
    extensions: Arc<RevsetExtensions>,
    repo: &ReadonlyRepo,
    revision: &str,
    expression: Arc<UserRevsetExpression>,
) -> Result<Commit> {
    let id_prefixes = env.new_id_prefix_context();
    let evaluation = RevsetExpressionEvaluator::new(repo, extensions, &id_prefixes, expression);
    let mut commits = evaluation
        .evaluate_to_commits()
        .with_context(|| format!("could not resolve revision {revision:?}"))?;
    let commit = commits
        .try_next()
        .await?
        .with_context(|| format!("revision {revision:?} resolved to no commits"))?;
    ensure!(
        commits.try_next().await?.is_none(),
        "revision {revision:?} resolved to more than one commit; select a single revision with -r"
    );
    Ok(commit)
}

// Adapted from jj-cli's parse_file_patterns and parse_union_filesets.
fn parse_filesets(
    ui: &Ui,
    env: &WorkspaceEnvironment,
    inputs: &[&str],
) -> Result<Box<dyn Matcher>> {
    if inputs.is_empty() {
        return Ok(FilesetExpression::all().to_matcher());
    }
    let mut diagnostics = FilesetDiagnostics::new();
    let context = env.fileset_parse_context();
    let expressions = inputs
        .iter()
        .map(|input| {
            fileset::parse_maybe_bare(&mut diagnostics, input, &context)
                .with_context(|| format!("invalid fileset {input:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    print_parse_diagnostics(ui, "In fileset expression", &diagnostics)?;
    Ok(FilesetExpression::union_all(expressions).to_matcher())
}

fn validate_selected_path(path: &str) -> Result<()> {
    validate_member_path(path)?;
    let mut end = 0;
    for component in path.split('/') {
        end += component.len();
        if component.eq_ignore_ascii_case(".git") || component.eq_ignore_ascii_case(".jj") {
            // Escape for the fileset string literal, then for the shell's single quotes.
            let subtree = format_string(&path[..end]).replace('\'', "'\\''");
            bail!(
                "cannot export {path:?}: reserved repository metadata component {component:?}; \
                 exclude the reserved subtree with this fileset: 'all() ~ root:{subtree}'"
            );
        }
        end += 1;
    }
    Ok(())
}

async fn plan_entries(commit: &Commit, matcher: &dyn Matcher) -> Result<Vec<Entry>> {
    let tree = commit.tree();
    let mut selected = tree.entries_matching(matcher);
    let mut entries = Vec::new();
    while let Some((path, value)) = selected.next().await {
        let name = path.as_internal_file_string();
        validate_selected_path(name)?;
        let value = value.with_context(|| format!("could not read tree member {name:?}"))?;
        let value = value
            .as_resolved()
            .with_context(|| format!("unresolved conflict at {name:?}"))?;
        let kind = match value {
            Some(TreeValue::File { id, executable, .. }) => EntryKind::File {
                id: id.clone(),
                executable: *executable,
            },
            Some(TreeValue::Symlink(id)) => {
                let target = commit
                    .store()
                    .read_symlink(&path, id)
                    .await
                    .with_context(|| format!("could not read symbolic link {name:?}"))?;
                EntryKind::Symlink(target)
            }
            Some(TreeValue::GitSubmodule(_)) => bail!("cannot export Git submodule at {name:?}"),
            Some(TreeValue::Tree(_)) => bail!("unexpected directory entry at {name:?}"),
            None => continue,
        };
        entries.push(Entry {
            path: name.to_owned(),
            kind,
        });
    }
    ensure!(!entries.is_empty(), "no files match the archive selection");
    entries.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::fileset::{FilesetAliasesMap, FilesetParseContext};
    use jj_lib::ui_path::RepoPathUiConverter;

    #[test]
    fn rejects_repository_metadata_components_with_a_fileset_hint() {
        let context = FilesetParseContext {
            aliases_map: &FilesetAliasesMap::new(),
            path_converter: &RepoPathUiConverter::Fs {
                cwd: PathBuf::from("/repo"),
                base: PathBuf::from("/repo"),
            },
        };
        for (path, subtree) in [
            (".git", ".git"),
            (".jj", ".jj"),
            (".Git/metadata", ".Git"),
            ("nested/.jJ/.git/metadata", "nested/.jJ"),
            ("nested/.GIT", "nested/.GIT"),
            (
                r#"quoted\"\\'parent/.JJ/metadata"#,
                r#"quoted\"\\'parent/.JJ"#,
            ),
        ] {
            let error = validate_selected_path(path).unwrap_err().to_string();
            assert!(error.contains(&format!("{path:?}")), "{error}");
            assert!(
                error.contains("reserved repository metadata component"),
                "{error}"
            );
            let (_, arg) = error.split_once("with this fileset: ").unwrap();
            let expression = arg
                .strip_prefix('\'')
                .unwrap()
                .strip_suffix('\'')
                .unwrap()
                .replace("'\\''", "'");
            let matcher = fileset::parse(&mut FilesetDiagnostics::new(), &expression, &context)
                .unwrap()
                .to_matcher();
            let matches =
                |path: &str| matcher.matches(RepoPath::from_internal_string(path).unwrap());
            assert!(!matches(path), "{error}");
            assert!(!matches(&format!("{subtree}/another")), "{error}");
            assert!(matches(&format!("{subtree}-notes/another")), "{error}");
        }
        for path in [".gitignore", "nested/.jj-notes", "git/.github/readme"] {
            assert!(validate_selected_path(path).is_ok(), "rejected {path:?}");
        }
    }
}
