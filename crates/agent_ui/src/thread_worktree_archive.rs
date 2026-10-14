use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, Result, anyhow};
use futures::{AsyncWriteExt as _, FutureExt as _, StreamExt, channel::oneshot};
use git::repository::{
    ArchiveCheckpoint, ArchiveJobStartGate, Worktree as GitWorktree, archive_git_command_timeout,
    git_command_options, parse_archive_worktrees, verify_git_ref_absent,
};
#[cfg(any(test, feature = "test-support"))]
pub use git::repository::{
    ArchiveGitBinaryGuard, ArchiveGitTimeoutGuard, set_archive_git_binary_for_test,
    set_archive_git_command_timeout_for_test as set_remote_archive_git_timeout_for_test,
};
use gpui::{App, AsyncApp, BackgroundExecutor, Entity, Task};
#[cfg(any(test, feature = "test-support"))]
use parking_lot::Mutex;
use project::{
    LocalProjectFlags, Project, WorktreeId,
    git_store::{
        Repository, RepositorySnapshot, WorktreeRemovalUncertain, WorktreeRemovalVetoed,
        worktrees_directory_for_repo,
    },
    project_settings::ProjectSettings,
};
use recent_projects::restore_project_group_connection_options;
use remote::{Interactive, RemoteClient, RemoteConnectionOptions};
use settings::Settings;
use util::{
    ResultExt,
    command::{Stdio, new_command},
    paths::PathStyle,
};
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    terminal_thread_metadata_store::terminal_remote_route_is_known,
    thread_metadata_store::{
        ArchivedGitWorktree, ArchivedWorktreeLink, ThreadId, ThreadMetadata, ThreadMetadataStore,
    },
};

/// The plan for archiving a single git worktree root.
///
/// A thread can have multiple folder paths open, so there may be multiple
/// `RootPlan`s per archival operation. Each one captures everything needed to
/// persist the worktree's git state and then remove it from disk.
///
/// All fields are gathered synchronously by [`build_root_plan`] while the
/// worktree is still loaded in open projects. This is important because
/// workspace removal tears down project and repository entities, making
/// them unavailable for the later async persist/remove steps.
#[derive(Clone)]
pub struct RootPlan {
    /// Absolute path of the git worktree on disk.
    pub root_path: PathBuf,
    /// Absolute path to the main git repository this worktree is linked to.
    /// Used both for creating a git ref to prevent GC of WIP commits during
    /// [`persist_worktree_state`], and for `git worktree remove` during
    /// [`remove_root`].
    pub main_repo_path: PathBuf,
    /// Every open `Project` that has this worktree loaded, so they can all
    /// call `remove_worktree` and release it during [`remove_root`].
    /// Multiple projects can reference the same path when the user has the
    /// worktree open in more than one workspace.
    pub affected_projects: Vec<AffectedProject>,
    /// The `Repository` entity for this linked worktree, used to run git
    /// commands (create WIP commits, stage files, reset) during
    /// [`persist_worktree_state`].
    pub worktree_repo: Entity<Repository>,
    /// The branch the worktree was on, so it can be restored later.
    /// `None` if the worktree was in detached HEAD state.
    pub branch_name: Option<String>,
    /// Remote connection options for the project that owns this worktree,
    /// used to create temporary remote projects when the main repo isn't
    /// loaded in any open workspace.
    pub remote_connection: Option<RemoteConnectionOptions>,
    /// The creation time of the worktree's git metadata directory that was
    /// recorded when Zed created the worktree. [`remove_root`] re-stats the
    /// directory and refuses to delete anything if the time has changed,
    /// which means the worktree was recreated outside Zed.
    pub recorded_created_at: SystemTime,
}

/// A `Project` that references a worktree being archived, paired with the
/// `WorktreeId` it uses for that worktree.
///
/// The same worktree path can appear in multiple open workspaces/projects
/// (e.g. when the user has two windows open that both include the same
/// linked worktree). Each one needs to call `remove_worktree` and wait for
/// the release during [`remove_root`], otherwise the project would still
/// hold a reference to the directory and `git worktree remove` would fail.
#[derive(Clone)]
pub struct AffectedProject {
    pub project: Entity<Project>,
    pub worktree_id: WorktreeId,
}

#[derive(Clone, Copy)]
pub enum RootRemovalStage {
    Detach,
    Delete,
}

pub enum PersistWorktreeStateOutcome {
    Archived {
        archived_worktree_id: i64,
        checkpoint: ArchiveCheckpoint,
        thread_ids: Vec<ThreadId>,
    },
    Kept,
}

pub fn same_archive_route(
    left: Option<&RemoteConnectionOptions>,
    right: Option<&RemoteConnectionOptions>,
) -> bool {
    terminal_remote_route_is_known(left)
        && terminal_remote_route_is_known(right)
        && archive_route_fields_match(left, right)
}

fn archive_route_matches_active(
    archived: &RemoteConnectionOptions,
    active: &RemoteConnectionOptions,
) -> bool {
    // An established SSH transport with no arguments or forwards uses the direct route.
    terminal_remote_route_is_known(Some(archived))
        && archive_route_fields_match(Some(archived), Some(active))
}

fn archive_route_fields_match(
    left: Option<&RemoteConnectionOptions>,
    right: Option<&RemoteConnectionOptions>,
) -> bool {
    if !project::same_remote_identity_and_engine(left, right) {
        return false;
    }
    match (left, right) {
        (Some(RemoteConnectionOptions::Ssh(left)), Some(RemoteConnectionOptions::Ssh(right))) => {
            !left.unresolved_custom_route
                && !right.unresolved_custom_route
                && left.args.as_deref().unwrap_or_default()
                    == right.args.as_deref().unwrap_or_default()
                && left.port_forwards.as_deref().unwrap_or_default()
                    == right.port_forwards.as_deref().unwrap_or_default()
        }
        _ => true,
    }
}

/// Transport options can identify different routes to the same physical root.
pub fn archive_root_owner_matches(
    owner: Option<&RemoteConnectionOptions>,
    root: Option<&RemoteConnectionOptions>,
) -> bool {
    project::same_remote_identity_and_engine(owner, root)
}

impl RootPlan {
    pub fn matches_target(&self, other: &Self) -> bool {
        self.root_path == other.root_path
            && self.main_repo_path == other.main_repo_path
            && self.worktree_repo == other.worktree_repo
            && self.branch_name == other.branch_name
            && self.recorded_created_at == other.recorded_created_at
            && same_archive_route(
                self.remote_connection.as_ref(),
                other.remote_connection.as_ref(),
            )
            && self.affected_projects.len() == other.affected_projects.len()
            && self.affected_projects.iter().all(|target| {
                other.affected_projects.iter().any(|candidate| {
                    target.project == candidate.project
                        && target.worktree_id == candidate.worktree_id
                })
            })
    }
}

fn archived_worktree_ref_name(id: i64) -> String {
    format!("refs/archived-worktrees/{}", id)
}

/// Resolves the Zed-managed worktrees base directory for a given repo.
///
/// This intentionally reads the *global* `git.worktree_directory` setting
/// rather than any project-local override, because Zed always uses the
/// global value when creating worktrees and the archive check must match.
fn worktrees_base_for_repo(
    main_repo_path: &Path,
    path_style: PathStyle,
    cx: &App,
) -> Option<PathBuf> {
    let setting = &ProjectSettings::get_global(cx).git.worktree_directory;
    worktrees_directory_for_repo(main_repo_path, setting, path_style).log_err()
}

/// Builds a [`RootPlan`] for archiving the git worktree at `path`.
///
/// This is a synchronous planning step that must run *before* any workspace
/// removal, because it needs live project and repository entities that are
/// torn down when a workspace is removed. It does three things:
///
/// 1. Finds every `Project` across all open workspaces that has this
///    worktree loaded (`affected_projects`).
/// 2. Looks for a `Repository` entity whose snapshot identifies this path
///    as a linked worktree (`worktree_repo`), which is needed for the git
///    operations in [`persist_worktree_state`].
/// 3. Determines the `main_repo_path` — the parent repo that owns this
///    linked worktree — needed for both git ref creation and
///    `git worktree remove`.
///
/// Returns `None` if the path is not a linked worktree (main worktrees
/// cannot be archived to disk) or if no open project has it loaded.
pub fn build_root_plan(
    path: &Path,
    remote_connection: Option<&RemoteConnectionOptions>,
    workspaces: &[Entity<Workspace>],
    cx: &App,
) -> Option<RootPlan> {
    let path = path.to_path_buf();

    let affected_projects = workspaces
        .iter()
        .filter_map(|workspace| {
            let project = workspace.read(cx).project().clone();
            if !same_archive_route(
                project.read(cx).remote_connection_options(cx),
                remote_connection,
            ) {
                return None;
            }
            let worktree = project
                .read(cx)
                .visible_worktrees(cx)
                .find(|worktree| worktree.read(cx).abs_path().as_ref() == path.as_path())?;
            let worktree_id = worktree.read(cx).id();
            Some(AffectedProject {
                project,
                worktree_id,
            })
        })
        .collect::<Vec<_>>();

    if affected_projects.is_empty() {
        return None;
    }

    let linked_repo = workspaces
        .iter()
        .filter(|workspace| {
            same_archive_route(
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_connection_options(cx),
                remote_connection,
            )
        })
        .flat_map(|workspace| {
            let project = workspace.read(cx).project().read(cx);
            project
                .repositories(cx)
                .values()
                .filter_map(|repo| {
                    let snapshot = repo.read(cx).snapshot();
                    (snapshot.is_linked_worktree()
                        && snapshot.work_directory_abs_path.as_ref() == path.as_path())
                    .then(|| {
                        (
                            snapshot,
                            repo.clone(),
                            project.remote_connection_options(cx).cloned(),
                        )
                    })
                })
                .collect::<Vec<_>>()
        })
        .min_by_key(|(_, repo, _)| repo.entity_id().as_u64());

    // Only linked worktrees can be archived to disk via `git worktree remove`.
    // Main worktrees must be left alone — git refuses to remove them.
    let (linked_snapshot, repo, repository_connection) = linked_repo?;
    let main_repo_path = linked_snapshot.main_worktree_abs_path()?.to_path_buf();

    // Only archive worktrees that live inside the Zed-managed worktrees
    // directory (configured via `git.worktree_directory`). Worktrees the
    // user created outside that directory should be left untouched.
    let worktrees_base = worktrees_base_for_repo(&main_repo_path, linked_snapshot.path_style, cx)?;
    if !path.starts_with(&worktrees_base) {
        return None;
    }

    // Only archive worktrees that Zed explicitly created. The directory
    // check above constrains paths, but the database record is what
    // distinguishes a Zed-created worktree from one the user manually
    // created under the same directory layout. The recorded creation time
    // is re-verified against the filesystem in [`remove_root`] before
    // anything is deleted.
    let recorded_created_at =
        git_ui_core::created_worktrees::recorded_created_at(&path, remote_connection, cx)?;

    let branch_name = linked_snapshot
        .branch
        .as_ref()
        .map(|branch| branch.name().to_string());

    Some(RootPlan {
        root_path: path,
        main_repo_path,
        affected_projects,
        worktree_repo: repo,
        branch_name,
        remote_connection: repository_connection,
        recorded_created_at,
    })
}

