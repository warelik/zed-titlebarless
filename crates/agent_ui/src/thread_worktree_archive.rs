use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context as _, Result, anyhow};
use futures::StreamExt;
use gpui::{App, AsyncApp, Entity, Task};
use project::{
    LocalProjectFlags, Project, WorktreeId,
    git_store::{
        Repository, WorktreeRemovalUncertain, WorktreeRemovalVetoed, worktrees_directory_for_repo,
    },
    project_settings::ProjectSettings,
};
use remote::RemoteConnectionOptions;
use settings::Settings;
use util::{ResultExt, paths::PathStyle};
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    terminal_thread_metadata_store::terminal_remote_route_is_known,
    thread_metadata_store::{ArchivedGitWorktree, ThreadId, ThreadMetadataStore},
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

pub fn same_archive_route(
    left: Option<&RemoteConnectionOptions>,
    right: Option<&RemoteConnectionOptions>,
) -> bool {
    if left.map(RemoteConnectionOptions::identity) != right.map(RemoteConnectionOptions::identity)
        || !terminal_remote_route_is_known(left)
        || !terminal_remote_route_is_known(right)
    {
        return false;
    }
    match (left, right) {
        (Some(RemoteConnectionOptions::Ssh(left)), Some(RemoteConnectionOptions::Ssh(right))) => {
            left.args.as_deref().unwrap_or_default() == right.args.as_deref().unwrap_or_default()
                && left.port_forwards.as_deref().unwrap_or_default()
                    == right.port_forwards.as_deref().unwrap_or_default()
        }
        (
            Some(RemoteConnectionOptions::Docker(left)),
            Some(RemoteConnectionOptions::Docker(right)),
        ) => left.name == right.name && left.use_podman == right.use_podman,
        _ => true,
    }
}