/// Removes a local worktree from all affected projects and deletes it from
/// disk via `git worktree remove`.
///
/// This is the destructive counterpart to [`persist_worktree_state`]. It
/// first detaches the worktree from every [`AffectedProject`], waits for
/// each project to fully release it, then asks the main repository to
/// delete the worktree directory. If directory removal fails, a verified
/// surviving worktree can be reattached without discarding its checkpoint.
/// A veto returns `Ok(false)` and leaves the worktree in place.
pub async fn remove_root(
    root: &RootPlan,
    checkpoint: ArchiveCheckpoint,
    can_remove: impl Fn(&RootPlan, RootRemovalStage, &App) -> bool + 'static,
    cx: &mut AsyncApp,
) -> Result<bool> {
    // The stock server accepts only a path, not the verified checkout identity.
    if root.remote_connection.is_some() {
        return Ok(false);
    }

    verify_created_by_zed(root, cx).await?;

    let fs = cx.update(|cx| {
        root.affected_projects
            .first()
            .map(|affected| affected.project.read(cx).fs().clone())
    });
    let original = if let Some(fs) = fs {
        snapshot_worktree(fs.as_ref(), &root.root_path)
            .await
            .log_err()
            .filter(|snapshot| !snapshot.is_empty())
            .map(|snapshot| (fs, snapshot))
    } else {
        None
    };

    let release_tasks = cx.update(|cx| {
        can_remove(root, RootRemovalStage::Detach, cx).then(|| {
            root.affected_projects
                .iter()
                .map(|affected| {
                    let worktree_id = affected.worktree_id;
                    affected.project.update(cx, |project, cx| {
                        let wait = project.wait_for_worktree_release(worktree_id, cx);
                        project.remove_worktree(worktree_id, cx);
                        wait
                    })
                })
                .collect()
        })
    });
    let Some(release_tasks) = release_tasks else {
        return Ok(false);
    };

    let result =
        remove_root_after_worktree_removal(root, checkpoint, release_tasks, can_remove, cx).await;
    if !matches!(&result, Ok(true)) {
        let uncertainty = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<WorktreeRemovalUncertain>());
        let directory_failed = matches!(uncertainty, Some(WorktreeRemovalUncertain::Directory(_)));
        if uncertainty.is_none() {
            reattach_surviving_root(root, None, cx).await;
        } else if directory_failed
            && let Some((fs, original)) = original
            && reattach_surviving_root(root, Some((fs.as_ref(), &original)), cx).await
        {
            let error = result.unwrap_err().downcast::<WorktreeRemovalUncertain>()?;
            return Err(match error {
                WorktreeRemovalUncertain::Directory(cause) => cause,
                other => other.into(),
            });
        }
        return result;
    }

    // The worktree is gone, so its registry record is now stale. If the
    // user later creates a new worktree at the same path outside Zed, a
    // leftover record would only be saved by the creation time check, so
    // remove it eagerly.
    cx.update(|cx| {
        git_ui_core::created_worktrees::forget_created_worktree(
            &root.root_path,
            root.remote_connection.as_ref(),
            cx,
        )
    })
    .await
    .log_err();

    Ok(true)
}

/// Confirms that the worktree on disk is still the one Zed created, by
/// comparing the creation time of its git metadata directory against the
/// time recorded when Zed created it.
///
/// Outcomes:
/// - Creation time matches the recorded one: proceed.
/// - Worktree directory no longer exists: proceed — there is nothing on
///   disk to protect, and removal will only clean up git metadata.
/// - Creation time differs: the worktree was removed and recreated outside
///   Zed. The registry record is removed (so subsequent archival attempts
///   skip the worktree entirely) and an error is returned so the caller
///   leaves the directory untouched.
/// - Creation time cannot be read: return an error but keep the record,
///   since the failure may be transient.
async fn verify_created_by_zed(root: &RootPlan, cx: &mut AsyncApp) -> Result<()> {
    let deadline = Instant::now() + archive_git_command_timeout();
    let created_at = root
        .worktree_repo
        .read_with(cx, |repo, cx| {
            repo.archive_worktree_created_at(deadline, root.root_path.clone(), cx)
        })
        .await
        .with_context(|| {
            format!(
                "refusing to delete worktree at {}: failed to verify that Zed created it",
                root.root_path.display()
            )
        })?;

    match created_at {
        None => Ok(()),
        Some(created_at) if created_at == root.recorded_created_at => Ok(()),
        Some(_) => {
            cx.update(|cx| {
                git_ui_core::created_worktrees::forget_created_worktree(
                    &root.root_path,
                    root.remote_connection.as_ref(),
                    cx,
                )
            })
            .await
            .log_err();
            Err(anyhow!(
                "refusing to delete worktree at {}: it is not the worktree Zed created \
                 (it was likely removed and recreated outside Zed)",
                root.root_path.display()
            ))
        }
    }
}

async fn remove_root_after_worktree_removal(
    root: &RootPlan,
    checkpoint: ArchiveCheckpoint,
    release_tasks: Vec<Task<Result<()>>>,
    can_remove: impl Fn(&RootPlan, RootRemovalStage, &App) -> bool + 'static,
    cx: &mut AsyncApp,
) -> Result<bool> {
    for task in release_tasks {
        if let Err(error) = task.await {
            log::error!("Failed waiting for worktree release: {error:#}");
        }
    }

    let (repo, project) = find_or_create_repository(&root.main_repo_path, None, cx).await?;
    let root = root.clone();
    let receiver = repo.update(cx, |repo, _cx| {
        repo.remove_worktree_guarded(
            root.root_path.clone(),
            root.recorded_created_at,
            checkpoint,
            move |cx| can_remove(&root, RootRemovalStage::Delete, cx),
        )
    });
    let result = receiver
        .await
        .context("git worktree metadata cleanup was canceled")
        .context(WorktreeRemovalUncertain::Unknown)?;
    // `project` may be a live workspace project or a temporary one created
    // by `find_or_create_repository`. In the temporary case we must keep it
    // alive until the repo removes the worktree
    drop(project);
    if result
        .as_ref()
        .is_err_and(|error| error.is::<WorktreeRemovalVetoed>())
    {
        return Ok(false);
    }
    result.context("git worktree metadata cleanup failed")?;
    Ok(true)
}

/// Finds a live `Repository` entity for the given path, or creates a temporary
/// project to obtain one.
///
/// `Repository` entities can only be obtained through a `Project` because
/// `GitStore` (which creates and manages `Repository` entities) is owned by
/// `Project`. When no open workspace contains the repo we need, we spin up a
/// headless project just to get a `Repository` handle. For local paths this is
/// a `Project::local`; for remote paths we build a `Project::remote` through
/// the connection pool (reusing the existing SSH transport), which requires
/// the caller to pass the matching `RemoteConnectionOptions` so we only match
/// and fall back onto projects that share the same remote route. The
/// caller keeps the returned `Entity<Project>` alive for the duration of the
/// git operations, then drops it.
///
/// Future improvement: decoupling `GitStore` from `Project` so that
/// `Repository` entities can be created standalone would eliminate this
/// temporary-project workaround.
async fn find_or_create_repository(
    repo_path: &Path,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<(Entity<Repository>, Entity<Project>)> {
    find_or_create_repository_matching(repo_path, remote_connection, false, cx).await
}

async fn find_or_create_repository_matching(
    repo_path: &Path,
    remote_connection: Option<&RemoteConnectionOptions>,
    restore: bool,
    cx: &mut AsyncApp,
) -> Result<(Entity<Repository>, Entity<Project>)> {
    let repo_path_owned = repo_path.to_path_buf();
    let remote_connection_owned = remote_connection.cloned();

    // First, try to find a live repository in any open workspace whose
    // remote connection matches (so a local `/project` and a remote
    // `/project` are not confused).
    let live_repo = cx.update(|cx| {
        all_open_workspaces(cx)
            .into_iter()
            .filter_map(|workspace| {
                let project = workspace.read(cx).project().clone();
                if remote_connection_owned.is_none() && !project.read(cx).is_local() {
                    return None;
                }
                let actual = project.read(cx).remote_connection_options(cx);
                let wanted = remote_connection_owned.as_ref();
                if !same_archive_route(actual, wanted) && !(restore && actual == wanted) {
                    return None;
                }
                // Retained remote workspaces can outlive their transport. Let
                // the live connection pool or another workspace serve the repo.
                if let Some(client) = project.read(cx).remote_client()
                    && !client.read(cx).has_live_transport()
                {
                    return None;
                }

                Some((
                    project
                        .read(cx)
                        .repositories(cx)
                        .values()
                        .find(|repo| {
                            repo.read(cx).snapshot().work_directory_abs_path.as_ref()
                                == repo_path_owned.as_path()
                        })
                        .cloned()?,
                    project.clone(),
                ))
            })
            .next()
    });

    if let Some((repo, project)) = live_repo {
        return Ok((repo, project));
    }

    let app_state =
        current_app_state(cx).context("no app state available for temporary project")?;

    // For remote paths, create a fresh RemoteClient through the connection
    // pool (reusing the existing SSH transport) and build a temporary
    // remote project. Each RemoteClient gets its own server-side headless
    // project, so there are no RPC routing conflicts with other projects.
    let temp_project = if let Some(connection) = remote_connection_owned {
        anyhow::ensure!(
            restore || terminal_remote_route_is_known(Some(&connection)),
            "cannot open repository without a known remote route"
        );
        let remote_client = cx
            .update(|cx| {
                let active = remote::active_connection(&connection, cx)
                    .or_else(|| {
                        remote::active_connection_matching(
                            |active| archive_route_matches_active(&connection, active),
                            cx,
                        )
                    })
                    .context("cannot open repository on disconnected remote machine")?;
                anyhow::Ok(remote_connection::connect_reusing_pool(active, cx))
            })?
            .await?
            .context("remote connection was canceled")?;

        cx.update(|cx| {
            Project::remote(
                remote_client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        })
    } else {
        cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                LocalProjectFlags::default(),
                cx,
            )
        })
    };

    let repo_path_for_worktree = repo_path.to_path_buf();
    let create_worktree = temp_project.update(cx, |project, cx| {
        project.create_worktree(repo_path_for_worktree, true, cx)
    });
    let _worktree = create_worktree.await?;
    let initial_scan = temp_project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx));
    initial_scan.await;

    let repo_path_for_find = repo_path.to_path_buf();
    let repo = temp_project
        .update(cx, |project, cx| {
            project
                .repositories(cx)
                .values()
                .find(|repo| {
                    repo.read(cx).snapshot().work_directory_abs_path.as_ref()
                        == repo_path_for_find.as_path()
                })
                .cloned()
        })
        .context("failed to resolve temporary repository handle")?;

    let barrier = repo.update(cx, |repo: &mut Repository, _cx| repo.barrier());
    barrier
        .await
        .map_err(|_| anyhow!("temporary repository barrier canceled"))?;
    Ok((repo, temp_project))
}

/// Reattaching is independent of retaining the recovery checkpoint.
async fn reattach_surviving_root(
    root: &RootPlan,
    original: Option<(&dyn fs::Fs, &[(PathBuf, fs::Metadata)])>,
    cx: &mut AsyncApp,
) -> bool {
    let deadline = Instant::now() + archive_git_command_timeout();
    let created_at = root
        .worktree_repo
        .read_with(cx, |repo, cx| {
            repo.archive_worktree_created_at(deadline, root.root_path.clone(), cx)
        })
        .await;
    if !matches!(created_at, Ok(Some(created_at)) if created_at == root.recorded_created_at) {
        return false;
    }
    if let Some((fs, original)) = original
        && !snapshot_worktree(fs, &root.root_path)
            .await
            .log_err()
            .is_some_and(|current| current == original)
    {
        return false;
    }

    let mut reattached = true;
    for affected in &root.affected_projects {
        let task = affected.project.update(cx, |project, cx| {
            (!project.has_worktree_at_or_below(&root.root_path, |_| false, cx))
                .then(|| project.create_worktree(&root.root_path, true, cx))
        });
        if let Some(task) = task {
            reattached &= task.await.log_err().is_some();
        }
    }
    reattached
}

async fn snapshot_worktree(fs: &dyn fs::Fs, root: &Path) -> Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut snapshot = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Some(metadata) = fs.metadata(&path).await? else {
            if path == root {
                return Ok(Vec::new());
            }
            anyhow::bail!("worktree path disappeared: {}", path.display());
        };
        let is_dir = metadata.is_dir && !metadata.is_symlink;
        snapshot.push((path.clone(), metadata));
        if is_dir {
            let mut entries = fs.read_dir(&path).await?;
            while let Some(path) = entries.next().await {
                let path = path?;
                pending.push(path);
            }
        }
    }
    snapshot.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(snapshot)
}

fn thread_owns_archive(thread: &ThreadMetadata, root: &RootPlan) -> bool {
    same_archive_route(
        thread.remote_connection.as_ref(),
        root.remote_connection.as_ref(),
    ) && thread.references_folder_path(&root.root_path)
}

pub fn archive_owners_are_current(root: &RootPlan, thread_ids: &[ThreadId], cx: &App) -> bool {
    let store = ThreadMetadataStore::global(cx);
    let store = store.read(cx);
    // If an owner changed after linking, keep the checkout and roll back its links.
    !thread_ids.is_empty()
        && thread_ids.iter().all(|id| {
            store
                .entry(*id)
                .is_some_and(|thread| thread_owns_archive(thread, root))
        })
}

/// Saves the worktree's Git state so it can be restored from a thread archive.
/// Keeps the checkout when there is no thread to link to the checkpoint.
///
/// This creates two detached commits (via [`create_archive_checkpoint`] on
/// the `GitRepository` trait) that capture the staged and unstaged state
/// without moving any branch ref. The commits are:
///   - "WIP staged": a tree matching the current index, parented on HEAD
///   - "WIP unstaged": a tree with tracked and non-ignored untracked files,
///     parented on the staged commit
///
/// After creating the commits, this function:
///   1. Records the commit SHAs, branch name, and paths in a DB record.
///   2. Links threads that still reference this worktree to that record.
///   3. Creates a git ref on the main repo to prevent GC of the commits.
///
/// Returns whether a checkpoint was persisted and, when so, its DB row ID and
/// checkpoint for deletion checks.
pub async fn persist_worktree_state(
    root: &RootPlan,
    cx: &mut AsyncApp,
) -> Result<PersistWorktreeStateOutcome> {
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    let has_owner = store.read_with(cx, |store, _cx| {
        store
            .entries()
            .any(|thread| thread_owns_archive(thread, root))
    });
    if !has_owner {
        return Ok(PersistWorktreeStateOutcome::Kept);
    }

    let worktree_repo = root.worktree_repo.clone();

    let checkpoint = worktree_repo
        .update(cx, |repo, _cx| repo.create_local_archive_checkpoint())
        .await
        .map_err(|_| anyhow!("create_archive_checkpoint canceled"))?
        .context("failed to create archive checkpoint")?;
    if !cx.update(|cx| {
        store
            .read(cx)
            .entries()
            .any(|thread| thread_owns_archive(thread, root))
    }) {
        return Ok(PersistWorktreeStateOutcome::Kept);
    }

    // Create DB record
    let worktree_path_str = root.root_path.to_string_lossy().to_string();
    let main_repo_path_str = root.main_repo_path.to_string_lossy().to_string();
    let branch_name = root.branch_name.clone().or_else(|| {
        worktree_repo.read_with(cx, |repo, _cx| {
            repo.snapshot()
                .branch
                .as_ref()
                .map(|branch| branch.name().to_string())
        })
    });

    let (main_repo, _temp_project) =
        find_or_create_repository(&root.main_repo_path, root.remote_connection.as_ref(), cx)
            .await
            .context("could not open main repo to create archive ref")?;
    let archived_worktree_id = store
        .read_with(cx, |store, cx| {
            store.create_archived_worktree(
                worktree_path_str.clone(),
                main_repo_path_str.clone(),
                branch_name.clone(),
                checkpoint.staged_sha.clone(),
                checkpoint.unstaged_sha.clone(),
                checkpoint.head_sha.clone(),
                cx,
            )
        })
        .await
        .context("failed to create archived worktree DB record")?;

    // Pin the detached commits before exposing a restorable link in the database.
    let ref_name = archived_worktree_ref_name(archived_worktree_id);
    let rx = main_repo.update(cx, |repo, _cx| {
        repo.update_ref(ref_name.clone(), checkpoint.unstaged_sha.clone())
    });
    if let Err(error) = rx
        .await
        .map_err(|_| anyhow!("update_ref canceled"))
        .and_then(|r| r)
        .with_context(|| format!("failed to create ref {ref_name} on main repo"))
    {
        rollback_archive_ref(&main_repo, archived_worktree_id, cx).await;
        rollback_archive_row(archived_worktree_id, cx).await;
        return Err(error);
    }

    let linked = store
        .read_with(cx, |store, cx| {
            let thread_ids = store
                .entries()
                .filter(|thread| thread_owns_archive(thread, root))
                .map(|thread| thread.thread_id)
                .collect::<Vec<_>>();
            if thread_ids.is_empty() {
                return Task::ready(Ok(Vec::new()));
            }
            store.link_current_archive_owners(
                archived_worktree_id,
                root.root_path.clone(),
                root.remote_connection.clone(),
                thread_ids,
                cx,
            )
        })
        .await;
    let thread_ids = match linked {
        Ok(thread_ids) => thread_ids,
        Err(error) => {
            rollback_archive_ref(&main_repo, archived_worktree_id, cx).await;
            rollback_archive_row(archived_worktree_id, cx).await;
            return Err(error.context("failed to link threads to archived worktree"));
        }
    };
    if !cx.update(|cx| archive_owners_are_current(root, &thread_ids, cx)) {
        rollback_archive_ref(&main_repo, archived_worktree_id, cx).await;
        rollback_archive_row(archived_worktree_id, cx).await;
        return Ok(PersistWorktreeStateOutcome::Kept);
    }
    // See note in `remove_root_after_worktree_removal`: this may be a live
    // or temporary project; dropping only matters in the temporary case.
    drop(_temp_project);

    Ok(PersistWorktreeStateOutcome::Archived {
        archived_worktree_id,
        checkpoint,
        thread_ids,
    })
}

/// Undoes a successful [`persist_worktree_state`] by deleting the git ref
/// on the main repo and removing the DB record. Since the WIP commits are
/// detached (they don't move any branch), no git reset is needed — the
/// commits will be garbage-collected once the ref is removed.
pub async fn rollback_persist(archived_worktree_id: i64, root: &RootPlan, cx: &mut AsyncApp) {
    // Delete the git ref on main repo
    if let Ok((main_repo, _temp_project)) =
        find_or_create_repository(&root.main_repo_path, root.remote_connection.as_ref(), cx).await
    {
        rollback_archive_ref(&main_repo, archived_worktree_id, cx).await;
        // See note in `remove_root_after_worktree_removal`: this may be a
        // live or temporary project; dropping only matters in the temporary
        // case.
        drop(_temp_project);
    }

    rollback_archive_row(archived_worktree_id, cx).await;
}

async fn rollback_archive_ref(repo: &Entity<Repository>, id: i64, cx: &mut AsyncApp) {
    let rx = repo.update(cx, |repo, _cx| {
        repo.delete_ref(archived_worktree_ref_name(id))
    });
    rx.await
        .context("archive ref rollback canceled")
        .and_then(|result| result)
        .log_err();
}

async fn rollback_archive_row(id: i64, cx: &mut AsyncApp) {
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    if let Err(error) = store
        .read_with(cx, |store, cx| store.delete_archived_worktree(id, cx))
        .await
    {
        log::error!("Failed to delete archived worktree DB record during rollback: {error:#}");
    }
}

/// Restores a checkpoint without changing archive ownership.
pub async fn restore_worktree_via_git(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let (_cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
    restore_worktree(row, remote_connection, false, &cancel_rx, cx)
        .await
        .map(|(path, _, _)| path)
}

pub async fn restore_archived_worktree(
    thread_id: ThreadId,
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cancel: async_channel::Receiver<()>,
    cx: &mut AsyncApp,
) -> Result<Option<(PathBuf, Option<String>)>> {
    let expected = row.clone();
    let remote_connection = remote_connection.cloned();
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    let lock = store.update(cx, |store, _| store.archived_worktree_lock(expected.id));
    let (result_tx, result_rx) = oneshot::channel::<Result<Option<(PathBuf, Option<String>)>>>();
    cx.spawn(async move |cx| {
        let result = async {
            let _guard = lock.lock().await;
            ensure_restore_active(&cancel)?;
            let Some(row) = current_linked_archive(&store, thread_id, &expected, cx).await? else {
                return Ok(None);
            };
            let (restored_path, restored_created_at, notice) =
                restore_worktree(&row, remote_connection.as_ref(), true, &cancel, cx).await?;
            // Reusing a checkout by HEAD alone does not prove it holds the checkpoint.
            let preserve_checkpoint =
                restored_created_at.is_none() && row.restored_path.as_ref() == Some(&restored_path);
            store
                .read_with(cx, |store, cx| {
                    store.persist_restored_worktree_paths(
                        &row,
                        &restored_path,
                        restored_created_at,
                        cx,
                    )
                })
                .await?;
            if !cancel.is_closed() && !preserve_checkpoint {
                release_archive_link(&store, thread_id, &row, remote_connection.as_ref(), cx)
                    .await?;
            }
            Ok(Some((restored_path, notice)))
        }
        .await;
        if let Err(Err(error)) = result_tx.send(result)
            && !cancel.is_closed()
        {
            log::error!("Could not finish restoring archived worktree: {error:#}");
        }
    })
    .detach();
    result_rx
        .await
        .context("worktree restoration was canceled")?
}

fn ensure_restore_active(cancel: &async_channel::Receiver<()>) -> Result<()> {
    anyhow::ensure!(!cancel.is_closed(), "worktree restoration was canceled");
    Ok(())
}

fn archive_restore_timeout() -> anyhow::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "archive restore operation timed out").into()
}

fn is_archive_restore_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
}

async fn await_cancelable<T>(
    cancel: &async_channel::Receiver<()>,
    executor: &BackgroundExecutor,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    await_restore_with_timeout(executor, archive_git_command_timeout(), Some(cancel), fut).await
}

async fn await_bounded<T>(
    executor: &BackgroundExecutor,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    await_restore_with_timeout(executor, archive_git_command_timeout(), None, fut).await
}

async fn await_restore_with_timeout<T>(
    executor: &BackgroundExecutor,
    timeout: Duration,
    cancel: Option<&async_channel::Receiver<()>>,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    if let Some(cancel) = cancel {
        ensure_restore_active(cancel)?;
    }
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.recv().await,
            None => std::future::pending().await,
        }
    }
    .fuse();
    let (fut, timeout) = (fut.fuse(), executor.timer(timeout).fuse());
    futures::pin_mut!(fut, cancelled, timeout);
    futures::select_biased! {
        _ = cancelled => Err(anyhow!("worktree restoration was canceled")),
        result = fut => result,
        _ = timeout => Err(archive_restore_timeout()),
    }
}

fn archive_read_time_remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(archive_restore_timeout)
}