/// Transport options can identify different routes to the same physical root.
pub fn archive_root_owner_matches(
    owner: Option<&RemoteConnectionOptions>,
    root: Option<&RemoteConnectionOptions>,
) -> bool {
    owner.map(RemoteConnectionOptions::identity) == root.map(RemoteConnectionOptions::identity)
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
                    target.project == candidate.project && target.worktree_id == candidate.worktree_id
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
                workspace.read(cx).project().read(cx).remote_connection_options(cx),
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

    let result = remove_root_after_worktree_removal(root, release_tasks, can_remove, cx).await;
    if !matches!(&result, Ok(true)) {
        let uncertainty = result
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<WorktreeRemovalUncertain>());
        let directory_failed = matches!(uncertainty, Some(WorktreeRemovalUncertain::Directory(_)));
        if (uncertainty.is_none() || directory_failed)
            && let Some((fs, original)) = original
            && reattach_surviving_root(root, fs.as_ref(), &original, cx).await
            && directory_failed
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
    let receiver = root.worktree_repo.update(cx, |repo: &mut Repository, _cx| {
        repo.worktree_created_at(root.root_path.clone())
    });
    let created_at = receiver
        .await
        .map_err(|_| anyhow!("worktree creation time check was canceled"))?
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
        repo.remove_worktree_guarded(root.root_path.clone(), root.recorded_created_at, move |cx| {
            can_remove(&root, RootRemovalStage::Delete, cx)
        })
    });
    let result = receiver
        .await
        .context("git worktree metadata cleanup was canceled")
        .context(WorktreeRemovalUncertain::Unknown)?;
    // `project` may be a live workspace project or a temporary one created
    // by `find_or_create_repository`. In the temporary case we must keep it
    // alive until the repo removes the worktree
    drop(project);
    if result.as_ref().is_err_and(|error| error.is::<WorktreeRemovalVetoed>()) {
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
                let actual = project.read(cx).remote_connection_options(cx);
                let wanted = remote_connection_owned.as_ref();
                if !same_archive_route(actual, wanted) && !(restore && actual == wanted) {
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
                if !remote::has_active_connection(&connection, cx) {
                    anyhow::bail!("cannot open repository on disconnected remote machine");
                }
                Ok(remote_connection::connect_reusing_pool(connection, cx))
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
    fs: &dyn fs::Fs,
    original: &[(PathBuf, fs::Metadata)],
    cx: &mut AsyncApp,
) -> bool {
    if !worktree_root_is_unchanged(root, fs, original, cx).await {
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

async fn worktree_root_is_unchanged(
    root: &RootPlan,
    fs: &dyn fs::Fs,
    original: &[(PathBuf, fs::Metadata)],
    cx: &mut AsyncApp,
) -> bool {
    let receiver = root.worktree_repo.update(cx, |repo, _cx| {
        repo.worktree_created_at(root.root_path.clone())
    });
    if !matches!(receiver.await, Ok(Ok(Some(created_at))) if created_at == root.recorded_created_at) {
        return false;
    }
    snapshot_worktree(fs, &root.root_path)
        .await
        .log_err()
        .is_some_and(|current| current == original)
}

async fn snapshot_worktree(
    fs: &dyn fs::Fs,
    root: &Path,
) -> Result<Vec<(PathBuf, fs::Metadata)>> {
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

/// Saves the worktree's full git state so it can be restored later.
///
/// This creates two detached commits (via [`create_archive_checkpoint`] on
/// the `GitRepository` trait) that capture the staged and unstaged state
/// without moving any branch ref. The commits are:
///   - "WIP staged": a tree matching the current index, parented on HEAD
///   - "WIP unstaged": a tree with all files (including untracked),
///     parented on the staged commit
///
/// After creating the commits, this function:
///   1. Records the commit SHAs, branch name, and paths in a DB record.
///   2. Links every thread referencing this worktree to that record.
///   3. Creates a git ref on the main repo to prevent GC of the commits.
///
/// On success, returns the archived worktree DB row ID for rollback.
pub async fn persist_worktree_state(root: &RootPlan, cx: &mut AsyncApp) -> Result<i64> {
    let worktree_repo = root.worktree_repo.clone();

    let original_commit_hash = worktree_repo
        .update(cx, |repo, _cx| repo.head_sha())
        .await
        .map_err(|_| anyhow!("head_sha canceled"))?
        .context("failed to read original HEAD SHA")?
        .context("HEAD SHA is None")?;

    // Create two detached WIP commits without moving the branch.
    let checkpoint_rx = worktree_repo.update(cx, |repo, _cx| repo.create_archive_checkpoint());
    let (staged_commit_hash, unstaged_commit_hash) = checkpoint_rx
        .await
        .map_err(|_| anyhow!("create_archive_checkpoint canceled"))?
        .context("failed to create archive checkpoint")?;

    // Create DB record
    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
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
                staged_commit_hash.clone(),
                unstaged_commit_hash.clone(),
                original_commit_hash.clone(),
                cx,
            )
        })
        .await
        .context("failed to create archived worktree DB record")?;

    // Link all threads on this worktree to the archived record
    let thread_ids: Vec<ThreadId> = store.read_with(cx, |store, _cx| {
        store
            .entries()
            .filter(|thread| {
                same_archive_route(
                    thread.remote_connection.as_ref(),
                    root.remote_connection.as_ref(),
                ) && thread
                    .folder_paths()
                    .paths()
                    .iter()
                    .any(|p| p.as_path() == root.root_path)
            })
            .map(|thread| thread.thread_id)
            .collect()
    });

    for thread_id in &thread_ids {
        let link_result = store
            .read_with(cx, |store, cx| {
                store.link_thread_to_archived_worktree(*thread_id, archived_worktree_id, cx)
            })
            .await;
        if let Err(error) = link_result {
            rollback_archive_row(archived_worktree_id, cx).await;
            return Err(error.context("failed to link thread to archived worktree"));
        }
    }

    // Create git ref on main repo to prevent GC of the detached commits.
    // This is fatal: without the ref, git gc will eventually collect the
    // WIP commits and a later restore will silently fail.
    let ref_name = archived_worktree_ref_name(archived_worktree_id);
    let rx = main_repo.update(cx, |repo, _cx| {
        repo.update_ref(ref_name.clone(), unstaged_commit_hash.clone())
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
    // See note in `remove_root_after_worktree_removal`: this may be a live
    // or temporary project; dropping only matters in the temporary case.
    drop(_temp_project);

    Ok(archived_worktree_id)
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
    let rx = repo.update(cx, |repo, _cx| repo.delete_ref(archived_worktree_ref_name(id)));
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

/// Restores a previously archived worktree back to disk from its DB record.
///
/// Creates the git worktree at the original commit (the branch never moved
/// during archival since WIP commits are detached), switches to the branch,
/// then uses [`restore_archive_checkpoint`] to reconstruct the staged/
/// unstaged state from the WIP commit trees.
pub async fn restore_worktree_via_git(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    restore_worktree(row, remote_connection, false, || false, cx).await
}

/// Let an in-flight git operation finish before deciding whether to clean up
/// the new checkout or keep the restored checkpoint.
pub async fn restore_archived_worktree(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let row = row.clone();
    let remote_connection = remote_connection.cloned();
    let worktree_lock = cx.update(|cx| {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, _| store.archived_worktree_lock(row.id))
    });
    let (result_tx, result_rx) = futures::channel::oneshot::channel();
    cx.spawn(async move |cx| {
        let _worktree_guard = worktree_lock.lock().await;
        let result = restore_worktree(&row, remote_connection.as_ref(), true, || false, cx).await;
        if let Err(Err(error)) = result_tx.send(result) {
            log::error!("Could not finish restoring archived worktree: {error:#}");
        }
    })
    .detach();
    result_rx.await.context("worktree restoration was canceled")?
}

async fn restore_worktree(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    record_completion: bool,
    cancelled: impl Fn() -> bool,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    if let Some(restored_path) = &row.restored_path {
        return Ok(restored_path.clone());
    }

    let (main_repo, _temp_project) =
        find_or_create_repository_matching(&row.main_repo_path, remote_connection, true, cx)
            .await?;

    let fs = current_app_state(cx).context("no app state available")?.fs.clone();
    let mut worktree_path = row.worktree_path.clone();
    if remote_connection.is_none()
        && fs.metadata(&worktree_path).await?.is_some()
    {
        anyhow::bail!(
            "refusing to restore archive checkpoint over existing worktree '{}'; \
             remove or move the existing tree and retry restore",
            worktree_path.display()
        );
    }

    if remote_connection.is_none() {
        let worktrees = main_repo
            .update(cx, |repo, _cx| repo.worktrees())
            .await
            .map_err(|_| anyhow!("reading stale worktree registrations was canceled"))??;
        if worktrees.iter().any(|worktree| worktree.path == worktree_path) {
            let original_name = worktree_path.file_name().context("worktree path has no name")?;
            let mut free_path = None;
            for attempt in 1..=1000 {
                let mut name = original_name.to_owned();
                name.push("-restored");
                if attempt > 1 {
                    name.push(format!("-{attempt}"));
                }
                let candidate = worktree_path.with_file_name(name);
                if worktrees.iter().all(|worktree| worktree.path != candidate)
                    && fs.metadata(&candidate).await?.is_none()
                {
                    free_path = Some(candidate);
                    break;
                }
            }
            worktree_path = free_path.context("no free replacement path for archived worktree")?;
        }
    }

    anyhow::ensure!(!cancelled(), "worktree restoration was canceled");
    // Git adds the checkout without --force, so a non-empty path or stale
    // registration also fails safely on the remote host or after the check.
    let rx = main_repo.update(cx, |repo, _cx| {
        repo.create_worktree_detached(worktree_path.clone(), row.original_commit_hash.clone())
    });
    rx.await
        .map_err(|_| anyhow!("worktree creation was canceled"))?
        .context("failed to create worktree")?;

    let created_at = if remote_connection.is_none() {
        main_repo
            .update(cx, |repo, _| repo.worktree_created_at(worktree_path.clone()))
            .await
            .ok()
            .and_then(|result| result.log_err())
            .flatten()
    } else {
        None
    };
    let result = async {
        anyhow::ensure!(!cancelled(), "worktree restoration was canceled");
        complete_worktree_restore(
            row,
            &main_repo,
            &worktree_path,
            remote_connection,
            record_completion,
            cancelled,
            cx,
        )
        .await
    }
    .await;
    if result.is_err() {
        if let Some(created_at) = created_at {
            remove_new_worktree_on_error(&main_repo, &worktree_path, created_at, cx).await;
        }
    }
    result.map(|()| worktree_path)
}

async fn complete_worktree_restore(
    row: &ArchivedGitWorktree,
    main_repo: &Entity<Repository>,
    worktree_path: &Path,
    remote_connection: Option<&RemoteConnectionOptions>,
    record_completion: bool,
    cancelled: impl Fn() -> bool,
    cx: &mut AsyncApp,
) -> Result<()> {
    let (wt_repo, _temp_wt_project) =
        find_or_create_repository_matching(worktree_path, remote_connection, true, cx).await?;
    if let Some(branch_name) = &row.branch_name {
        if remote_connection.is_some() {
            // Remote worktree checkout has no detach RPC. Inspect the branch
            // tip before switching so a moved branch never receives the
            // archived checkpoint on top of its newer HEAD.
            let branches = wt_repo
                .update(cx, |repo, _cx| repo.branches())
                .await
                .map_err(|error| anyhow!("{error}"))??;
            let branch = branches
                .branches
                .iter()
                .find(|branch| branch.name() == branch_name);
            match branch {
                Some(branch) if branch.most_recent_commit.as_ref().is_some_and(|commit| {
                    commit.sha.as_ref() == row.original_commit_hash.as_str()
                }) => {
                    wt_repo
                        .update(cx, |repo, _cx| repo.change_branch(branch_name.clone()))
                        .await
                        .map_err(|error| anyhow!("{error}"))??;
                }
                Some(branch) => {
                    let Some(sha) = branch.most_recent_commit.as_ref() else {
                        anyhow::bail!(
                            "could not determine remote branch '{branch_name}' tip before restore"
                        );
                    };
                    log::info!(
                        "Remote branch '{branch_name}' moved from {} to {sha}; keeping restored worktree detached at {}",
                        row.original_commit_hash,
                        row.original_commit_hash,
                    );
                }
                None => {
                    wt_repo
                        .update(cx, |repo, _cx| repo.create_branch(branch_name.clone(), None))
                        .await
                        .map_err(|error| anyhow!("{error}"))??;
                }
            }
        } else {
        // Attempt to check out the branch the worktree was previously on.
        let checkout_result = wt_repo
            .update(cx, |repo, _cx| repo.change_branch(branch_name.clone()))
            .await;

        match checkout_result.map_err(|e| anyhow!("{e}")).flatten() {
            Ok(()) => {
                // Branch checkout succeeded. Check whether the branch has moved since
                // we archived the worktree, by comparing HEAD to the expected SHA.
                let head_sha = wt_repo
                    .update(cx, |repo, _cx| repo.head_sha())
                    .await
                    .map_err(|e| anyhow!("{e}"))
                    .and_then(|r| r);

                match head_sha {
                    Ok(Some(sha)) if sha == row.original_commit_hash => {
                        // Branch still points at the original commit; we're all done!
                    }
                    Ok(Some(sha)) => {
                        // The branch has moved. We don't want to restore the worktree to
                        // a different filesystem state, so checkout the original commit
                        // in detached HEAD state.
                        log::info!(
                            "Branch '{branch_name}' has moved since archival (now at {sha}); \
                             restoring worktree in detached HEAD at {}",
                            row.original_commit_hash
                        );
                        let detach_result = main_repo
                            .update(cx, |repo, _cx| {
                                repo.checkout_branch_in_worktree(
                                    row.original_commit_hash.clone(),
                                    worktree_path.to_path_buf(),
                                    false,
                                )
                            })
                            .await;

                        if let Err(error) = detach_result.map_err(|e| anyhow!("{e}")).flatten() {
                            log::warn!(
                                "Failed to detach HEAD at {}: {error:#}",
                                row.original_commit_hash
                            );
                        }
                    }
                    Ok(None) => {
                        log::warn!(
                            "head_sha unexpectedly returned None after checking out \"{branch_name}\"; \
                             proceeding in current HEAD state."
                        );
                    }
                    Err(error) => {
                        log::warn!(
                            "Failed to read HEAD after checking out \"{branch_name}\": {error:#}"
                        );
                    }
                }
            }
            Err(checkout_error) => {
                // We weren't able to check out the branch, most likely because it was deleted.
                // This is fine; users will often delete old branches! We'll try to recreate it.
                log::debug!(
                    "change_branch('{branch_name}') failed: {checkout_error:#}, trying create_branch"
                );
                let create_result = wt_repo
                    .update(cx, |repo, _cx| {
                        repo.create_branch(branch_name.clone(), None)
                    })
                    .await;

                if let Err(error) = create_result.map_err(|e| anyhow!("{e}")).flatten() {
                    log::warn!(
                        "Failed to create branch '{branch_name}': {error:#}; \
                         restored worktree will be in detached HEAD state."
                    );
                }
            }
        }
        }
    }

    anyhow::ensure!(!cancelled(), "worktree restoration was canceled");
    // Restore the staged/unstaged state from the WIP commit trees.
    // read-tree --reset -u applies the unstaged tree (including deletions)
    // to the working directory, then a bare read-tree sets the index to
    // the staged tree without touching the working directory.
    let restore_rx = wt_repo.update(cx, |repo, _cx| {
        repo.restore_archive_checkpoint(
            row.staged_commit_hash.clone(),
            row.unstaged_commit_hash.clone(),
        )
    });
    restore_rx
        .await
        .map_err(|_| anyhow!("restore_archive_checkpoint canceled"))
        .and_then(|r| r)
        .context("failed to restore archive checkpoint")?;

    if record_completion {
        let store = cx.update(|cx| ThreadMetadataStore::global(cx));
        let recorded = store
            .read_with(cx, |store, cx| {
                store.mark_archived_worktree_restored(row.id, worktree_path.to_path_buf(), cx)
            })
            .await
            .context("failed to persist restored worktree path")?;
        anyhow::ensure!(
            recorded,
            "archived worktree was restored concurrently at another path"
        );
    }

    git_ui_core::created_worktrees::record_created_worktree_for_repo(
        &wt_repo,
        worktree_path,
        remote_connection,
        cx,
    )
    .await;

    Ok(())
}

async fn remove_new_worktree_on_error(
    main_repo: &Entity<Repository>,
    worktree_path: &Path,
    created_at: SystemTime,
    cx: &mut AsyncApp,
) {
    let current = main_repo
        .update(cx, |repo, _| repo.worktree_created_at(worktree_path.to_path_buf()))
        .await;
    if !matches!(current, Ok(Ok(Some(current))) if current == created_at) {
        return;
    }
    let rx = main_repo.update(cx, |repo, _cx| {
        repo.remove_worktree(worktree_path.to_path_buf(), true)
    });
    rx.await.ok().and_then(|r| r.log_err());
}

/// Deletes the archive ref before dropping its database record.
pub async fn cleanup_archived_worktree_record(
    row: &ArchivedGitWorktree,
    remote_connection: Option<&RemoteConnectionOptions>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let worktree_lock = cx.update(|cx| {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, _| store.archived_worktree_lock(row.id))
    });
    let _worktree_guard = worktree_lock.lock().await;
    let (main_repo, _temp_project) =
        find_or_create_repository_matching(&row.main_repo_path, remote_connection, true, cx)
            .await?;
    let ref_name = archived_worktree_ref_name(row.id);
    let rx = main_repo.update(cx, |repo, _cx| repo.delete_ref(ref_name));
    rx.await.context("archive ref deletion was canceled")??;

    let store = cx.update(|cx| ThreadMetadataStore::global(cx));
    store
        .read_with(cx, |store, cx| store.delete_archived_worktree(row.id, cx))
        .await
}

/// Cleans up all archived worktree data associated with a thread being deleted.
///
/// This unlinks the thread from all its archived worktrees and, for any
/// archived worktree that is no longer referenced by any other thread,
/// deletes the git ref and DB records.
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

    for row in &archived_worktrees {
        let released_shared_link = store
            .read_with(cx, |store, cx| {
                store.release_archived_worktree_link_if_shared(thread_id, row.id, cx)
            })
            .await?;
        if !released_shared_link {
            cleanup_archived_worktree_record(row, remote_connection, cx).await?;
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
    use fs::{FakeFs, Fs as _};
    use git::repository::Worktree as GitWorktree;
    use gpui::{BorrowAppContext, TestAppContext};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use std::time::Duration;
    use workspace::MultiWorkspace;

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

        assert!(
            fs.is_dir(Path::new("/worktrees/project/feature/project"))
                .await
        );

        // Remove the root.
        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, |_, _, _| true, cx).await)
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
            cx.spawn(async move |cx| remove_root(&root, |_, _, _| true, cx).await)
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

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, |_, _, _| true, cx).await)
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

        let task = cx.update(|cx| {
            cx.spawn(async move |cx| remove_root(&root, |_, _, _| true, cx).await)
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
            assert!(!has_worktree, "a partially removed worktree must stay detached");
            assert!(!fs.is_file(&worktree_path.join("untracked")).await);
        } else {
            assert!(
                has_worktree,
                "rollback should have re-added the worktree to the project"
            );
            assert_eq!(fs.load(&worktree_path.join("untracked")).await.unwrap(), "WIP");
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