async fn await_queued_archive_job<T>(
    executor: &BackgroundExecutor,
    rx: oneshot::Receiver<Result<T>>,
    gate: ArchiveJobStartGate,
    cancel: Option<&async_channel::Receiver<()>>,
    failure_context: Option<&'static str>,
) -> Result<T> {
    let finish = |result: std::result::Result<Result<T>, oneshot::Canceled>| -> Result<T> {
        let result = result.context("archive Git job was canceled")?;
        match failure_context {
            Some(context) => result.context(context),
            None => result,
        }
    };
    if let Some(cancel) = cancel
        && let Err(error) = ensure_restore_active(cancel)
    {
        return if gate.try_abort() {
            Err(error)
        } else {
            finish(rx.await)
        };
    }
    let rx = rx.fuse();
    let timeout = executor.timer(archive_git_command_timeout()).fuse();
    let canceled = async {
        if let Some(cancel) = cancel {
            let _ = cancel.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    }
    .fuse();
    futures::pin_mut!(rx, timeout, canceled);
    let interruption = futures::select_biased! {
        result = rx.as_mut() => return finish(result),
        _ = canceled => anyhow!("worktree restoration was canceled"),
        _ = timeout => archive_restore_timeout(),
    };
    if gate.try_abort() {
        Err(interruption)
    } else {
        // A started mutation owns its deadline; keep the archive lock until it settles.
        finish(rx.await)
    }
}

async fn await_queued_archive_read<T>(
    executor: &BackgroundExecutor,
    rx: oneshot::Receiver<Result<T>>,
    gate: ArchiveJobStartGate,
    deadline: Instant,
    cancel: Option<&async_channel::Receiver<()>>,
    failure_context: Option<&'static str>,
) -> Result<T> {
    let remaining = match archive_read_time_remaining(deadline) {
        Ok(remaining) => remaining,
        Err(error) => {
            if !gate.try_abort() {
                let _ = rx.await;
            }
            return Err(error);
        }
    };
    let finish = |result: std::result::Result<Result<T>, oneshot::Canceled>| -> Result<T> {
        archive_read_time_remaining(deadline)?;
        let result = result.context("archive Git read was canceled")?;
        match failure_context {
            Some(context) => result.context(context),
            None => result,
        }
    };
    let rx = rx.fuse();
    let timeout = executor.timer(remaining).fuse();
    let canceled = async {
        if let Some(cancel) = cancel {
            let _ = cancel.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    }
    .fuse();
    futures::pin_mut!(rx, timeout, canceled);
    let interruption = futures::select_biased! {
        _ = timeout => archive_restore_timeout(),
        _ = canceled => anyhow!("worktree restoration was canceled"),
        result = rx.as_mut() => return finish(result),
    };
    if gate.try_abort() {
        Err(interruption)
    } else {
        // A started read must settle before the archive lock can be released.
        finish(rx.await)
    }
}

#[cfg(any(test, feature = "test-support"))]
static HOLD_NEXT_ARCHIVE_CREATE_QUEUE: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>> =
    Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
pub fn hold_next_archive_create_queue_for_test() -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    *HOLD_NEXT_ARCHIVE_CREATE_QUEUE.lock() = Some((entered_tx, release_rx));
    (entered_rx, release_tx)
}

#[cfg(any(test, feature = "test-support"))]
struct MockArchiveCheckoutGate {
    route: RemoteConnectionOptions,
    added: oneshot::Sender<PathBuf>,
    opened: oneshot::Receiver<()>,
}

#[cfg(any(test, feature = "test-support"))]
impl gpui::Global for MockArchiveCheckoutGate {}

#[cfg(any(test, feature = "test-support"))]
pub fn install_mock_archive_checkout_gate_for_test(
    route: RemoteConnectionOptions,
    cx: &mut App,
) -> (oneshot::Receiver<PathBuf>, oneshot::Sender<()>) {
    assert!(matches!(route, RemoteConnectionOptions::Mock(_)));
    assert!(!cx.has_global::<MockArchiveCheckoutGate>());
    let (added, added_rx) = oneshot::channel();
    let (opened_tx, opened) = oneshot::channel();
    cx.set_global(MockArchiveCheckoutGate {
        route,
        added,
        opened,
    });
    (added_rx, opened_tx)
}

async fn current_linked_archive(
    store: &Entity<ThreadMetadataStore>,
    thread_id: ThreadId,
    expected: &ArchivedGitWorktree,
    cx: &AsyncApp,
) -> Result<Option<ArchivedGitWorktree>> {
    let rows = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await?;
    Ok(rows.into_iter().find(|row| {
        row.id == expected.id
            && row.worktree_path == expected.worktree_path
            && row.main_repo_path == expected.main_repo_path
            && row.original_commit_hash == expected.original_commit_hash
            && row.staged_commit_hash == expected.staged_commit_hash
            && row.unstaged_commit_hash == expected.unstaged_commit_hash
    }))
}

async fn restore_worktree(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    capture_identity: bool,
    cancel: &async_channel::Receiver<()>,
    cx: &mut AsyncApp,
) -> Result<(PathBuf, Option<SystemTime>, Option<String>)> {
    #[cfg(any(test, feature = "test-support"))]
    let mock_checkout_gate = cx.update(|cx| {
        if cx
            .try_global::<MockArchiveCheckoutGate>()
            .is_some_and(|gate| remote_connection == Some(&gate.route))
        {
            Some(cx.remove_global::<MockArchiveCheckoutGate>())
        } else {
            None
        }
    });
    let executor = cx.background_executor().clone();
    let (main_repo, project) = await_cancelable(
        cancel, &executor,
        find_or_create_repository_matching(&row.main_repo_path, remote_connection, true, cx),
    ).await?;
    let remote_path_style = remote_connection
        .map(|_| main_repo.read_with(cx, |repo, _| repo.snapshot().path_style));
    let worktrees = if remote_path_style.is_some() {
        let deadline = Instant::now() + archive_git_command_timeout();
        read_remote_restore_worktrees(&project, &main_repo, deadline, cancel, cx).await?
    } else {
        let deadline = Instant::now() + archive_git_command_timeout();
        let gate = ArchiveJobStartGate::new();
        let rx = main_repo.update(cx, |repo, _| {
            repo.archive_local_worktrees(deadline, Some(cancel.clone()), gate.clone())
        });
        await_queued_archive_read(
            &executor,
            rx,
            gate,
            deadline,
            Some(cancel),
            Some("could not read local worktree registrations"),
        )
        .await?
    };
    let registration_matches = |registration: &Path, path: &Path| match remote_path_style {
        Some(style) => remote_worktree_path_matches(registration, path, style),
        None => registration == path,
    };
    if let Some(restored_path) = &row.restored_path {
        let registered = worktrees.iter().any(|worktree| {
            !worktree.is_main
                && !worktree.is_bare
                && registration_matches(&worktree.path, restored_path)
        });
        if registered && await_cancelable(
            cancel, &executor, host_worktree_path(&project, restored_path, cx),
        ).await? == Some(true) {
            // A read failure cannot establish that the saved checkout changed.
            let (restored_repo, restored_project) = await_cancelable(
                cancel, &executor,
                find_or_create_repository_matching(restored_path, remote_connection, true, cx),
            ).await?;
            let main_snapshot = main_repo.read_with(cx, |repo, _| repo.snapshot());
            let restored_snapshot = restored_repo.read_with(cx, |repo, _| repo.snapshot());
            if restored_snapshot.is_linked_worktree()
                && restored_snapshot.common_dir_abs_path == main_snapshot.common_dir_abs_path
            {
                let can_reuse = match row.restored_created_at {
                    Some(expected_created_at) => {
                        let deadline = Instant::now() + archive_git_command_timeout();
                        let created_at = await_restore_with_timeout(
                            &executor,
                            archive_read_time_remaining(deadline)?,
                            Some(cancel),
                            read_restore_created_at(&restored_repo, restored_path, deadline, cx),
                        )
                        .await?;
                        created_at == Some(expected_created_at)
                    }
                    // A matching HEAD cannot verify the identity of a legacy checkout.
                    None => {
                        let head = if remote_connection.is_some() {
                            let deadline = Instant::now() + archive_git_command_timeout();
                            read_remote_restore_head(
                                &restored_project,
                                &restored_repo,
                                deadline,
                                Some(cancel),
                                cx,
                            )
                            .await?
                        } else {
                            let deadline = Instant::now() + archive_git_command_timeout();
                            read_local_restore_head(
                                &restored_repo,
                                deadline,
                                Some(cancel.clone()),
                                cx,
                            )
                            .await?
                        };
                        head == row.original_commit_hash
                    }
                };
                if can_reuse {
                    return Ok((restored_path.clone(), row.restored_created_at, None));
                }
            }
        }
    }

    let original_name = row
        .worktree_path
        .file_name()
        .context("worktree path has no name")?;
    let mut free_path = None;
    for attempt in 0..=1000 {
        ensure_restore_active(cancel)?;
        let candidate = if attempt == 0 {
            row.worktree_path.clone()
        } else {
            let mut name = original_name.to_owned();
            name.push("-restored");
            if attempt > 1 {
                name.push(format!("-{attempt}"));
            }
            row.worktree_path.with_file_name(name)
        };
        if (row.restored_path.is_none() || attempt > 0)
            && row.restored_path.as_ref() != Some(&candidate)
            && worktrees
                .iter()
                .all(|worktree| !registration_matches(&worktree.path, &candidate))
            && await_cancelable(cancel, &executor, host_worktree_path(&project, &candidate, cx))
                .await?
                .is_none()
        {
            free_path = Some(candidate);
            break;
        }
    }
    let worktree_path = free_path.context("no free replacement path for archived worktree")?;

    ensure_restore_active(cancel)?;
    if remote_connection.is_some() {
        let client = project
            .read_with(cx, |project, _| project.remote_client())
            .context("remote repository has no connection")?;
        let main_snapshot = main_repo.read_with(cx, |repo, _| repo.snapshot());
        let main_worktree = remote_git_path(
            &main_snapshot.work_directory_abs_path,
            main_snapshot.path_style,
        )?;
        let main_git_dir = remote_git_path(
            &main_snapshot.repository_dir_abs_path,
            main_snapshot.path_style,
        )?;
        let target_worktree = remote_git_path(&worktree_path, main_snapshot.path_style)?;
        let mut command = remote_archive_git_command(
            &client,
            main_worktree,
            main_git_dir,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                target_worktree,
                row.unstaged_commit_hash.as_str(),
            ],
            cx,
        )?;
        await_bounded(&executor, async move {
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("could not run Git on the remote host")?;
            let output = child
                .output()
                .await
                .context("could not read remote Git output")?;
            anyhow::ensure!(
                output.status.success(),
                "failed to create remote worktree: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            anyhow::Ok(())
        })
        .await?;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(gate) = mock_checkout_gate {
            gate.added
                .send(worktree_path.clone())
                .map_err(|_| anyhow!("test checkout observer was dropped"))?;
            await_cancelable(cancel, &executor, async {
                gate.opened
                    .await
                    .context("test did not open the added worktree")
            })
            .await?;
        }
    } else {
        let gate = ArchiveJobStartGate::new();
        let rx = main_repo.update(cx, |repo, _| {
            #[cfg(any(test, feature = "test-support"))]
            if let Some((entered, release)) = HOLD_NEXT_ARCHIVE_CREATE_QUEUE.lock().take() {
                repo.hold_job_queue_for_test(entered, release);
            }
            repo.create_worktree_detached(
                worktree_path.clone(),
                row.unstaged_commit_hash.clone(),
                gate.clone(),
            )
        });
        await_queued_archive_job(
            &executor,
            rx,
            gate,
            Some(cancel),
            Some("failed to create worktree"),
        )
        .await?;
    }

    // A failed or canceled restore can leave a usable checkout or user edits. A
    // retry uses a free sibling so neither the checkout nor the ref is lost.
    ensure_restore_active(cancel)?;
    let (wt_repo, wt_project) = await_cancelable(
        cancel, &executor,
        find_or_create_repository_matching(&worktree_path, remote_connection, true, cx),
    ).await?;
    let restored_created_at = if capture_identity {
        let deadline = Instant::now() + archive_git_command_timeout();
        match await_restore_with_timeout(
            &executor,
            archive_read_time_remaining(deadline)?,
            Some(cancel),
            read_restore_created_at(&wt_repo, &worktree_path, deadline, cx),
        )
        .await
        {
            Err(error) if is_archive_restore_timeout(&error) => return Err(error),
            result => result.log_err().flatten(),
        }
    } else {
        None
    };
    ensure_restore_active(cancel)?;
    let notice = if remote_connection.is_some() {
        let client = wt_project
            .read_with(cx, |project, _| project.remote_client())
            .context("remote worktree has no connection")?;
        let snapshot = wt_repo.read_with(cx, |repo, _| repo.snapshot());
        finish_remote_archive_restore(
            row,
            &client,
            &worktree_path,
            &snapshot.repository_dir_abs_path,
            snapshot.path_style,
            cancel,
            cx,
        )
        .await
        .context("failed to restore remote archive checkpoint")?
    } else {
        let gate = ArchiveJobStartGate::new();
        let rx = wt_repo.update(cx, |repo, _| {
            repo.finish_local_archive_restore(
                ArchiveCheckpoint {
                    head_sha: row.original_commit_hash.clone(),
                    staged_sha: row.staged_commit_hash.clone(),
                    unstaged_sha: row.unstaged_commit_hash.clone(),
                },
                row.branch_name.clone(),
                cancel.clone(),
                gate.clone(),
            )
        });
        await_queued_archive_job(
            &executor,
            rx,
            gate,
            Some(cancel),
            Some("failed to restore archive checkpoint"),
        )
        .await?
    };
    let head = if remote_connection.is_some() {
        let deadline = Instant::now() + archive_git_command_timeout();
        read_remote_restore_head(&wt_project, &wt_repo, deadline, None, cx).await?
    } else {
        let deadline = Instant::now() + archive_git_command_timeout();
        read_local_restore_head(&wt_repo, deadline, None, cx).await?
    };
    anyhow::ensure!(
        head == row.original_commit_hash,
        "restored worktree HEAD is {head}, expected {}",
        row.original_commit_hash
    );
    if let Some(notice) = &notice {
        log::warn!("{notice}");
    }

    let created_at = match restored_created_at {
        Some(_) => restored_created_at,
        None => {
            let deadline = Instant::now() + archive_git_command_timeout();
            match read_restore_created_at(&wt_repo, &worktree_path, deadline, cx).await {
                Err(error) if is_archive_restore_timeout(&error) => return Err(error),
                result => result.log_err().flatten(),
            }
        }
    };
    if let Some(created_at) = created_at {
        let record = cx.update(|cx| {
            git_ui_core::created_worktrees::record_created_worktree(
                &worktree_path,
                remote_connection,
                created_at,
                cx,
            )
        });
        if let Err(error) = record.await {
            log::warn!("Failed to record created worktree {}: {error:#}", worktree_path.display());
        }
    }
    Ok((
        worktree_path,
        created_at.filter(|_| capture_identity),
        notice,
    ))
}

async fn finish_remote_archive_restore(
    row: &ArchivedGitWorktree,
    client: &Entity<RemoteClient>,
    worktree_path: &Path,
    git_dir: &Path,
    path_style: PathStyle,
    cancel: &async_channel::Receiver<()>,
    cx: &AsyncApp,
) -> Result<Option<String>> {
    let executor = cx.background_executor().clone();
    let worktree = remote_git_path(worktree_path, path_style)?;
    let git_dir = remote_git_path(git_dir, path_style)?;
    let head = row.original_commit_hash.as_str();
    let staged = row.staged_commit_hash.as_str();
    let unstaged = row.unstaged_commit_hash.as_str();
    for sha in [head, staged, unstaged] {
        anyhow::ensure!(
            matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid archive commit ID"
        );
    }

    let git_output = async |args: &[&str], input: Option<&[u8]>| {
        let mut command = remote_archive_git_command(client, worktree, git_dir, args, cx)?;
        let (output, input_result) = if let Some(input) = input {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("could not run Git on the remote host")?;
            let mut stdin = child
                .stdin
                .take()
                .context("remote Git command has no stdin")?;
            futures::join!(child.output(), async move { stdin.write_all(input).await })
        } else {
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("could not run Git on the remote host")?;
            (child.output().await, Ok(()))
        };
        Ok::<_, anyhow::Error>((
            output.context("could not read remote Git output")?,
            input_result,
        ))
    };
    let run_git = async |args: &[&str], input: Option<&[u8]>| -> Result<Vec<u8>> {
        let (output, input_result) = git_output(args, input).await?;
        anyhow::ensure!(
            output.status.success(),
            "remote Git failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        input_result.context("could not send input to remote Git")?;
        Ok(output.stdout)
    };
    let git_read = async |args: &[&str]| {
        await_cancelable(cancel, &executor, run_git(args, None)).await
    };
    let git_mutate = async |args: &[&str], input: Option<&[u8]>| {
        ensure_restore_active(cancel)?;
        await_bounded(&executor, run_git(args, input)).await
    };

    let index = git_read(&["rev-parse", "--path-format=absolute", "--git-path", "index"]).await?;
    let index = Path::new(std::str::from_utf8(&index)?.trim_end_matches(['\r', '\n']));
    anyhow::ensure!(
        path_style.normalize_separators(index)
            == path_style.normalize_separators(&path_style.join(git_dir, "index")),
        "remote Git uses an unexpected index"
    );

    let commits = git_read(&["rev-parse", "HEAD", &format!("{staged}^"), &format!("{unstaged}^")]).await?;
    anyhow::ensure!(
        std::str::from_utf8(&commits)?
            .lines()
            .eq([unstaged, head, staged]),
        "remote checkout HEAD or checkpoint history has changed"
    );
    let status = git_read(&[
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignored=matching",
        "--ignore-submodules=none",
    ]).await?;
    anyhow::ensure!(
        status.is_empty(),
        "refusing to apply the archive checkpoint to a modified remote worktree"
    );

    // The worktree was created from `unstaged`, so only merge the index here.
    // This avoids the stock server's destructive read-tree --reset -u path.
    git_mutate(&["read-tree", "-m", unstaged, staged], None).await?;
    git_read(&["diff-index", "--quiet", "--cached", staged, "--"]).await?;
    // Move the detached worktree HEAD only if it is still the checkpoint commit.
    git_mutate(&["update-ref", "--no-deref", "HEAD", head, unstaged], None).await?;

    let Some(branch_name) = &row.branch_name else {
        return Ok(None);
    };
    let branch = format!("refs/heads/{branch_name}");
    let reattach = async {
        anyhow::ensure!(!branch.contains('\0'), "invalid archive branch name");
        git_read(&["check-ref-format", &branch]).await?;
        let worktrees = git_read(&["worktree", "list", "--porcelain", "-z"]).await?;
        anyhow::ensure!(
            !worktrees
                .split(|byte| *byte == 0)
                .any(|field| field.strip_prefix(b"branch ") == Some(branch.as_bytes())),
            "the branch is already checked out in a worktree"
        );
        let (branch_status, input_result) = await_cancelable(
            cancel, &executor, git_output(&["show-ref", "--exists", &branch], None),
        ).await?;
        input_result.context("could not send input to remote Git")?;
        // Lock the branch and HEAD together so neither can change after its check.
        let branch_command = match branch_status.status.code() {
            Some(0) => "verify",
            Some(2) => "create",
            _ => anyhow::bail!(
                "could not check remote branch: {}",
                String::from_utf8_lossy(&branch_status.stderr).trim()
            ),
        };
        let input = format!(
            "start\0option no-deref\0{branch_command} {branch}\0{head}\0symref-update HEAD\0{branch}\0oid\0{head}\0commit\0"
        );
        let output = git_mutate(&["update-ref", "--stdin", "-z"], Some(input.as_bytes())).await?;
        anyhow::ensure!(
            std::str::from_utf8(&output)?
                .lines()
                .eq(["start: ok", "commit: ok"]),
            "remote Git did not acknowledge the branch transaction"
        );
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = reattach {
        ensure_restore_active(cancel)?;
        if is_archive_restore_timeout(&error) {
            return Err(error);
        }
        log::warn!("Could not reattach archive restore to {branch_name:?}: {error:#}");
        return Ok(Some(format!(
            "Restored at a detached HEAD. Git could not safely reattach branch {branch_name:?}."
        )));
    }
    let branch_users = match await_bounded(
        &executor, run_git(&["worktree", "list", "--porcelain", "-z"], None),
    ).await {
        Err(error) if is_archive_restore_timeout(&error) => return Err(error),
        result => result,
    };
    if !branch_users.is_ok_and(|worktrees| {
        worktrees
            .split(|byte| *byte == 0)
            .filter(|field| field.strip_prefix(b"branch ") == Some(branch.as_bytes()))
            .count()
            == 1
    }) {
        // Finish verifying the committed attachment even if the restore was canceled.
        let target = await_bounded(
            &executor, run_git(&["symbolic-ref", "--quiet", "--no-recurse", "HEAD"], None),
        ).await?;
        anyhow::ensure!(
            std::str::from_utf8(&target)?.trim_end_matches(['\r', '\n']) == branch,
            "restored HEAD changed before detaching"
        );
        await_bounded(&executor, run_git(&["update-ref", "--no-deref", "HEAD", head, head], None)).await?;
        return Ok(Some(format!(
            "Restored at a detached HEAD. Git could not safely reattach branch {branch_name:?}."
        )));
    }
    Ok(None)
}

fn remote_archive_git_command(
    client: &Entity<RemoteClient>,
    worktree: &str,
    git_dir: &str,
    args: &[&str],
    cx: &AsyncApp,
) -> Result<util::command::Command> {
    // The SSH command cannot consult the server's worktree trust state.
    let args = git_command_options(false)
        .map(str::to_owned)
        .chain(
            [
                "-C",
                worktree,
                "--git-dir",
                git_dir,
                "--work-tree",
                worktree,
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .chain(args.iter().map(|arg| (*arg).to_owned()))
        .collect::<Vec<_>>();
    let template = client.read_with(cx, |client, _| {
        client.build_command(
            Some("git".into()),
            &args,
            &Default::default(),
            None,
            None,
            Interactive::No,
        )
    })?;
    let mut command = new_command(template.program);
    command
        .args(template.args)
        .envs(template.env)
        .kill_on_drop(true);
    Ok(command)
}

fn remote_git_path(path: &Path, path_style: PathStyle) -> Result<&str> {
    let path_str = path.to_str().context("remote Git path is not UTF-8")?;
    anyhow::ensure!(path_style.is_absolute(path), "remote Git path is relative");
    anyhow::ensure!(
        !path_str.chars().any(|ch| ch.is_control()
            || (path_style.is_windows() && matches!(ch, '\u{2018}'..='\u{201f}'))),
        "remote Git path cannot be passed to the remote shell exactly"
    );
    Ok(path_str)
}

async fn read_remote_restore_worktrees(
    project: &Entity<Project>,
    repo: &Entity<Repository>,
    deadline: Instant,
    cancel: &async_channel::Receiver<()>,
    cx: &AsyncApp,
) -> Result<Vec<GitWorktree>> {
    let snapshot = repo.read_with(cx, |repo, _| repo.snapshot());
    read_remote_restore_git(
        project,
        &snapshot,
        &["worktree", "list", "--porcelain", "-z"],
        deadline,
        Some(cancel),
        |raw| parse_remote_restore_worktrees(raw, snapshot.path_style),
        cx,
    )
    .await
    .context("could not read remote worktree registrations")
}

fn parse_remote_restore_worktrees(raw: &[u8], path_style: PathStyle) -> Result<Vec<GitWorktree>> {
    let mut worktrees = parse_archive_worktrees(raw)?;
    for worktree in &worktrees {
        anyhow::ensure!(
            path_style.is_absolute(&worktree.path),
            "remote Git reported a non-absolute worktree path: {:?}",
            worktree.path
        );
    }
    if let Some(primary) = worktrees.first_mut() {
        primary.is_main = !primary.is_bare;
    }
    Ok(worktrees)
}

fn remote_worktree_path_matches(left: &Path, right: &Path, path_style: PathStyle) -> bool {
    path_style
        .strip_prefix(left, right)
        .is_ok_and(|suffix| suffix.as_os_str().is_empty())
}

async fn read_remote_restore_head(
    project: &Entity<Project>,
    repo: &Entity<Repository>,
    deadline: Instant,
    cancel: Option<&async_channel::Receiver<()>>,
    cx: &AsyncApp,
) -> Result<String> {
    let snapshot = repo.read_with(cx, |repo, _| repo.snapshot());
    read_remote_restore_git(
        project,
        &snapshot,
        &["rev-parse", "--verify", "HEAD"],
        deadline,
        cancel,
        parse_remote_restore_head,
        cx,
    )
    .await
    .context("could not resolve remote worktree HEAD")
}

fn parse_remote_restore_head(raw: &[u8]) -> Result<String> {
    let raw = std::str::from_utf8(raw)?;
    let head = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .context("invalid remote Git HEAD output")?;
    anyhow::ensure!(
        matches!(head.len(), 40 | 64)
            && head.bytes().all(|byte| byte.is_ascii_hexdigit())
            && head.bytes().any(|byte| byte != b'0'),
        "invalid remote Git HEAD output"
    );
    Ok(head.to_owned())
}

async fn read_remote_restore_git<T>(
    project: &Entity<Project>,
    snapshot: &RepositorySnapshot,
    args: &[&str],
    deadline: Instant,
    cancel: Option<&async_channel::Receiver<()>>,
    parse: impl FnOnce(&[u8]) -> Result<T>,
    cx: &AsyncApp,
) -> Result<T> {
    let result = await_restore_with_timeout(
        cx.background_executor(),
        archive_read_time_remaining(deadline)?,
        cancel,
        async {
            let client = project
                .read_with(cx, |project, _| project.remote_client())
                .context("remote repository has no connection")?;
            let worktree = remote_git_path(&snapshot.work_directory_abs_path, snapshot.path_style)?;
            let git_dir = remote_git_path(&snapshot.repository_dir_abs_path, snapshot.path_style)?;
            let mut command = remote_archive_git_command(&client, worktree, git_dir, args, cx)?;
            if let Some(cancel) = cancel {
                ensure_restore_active(cancel)?;
            }
            archive_read_time_remaining(deadline)?;
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("could not run Git on the remote host")?;
            let output = child.output().await.context("could not read remote Git output")?;
            archive_read_time_remaining(deadline)?;
            anyhow::ensure!(
                output.status.success(),
                "remote Git failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            parse(&output.stdout)
        },
    )
    .await;
    archive_read_time_remaining(deadline)?;
    if let Some(cancel) = cancel {
        ensure_restore_active(cancel)?;
    }
    result
}

async fn host_worktree_path(
    project: &Entity<Project>,
    path: &Path,
    cx: &AsyncApp,
) -> Result<Option<bool>> {
    project
        .read_with(cx, |project, cx| project.host_path_is_dir(path, cx))
        .context("unable to check worktree path on its host")?
        .await
}

#[cfg(any(test, feature = "test-support"))]
static FAIL_NEXT_RESTORE_CREATED_AT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(test, feature = "test-support"))]
pub fn fail_next_restore_created_at_for_test() {
    FAIL_NEXT_RESTORE_CREATED_AT.store(true, std::sync::atomic::Ordering::SeqCst);
}

async fn read_restore_created_at(
    repo: &Entity<Repository>,
    path: &Path,
    deadline: Instant,
    cx: &AsyncApp,
) -> Result<Option<SystemTime>> {
    #[cfg(any(test, feature = "test-support"))]
    if FAIL_NEXT_RESTORE_CREATED_AT.swap(false, std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("injected restore created_at lookup failure");
    }
    repo.read_with(cx, |repo, cx| {
        repo.archive_worktree_created_at(deadline, path.to_path_buf(), cx)
    })
    .await
}

async fn read_local_restore_head(
    repo: &Entity<Repository>,
    deadline: Instant,
    cancel: Option<async_channel::Receiver<()>>,
    cx: &mut AsyncApp,
) -> Result<String> {
    let gate = ArchiveJobStartGate::new();
    let rx = repo.update(cx, |repo, _| {
        repo.archive_local_head_sha(deadline, cancel.clone(), gate.clone())
    });
    await_queued_archive_read(
        cx.background_executor(),
        rx,
        gate,
        deadline,
        cancel.as_ref(),
        Some("could not resolve restored worktree HEAD"),
    )
    .await
}

async fn release_archive_link(
    store: &Entity<ThreadMetadataStore>,
    thread_id: ThreadId,
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let ownership = store
        .read_with(cx, |store, cx| {
            store.release_archived_worktree_link(thread_id, row.id, cx)
        })
        .await?;
    if ownership == ArchivedWorktreeLink::SoleOwner {
        let connection = cx.update(|cx| {
            remote_connection
                .cloned()
                .map(|options| restore_project_group_connection_options(options, cx))
                .transpose()
        })?;
        let executor = cx.background_executor().clone();
        let (main_repo, project) = await_bounded(
            &executor,
            find_or_create_repository_matching(&row.main_repo_path, connection.as_ref(), true, cx),
        )
        .await?;
        delete_archive_ref(&main_repo, &project, row.id, &row.unstaged_commit_hash, cx).await?;
        store
            .read_with(cx, |store, cx| store.delete_archived_worktree(row.id, cx))
            .await?;
    }
    Ok(())
}

async fn delete_archive_ref(
    repo: &Entity<Repository>,
    project: &Entity<Project>,
    archive_id: i64,
    expected_commit: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    let ref_name = archived_worktree_ref_name(archive_id);
    let executor = cx.background_executor().clone();
    if let Some(client) = project.read_with(cx, |project, _| project.remote_client()) {
        anyhow::ensure!(
            matches!(expected_commit.len(), 40 | 64)
                && expected_commit.bytes().all(|b| b.is_ascii_hexdigit())
                && expected_commit.bytes().any(|b| b != b'0'),
            "invalid expected commit for deleting {ref_name}"
        );
        let snapshot = repo.read_with(cx, |repo, _| repo.snapshot());
        let worktree = remote_git_path(&snapshot.work_directory_abs_path, snapshot.path_style)?;
        let git_dir = remote_git_path(&snapshot.repository_dir_abs_path, snapshot.path_style)?;
        let mut command = remote_archive_git_command(
            &client,
            worktree,
            git_dir,
            &[
                "update-ref",
                "--no-deref",
                "-d",
                "--",
                &ref_name,
                expected_commit,
            ],
            cx,
        )?;
        let output = await_bounded(&executor, async move {
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .context("could not run Git on the remote host")?;
            child
                .output()
                .await
                .context("could not read remote Git output")
        })
        .await?;
        if !output.status.success() {
            let error = || {
                format!(
                    "remote Git could not delete {ref_name}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            };
            if output.status.code() == Some(1) {
                let check = remote_archive_git_command(
                    &client,
                    worktree,
                    git_dir,
                    &["update-ref", "--no-deref", "--stdin", "-z"],
                    cx,
                )?;
                if await_bounded(
                    &executor,
                    verify_git_ref_absent(check, &ref_name, expected_commit.len()),
                )
                .await
                .with_context(error)?
                {
                    return Ok(());
                }
            }
            anyhow::bail!("{}", error());
        }
    } else {
        let gate = ArchiveJobStartGate::new();
        let rx = repo.update(cx, |repo, _| {
            repo.delete_local_ref_if_matches(ref_name, expected_commit.to_owned(), gate.clone())
        });
        await_queued_archive_job(&executor, rx, gate, None, None).await?;
    }
    Ok(())
}

/// Releases the thread's archive links and deletes refs only for sole owners.
pub async fn cleanup_thread_archived_worktrees(
    thread_id: ThreadId,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    let archived_worktrees = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await?;
    for expected in &archived_worktrees {
        let lock = store.update(cx, |store, _| store.archived_worktree_lock(expected.id));
        let _guard = lock.lock().await;
        if let Some(row) = current_linked_archive(&store, thread_id, expected, cx).await? {
            release_archive_link(&store, thread_id, &row, remote_connection, cx).await?;
        }
    }
    Ok(())
}

/// Collects every `Workspace` entity across all open `MultiWorkspace` windows.
pub fn all_open_workspaces(cx: &App) -> Vec<Entity<Workspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .flat_map(|multi_workspace| {
            multi_workspace
                .read(cx)
                .map(|multi_workspace| multi_workspace.workspaces().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect()
}

pub fn workspaces_for_archive(
    multi_workspace: Option<&Entity<MultiWorkspace>>,
    cx: &App,
) -> Vec<Entity<Workspace>> {
    let mut workspaces = multi_workspace
        .map(|multi_workspace| {
            multi_workspace
                .read(cx)
                .workspaces()
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for workspace in all_open_workspaces(cx) {
        if !workspaces.contains(&workspace) {
            workspaces.push(workspace);
        }
    }
    workspaces
}

fn current_app_state(cx: &mut AsyncApp) -> Option<Arc<AppState>> {
    cx.update(|cx| {
        all_open_workspaces(cx)
            .into_iter()
            .next()
            .map(|workspace| workspace.read(cx).app_state().clone())
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v2::schema as acp;
    use fs::{FakeFs, Fs as _};
    use git::repository::Worktree as GitWorktree;
    use gpui::{BorrowAppContext, TestAppContext};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use std::time::Duration;
    use workspace::{MultiWorkspace, PathList};

    use crate::thread_metadata_store::WorktreePaths;

    #[test]
    fn test_remote_archive_worktree_list_preserves_paths_and_checkout_kind() {
        let raw = b"worktree /repo.git\0bare\0\0\
                    worktree /linked with spaces\r\nand newline \0\
                    HEAD 1234567890123456789012345678901234567890\0\
                    detached\0locked reason\nwith newline\0\0";
        let worktrees = parse_remote_restore_worktrees(raw, PathStyle::Unix).unwrap();
        assert_eq!(worktrees.len(), 2);
        assert_eq!(worktrees[0].path.as_os_str(), "/repo.git");
        assert!(worktrees[0].is_bare);
        assert!(!worktrees[0].is_main);
        assert_eq!(
            worktrees[1].path.as_os_str(),
            "/linked with spaces\r\nand newline "
        );
        assert!(!worktrees[1].is_bare);
        assert!(!worktrees[1].is_main);

        let raw = b"worktree C:/main repo\0\
                    HEAD 0000000000000000000000000000000000000000\0\
                    branch refs/heads/main\0\0\
                    worktree C:/linked repo\0\
                    HEAD 1234567890123456789012345678901234567890\0\
                    branch refs/heads/topic\0prunable missing checkout\0\0";
        let worktrees = parse_remote_restore_worktrees(raw, PathStyle::Windows).unwrap();
        assert_eq!(worktrees.len(), 2);
        assert!(worktrees[0].is_main);
        assert!(!worktrees[0].is_bare);
        assert!(!worktrees[1].is_main);
        assert!(remote_worktree_path_matches(
            &worktrees[1].path,
            Path::new(r"C:\linked repo"),
            PathStyle::Windows,
        ));
        assert!(!remote_worktree_path_matches(
            &worktrees[1].path,
            Path::new(r"C:\linked repo\child"),
            PathStyle::Windows,
        ));
    }

    #[test]
    fn test_remote_archive_worktree_list_rejects_malformed_records() {
        let raw = b"worktree /repo.git\0bare\0\0";
        assert!(parse_remote_restore_worktrees(raw, PathStyle::Windows).is_err());
        for malformed in [
            b"".as_slice(),
            b"worktree /repo.git\0bare\0",
            b"worktree repo.git\0bare\0\0",
            b"worktree /repo\xff.git\0bare\0\0",
            b"worktree /repo.git\0bare\0unknown field\0\0",
            b"worktree /repo\0HEAD 1234567890123456789012345678901234567890\0\0",
        ] {
            assert!(parse_remote_restore_worktrees(malformed, PathStyle::Unix).is_err());
        }
    }

    #[test]
    fn test_remote_archive_head_requires_one_full_nonzero_object_id() {
        let sha1 = "1234567890123456789012345678901234567890";
        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_remote_restore_head(format!("{sha1}\n").as_bytes()).unwrap(),
            sha1
        );
        assert_eq!(
            parse_remote_restore_head(format!("{sha256}\r\n").as_bytes()).unwrap(),
            sha256
        );
        for malformed in [
            sha1.to_owned(),
            format!("{sha1}\n\n"),
            format!(" {sha1}\n"),
            format!("{sha1}\n{sha1}\n"),
            "0".repeat(40) + "\n",
            "z".repeat(40) + "\n",
        ] {
            assert!(parse_remote_restore_head(malformed.as_bytes()).is_err());
        }
    }

    #[test]
    fn test_archive_route_matches_ssh_arguments_and_rejects_unknown_targets() {
        let unknown = remote::SshConnectionOptions {
            host: "work.example".into(),
            username: Some("dev".into()),
            port: Some(22),
            ..Default::default()
        };
        let direct = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            args: Some(Vec::new()),
            ..unknown.clone()
        });
        let first = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            args: Some(vec!["-J".into(), "jump-a".into()]),
            ..unknown.clone()
        });
        let second = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            args: Some(vec!["-J".into(), "jump-b".into()]),
            ..unknown.clone()
        });
        let unknown = RemoteConnectionOptions::Ssh(unknown);
        assert_eq!(first.identity(), second.identity());
        assert!(!same_archive_route(Some(&first), Some(&second)));
        assert!(archive_root_owner_matches(Some(&first), Some(&second)));
        assert!(same_archive_route(Some(&first), Some(&first)));
        assert!(same_archive_route(Some(&direct), Some(&direct)));
        assert!(!same_archive_route(Some(&unknown), Some(&direct)));
        assert!(archive_root_owner_matches(Some(&unknown), Some(&direct)));
    }

    #[test]
    fn test_archive_routes_match_renamed_docker_by_identity_and_engine() {
        let docker = remote::DockerConnectionOptions {
            name: "work".into(),
            container_id: "container-id".into(),
            remote_user: "dev".into(),
            ..Default::default()
        };
        let archived = RemoteConnectionOptions::Docker(docker.clone());
        for (change, current, expected_match) in [
            (
                "name",
                remote::DockerConnectionOptions {
                    name: "renamed-work".into(),
                    ..docker.clone()
                },
                true,
            ),
            (
                "container ID",
                remote::DockerConnectionOptions {
                    container_id: "other-container-id".into(),
                    ..docker.clone()
                },
                false,
            ),
            (
                "remote user",
                remote::DockerConnectionOptions {
                    remote_user: "other-user".into(),
                    ..docker.clone()
                },
                false,
            ),
            (
                "engine",
                remote::DockerConnectionOptions {
                    use_podman: true,
                    ..docker
                },
                false,
            ),
        ] {
            let current = RemoteConnectionOptions::Docker(current);
            assert_eq!(
                same_archive_route(Some(&current), Some(&archived)),
                expected_match,
                "{change}: restore route",
            );
            assert_eq!(
                archive_route_matches_active(&archived, &current),
                expected_match,
                "{change}: active route",
            );
        }
    }

    #[test]
    fn test_archive_route_matches_active_transport_ignoring_connection_setup_options() {
        let direct = remote::SshConnectionOptions {
            host: "work.example".into(),
            args: Some(Vec::new()),
            ..Default::default()
        };
        let active = remote::SshConnectionOptions {
            args: None,
            connection_timeout: Some(30),
            password: Some("fixture password".into()),
            upload_binary_over_ssh: true,
            ..direct.clone()
        };
        let unresolved = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            unresolved_custom_route: true,
            ..direct.clone()
        });
        let custom = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            args: Some(vec!["-J".into(), "jump".into()]),
            ..direct.clone()
        });
        let forwarded = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            port_forwards: Some(vec![remote::SshPortForwardOption {
                local_host: None,
                local_port: 9000,
                remote_host: None,
                remote_port: 9001,
            }]),
            ..direct.clone()
        });
        let direct = RemoteConnectionOptions::Ssh(direct);
        let active = RemoteConnectionOptions::Ssh(active);
        assert!(archive_route_matches_active(&direct, &active));
        assert!(!archive_route_matches_active(&active, &direct));
        assert!(!archive_route_matches_active(&unresolved, &active));
        assert!(!archive_route_matches_active(&custom, &active));
        assert!(!archive_route_matches_active(&forwarded, &active));

        let docker = remote::DockerConnectionOptions {
            name: "work".into(),
            container_id: "container-id".into(),
            remote_user: "dev".into(),
            ..Default::default()
        };
        let active = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
            upload_binary_over_docker_exec: true,
            ..docker.clone()
        });
        let podman = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
            use_podman: true,
            ..docker.clone()
        });
        let renamed_docker = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
            name: "renamed-work".into(),
            ..docker.clone()
        });
        let thread = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: None,
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: None,
            title_override: None,
            updated_at: chrono::Utc::now(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[Path::new("/project")])),
            remote_connection: Some(RemoteConnectionOptions::Docker(docker.clone())),
            archived: false,
        };
        assert!(archive_route_matches_active(
            &RemoteConnectionOptions::Docker(docker),
            &active,
        ));
        assert!(!archive_route_matches_active(&podman, &active));
        assert!(archive_root_owner_matches(Some(&renamed_docker), Some(&active)));
        assert!(!archive_root_owner_matches(Some(&podman), Some(&active)));
        assert!(thread.matches_remote_connection(Some(&renamed_docker)));
        assert!(!thread.matches_remote_connection(Some(&podman)));
    }

    #[gpui::test]
    async fn test_created_worktrees_separate_docker_and_podman_routes(cx: &mut TestAppContext) {
        init_test(cx);
        let path = Path::new("/worktrees/project/feature/project");
        let docker = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
            name: "work".into(),
            container_id: "container-id".into(),
            remote_user: "dev".into(),
            ..Default::default()
        });
        let podman = RemoteConnectionOptions::Docker(remote::DockerConnectionOptions {
            use_podman: true,
            ..match &docker {
                RemoteConnectionOptions::Docker(options) => options.clone(),
                _ => unreachable!(),
            }
        });
        assert_eq!(docker.host_key(), "docker:dev@work:container-id");
        assert_eq!(podman.host_key(), "podman:dev@work:container-id");

        let docker_time = std::time::UNIX_EPOCH + Duration::from_secs(10);
        let podman_time = std::time::UNIX_EPOCH + Duration::from_secs(20);
        cx.update(|cx| {
            git_ui_core::created_worktrees::record_created_worktree(
                path,
                Some(&docker),
                docker_time,
                cx,
            )
        })
        .await
        .unwrap();
        cx.update(|cx| {
            git_ui_core::created_worktrees::record_created_worktree(
                path,
                Some(&podman),
                podman_time,
                cx,
            )
        })
        .await
        .unwrap();
        cx.update(|cx| {
            assert_eq!(
                git_ui_core::created_worktrees::recorded_created_at(path, Some(&docker), cx),
                Some(docker_time)
            );
            assert_eq!(
                git_ui_core::created_worktrees::recorded_created_at(path, Some(&podman), cx),
                Some(podman_time)
            );
        });

        cx.update(|cx| git_ui_core::created_worktrees::forget_created_worktree(path, Some(&docker), cx))
            .await
            .unwrap();
        cx.update(|cx| {
            assert!(git_ui_core::created_worktrees::recorded_created_at(path, Some(&docker), cx).is_none());
            assert_eq!(
                git_ui_core::created_worktrees::recorded_created_at(path, Some(&podman), cx),
                Some(podman_time)
            );
        });
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            // Use an isolated DB so parallel tests can't see each other's
            // created-worktree records.
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
    }

    async fn fake_worktree_created_at(fs: &FakeFs, worktree_path: &Path) -> SystemTime {
        crate::test_support::fake_worktree_created_at(fs, worktree_path).await
    }

    async fn record_zed_created_worktree(
        fs: &FakeFs,
        worktree_path: &Path,
        cx: &mut TestAppContext,
    ) {
        crate::test_support::record_zed_created_worktree(fs, worktree_path, None, cx).await
    }

    #[gpui::test]
    async fn test_local_archive_repository_lookup_skips_collab_guest(cx: &mut TestAppContext) {
        init_test(cx);

        let path = Path::new("/project");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path, json!({ ".git": {} })).await;
        fs.set_branch_name(&path.join(".git"), Some("main"));
        let collab = Project::test(fs, [path], cx).await;
        collab
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        collab.update(cx, |project, cx| {
            assert!(project.repositories(cx).values().any(|repo| {
                repo.read(cx).snapshot().work_directory_abs_path.as_ref() == path
            }));
            project.mark_as_collab_for_testing();
        });
        let _multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(collab.clone(), window, cx));

        let (_, project) = find_or_create_repository(path, None, &mut cx.to_async())
            .await
            .unwrap();
        assert!(project.read_with(cx, |project, _| project.is_local()));
    }

    #[gpui::test]
    async fn test_build_root_plan_returns_none_for_main_worktree(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        // The main worktree should NOT produce a root plan.
        workspace.read_with(cx, |_workspace, cx| {
            let plan = build_root_plan(
                Path::new("/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_none(),
                "build_root_plan should return None for a main worktree",
            );
        });
    }

    #[gpui::test]
    async fn test_build_root_plan_returns_some_for_linked_worktree(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, Path::new("/worktrees/project/feature/project"), cx).await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        workspace.read_with(cx, |_workspace, cx| {
            // The linked worktree SHOULD produce a root plan.
            let plan = build_root_plan(
                Path::new("/worktrees/project/feature/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_some(),
                "build_root_plan should return Some for a linked worktree",
            );
            let plan = plan.unwrap();
            assert_eq!(
                plan.root_path,
                PathBuf::from("/worktrees/project/feature/project")
            );
            assert_eq!(plan.main_repo_path, PathBuf::from("/project"));

            // The main worktree should still return None.
            let main_plan = build_root_plan(
                Path::new("/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                main_plan.is_none(),
                "build_root_plan should return None for the main worktree \
                 even when a linked worktree exists",
            );
        });
    }

    #[gpui::test]
    async fn test_build_root_plan_returns_none_for_external_linked_worktree(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/external-worktree"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

        let project = Project::test(
            fs.clone(),
            [Path::new("/project"), Path::new("/external-worktree")],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        workspace.read_with(cx, |_workspace, cx| {
            let plan = build_root_plan(
                Path::new("/external-worktree"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_none(),
                "build_root_plan should return None for a linked worktree \
                 outside the Zed-managed worktrees directory",
            );
        });
    }

    #[gpui::test]
    async fn test_build_root_plan_returns_none_for_unrecorded_linked_worktree_in_managed_directory(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        // Deliberately don't record the worktree in the created-worktrees
        // registry: it represents a worktree the user created manually.

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        workspace.read_with(cx, |_workspace, cx| {
            let plan = build_root_plan(
                Path::new("/worktrees/project/feature/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_none(),
                "build_root_plan should return None for a linked worktree Zed didn't create, \
                 even when it lives inside the Zed-managed worktrees directory",
            );
        });
    }

    #[gpui::test]
    async fn test_build_root_plan_with_custom_worktree_directory(cx: &mut TestAppContext) {
        init_test(cx);

        // Override the worktree_directory setting to a non-default location.
        // With main repo at /project and setting "../custom-worktrees", the
        // resolved base is /custom-worktrees/project.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.git.get_or_insert(Default::default()).worktree_directory =
                        Some("../custom-worktrees".to_string());
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature", "feature2"]);

        // Worktree inside the custom managed directory.
        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/custom-worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(
            &fs,
            Path::new("/custom-worktrees/project/feature/project"),
            cx,
        )
        .await;

        // Worktree outside the custom managed directory (at the default
        // `../worktrees` location, which is not what the setting says).
        // It is recorded as Zed-created so that the directory check, not
        // the registry, is what excludes it below.
        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature2/project"),
                ref_name: Some("refs/heads/feature2".into()),
                sha: "def456".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, Path::new("/worktrees/project/feature2/project"), cx)
            .await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/custom-worktrees/project/feature/project"),
                Path::new("/worktrees/project/feature2/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        workspace.read_with(cx, |_workspace, cx| {
            // Worktree inside the custom managed directory SHOULD be archivable.
            let plan = build_root_plan(
                Path::new("/custom-worktrees/project/feature/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_some(),
                "build_root_plan should return Some for a worktree inside \
                 the custom worktree_directory",
            );

            // Worktree at the default location SHOULD NOT be archivable
            // because the setting points elsewhere.
            let plan = build_root_plan(
                Path::new("/worktrees/project/feature2/project"),
                None,
                std::slice::from_ref(&workspace),
                cx,
            );
            assert!(
                plan.is_none(),
                "build_root_plan should return None for a worktree outside \
                 the custom worktree_directory, even if it would match the default",
            );
        });
    }

    #[gpui::test]
    async fn test_remove_root_deletes_directory_and_git_metadata(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, Path::new("/worktrees/project/feature/project"), cx).await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        // Build the root plan while the worktree is still loaded.
        let root = workspace
            .read_with(cx, |_workspace, cx| {
                build_root_plan(
                    Path::new("/worktrees/project/feature/project"),
                    None,
                    std::slice::from_ref(&workspace),
                    cx,
                )
            })
            .expect("should produce a root plan for the linked worktree");
        let checkpoint = root
            .worktree_repo
            .update(cx, |repo, _| repo.create_local_archive_checkpoint())
            .await
            .unwrap()
            .unwrap();

        assert!(
            fs.is_dir(Path::new("/worktrees/project/feature/project"))
                .await
        );

        // Remove the root.
        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, checkpoint, |_, _, _| true, cx).await)
        });
        assert!(task.await.expect("remove_root should succeed"));

        cx.run_until_parked();

        // The FakeFs directory should be gone.
        assert!(
            !fs.is_dir(Path::new("/worktrees/project/feature/project"))
                .await,
            "linked worktree directory should be removed from FakeFs"
        );
    }

    #[gpui::test]
    async fn test_worktree_archive_keeps_checkout_when_owner_disappears(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(ThreadMetadataStore::init_global);
        let fs = FakeFs::new(cx.executor());
        let main_path = Path::new("/project");
        let root_path = Path::new("/worktrees/project/feature/project");
        let git_dir = main_path.join(".git");
        fs.insert_tree(main_path, json!({ ".git": {} })).await;
        fs.set_branch_name(&git_dir, Some("main"));
        fs.insert_branches(&git_dir, &["main", "feature"]);
        fs.add_linked_worktree_for_repo(
            &git_dir,
            true,
            GitWorktree {
                path: root_path.to_path_buf(),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, root_path, cx).await;

        let project = Project::test(fs.clone(), [main_path, root_path], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |workspace, _| workspace.workspace().clone())
            .unwrap();
        cx.run_until_parked();
        let root = workspace
            .read_with(cx, |_, cx| {
                build_root_plan(root_path, None, std::slice::from_ref(&workspace), cx)
            })
            .unwrap();
        let store = cx.update(|cx| ThreadMetadataStore::global(cx));
        let thread_id = ThreadId::new();
        store.update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some(acp::SessionId::new("archive-owner")),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: None,
                    title_override: None,
                    updated_at: chrono::Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[root_path])),
                    remote_connection: None,
                    archived: true,
                },
                cx,
            );
        });
        let repo = root.worktree_repo.clone();
        let (release, wait) = async_channel::bounded::<()>(1);
        let gate = repo.update(cx, |repo, _| {
            repo.send_job("hold archive Git job", None, move |_, _| async move {
                wait.recv().await.unwrap();
            })
        });
        let persist =
            cx.update(|cx| cx.spawn(async move |cx| persist_worktree_state(&root, cx).await));
        cx.run_until_parked();
        assert!(repo.read_with(cx, |repo, _| {
            let jobs = repo.job_debug_queue().to_debug_value();
            jobs["entries"].as_array().unwrap().iter().any(|job| {
                job["description"].as_str() == Some("create_archive_checkpoint")
                    && job["status"].as_str() == Some("Pending")
            })
        }));
        store.update(cx, |store, cx| store.delete(thread_id, cx));
        release.send(()).await.unwrap();
        gate.await.unwrap();

        assert!(matches!(
            persist.await.unwrap(),
            PersistWorktreeStateOutcome::Kept
        ));
        let rows = store
            .read_with(cx, |store, cx| {
                store.get_archived_worktrees_for_thread(thread_id, cx)
            })
            .await
            .unwrap();
        assert!(rows.is_empty());
        assert!(fs.is_dir(root_path).await);
        fs.with_git_state(&git_dir, false, |state| {
            assert!(
                !state
                    .refs
                    .keys()
                    .any(|name| name.starts_with("refs/archived-worktrees/"))
            );
        })
        .unwrap();
    }

    #[gpui::test]
    async fn test_remove_root_succeeds_when_directory_already_gone(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, Path::new("/worktrees/project/feature/project"), cx).await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        let root = workspace
            .read_with(cx, |_workspace, cx| {
                build_root_plan(
                    Path::new("/worktrees/project/feature/project"),
                    None,
                    std::slice::from_ref(&workspace),
                    cx,
                )
            })
            .expect("should produce a root plan for the linked worktree");
        let checkpoint = root
            .worktree_repo
            .update(cx, |repo, _| repo.create_local_archive_checkpoint())
            .await
            .unwrap()
            .unwrap();

        // Manually remove the worktree directory from FakeFs before calling
        // remove_root, simulating the directory being deleted externally.
        fs.as_ref()
            .remove_dir(
                Path::new("/worktrees/project/feature/project"),
                fs::RemoveOptions {
                    recursive: true,
                    ignore_if_not_exists: false,
                },
            )
            .await
            .unwrap();
        assert!(
            !fs.as_ref()
                .is_dir(Path::new("/worktrees/project/feature/project"))
                .await
        );

        // remove_root should still succeed — fs.remove_dir with
        // ignore_if_not_exists handles NotFound, and git worktree remove
        // handles a missing working tree directory.
        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, checkpoint, |_, _, _| true, cx).await)
        });
        assert!(
            task.await
                .expect("remove_root should succeed even when directory is already gone")
        );
    }

    #[gpui::test]
    async fn test_remove_root_refuses_when_worktree_recreated_outside_zed(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

        // Record a creation time that doesn't match the directory on disk,
        // simulating a worktree that was removed and recreated outside Zed
        // after Zed recorded the original.
        let worktree_path = Path::new("/worktrees/project/feature/project");
        let actual_created_at = fake_worktree_created_at(&fs, worktree_path).await;
        cx.update(|cx| {
            git_ui_core::created_worktrees::record_created_worktree(
                worktree_path,
                None,
                actual_created_at + Duration::from_secs(1),
                cx,
            )
        })
        .await
        .unwrap();

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        let root = workspace
            .read_with(cx, |_workspace, cx| {
                build_root_plan(
                    Path::new("/worktrees/project/feature/project"),
                    None,
                    std::slice::from_ref(&workspace),
                    cx,
                )
            })
            .expect("should produce a root plan while the record exists");
        let checkpoint = root
            .worktree_repo
            .update(cx, |repo, _| repo.create_local_archive_checkpoint())
            .await
            .unwrap()
            .unwrap();

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, checkpoint, |_, _, _| true, cx).await)
        });
        let error = task
            .await
            .expect_err("remove_root should refuse to delete a recreated worktree");
        assert!(
            error.to_string().contains("not the worktree Zed created"),
            "unexpected error: {error:#}"
        );

        cx.run_until_parked();

        // The directory must be left untouched.
        assert!(
            fs.is_dir(Path::new("/worktrees/project/feature/project"))
                .await,
            "worktree directory should not be deleted on creation time mismatch"
        );

        // The stale record should be forgotten, so subsequent archival
        // attempts skip the worktree entirely.
        workspace.read_with(cx, |_workspace, cx| {
            assert!(
                git_ui_core::created_worktrees::recorded_created_at(worktree_path, None, cx)
                    .is_none(),
                "stale created-worktree record should be removed"
            );
            let plan = build_root_plan(worktree_path, None, std::slice::from_ref(&workspace), cx);
            assert!(
                plan.is_none(),
                "build_root_plan should return None after the stale record is removed"
            );
        });
    }

    async fn assert_remove_dir_failure(cx: &mut TestAppContext, partial: bool) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
        fs.set_branch_name(Path::new("/project/.git"), Some("main"));
        fs.insert_branches(Path::new("/project/.git"), &["main", "feature"]);

        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            GitWorktree {
                path: PathBuf::from("/worktrees/project/feature/project"),
                ref_name: Some("refs/heads/feature".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        record_zed_created_worktree(&fs, Path::new("/worktrees/project/feature/project"), cx).await;

        let project = Project::test(
            fs.clone(),
            [
                Path::new("/project"),
                Path::new("/worktrees/project/feature/project"),
            ],
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .read_with(cx, |mw, _cx| mw.workspace().clone())
            .unwrap();

        cx.run_until_parked();

        let root = workspace
            .read_with(cx, |_workspace, cx| {
                build_root_plan(
                    Path::new("/worktrees/project/feature/project"),
                    None,
                    std::slice::from_ref(&workspace),
                    cx,
                )
            })
            .expect("should produce a root plan for the linked worktree");
        // Make deleting the worktree directory fail, while leaving the
        // worktree itself intact so the created-by-Zed verification passes.
        let worktree_path = Path::new("/worktrees/project/feature/project");
        fs.insert_file(worktree_path.join("untracked"), b"WIP".to_vec())
            .await;
        if partial {
            fs.set_partial_remove_dir_error(
                worktree_path,
                "untracked",
                "simulated remove_dir failure".into(),
            );
        } else {
            fs.set_remove_dir_error(worktree_path, "simulated remove_dir failure".into());
        }

        let checkpoint = root
            .worktree_repo
            .update(cx, |repo, _| repo.create_local_archive_checkpoint())
            .await
            .unwrap()
            .unwrap();
        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, checkpoint, |_, _, _| true, cx).await)
        });
        let result = task.await;

        assert!(
            result.is_err(),
            "remove_root should return an error when fs.remove_dir fails"
        );
        let error = result.unwrap_err();
        assert_eq!(error.is::<WorktreeRemovalUncertain>(), partial);
        let error_message = format!("{error:#}");
        assert!(
            error_message.contains("failed to delete worktree directory"),
            "error should mention the directory deletion failure, got: {error_message}"
        );

        cx.run_until_parked();

        // After rollback, the worktree should be re-added to the project.
        let has_worktree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .any(|wt| wt.read(cx).abs_path().as_ref() == worktree_path)
        });
        if partial {
            assert!(
                !has_worktree,
                "a partially removed worktree must stay detached"
            );
            assert!(!fs.is_file(&worktree_path.join("untracked")).await);
        } else {
            assert!(
                has_worktree,
                "rollback should have re-added the worktree to the project"
            );
            assert_eq!(
                fs.load(&worktree_path.join("untracked")).await.unwrap(),
                "WIP"
            );
        }
    }

    #[gpui::test]
    async fn test_remove_root_returns_error_and_rolls_back_on_remove_dir_failure(
        intact_cx: &mut TestAppContext,
        partial_cx: &mut TestAppContext,
    ) {
        assert_remove_dir_failure(intact_cx, false).await;
        assert_remove_dir_failure(partial_cx, true).await;
    }
}
