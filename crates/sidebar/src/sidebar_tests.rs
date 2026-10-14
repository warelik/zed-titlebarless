use super::*;
use acp_thread::{AcpThread, PermissionOptions, StubAgentConnection};
use agent::ThreadStore;
use agent_client_protocol::{v1::schema as acp_v1, v2::schema as acp_v2};
use agent_settings::AgentSettings;
use agent_ui::{
    ThreadId,
    terminal_thread_metadata_store::{
        TerminalThreadMetadata, TerminalThreadMetadataStore, TestTerminalMetadataDbName,
    },
    test_support::{
        active_session_id, active_thread_id, open_thread_with_connection,
        open_thread_with_custom_connection, send_message,
    },
    thread_metadata_store::{ArchivedGitWorktree, ThreadMetadata, WorktreePaths},
};
use chrono::DateTime;
use fs::{FakeFs, Fs};
use git_ui_core::worktree_labels::WorkspaceMenuWorktreeLabel;
use gpui::{
    AnyView, App, Bounds, Corners, Decorations, Hsla, Point, Rgba, ScaledPixels, TestAppContext,
    Tiling, UpdateGlobal, VisualTestContext, point,
};
use platform_title_bar::PlatformTitleBar;
use pretty_assertions::assert_eq;
use project::AgentId;
use settings::{
    FontSize, Settings, SettingsStore, SidebarDockPosition, TitleBarVisibility, UiDensity,
};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use util::{path_list::PathList, rel_path::rel_path};
use workspace::{
    dock::{DockPosition, PanelEvent, test::TestPanel},
    item::test::{TestItem, TestProjectItem},
};

fn close_terminal_from_sidebar(
    sidebar: &Entity<Sidebar>,
    terminal_id: TerminalId,
    cx: &mut VisualTestContext,
) {
    let (metadata, workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("terminal should be visible in sidebar")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &workspace, window, cx);
    });
}

enum TerminalCloseSource {
    Sidebar,
    AgentPanel,
}

impl TerminalCloseSource {
    fn close(
        &self,
        sidebar: &Entity<Sidebar>,
        panel: &Entity<AgentPanel>,
        terminal_id: TerminalId,
        cx: &mut VisualTestContext,
    ) {
        match self {
            Self::Sidebar => close_terminal_from_sidebar(sidebar, terminal_id, cx),
            Self::AgentPanel => panel.update(cx, |panel, cx| {
                panel.emit_test_terminal_close(terminal_id, cx);
            }),
        }
    }
}

fn use_unique_metadata_databases(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_TEST_DATABASE: AtomicUsize = AtomicUsize::new(0);
    let test_database_id = NEXT_TEST_DATABASE.fetch_add(1, Ordering::SeqCst);
    cx.update(|cx| {
        cx.set_global(agent_ui::thread_metadata_store::TestMetadataDbName(
            format!("SIDEBAR_THREAD_METADATA_{test_database_id}"),
        ));
        cx.set_global(TestTerminalMetadataDbName(format!(
            "SIDEBAR_TERMINAL_THREAD_METADATA_{test_database_id}"
        )));
    });
}

fn set_max_idle_retained_threads(max_idle_retained_threads: usize, cx: &mut App) {
    AgentSettings::override_global(
        AgentSettings {
            max_idle_retained_threads,
            ..AgentSettings::get_global(cx).clone()
        },
        cx,
    );
}

fn init_test(cx: &mut TestAppContext) {
    use_unique_metadata_databases(cx);
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        // Use an isolated DB so parallel tests can't see each other's
        // persisted records (e.g. created-worktree records).
        cx.set_global(db::AppDatabase::test_new());
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        TerminalThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });
}

#[track_caller]
fn assert_active_thread(sidebar: &Sidebar, session_id: &acp::SessionId, msg: &str) {
    let active = sidebar.active_entry.as_ref();
    let matches = active.is_some_and(|entry| {
        matches!(entry, ActiveEntry::Thread { session_id: Some(active_session_id), .. } if active_session_id == session_id)
            || sidebar.contents.entries.iter().any(|list_entry| {
                matches!(list_entry, ListEntry::Thread(t)
                    if t.metadata.session_id.as_ref() == Some(session_id)
                        && entry.matches_entry(list_entry))
            })
    });
    assert!(
        matches,
        "{msg}: expected active_entry for session {session_id:?}, got {:?}",
        active,
    );
}

#[track_caller]
fn is_active_session(sidebar: &Sidebar, session_id: &acp::SessionId) -> bool {
    let thread_id = sidebar
        .contents
        .entries
        .iter()
        .find_map(|entry| match entry {
            ListEntry::Thread(t) if t.metadata.session_id.as_ref() == Some(session_id) => {
                Some(t.metadata.thread_id)
            }
            _ => None,
        });
    match thread_id {
        Some(tid) => {
            matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { thread_id, .. }) if *thread_id == tid)
        }
        // Thread not in sidebar entries — can't confirm it's active.
        None => false,
    }
}

#[track_caller]
fn assert_active_draft(sidebar: &Sidebar, workspace: &Entity<Workspace>, msg: &str) {
    assert!(
        matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { workspace: ws, .. }) if ws == workspace),
        "{msg}: expected active_entry to be Draft for workspace {:?}, got {:?}",
        workspace.entity_id(),
        sidebar.active_entry,
    );
}

fn has_thread_entry(sidebar: &Sidebar, session_id: &acp::SessionId) -> bool {
    sidebar
        .contents
        .entries
        .iter()
        .any(|entry| matches!(entry, ListEntry::Thread(t) if t.metadata.session_id.as_ref() == Some(session_id)))
}

#[track_caller]
fn assert_project_header_has_threads(
    sidebar: &Entity<Sidebar>,
    project_name: &str,
    expected_has_threads: bool,
    cx: &mut gpui::VisualTestContext,
) {
    sidebar.read_with(cx, |sidebar, _cx| {
        let has_threads = sidebar.contents.entries.iter().find_map(|entry| {
            if let ListEntry::ProjectHeader {
                label, has_threads, ..
            } = entry
                && label.as_ref() == project_name
            {
                Some(*has_threads)
            } else {
                None
            }
        });

        assert_eq!(
            has_threads,
            Some(expected_has_threads),
            "expected project header `{project_name}` to have has_threads={expected_has_threads}, got {has_threads:?}"
        );
    });
}

#[track_caller]
fn assert_remote_project_integration_sidebar_state(
    sidebar: &mut Sidebar,
    main_thread_id: &acp::SessionId,
    remote_thread_id: &acp::SessionId,
) {
    let mut project_headers = sidebar.contents.entries.iter().filter_map(|entry| {
        if let ListEntry::ProjectHeader { label, .. } = entry {
            Some(label.as_ref())
        } else {
            None
        }
    });

    let Some(project_header) = project_headers.next() else {
        panic!("expected exactly one sidebar project header named `project`, found none");
    };
    assert_eq!(
        project_header, "project",
        "expected the only sidebar project header to be `project`"
    );
    if let Some(unexpected_header) = project_headers.next() {
        panic!(
            "expected exactly one sidebar project header named `project`, found extra header `{unexpected_header}`"
        );
    }

    let mut saw_main_thread = false;
    let mut saw_remote_thread = false;
    for entry in &sidebar.contents.entries {
        match entry {
            ListEntry::ProjectHeader { label, .. } => {
                assert_eq!(
                    label.as_ref(),
                    "project",
                    "expected the only sidebar project header to be `project`"
                );
            }
            ListEntry::Thread(thread)
                if thread.metadata.session_id.as_ref() == Some(main_thread_id) =>
            {
                saw_main_thread = true;
            }
            ListEntry::Thread(thread)
                if thread.metadata.session_id.as_ref() == Some(remote_thread_id) =>
            {
                saw_remote_thread = true;
            }
            ListEntry::Thread(thread) => {
                let title = thread.metadata.display_title();
                panic!(
                    "unexpected sidebar thread while simulating remote project integration flicker: title=`{}`",
                    title
                );
            }
            ListEntry::Terminal(terminal) => {
                panic!(
                    "unexpected sidebar terminal while simulating remote project integration flicker: title=`{}`",
                    terminal.metadata.title
                );
            }
        }
    }

    assert!(
        saw_main_thread,
        "expected the sidebar to keep showing `Main Thread` under `project`"
    );
    assert!(
        saw_remote_thread,
        "expected the sidebar to keep showing `Worktree Thread` under `project`"
    );
}

async fn init_test_project(
    worktree_path: &str,
    cx: &mut TestAppContext,
) -> Entity<project::Project> {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(worktree_path, serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    project::Project::test(fs, [worktree_path.as_ref()], cx).await
}

#[gpui::test]
async fn test_workspace_menu_uses_bare_repository_worktree_name(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/zed/.bare",
        serde_json::json!({
            "worktrees": {
                "glossy-walrus": {
                    "commondir": "../..",
                    "HEAD": "ref: refs/heads/glossy-walrus",
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/zed/glossy-walrus/zed",
        serde_json::json!({
            ".git": "gitdir: /zed/.bare/worktrees/glossy-walrus",
            "src": {},
        }),
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project =
        project::Project::test(fs, [Path::new("/worktrees/zed/glossy-walrus/zed")], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    let labels = cx.update(|_window, cx| workspace_menu_worktree_labels(&workspace, cx));

    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].primary_name.as_ref(), "glossy-walrus");
    assert_eq!(labels[0].secondary_name, None);
}

#[gpui::test]
async fn test_delta_checkout_subfolders_are_named_after_their_checkout(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({
            ".git": { "HEAD": "ref: refs/heads/main\n" },
            ".delta": {
                "clones": {
                    "a": {
                        "repo.git": {
                            "HEAD": "ref: refs/heads/feature\n",
                            "config": "[core]\n\tbare = false\n",
                            "worktrees": {
                                "review": {
                                    "HEAD": "ref: refs/heads/review\n",
                                    "commondir": "../..",
                                    "gitdir": util::path!("/review/repo/.git"),
                                },
                            },
                            "delta": { "copy-baseline": "" },
                            "objects": {
                                "info": {
                                    "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                                },
                            },
                        },
                    },
                    "b": {
                        "repo.git": {
                            "HEAD": "ref: refs/heads/feature\n",
                            "config": "[core]\n\tbare = false\n",
                            "delta": { "copy-baseline": "" },
                            "objects": {
                                "info": {
                                    "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                                },
                            },
                        },
                    },
                },
                "worktrees": {
                    "a": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/a/repo.git")),
                            "src": {},
                        },
                    },
                    "review-b": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/b/repo.git")),
                            "src": {},
                        },
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        util::path!("/review/repo"),
        serde_json::json!({
            ".git": format!(
                "gitdir: {}\n",
                util::path!("/repo/.delta/clones/a/repo.git/worktrees/review")
            ),
        }),
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    for (name, folder_name, minute) in [("a", "a", 2), ("b", "review-b", 1)] {
        save_thread_metadata_with_main_paths(
            name,
            &format!("Thread {name}"),
            PathList::new(&[PathBuf::from(util::path!("/repo/.delta/worktrees"))
                .join(folder_name)
                .join("repo")
                .join("src")]),
            PathList::new(&[Path::new(util::path!("/repo"))]),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, minute, 0).unwrap(),
            cx,
        );
    }
    let project_a = project::Project::test(
        fs.clone(),
        [Path::new(util::path!("/repo/.delta/worktrees/a/repo/src"))],
        cx,
    )
    .await;
    let project_b = project::Project::test(
        fs.clone(),
        [Path::new(util::path!(
            "/repo/.delta/worktrees/review-b/repo/src"
        ))],
        cx,
    )
    .await;
    let project_review =
        project::Project::test(fs.clone(), [Path::new(util::path!("/review/repo"))], cx).await;
    for project in [&project_a, &project_b, &project_review] {
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
    }

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let workspace_b = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_review, window, cx);
        multi_workspace.test_add_workspace(project_b, window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    let mut labels = cx.update(|_window, cx| {
        multi_workspace
            .read(cx)
            .workspaces()
            .flat_map(|workspace| workspace_menu_worktree_labels(workspace, cx))
            .map(|label| {
                (
                    label.primary_name.to_string(),
                    label.secondary_name.map(|name| name.to_string()),
                )
            })
            .collect::<Vec<_>>()
    });
    labels.sort();

    assert_eq!(
        (labels, visible_entries_as_strings(&sidebar, cx)),
        (
            vec![
                ("a/repo/review/repo".to_string(), None),
                ("src".to_string(), Some("a".to_string())),
                ("src".to_string(), Some("b/repo".to_string())),
            ],
            vec![
                "v [repo]".to_string(),
                "  Thread a {a}".to_string(),
                "  Thread b {b/repo}".to_string(),
            ]
        )
    );

    multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove([workspace_b], RemovalIntent::KeepProject, window, cx)
        })
        .await
        .unwrap();
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [repo]", "  Thread a {a}", "  Thread b {b/repo}"]
    );
}

#[gpui::test]
async fn test_project_menu_of_a_group_with_delta_checkouts(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let delta_clone = || {
        serde_json::json!({
            "HEAD": "ref: refs/heads/feature\n",
            "config": "[core]\n\tbare = false\n",
            "delta": { "copy-baseline": "" },
            "objects": {
                "info": {
                    "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                },
            },
        })
    };
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({
            ".git": {
                "HEAD": "ref: refs/heads/main\n",
                "worktrees": {
                    "feature": {
                        "HEAD": "ref: refs/heads/feature\n",
                        "commondir": "../..",
                        "gitdir": util::path!("/worktrees/feature/repo/.git"),
                    },
                },
            },
            ".delta": {
                "clones": {
                    "a": { "repo.git": delta_clone() },
                    "b": { "repo.git": delta_clone() },
                },
                "worktrees": {
                    "a": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/a/repo.git")),
                            "src": {},
                        },
                    },
                    "b": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/b/repo.git")),
                        },
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        util::path!("/worktrees/feature/repo"),
        serde_json::json!({
            ".git": format!("gitdir: {}\n", util::path!("/repo/.git/worktrees/feature")),
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(util::path!("/tools"), serde_json::json!({ "bin": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let checkout_subfolder = PathBuf::from(util::path!("/repo/.delta/worktrees/a/repo/src"));
    let root_sets = [
        vec![PathBuf::from(util::path!("/repo/.delta/worktrees/b/repo"))],
        vec![checkout_subfolder.clone()],
        vec![PathBuf::from(util::path!("/worktrees/feature/repo"))],
        vec![
            PathBuf::from(util::path!("/repo")),
            PathBuf::from(util::path!("/tools")),
        ],
        vec![
            PathBuf::from(util::path!("/repo/.delta/worktrees/b/repo")),
            PathBuf::from(util::path!("/tools")),
        ],
        vec![PathBuf::from(util::path!("/worktrees/feature/repo/src"))],
        vec![PathBuf::from(util::path!("/repo"))],
    ];
    let mut projects = Vec::new();
    for roots in &root_sets {
        let project = project::Project::test(
            fs.clone(),
            roots.iter().map(|root| root.as_path()).collect::<Vec<_>>(),
            cx,
        )
        .await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        projects.push(project);
    }
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(projects[0].clone(), window, cx));
    let sibling_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let mut workspaces = vec![sibling_workspace.clone()];
    for project in &projects[1..] {
        workspaces.push(
            multi_workspace.update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(project.clone(), window, cx)
            }),
        );
    }
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(sibling_workspace.clone(), None, window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let open_labels = workspaces
        .iter()
        .map(|workspace| {
            cx.update(|_window, cx| {
                menu_label_names(&workspace_menu_worktree_labels(workspace, cx))
            })
        })
        .collect::<Vec<_>>();
    let expected_labels = vec![
        vec![("b".to_string(), None)],
        vec![("src".to_string(), Some("a".to_string()))],
        vec![("feature".to_string(), None)],
        vec![
            ("repo".to_string(), Some("main".to_string())),
            ("tools".to_string(), None),
        ],
        vec![
            ("repo".to_string(), Some("b".to_string())),
            ("tools".to_string(), None),
        ],
        vec![("src".to_string(), None)],
        vec![("main".to_string(), None)],
    ];
    assert_eq!(open_labels, expected_labels);

    let project_group_keys = [&workspaces[0], &workspaces[3]]
        .map(|workspace| workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx)));
    let group_workspaces = multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace
            .workspaces_for_project_group(&project_group_keys[0], cx)
            .cloned()
            .collect::<Vec<_>>()
    });
    let mut creation_bases = Vec::new();
    for active_workspace in [&workspaces[0], &workspaces[6], &workspaces[3]] {
        creation_bases.push(cx.update(|_, cx| {
            let mut bases = worktree_creation_base_workspaces(
                &project_group_keys[0],
                Some(active_workspace),
                &group_workspaces,
                cx,
            )
            .into_iter()
            .map(|(workspace, is_named)| {
                (
                    git_project_group_key(&workspace, cx)
                        .path_list()
                        .paths()
                        .to_vec(),
                    is_named,
                )
            })
            .collect::<Vec<_>>();
            bases.sort();
            bases
        }));
    }
    let source_identity = vec![PathBuf::from(util::path!("/repo"))];
    let clone_identity = |name: &str| {
        vec![
            Path::new(util::path!("/repo/.delta/clones"))
                .join(name)
                .join("repo.git"),
        ]
    };
    assert_eq!(
        creation_bases,
        [
            vec![(clone_identity("b"), true)],
            vec![(source_identity.clone(), false)],
            vec![
                (source_identity, true),
                (clone_identity("a"), true),
                (clone_identity("b"), true),
            ],
        ],
        "a worktree is created in the active checkout, or offered once per repository of the \
         group; a base other than the group's own repository is named"
    );

    cx.run_until_parked();
    let open_worktree_roots = group_workspaces
        .iter()
        .map(|workspace| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .root_paths(cx)
                    .iter()
                    .map(|path| path.to_path_buf())
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    let active_roots = active_root_paths(&multi_workspace, cx);
    let inactive_worktree_row = open_worktree_roots
        .iter()
        .position(|roots| *roots != active_roots)
        .unwrap();
    let menu_handle = project_menu_handle(&sidebar, &project_group_keys[0], cx);
    let is_menu_open_after_open_worktree =
        confirm_project_menu_row(&menu_handle, 1 + inactive_worktree_row, cx);
    cx.run_until_parked();
    assert_eq!(
        (
            is_menu_open_after_open_worktree,
            active_root_paths(&multi_workspace, cx),
        ),
        (false, open_worktree_roots[inactive_worktree_row].clone()),
        "Enter on an open worktree's row closes the menu at once and activates that worktree"
    );
}

#[gpui::test]
async fn test_project_menu_opens_the_worktree_picker_of_its_group(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let delta_clone = |branch: &str| {
        serde_json::json!({
            "repo.git": {
                "HEAD": format!("ref: refs/heads/{branch}\n"),
                "config": "[core]\n\tbare = false\n",
                "delta": { "copy-baseline": "" },
                "objects": {
                    "info": {
                        "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                    },
                },
            },
        })
    };
    let delta_checkout = |namespace: &str| {
        serde_json::json!({
            "repo": {
                ".git": format!(
                    "gitdir: {}/{namespace}/repo.git\n",
                    util::path!("/repo/.delta/clones")
                ),
            },
        })
    };
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({
            ".delta": {
                "clones": { "a": delta_clone("feature"), "b": delta_clone("feature-b") },
                "worktrees": { "a": delta_checkout("a"), "b": delta_checkout("b") },
            },
        }),
    )
    .await;
    fs.insert_tree(util::path!("/other"), serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let mut projects = Vec::new();
    for root in [
        util::path!("/other"),
        util::path!("/repo/.delta/worktrees/a/repo"),
        util::path!("/repo"),
        util::path!("/repo/.delta/worktrees/b/repo"),
    ] {
        let project = project::Project::test(fs.clone(), [Path::new(root)], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        projects.push(project);
    }
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(projects[0].clone(), window, cx));
    let checkout_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(projects[1].clone(), window, cx)
    });
    let source_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(projects[2].clone(), window, cx)
    });
    let second_checkout_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(projects[3].clone(), window, cx)
    });
    let other_workspace = multi_workspace.read_with(cx, |multi_workspace, _| {
        multi_workspace.workspaces().next().unwrap().clone()
    });
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(source_workspace.clone(), None, window, cx);
        multi_workspace.activate(other_workspace.clone(), None, window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    let project_group_key =
        checkout_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
    let other_group_key =
        other_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, cx| {
            (
                source_workspace.read(cx).project_group_key(cx) == project_group_key,
                worktree_picker_workspace(multi_workspace, &project_group_key, cx),
                worktree_picker_workspace(multi_workspace, &other_group_key, cx),
            )
        }),
        (true, Some(checkout_workspace.clone()), None),
        "the group's last active workspace has no repository, so its checkout is used; \
         a group without a Git repository gets no worktree picker row"
    );
    checkout_workspace.update_in(cx, |workspace, window, cx| {
        let project = workspace.project().clone();
        let workspace_handle = workspace.weak_handle();
        workspace.toggle_modal(window, cx, |window, cx| {
            WorktreePicker::new_modal(project, workspace_handle, None, window, cx)
        });
    });
    cx.run_until_parked();
    let stale_picker = checkout_workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_modal::<WorktreePicker>(cx)
            .map(|picker| picker.entity_id())
    });
    let menu_handle = project_menu_handle(&sidebar, &project_group_key, cx);
    let is_menu_open = confirm_project_menu_row(&menu_handle, 5, cx);
    cx.run_until_parked();
    assert_eq!(
        (
            is_menu_open,
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone()),
            checkout_workspace.read_with(cx, |workspace, cx| {
                let picker = workspace
                    .active_modal::<WorktreePicker>(cx)
                    .map(|picker| picker.entity_id());
                picker.is_some() && picker != stale_picker
            }),
        ),
        (false, checkout_workspace, true),
        "the group's own workspace is activated and shows the worktree picker"
    );

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(second_checkout_workspace.clone(), None, window, cx);
        multi_workspace.activate(other_workspace.clone(), None, window, cx);
    });
    let host_of_last_active_checkout = multi_workspace.read_with(cx, |multi_workspace, cx| {
        worktree_picker_workspace(multi_workspace, &project_group_key, cx)
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings
                .git
                .get_or_insert_default()
                .enabled
                .get_or_insert_default()
                .enable_status = Some(false);
        });
    });
    let host_without_git_status = multi_workspace.read_with(cx, |multi_workspace, cx| {
        worktree_picker_workspace(multi_workspace, &project_group_key, cx)
    });
    assert_eq!(
        (host_of_last_active_checkout, host_without_git_status),
        (Some(second_checkout_workspace), None),
        "the group's last active checkout hosts the picker; without Git status there is no row"
    );
}

#[gpui::test]
async fn test_key_change_keeps_the_group_of_closed_rows_that_stay_listed(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let delta_clone = || {
        serde_json::json!({
            "HEAD": "ref: refs/heads/feature\n",
            "config": "[core]\n\tbare = false\n",
            "delta": { "copy-baseline": "" },
            "objects": {
                "info": {
                    "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                },
            },
        })
    };
    fs.insert_tree(
        util::path!("/repo"),
        serde_json::json!({
            ".git": { "HEAD": "ref: refs/heads/main\n" },
            ".delta": {
                "clones": {
                    "a": { "repo.git": delta_clone() },
                    "b": { "repo.git": delta_clone() },
                },
                "worktrees": {
                    "a": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/a/repo.git")),
                            "src": {},
                        },
                    },
                    "b": {
                        "repo": {
                            ".git": format!("gitdir: {}\n", util::path!("/repo/.delta/clones/b/repo.git")),
                        },
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(util::path!("/tools"), serde_json::json!({ "bin": {} }))
        .await;
    fs.insert_tree(util::path!("/other"), serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree(
        util::path!("/next"),
        serde_json::json!({ ".git": { "HEAD": "ref: refs/heads/main\n" } }),
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let checkout_a = PathBuf::from(util::path!("/repo/.delta/worktrees/a/repo"));
    let checkout_b = PathBuf::from(util::path!("/repo/.delta/worktrees/b/repo"));
    let clone_a = PathBuf::from(util::path!("/repo/.delta/clones/a/repo.git"));
    let source = PathList::new(&[Path::new(util::path!("/repo"))]);
    let saved_at =
        |minute| chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, minute, 0).unwrap();
    save_thread_metadata_with_worktree_paths(
        "own-subfolder",
        "Own subfolder",
        WorktreePaths::from_path_lists(source.clone(), PathList::new(&[checkout_a.join("src")]))
            .unwrap()
            .with_delta_clones([(
                checkout_a.join("src"),
                project::DeltaClone {
                    path: clone_a.clone(),
                    is_linked_worktree: false,
                    checkout_path: Some(checkout_a.clone()),
                },
            )]),
        saved_at(1),
        cx,
    );
    let other_draft_id = save_draft_metadata_with_main_paths(
        None,
        PathList::new(std::slice::from_ref(&checkout_b)),
        source.clone(),
        saved_at(2),
        cx,
    );
    let project = project::Project::test(fs.clone(), [checkout_a.as_path()], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let other_project =
        project::Project::test(fs.clone(), [Path::new(util::path!("/other"))], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let checkout_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(other_project, window, cx);
        multi_workspace.activate(checkout_workspace, None, window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    save_thread_metadata_with_main_paths(
        "own-root",
        "Own root",
        PathList::new(std::slice::from_ref(&checkout_a)),
        source.clone(),
        saved_at(3),
        cx,
    );

    let mut entries = Vec::new();
    entries.push(entries_after_folder_change(&sidebar, &project, true, cx).await);
    entries.push(entries_after_folder_change(&sidebar, &project, false, cx).await);

    let marker_path = clone_a.join("delta/copy-baseline");
    fs.remove_file(&marker_path, fs::RemoveOptions::default())
        .await
        .unwrap();
    entries.push(updated_entries(&sidebar, cx));
    fs.insert_file(&marker_path, Vec::new()).await;
    entries.push(updated_entries(&sidebar, cx));

    let alternates_path = clone_a.join("objects/info/alternates");
    fs.insert_file(
        &alternates_path,
        format!("{}\n", util::path!("/next/.git/objects")).into_bytes(),
    )
    .await;
    entries.push(updated_entries(&sidebar, cx));
    fs.insert_file(
        &alternates_path,
        format!("{}\n", util::path!("/repo/.git/objects")).into_bytes(),
    )
    .await;
    entries.push(updated_entries(&sidebar, cx));

    cx.update(|_, cx| {
        agent_ui::draft_prompt_store::write(
            other_draft_id,
            &[acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "Other draft",
            ))],
            cx,
        )
    })
    .await
    .unwrap();
    entries.push(entries_after_folder_change(&sidebar, &project, true, cx).await);
    entries.push(entries_after_folder_change(&sidebar, &project, false, cx).await);

    cx.update(|_, cx| agent_ui::draft_prompt_store::delete(other_draft_id, cx))
        .await
        .unwrap();
    save_terminal_metadata_with_main_paths(
        "Other terminal",
        PathList::new(&[checkout_b]),
        source,
        saved_at(4),
        cx,
    );
    entries.push(entries_after_folder_change(&sidebar, &project, true, cx).await);

    assert_eq!(
        entries,
        vec![
            vec!["v [other]", "v [repo, tools]", "  Own root {repo:a}"],
            vec![
                "v [other]",
                "v [repo]",
                "  Own root {a}",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo]",
                "  Own root {repo}",
                "v [repo]",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo]",
                "  Own root {a}",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [next]",
                "  Own root {a}",
                "v [repo]",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo]",
                "  Own root {a}",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo, tools]",
                "  Own root {repo:a}",
                "v [repo]",
                "  Other draft {b}",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo]",
                "  Own root {a}",
                "  Other draft {b}",
                "  Own subfolder {a}"
            ],
            vec![
                "v [other]",
                "v [repo, tools]",
                "  Own root {repo:a}",
                "v [repo]",
                "  Other terminal {b}",
                "  Own subfolder {a}"
            ],
        ]
    );
}

fn setup_sidebar(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut gpui::VisualTestContext,
) -> Entity<Sidebar> {
    let sidebar = setup_sidebar_closed(multi_workspace, cx);
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    cx.run_until_parked();
    sidebar
}

fn setup_sidebar_closed(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut gpui::VisualTestContext,
) -> Entity<Sidebar> {
    let multi_workspace = multi_workspace.clone();
    let sidebar =
        cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
    multi_workspace.update(cx, |mw, cx| {
        mw.register_sidebar(sidebar.clone(), cx);
    });
    cx.run_until_parked();
    sidebar
}

fn set_threads_sidebar_default_width(width: f32, cx: &mut App) {
    SettingsStore::update_global(cx, |store, cx| {
        store
            .set_user_settings(
                &format!(r#"{{"agent": {{"threads_sidebar": {{"default_width": {width}}}}}}}"#),
                cx,
            )
            .unwrap();
    });
}

async fn save_n_test_threads(
    count: u32,
    project: &Entity<project::Project>,
    cx: &mut gpui::VisualTestContext,
) {
    for i in 0..count {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(format!("thread-{}", i))),
            Some(format!("Thread {}", i + 1).into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, i).unwrap(),
            None,
            None,
            project,
            cx,
        )
    }
    cx.run_until_parked();
}

async fn save_test_thread_metadata(
    session_id: &acp::SessionId,
    project: &Entity<project::Project>,
    cx: &mut TestAppContext,
) {
    save_thread_metadata(
        session_id.clone(),
        Some("Test".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        project,
        cx,
    )
}

async fn save_named_thread_metadata(
    session_id: &str,
    title: &str,
    project: &Entity<project::Project>,
    cx: &mut gpui::VisualTestContext,
) {
    save_thread_metadata(
        acp::SessionId::new(Arc::from(session_id)),
        Some(SharedString::from(title.to_string())),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        project,
        cx,
    );
    cx.run_until_parked();
}

/// Seeds a pre-built [`ThreadMetadata`] into the global store so tests can
/// exercise flows that resolve a thread by id.
fn seed_thread_metadata(metadata: ThreadMetadata, cx: &mut TestAppContext) {
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();
}

/// Spins up a fresh remote project backed by a headless server sharing
/// `server_fs`, opens the given worktree path on it, and returns the
/// project together with the headless entity (which the caller must keep
/// alive for the duration of the test) and the `RemoteConnectionOptions`
/// used for the fake server. Passing those options back into
/// `reuse_opts` on a subsequent call makes the new project share the
/// same `RemoteConnectionIdentity`, matching how Zed treats multiple
/// projects on the same SSH host.
async fn start_remote_project(
    server_fs: &Arc<impl Fs + 'static>,
    worktree_path: &Path,
    app_state: &Arc<workspace::AppState>,
    reuse_opts: Option<&remote::RemoteConnectionOptions>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<project::Project>,
    Entity<remote_server::HeadlessProject>,
    remote::RemoteConnectionOptions,
) {
    start_remote_project_with_reported_options(
        server_fs,
        worktree_path,
        app_state,
        reuse_opts,
        None,
        None,
        cx,
        server_cx,
    )
    .await
}

async fn start_remote_project_with_reported_options(
    server_fs: &Arc<impl Fs + 'static>,
    worktree_path: &Path,
    app_state: &Arc<workspace::AppState>,
    reuse_opts: Option<&remote::RemoteConnectionOptions>,
    reported_options: Option<remote::RemoteConnectionOptions>,
    birthtime_requests: Option<async_channel::Sender<(u64, String)>>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<project::Project>,
    Entity<remote_server::HeadlessProject>,
    remote::RemoteConnectionOptions,
) {
    let (headless, opts) = start_remote_server(server_fs, reuse_opts, reported_options, cx, server_cx);
    if let Some(birthtime_requests) = birthtime_requests {
        cx.update(|cx| {
            remote::MockConnection::intercept_messages(
                &opts,
                cx,
                move |envelope| {
                    if let Some(client::proto::envelope::Payload::GitWorktreeCreatedAt(request)) =
                        &envelope.payload
                    {
                        let _ = birthtime_requests
                            .try_send((request.repository_id, request.worktree_path.clone()));
                    }
                },
                |_| {},
            );
        });
    }
    let remote_client = remote::RemoteClient::connect_mock(opts.clone(), cx).await;
    let project = cx.update(|cx| {
        let project_client = client::Client::new(
            Arc::new(clock::FakeSystemClock::new()),
            http_client::FakeHttpClient::with_404_response(),
            cx,
        );
        let user_store = cx.new(|cx| client::UserStore::new(project_client.clone(), cx));
        project::Project::remote(
            remote_client,
            project_client,
            node_runtime::NodeRuntime::unavailable(),
            user_store,
            app_state.languages.clone(),
            app_state.fs.clone(),
            false,
            cx,
        )
    });

    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(worktree_path, true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    (project, headless, opts)
}

fn start_remote_server(
    server_fs: &Arc<impl Fs + 'static>,
    reuse_opts: Option<&RemoteConnectionOptions>,
    reported_options: Option<RemoteConnectionOptions>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (Entity<remote_server::HeadlessProject>, RemoteConnectionOptions) {
    // Drop the guard immediately so the client can complete the mock handshake.
    let (opts, server_session) = match reuse_opts {
        Some(existing) => {
            let (session, _) = remote::RemoteClient::fake_server_with_opts(existing, cx, server_cx);
            (existing.clone(), session)
        }
        None => {
            let (opts, session, _) = remote::RemoteClient::fake_server(cx, server_cx);
            (opts, session)
        }
    };
    if !server_fs.is_fake() {
        cx.update(|cx| remote::MockConnection::run_git_locally(&opts, cx));
    }
    if let Some(reported_options) = reported_options {
        cx.update(|cx| {
            remote::MockConnection::report_connection_options(&opts, reported_options, cx);
        });
    }

    server_cx.update(remote_server::HeadlessProject::init);
    let server_executor = server_cx.executor();
    let fs = server_fs.clone();
    let headless = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session,
                fs,
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor.clone())),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    (headless, opts)
}

fn save_thread_metadata(
    session_id: acp::SessionId,
    title: Option<SharedString>,
    updated_at: DateTime<Utc>,
    created_at: Option<DateTime<Utc>>,
    interacted_at: Option<DateTime<Utc>>,
    project: &Entity<project::Project>,
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        let worktree_paths = project.read(cx).worktree_paths(cx);
        let remote_connection = project.read(cx).remote_connection_options(cx).cloned();
        let thread_id = ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .unwrap_or_else(ThreadId::new);
        let metadata = ThreadMetadata {
            thread_id,
            session_id: Some(session_id),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title,
            title_override: None,
            updated_at,
            created_at,
            interacted_at,
            worktree_paths,
            archived: false,
            remote_connection,
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();
}

fn save_thread_metadata_with_main_paths(
    session_id: &str,
    title: &str,
    folder_paths: PathList,
    main_worktree_paths: PathList,
    updated_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) {
    save_thread_metadata_with_worktree_paths(
        session_id,
        title,
        WorktreePaths::from_path_lists(main_worktree_paths, folder_paths).unwrap(),
        updated_at,
        cx,
    );
}

fn save_thread_metadata_with_worktree_paths(
    session_id: &str,
    title: &str,
    worktree_paths: WorktreePaths,
    updated_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) {
    let session_id = acp::SessionId::new(Arc::from(session_id));
    let title = SharedString::from(title.to_string());
    let thread_id = cx.update(|cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .unwrap_or_else(ThreadId::new)
    });
    let metadata = ThreadMetadata {
        thread_id,
        session_id: Some(session_id),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some(title),
        title_override: None,
        updated_at,
        created_at: None,
        interacted_at: None,
        worktree_paths,
        archived: false,
        remote_connection: None,
    };
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();
}

fn save_draft_metadata_with_main_paths(
    title: Option<SharedString>,
    folder_paths: PathList,
    main_worktree_paths: PathList,
    updated_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) -> ThreadId {
    let thread_id = ThreadId::new();
    let metadata = ThreadMetadata {
        thread_id,
        session_id: None,
        agent_id: agent::ZED_AGENT_ID.clone(),
        title,
        title_override: None,
        updated_at,
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_path_lists(main_worktree_paths, folder_paths).unwrap(),
        archived: false,
        remote_connection: None,
    };
    cx.update(|cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();
    thread_id
}

fn focus_sidebar(sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext) {
    sidebar.update_in(cx, |_, window, cx| {
        cx.focus_self(window);
    });
    cx.run_until_parked();
}

fn enter_renamed_title(
    sidebar: &Entity<Sidebar>,
    target: RenameTarget,
    renamed_title: &str,
    cx: &mut gpui::VisualTestContext,
) {
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.rename_target, Some(target));
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.rename_editor.update(cx, |editor, cx| {
            editor.set_text(renamed_title, window, cx);
        });
    });
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.finish_entry_rename(window, cx);
    });
    cx.run_until_parked();
}

fn request_test_tool_authorization(
    thread: &Entity<AcpThread>,
    tool_call_id: &str,
    option_id: &str,
    cx: &mut gpui::VisualTestContext,
) {
    let tool_call_id = acp::ToolCallId::new(tool_call_id);
    let label = format!("Tool {tool_call_id}");
    let option_id = acp_v2::PermissionOptionId::new(option_id);
    let _authorization_task = cx.update(|_, cx| {
        thread.update(cx, |thread, cx| {
            thread
                .request_tool_call_authorization(
                    acp_v1::ToolCall::new(acp_v1::ToolCallId::new(tool_call_id.0), label)
                        .kind(acp_v1::ToolKind::Edit)
                        .into(),
                    PermissionOptions::Flat(vec![acp_v2::PermissionOption::new(
                        option_id,
                        "Allow",
                        acp_v2::PermissionOptionKind::AllowOnce,
                    )]),
                    acp_thread::AuthorizationKind::PermissionGrant,
                    cx,
                )
                .unwrap()
        })
    });
    cx.run_until_parked();
}

fn format_linked_worktree_chips(worktrees: &[ThreadItemWorktreeInfo]) -> String {
    let mut seen = Vec::new();
    let mut chips = Vec::new();
    for wt in worktrees {
        if wt.kind == ui::WorktreeKind::Main {
            continue;
        }
        let Some(name) = wt.worktree_name.as_ref() else {
            continue;
        };
        if !seen.contains(name) {
            seen.push(name.clone());
            chips.push(format!("{{{}}}", name));
        }
    }
    if chips.is_empty() {
        String::new()
    } else {
        format!(" {}", chips.join(", "))
    }
}

fn visible_entries_as_strings(
    sidebar: &Entity<Sidebar>,
    cx: &mut gpui::VisualTestContext,
) -> Vec<String> {
    sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .contents
            .entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                let selected = if sidebar.selection == Some(ix) {
                    "  <== selected"
                } else {
                    ""
                };
                match entry {
                    ListEntry::ProjectHeader { label, key, .. } => {
                        let icon = if sidebar.is_group_collapsed(key, cx) {
                            ">"
                        } else {
                            "v"
                        };
                        format!("{} [{}]{}", icon, label, selected)
                    }
                    ListEntry::Thread(thread) => {
                        let title = thread.metadata.display_title();
                        let worktree = format_linked_worktree_chips(&thread.worktrees);

                        {
                            let live = if thread.is_live { " *" } else { "" };
                            let status_str = match thread.status {
                                AgentThreadStatus::Running => " (running)",
                                AgentThreadStatus::Error => " (error)",
                                AgentThreadStatus::WaitingForConfirmation => " (waiting)",
                                _ => "",
                            };
                            let notified = if sidebar
                                .contents
                                .is_thread_notified(&thread.metadata.thread_id)
                            {
                                " (!)"
                            } else {
                                ""
                            };
                            format!("  {title}{worktree}{live}{status_str}{notified}{selected}")
                        }
                    }
                    ListEntry::Terminal(terminal) => {
                        let title = terminal.metadata.display_title();
                        let worktree = format_linked_worktree_chips(&terminal.worktrees);
                        format!("  {title}{worktree}{selected}")
                    }
                }
            })
            .collect()
    })
}

#[gpui::test]
async fn test_sidebar_background_with_transparent_panel(cx: &mut TestAppContext) {
    let (_, project) = init_multi_project_test(&["/my-project"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for panel_alpha in [0.0, 0.4] {
        set_sidebar_test_panel_alpha(panel_alpha, cx);
        let background = cx.update(|_, cx| {
            let colors = cx.theme().colors();
            colors.background.blend(colors.panel_background)
        });
        cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(400.), px(240.)),
            |_, _| sidebar.clone().into_any_element(),
        );

        cx.update(|window, _| {
            let quads = window.painted_quads();
            let sidebar_background = quads.first().expect("Sidebar should paint its background");
            assert_eq!(sidebar_background.background.as_solid(), Some(background));
        });
    }
}

#[gpui::test]
async fn test_sidebar_action_hover_contrasts_with_row(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    cx.update(|cx| AgentRegistryStore::init_test_global(cx, Vec::new()));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    save_n_test_threads(1, &project, cx).await;

    for (query, panel_alpha) in [("my-project", 1.0), ("", 1.0), ("", 0.0), ("", 0.2)] {
        set_sidebar_test_panel_alpha(panel_alpha, cx);
        type_in_search(&sidebar, query, cx);
        let row_bounds = sidebar.read_with(cx, |sidebar, _| {
            sidebar
                .list_state
                .bounds_for_item(0)
                .expect("rendered project header")
        });
        if query.is_empty() {
            cx.simulate_mouse_move(row_bounds.center(), None, Modifiers::default());
            let hover =
                cx.update(|_, cx| u32::from(Rgba::from(cx.theme().colors().ghost_element_hover)));
            assert_eq!(
                sidebar_painted_background_at(row_bounds.center(), cx),
                hover
            );
        }
        for selector in ["ICON-Plus", "ICON-Ellipsis"] {
            assert_sidebar_action_hover(selector, row_bounds, cx);
        }
        if query.is_empty() {
            let thread_bounds = sidebar.read_with(cx, |sidebar, _| {
                sidebar
                    .list_state
                    .bounds_for_item(1)
                    .expect("rendered thread")
            });
            for selector in ["ICON-Pencil", "ICON-Archive"] {
                assert_sidebar_action_hover(selector, thread_bounds, cx);
            }
        }
    }

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.show_archive(window, cx);
        let SidebarView::Archive(archive) = &sidebar.view else {
            panic!("Thread History should be open");
        };
        window.focus(&archive.focus_handle(cx), cx);
    });
    cx.run_until_parked();

    for (archived, selector) in [(false, "ICON-Archive"), (true, "ICON-Trash")] {
        if archived {
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx).update(cx, |store, cx| {
                    let thread_id = store.entries().next().expect("seeded thread").thread_id;
                    store.archive(thread_id, None, cx);
                });
            });
            cx.run_until_parked();
        }
        cx.dispatch_action(SelectFirst);
        let row_bounds = cx.update(|window, cx| {
            window
                .painted_quads()
                .into_iter()
                .find(|quad| quad.border_color == cx.theme().colors().panel_focused_border)
                .expect("selected Thread History row")
                .bounds
                .map(|value| px(value.as_f32() / window.scale_factor()))
        });
        for panel_alpha in [1.0, 0.0, 0.2] {
            set_sidebar_test_panel_alpha(panel_alpha, cx);
            assert_sidebar_action_hover(selector, row_bounds, cx);
        }
    }
}

#[gpui::test]
async fn test_thread_metadata_update_preserves_sticky_header_measurements(cx: &mut TestAppContext) {
    let (fs, project_a) = init_multi_project_test(&["/project-a", "/project-b"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    add_test_project("/project-b", &fs, &multi_workspace, cx).await;

    save_thread_metadata(
        acp::SessionId::new(Arc::from("project-a-thread")),
        Some("Project A Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project_a,
        cx,
    );
    save_thread_metadata_with_main_paths(
        "project-b-thread",
        "Project B Thread",
        PathList::new(&[PathBuf::from("/project-b")]),
        PathList::new(&[PathBuf::from("/project-b")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        cx,
    );

    cx.draw(
        gpui::point(px(0.), px(0.)),
        gpui::size(px(400.), px(240.)),
        |_, _| sidebar.clone().into_any_element(),
    );
    cx.run_until_parked();

    let next_header_ix = sidebar.read_with(cx, |sidebar, _| {
        assert!(
            sidebar.contents.project_header_indices.len() == 2,
            "test setup should render exctly two project headers"
        );
        sidebar.contents.project_header_indices[1]
    });

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.list_state.scroll_to(gpui::ListOffset {
            item_ix: next_header_ix - 1,
            offset_in_item: px(24.),
        });
        cx.notify();
    });
    cx.draw(
        gpui::point(px(0.), px(0.)),
        gpui::size(px(400.), px(240.)),
        |_, _| sidebar.clone().into_any_element(),
    );
    cx.run_until_parked();

    let bounds_before = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .list_state
            .bounds_for_item(next_header_ix)
            .expect("next project header should be measured before metadata update")
    });

    save_thread_metadata(
        acp::SessionId::new(Arc::from("project-a-thread")),
        Some("Renamed Project A Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 1, 0).unwrap(),
        None,
        None,
        &project_a,
        cx,
    );

    let bounds_after = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .list_state
            .bounds_for_item(next_header_ix)
            .expect("same-shape metadata update should preserve next header measurements")
    });
    assert_eq!(bounds_before, bounds_after);
}

#[gpui::test]
async fn test_thread_status_update_does_not_reset_list_measurements(cx: &mut TestAppContext) {
    // When a thread's status changes (e.g. Running -> Completed after sending a message), the
    // shape sequence is unchanged, so `update_entries` should not reset the underlying
    // `ListState`. Resetting throws away measured item bounds for one frame, which makes the
    // sticky project header flicker between its pushed-off and fully-on-screen positions.
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(2, &project, cx).await;
    cx.run_until_parked();

    let before = sidebar.read_with(cx, |sidebar, app| {
        sidebar
            .entry_shapes(multi_workspace.read(app))
            .collect::<Vec<_>>()
    });
    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    let after = sidebar.read_with(cx, |sidebar, app| {
        sidebar
            .entry_shapes(multi_workspace.read(app))
            .collect::<Vec<_>>()
    });

    assert_eq!(
        before, after,
        "a no-op rebuild should produce an identical shape sequence"
    );
}

#[gpui::test]
async fn test_collapse_changes_entry_shape(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(2, &project, cx).await;
    cx.run_until_parked();

    let project_group_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    let before = sidebar.read_with(cx, |sidebar, app| {
        sidebar
            .entry_shapes(multi_workspace.read(app))
            .collect::<Vec<_>>()
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.toggle_collapse(&project_group_key, window, cx);
    });
    cx.run_until_parked();
    let after = sidebar.read_with(cx, |sidebar, app| {
        sidebar
            .entry_shapes(multi_workspace.read(app))
            .collect::<Vec<_>>()
    });

    assert_ne!(
        before, after,
        "collapsing the project group should change the shape sequence so the list resets"
    );
}

#[gpui::test]
async fn test_serialization_round_trip(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(3, &project, cx).await;

    let project_group_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    // Set a custom width and collapse the group.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.set_width(Some(px(420.0)), cx);
        sidebar.toggle_collapse(&project_group_key, window, cx);
    });
    cx.run_until_parked();

    // Capture the serialized state from the first sidebar.
    let serialized = sidebar.read_with(cx, |sidebar, cx| sidebar.serialized_state(cx));
    let serialized = serialized.expect("serialized_state should return Some");

    // Create a fresh sidebar and restore into it.
    let sidebar2 =
        cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
    cx.run_until_parked();

    sidebar2.update_in(cx, |sidebar, window, cx| {
        sidebar.restore_serialized_state(&serialized, window, cx);
    });
    cx.run_until_parked();

    // Assert all serialized fields match.
    let width1 = sidebar.read_with(cx, |s, _| s.width);
    let width2 = sidebar2.read_with(cx, |s, _| s.width);

    assert_eq!(width1, width2);
    assert_eq!(width1, px(420.0));
}

#[gpui::test]
async fn test_width_reset_returns_configured_default(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    cx.update(|cx| set_threads_sidebar_default_width(360.0, cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    assert_eq!(
        sidebar.read_with(cx, |sidebar, _| sidebar.width),
        px(360.0),
        "a fresh sidebar should open at the configured width"
    );

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(Some(px(420.0)), cx);
    });
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(420.0));

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(None, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        sidebar.read_with(cx, |sidebar, _| sidebar.width),
        px(360.0),
        "resetting the width should return to the configured width, not a fixed default"
    );
}

#[gpui::test]
async fn test_width_setting_overrides_manual_resize(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    cx.update(|_window, cx| set_threads_sidebar_default_width(360.0, cx));
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(360.0));
    assert!(!sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user));

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(Some(px(420.0)), cx);
    });
    cx.update(|_window, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    r#"{"agent":{"threads_sidebar":{"default_width":360,"position":"right"}}}"#,
                    cx,
                )
                .expect("settings are valid");
        });
    });
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(420.0));
    assert!(sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user));

    cx.update(|_window, cx| set_threads_sidebar_default_width(500.0, cx));
    cx.run_until_parked();
    assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(500.0));
    assert!(!sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user));

    for (configured, expected) in [
        (5.0, THREADS_LIST_MIN_WIDTH),
        (360.0, px(360.0)),
        (5000.0, THREADS_LIST_MAX_WIDTH),
    ] {
        cx.update(|_window, cx| set_threads_sidebar_default_width(configured, cx));
        cx.run_until_parked();
        assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), expected);
        let serialized = sidebar
            .read_with(cx, |sidebar, cx| sidebar.serialized_state(cx))
            .expect("sidebar state is serialized");
        let serialized: SerializedSidebar =
            serde_json::from_str(&serialized).expect("sidebar state is valid");
        assert_eq!(serialized.width, None);
        assert!(!serialized.width_set_by_user);
    }
}

#[gpui::test]
async fn test_restored_width_preserves_legacy_resizes(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

    for (state, expected, width_set_by_user) in [
        (r#"{"width":null}"#, 360.0, false),
        (r#"{"width":300.0}"#, 360.0, false),
        (r#"{"width":420.0}"#, 420.0, true),
        (r#"{"width":300.0,"width_set_by_user":true}"#, 300.0, true),
    ] {
        cx.update(|_window, cx| set_threads_sidebar_default_width(360.0, cx));
        let sidebar =
            cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
        cx.run_until_parked();
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.restore_serialized_state(state, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            sidebar.read_with(cx, |sidebar, _| sidebar.width),
            px(expected)
        );
        assert_eq!(
            sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user),
            width_set_by_user
        );

        let serialized = sidebar
            .read_with(cx, |sidebar, cx| sidebar.serialized_state(cx))
            .expect("sidebar state is serialized");
        let serialized: SerializedSidebar =
            serde_json::from_str(&serialized).expect("sidebar state is valid");
        assert_eq!(serialized.width, width_set_by_user.then_some(expected));
        assert_eq!(serialized.width_set_by_user, width_set_by_user);

        cx.update(|_window, cx| set_threads_sidebar_default_width(500.0, cx));
        cx.run_until_parked();
        assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(500.0));
        assert!(!sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user));
    }
}

#[gpui::test]
async fn test_sidebar_width_minimum_is_independent_of_layout_opt_ins(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    for (compact, in_agent_panel) in [(false, false), (false, true), (true, false), (true, true)] {
        cx.update(|_window, cx| {
            let content = serde_json::json!({"agent": {"threads_sidebar": {
                "compact": compact, "in_agent_panel": in_agent_panel, "default_width": 300
            }}})
            .to_string();
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(&content, cx)
                    .expect("valid layout settings");
            });
        });
        cx.run_until_parked();
        sidebar.update_in(cx, |sidebar, _, cx| sidebar.set_width(Some(px(5.0)), cx));
        assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(100.0));
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.restore_serialized_state(r#"{"width":5,"width_set_by_user":true}"#, window, cx);
        });
        assert_eq!(sidebar.read_with(cx, |sidebar, _| sidebar.width), px(100.0));
        assert!(sidebar.read_with(cx, |sidebar, _| sidebar.width_set_by_user));
    }
}

#[gpui::test]
async fn test_configured_width_is_clamped_into_range(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    cx.update(|cx| set_threads_sidebar_default_width(5000.0, cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

    let wide_sidebar =
        cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
    cx.run_until_parked();
    assert_eq!(
        wide_sidebar.read_with(cx, |sidebar, _| sidebar.width),
        THREADS_LIST_MAX_WIDTH,
        "a configured width above the maximum should be clamped at construction"
    );

    wide_sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(None, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        wide_sidebar.read_with(cx, |sidebar, _| sidebar.width),
        THREADS_LIST_MAX_WIDTH,
        "resetting the width should not restore the unclamped configured width"
    );

    cx.update(|_window, cx| set_threads_sidebar_default_width(5.0, cx));
    let narrow_sidebar =
        cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
    cx.run_until_parked();
    assert_eq!(
        narrow_sidebar.read_with(cx, |sidebar, _| sidebar.width),
        THREADS_LIST_MIN_WIDTH,
        "a configured width below the minimum should be clamped at construction"
    );
}

#[gpui::test]
async fn test_only_a_user_chosen_width_is_persisted(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    cx.update(|cx| set_threads_sidebar_default_width(360.0, cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Serialization runs on many triggers besides resizing, so a sidebar the
    // user has never resized must not record a width at all.
    let untouched = sidebar
        .read_with(cx, |sidebar, cx| sidebar.serialized_state(cx))
        .expect("serialized_state should return Some");
    assert!(
        !untouched.contains("360"),
        "an unresized sidebar should not persist its width, got {untouched}"
    );

    // A legacy width matching the old default is ambiguous, so the setting takes precedence
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.restore_serialized_state(r#"{"width":300.0}"#, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        sidebar.read_with(cx, |sidebar, _| sidebar.width),
        px(360.0),
        "the legacy default width falls back to the setting"
    );

    // A width the user picked survives, and keeps surviving across restores.
    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(Some(px(420.0)), cx);
    });
    cx.run_until_parked();
    let resized = sidebar
        .read_with(cx, |sidebar, cx| sidebar.serialized_state(cx))
        .expect("serialized_state should return Some");

    let restored =
        cx.update(|window, cx| cx.new(|cx| Sidebar::new(multi_workspace.clone(), window, cx)));
    cx.run_until_parked();
    restored.update_in(cx, |sidebar, window, cx| {
        sidebar.restore_serialized_state(&resized, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        restored.read_with(cx, |sidebar, _| sidebar.width),
        px(420.0),
        "a user-chosen width should survive a restore"
    );

    // Resetting gives the width back to the setting, and stops persisting it.
    restored.update_in(cx, |sidebar, _window, cx| {
        sidebar.set_width(None, cx);
    });
    cx.run_until_parked();
    let after_reset = restored
        .read_with(cx, |sidebar, cx| sidebar.serialized_state(cx))
        .expect("serialized_state should return Some");
    assert!(
        !after_reset.contains("420"),
        "resetting should stop persisting the width, got {after_reset}"
    );
}

#[gpui::test]
async fn test_restore_serialized_archive_view_does_not_panic(cx: &mut TestAppContext) {
    // A regression test to ensure that restoring a serialized archive view does not panic.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.update(|_window, cx| {
        AgentRegistryStore::init_test_global(cx, vec![]);
    });

    let serialized = serde_json::to_string(&SerializedSidebar {
        width: Some(400.0),
        width_set_by_user: true,
        active_view: SerializedSidebarView::History,
    })
    .expect("serialization should succeed");

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        if let Some(sidebar) = multi_workspace.sidebar() {
            sidebar.restore_serialized_state(&serialized, window, cx);
        }
    });
    cx.run_until_parked();

    // After the deferred `show_archive` runs, the view should be Archive.
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(sidebar.view, SidebarView::Archive(_)),
            "expected sidebar view to be Archive after restore, got ThreadList"
        );
    });
}

#[gpui::test]
async fn test_entities_released_on_window_close(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let weak_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().downgrade());
    let weak_sidebar = sidebar.downgrade();
    let weak_multi_workspace = multi_workspace.downgrade();

    drop(sidebar);
    drop(multi_workspace);
    cx.update(|window, _cx| window.remove_window());
    cx.run_until_parked();

    weak_multi_workspace.assert_released();
    weak_sidebar.assert_released();
    weak_workspace.assert_released();
}

#[gpui::test]
async fn test_single_workspace_no_threads(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (_sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    assert_eq!(
        visible_entries_as_strings(&_sidebar, cx),
        vec!["v [my-project]"]
    );
}

#[gpui::test]
async fn test_single_workspace_with_saved_threads(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-1")),
        Some("Fix crash in project panel".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-2")),
        Some("Add inline diff view".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix crash in project panel",
            "  Add inline diff view",
        ]
    );
}

#[gpui::test]
async fn test_workspace_lifecycle(cx: &mut TestAppContext) {
    let project = init_test_project("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Single workspace with a thread
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-a1")),
        Some("Thread A1".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Thread A1",
        ]
    );

    // Add a second workspace
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.create_test_workspace(window, cx).detach();
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Thread A1",
        ]
    );
}

#[gpui::test]
async fn test_collapse_and_expand_group(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(1, &project, cx).await;

    let project_group_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Thread 1",
        ]
    );

    // Collapse
    sidebar.update_in(cx, |s, window, cx| {
        s.toggle_collapse(&project_group_key, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]",
        ]
    );

    // Expand
    sidebar.update_in(cx, |s, window, cx| {
        s.toggle_collapse(&project_group_key, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Thread 1",
        ]
    );
}

#[gpui::test]
async fn test_collapse_state_survives_worktree_key_change(cx: &mut TestAppContext) {
    // When a worktree is added to a project, the project group key changes.
    // The sidebar's collapsed/expanded state is keyed by ProjectGroupKey, so
    // UI state must survive the key change.
    let (_fs, project) = init_multi_project_test(&["/project-a", "/project-b"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(2, &project, cx).await;
    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project-a]", "  Thread 2", "  Thread 1",]
    );

    // Collapse the group.
    let old_key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.toggle_collapse(&old_key, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["> [project-a]"]
    );

    // Add a second worktree — the key changes from [/project-a] to
    // [/project-a, /project-b].
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    // The group should still be collapsed under the new key.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["> [project-a, project-b]"]
    );
}

#[gpui::test]
async fn test_neighboring_activatable_entry_stays_within_project(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let header = |path: &str| ListEntry::ProjectHeader {
        key: ProjectGroupKey::new(None, PathList::new(&[std::path::PathBuf::from(path)])),
        label: path.into(),
        highlight_positions: Vec::new(),
        has_running_threads: false,
        waiting_thread_count: 0,
        has_notifications: false,
        is_active: false,
        has_threads: true,
    };
    let thread = |name: &str| {
        ListEntry::Thread(Arc::new(ThreadEntry {
            metadata: ThreadMetadata {
                thread_id: ThreadId::new(),
                session_id: Some(acp::SessionId::new(Arc::from(name))),
                agent_id: AgentId::new("zed-agent"),
                worktree_paths: WorktreePaths::default(),
                title: Some(name.to_string().into()),
                title_override: None,
                updated_at: Utc::now(),
                created_at: Some(Utc::now()),
                interacted_at: None,
                archived: false,
                remote_connection: None,
            },
            icon: IconName::ZedAgent,
            icon_from_external_svg: None,
            status: AgentThreadStatus::Completed,
            workspace: ThreadEntryWorkspace::Open(workspace.clone()),
            is_live: false,
            is_background: false,
            is_title_generating: false,
            draft: None,
            highlight_positions: Vec::new(),
            worktrees: Vec::new(),
            diff_stats: DiffStats::default(),
        }))
    };

    sidebar.update_in(cx, |s, _window, cx| {
        s.contents.entries = vec![
            header("/project-a"),
            thread("a-newest"),
            thread("a-oldest"),
            header("/project-b"),
            thread("b-newest"),
        ];

        let neighbor_session = |position: usize| match s.neighboring_activatable_entry(position, cx)
        {
            Some(ActivatableEntry::Thread { metadata, .. }) => metadata.session_id,
            _ => None,
        };

        assert_eq!(
            neighbor_session(2),
            Some(acp::SessionId::new(Arc::from("a-newest"))),
            "the neighbor should be the sibling in the same project, not the next project's thread"
        );
        assert_eq!(
            neighbor_session(4),
            Some(acp::SessionId::new(Arc::from("a-oldest"))),
            "an empty project should fall back to another project"
        );
    });
}

#[gpui::test]
async fn test_visible_entries_as_strings(cx: &mut TestAppContext) {
    use workspace::ProjectGroup;

    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let expanded_path = PathList::new(&[std::path::PathBuf::from("/expanded")]);
    let collapsed_path = PathList::new(&[std::path::PathBuf::from("/collapsed")]);

    // Set the collapsed group state through multi_workspace
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: ProjectGroupKey::new(None, collapsed_path.clone()),
            workspaces: Vec::new(),
            expanded: false,
        });
    });

    sidebar.update_in(cx, |s, _window, _cx| {
        let notified_thread_id = ThreadId::new();
        s.contents.notified_threads.insert(notified_thread_id);
        s.contents.entries = vec![
            // Expanded project header
            ListEntry::ProjectHeader {
                key: ProjectGroupKey::new(None, expanded_path.clone()),
                label: "expanded-project".into(),
                highlight_positions: Vec::new(),
                has_running_threads: false,
                waiting_thread_count: 0,
                has_notifications: false,
                is_active: true,
                has_threads: true,
            },
            ListEntry::Thread(Arc::new(ThreadEntry {
                metadata: ThreadMetadata {
                    thread_id: ThreadId::new(),
                    session_id: Some(acp::SessionId::new(Arc::from("t-1"))),
                    agent_id: AgentId::new("zed-agent"),
                    worktree_paths: WorktreePaths::default(),
                    title: Some("Completed thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: Some(Utc::now()),
                    interacted_at: None,
                    archived: false,
                    remote_connection: None,
                },
                icon: IconName::ZedAgent,
                icon_from_external_svg: None,
                status: AgentThreadStatus::Completed,
                workspace: ThreadEntryWorkspace::Open(workspace.clone()),
                is_live: false,
                is_background: false,
                is_title_generating: false,
                draft: None,
                highlight_positions: Vec::new(),
                worktrees: Vec::new(),
                diff_stats: DiffStats::default(),
            })),
            // Active thread with Running status
            ListEntry::Thread(Arc::new(ThreadEntry {
                metadata: ThreadMetadata {
                    thread_id: ThreadId::new(),
                    session_id: Some(acp::SessionId::new(Arc::from("t-2"))),
                    agent_id: AgentId::new("zed-agent"),
                    worktree_paths: WorktreePaths::default(),
                    title: Some("Running thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: Some(Utc::now()),
                    interacted_at: None,
                    archived: false,
                    remote_connection: None,
                },
                icon: IconName::ZedAgent,
                icon_from_external_svg: None,
                status: AgentThreadStatus::Running,
                workspace: ThreadEntryWorkspace::Open(workspace.clone()),
                is_live: true,
                is_background: false,
                is_title_generating: false,
                draft: None,
                highlight_positions: Vec::new(),
                worktrees: Vec::new(),
                diff_stats: DiffStats::default(),
            })),
            // Active thread with Error status
            ListEntry::Thread(Arc::new(ThreadEntry {
                metadata: ThreadMetadata {
                    thread_id: ThreadId::new(),
                    session_id: Some(acp::SessionId::new(Arc::from("t-3"))),
                    agent_id: AgentId::new("zed-agent"),
                    worktree_paths: WorktreePaths::default(),
                    title: Some("Error thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: Some(Utc::now()),
                    interacted_at: None,
                    archived: false,
                    remote_connection: None,
                },
                icon: IconName::ZedAgent,
                icon_from_external_svg: None,
                status: AgentThreadStatus::Error,
                workspace: ThreadEntryWorkspace::Open(workspace.clone()),
                is_live: true,
                is_background: false,
                is_title_generating: false,
                draft: None,
                highlight_positions: Vec::new(),
                worktrees: Vec::new(),
                diff_stats: DiffStats::default(),
            })),
            // Thread with WaitingForConfirmation status, not active
            // remote_connection: None,
            ListEntry::Thread(Arc::new(ThreadEntry {
                metadata: ThreadMetadata {
                    thread_id: ThreadId::new(),
                    session_id: Some(acp::SessionId::new(Arc::from("t-4"))),
                    agent_id: AgentId::new("zed-agent"),
                    worktree_paths: WorktreePaths::default(),
                    title: Some("Waiting thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: Some(Utc::now()),
                    interacted_at: None,
                    archived: false,
                    remote_connection: None,
                },
                icon: IconName::ZedAgent,
                icon_from_external_svg: None,
                status: AgentThreadStatus::WaitingForConfirmation,
                workspace: ThreadEntryWorkspace::Open(workspace.clone()),
                is_live: false,
                is_background: false,
                is_title_generating: false,
                draft: None,
                highlight_positions: Vec::new(),
                worktrees: Vec::new(),
                diff_stats: DiffStats::default(),
            })),
            // Background thread that completed (should show notification)
            // remote_connection: None,
            ListEntry::Thread(Arc::new(ThreadEntry {
                metadata: ThreadMetadata {
                    thread_id: notified_thread_id,
                    session_id: Some(acp::SessionId::new(Arc::from("t-5"))),
                    agent_id: AgentId::new("zed-agent"),
                    worktree_paths: WorktreePaths::default(),
                    title: Some("Notified thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: Some(Utc::now()),
                    interacted_at: None,
                    archived: false,
                    remote_connection: None,
                },
                icon: IconName::ZedAgent,
                icon_from_external_svg: None,
                status: AgentThreadStatus::Completed,
                workspace: ThreadEntryWorkspace::Open(workspace.clone()),
                is_live: true,
                is_background: true,
                is_title_generating: false,
                draft: None,
                highlight_positions: Vec::new(),
                worktrees: Vec::new(),
                diff_stats: DiffStats::default(),
            })),
            // Collapsed project header
            ListEntry::ProjectHeader {
                key: ProjectGroupKey::new(None, collapsed_path.clone()),
                label: "collapsed-project".into(),
                highlight_positions: Vec::new(),
                has_running_threads: false,
                waiting_thread_count: 0,
                has_notifications: false,
                is_active: false,
                has_threads: false,
            },
        ];

        // Select the Running thread (index 2)
        s.selection = Some(2);
    });

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [expanded-project]",
            "  Completed thread",
            "  Running thread * (running)  <== selected",
            "  Error thread * (error)",
            "  Waiting thread (waiting)",
            "  Notified thread * (!)",
            "> [collapsed-project]",
        ]
    );

    // Move selection to the collapsed header
    sidebar.update_in(cx, |s, _window, _cx| {
        s.selection = Some(6);
    });

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx).last().cloned(),
        Some("> [collapsed-project]  <== selected".to_string()),
    );

    // Clear selection
    sidebar.update_in(cx, |s, _window, _cx| {
        s.selection = None;
    });

    // No entry should have the selected marker
    let entries = visible_entries_as_strings(&sidebar, cx);
    for entry in &entries {
        assert!(
            !entry.contains("<== selected"),
            "unexpected selection marker in: {}",
            entry
        );
    }
}

#[gpui::test]
async fn test_keyboard_select_next_and_previous(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(3, &project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Entries: [header, thread3, thread2, thread1]
    // Focusing the sidebar does not set a selection; select_next/select_previous
    // handle None gracefully by starting from the first or last entry.
    focus_sidebar(&sidebar, cx);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), None);

    // First SelectNext from None starts at index 0
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));

    // Move down through remaining entries
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));

    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(2));

    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(3));

    // At the end, wraps back to first entry
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));

    // Navigate back to the end
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(2));
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(3));

    // Move back up
    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(2));

    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));

    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));

    // At the top, selection clears (focus returns to editor)
    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), None);
}

#[gpui::test]
async fn test_keyboard_select_first_and_last(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(3, &project, cx).await;
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);

    // SelectLast jumps to the end
    cx.dispatch_action(SelectLast);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(3));

    // SelectFirst jumps to the beginning
    cx.dispatch_action(SelectFirst);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));
}

#[gpui::test]
async fn test_refocus_sidebar_with_no_selection_focuses_search(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_handle(cx).focus(window, cx);
    });
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert!(!sidebar.focus_handle.is_focused(window));
        assert!(!sidebar.filter_editor.read(cx).is_focused(window));
        assert_eq!(sidebar.selection, None);
    });

    // Refocusing with no selection sends focus to search without selecting a row.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert!(sidebar.filter_editor.read(cx).is_focused(window));
        assert_eq!(sidebar.selection, None);
    });
}

#[gpui::test]
async fn test_refocus_sidebar_with_selection_preserves_it(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    sidebar.update(cx, |sidebar, cx| {
        sidebar.selection = Some(0);
        cx.notify();
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_handle(cx).focus(window, cx);
    });
    cx.run_until_parked();

    // Refocusing with a selection returns focus to the list and keeps that row selected.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, _cx| {
        assert!(sidebar.focus_handle.is_focused(window));
        assert_eq!(sidebar.selection, Some(0));
    });
}

#[gpui::test]
async fn test_leaving_sidebar_after_previous_focus_target_is_removed(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    let title_bar = cx.new(TestItem::new);
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        workspace.set_titlebar_item(AnyView::from(title_bar.clone()), window, cx);
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Right, 100, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.toggle_dock(DockPosition::Right, window, cx);
        panel
    });
    cx.run_until_parked();
    panel.update(cx, |_, cx| cx.emit(PanelEvent::ZoomIn));
    cx.run_until_parked();
    title_bar.update_in(cx, |title_bar, window, cx| {
        title_bar.focus_handle(cx).focus(window, cx);
    });
    cx.run_until_parked();
    let focus_state = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            let focused_region = [
                (FocusedRegion::TitleBar, title_bar.focus_handle(cx)),
                (FocusedRegion::Sidebar, sidebar.focus_handle(cx)),
                (FocusedRegion::Panel, panel.focus_handle(cx)),
                (FocusedRegion::Pane, workspace.focus_handle(cx)),
            ]
            .into_iter()
            .find_map(|(region, focus_handle)| {
                focus_handle.contains_focused(window, cx).then_some(region)
            });
            (focused_region, panel.read(cx).zoomed)
        })
    };
    assert_eq!(focus_state(cx), (Some(FocusedRegion::TitleBar), true));

    cx.dispatch_action(FocusWorkspaceSidebar);
    cx.run_until_parked();
    assert_eq!(focus_state(cx), (Some(FocusedRegion::Sidebar), true));

    cx.dispatch_action(FocusWorkspaceSidebar);
    cx.run_until_parked();
    assert_eq!(focus_state(cx), (Some(FocusedRegion::TitleBar), true));

    cx.dispatch_action(FocusWorkspaceSidebar);
    cx.run_until_parked();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.clear_titlebar_item(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(focus_state(cx), (Some(FocusedRegion::Sidebar), true));

    cx.dispatch_action(FocusWorkspaceSidebar);
    cx.run_until_parked();
    assert_eq!(focus_state(cx), (Some(FocusedRegion::Panel), true));
}

#[gpui::test]
async fn test_window_frame_corners_follow_content(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    setup_sidebar_closed(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    let window_handle = cx.update(|window, _| window.window_handle());
    cx.simulate_window_decorations_change(
        window_handle,
        Decorations::Client {
            tiling: Tiling::default(),
        },
    );
    let title_bar = cx.new(|cx| {
        PlatformTitleBar::new("title-bar", cx).with_multi_workspace(multi_workspace.downgrade())
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.set_titlebar_item(AnyView::from(title_bar), window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        window_corners(cx),
        WindowCorners {
            top_left: WindowCorner::Rounded,
            top_right: WindowCorner::Rounded,
            bottom_left: WindowCorner::Rounded,
            bottom_right: WindowCorner::Rounded,
        },
        "title bar and status bar shown"
    );

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.clear_titlebar_item(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        window_corners(cx),
        WindowCorners {
            top_left: WindowCorner::Square,
            top_right: WindowCorner::Square,
            bottom_left: WindowCorner::Rounded,
            bottom_right: WindowCorner::Rounded,
        },
        "title bar hidden"
    );

    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.status_bar.get_or_insert_default().show = Some(false);
        });
    });
    cx.run_until_parked();
    assert_eq!(
        window_corners(cx),
        WindowCorners {
            top_left: WindowCorner::Square,
            top_right: WindowCorner::Square,
            bottom_left: WindowCorner::Square,
            bottom_right: WindowCorner::Square,
        },
        "title bar and status bar hidden"
    );

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.toggle_sidebar(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        window_corners(cx),
        WindowCorners {
            top_left: WindowCorner::Rounded,
            top_right: WindowCorner::Square,
            bottom_left: WindowCorner::Rounded,
            bottom_right: WindowCorner::Square,
        },
        "title bar and status bar hidden, sidebar open on the left"
    );

    cx.update(|_, cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.threads_sidebar.position = SidebarDockPosition::Right;
        AgentSettings::override_global(settings, cx);
    });
    multi_workspace.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(
        window_corners(cx),
        WindowCorners {
            top_left: WindowCorner::Square,
            top_right: WindowCorner::Rounded,
            bottom_left: WindowCorner::Square,
            bottom_right: WindowCorner::Rounded,
        },
        "title bar and status bar hidden, sidebar open on the right"
    );
}

#[cfg(target_os = "macos")]
#[gpui::test]
async fn test_headers_follow_title_bar_visibility(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    cx.update(|cx| AgentRegistryStore::init_test_global(cx, Vec::new()));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let thread_list = header_search_offsets("sidebar-header-search", cx);
    assert_eq!(thread_list.hidden, thread_list.fullscreen);
    assert_ne!(thread_list.hidden, thread_list.shown);

    sidebar.update_in(cx, |sidebar, window, cx| sidebar.show_archive(window, cx));
    cx.run_until_parked();
    let archive = header_search_offsets("threads-archive-header-search", cx);
    assert_eq!(archive.hidden, archive.fullscreen);
    assert_ne!(archive.hidden, archive.shown);
}

#[gpui::test]
async fn test_header_alignment_with_title_bar_and_tabs(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    cx.update(|cx| AgentRegistryStore::init_test_global(cx, Vec::new()));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let title_bar = cx.new(|cx| {
        PlatformTitleBar::new("title-bar", cx).with_multi_workspace(multi_workspace.downgrade())
    });
    workspace.update_in(cx, |workspace, window, cx| {
        let item = cx.new(TestItem::new);
        workspace.add_item_to_active_pane(Box::new(item), None, false, window, cx);
    });
    let window_handle = cx.update(|window, _| window.window_handle());

    for (header_selector, search_selector) in [
        ("sidebar-header", "sidebar-header-search"),
        ("threads-archive-header", "threads-archive-header-search"),
    ] {
        if header_selector == "threads-archive-header" {
            sidebar.update_in(cx, |sidebar, window, cx| sidebar.show_archive(window, cx));
        }
        for ((font_size, density, decorations, position), scale_factor) in [
            (
                12.,
                UiDensity::Compact,
                Decorations::Server,
                SidebarDockPosition::Left,
            ),
            (
                16.,
                UiDensity::Default,
                Decorations::Client {
                    tiling: Tiling::default(),
                },
                SidebarDockPosition::Left,
            ),
            (
                24.,
                UiDensity::Comfortable,
                Decorations::Client {
                    tiling: Tiling::default(),
                },
                SidebarDockPosition::Right,
            ),
            (
                16.,
                UiDensity::Comfortable,
                Decorations::Client {
                    tiling: Tiling {
                        top: true,
                        left: true,
                        right: true,
                        bottom: true,
                    },
                },
                SidebarDockPosition::Right,
            ),
        ]
        .into_iter()
        .cartesian_product([1., 2.])
        {
            cx.simulate_scale_factor_change(scale_factor);
            cx.simulate_window_decorations_change(window_handle, decorations);
            for (visibility, fullscreen, title_bar_visible) in [
                (TitleBarVisibility::Always, false, true),
                (TitleBarVisibility::Never, false, false),
                (TitleBarVisibility::HideInFullScreen, false, true),
                (TitleBarVisibility::HideInFullScreen, true, false),
                (TitleBarVisibility::Always, true, true),
            ] {
                cx.update_global::<SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.title_bar.get_or_insert_default().show = Some(visibility);
                        settings.theme.ui_font_size = Some(FontSize(font_size));
                        settings.theme.ui_density = Some(density);
                        settings
                            .agent
                            .get_or_insert_default()
                            .threads_sidebar
                            .get_or_insert_default()
                            .position = Some(position);
                    });
                });
                workspace.update_in(cx, |workspace, window, cx| {
                    if window.is_fullscreen() != fullscreen {
                        window.toggle_fullscreen();
                    }
                    if title_bar_visible {
                        workspace.set_titlebar_item(AnyView::from(title_bar.clone()), window, cx);
                    } else {
                        workspace.clear_titlebar_item(window, cx);
                    }
                    cx.refresh_windows();
                });
                cx.run_until_parked();

                let header = cx
                    .debug_bounds(header_selector)
                    .expect("header is rendered");
                let tab = cx.debug_bounds("TAB-0").expect("tab is rendered");
                let search = cx
                    .debug_bounds(search_selector)
                    .expect("search is rendered");
                let center = if title_bar_visible {
                    assert_eq!(header.bottom(), tab.top());
                    match decorations {
                        Decorations::Client { .. } => header.center().y,
                        Decorations::Server => header.center().y - px(1.),
                    }
                } else {
                    assert_eq!(header.top(), tab.top());
                    assert_eq!(header.bottom(), tab.bottom());
                    tab.center().y - px(0.5)
                };
                let expected_top =
                    ((center - search.size.height / 2.) * scale_factor).floor() / scale_factor;
                assert_eq!(
                    search.top(),
                    expected_top,
                    "{header_selector}, {visibility:?}, {font_size}px, {scale_factor}x"
                );
            }
        }
    }
}

#[gpui::test]
async fn test_keyboard_confirm_on_project_header_toggles_collapse(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(1, &project, cx).await;
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Thread 1",
        ]
    );

    // Focus the sidebar and select the header
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(0);
    });

    // Confirm on project header collapses the group
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]  <== selected",
        ]
    );

    // Confirm again expands the group
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]  <== selected",
            "  Thread 1",
        ]
    );
}

#[gpui::test]
async fn test_keyboard_expand_and_collapse_selected_entry(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(1, &project, cx).await;
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Thread 1",
        ]
    );

    // Focus sidebar and manually select the header (index 0). Press left to collapse.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(0);
    });

    cx.dispatch_action(SelectParent);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]  <== selected",
        ]
    );

    // Press right to expand
    cx.dispatch_action(SelectChild);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]  <== selected",
            "  Thread 1",
        ]
    );

    // Press right again on already-expanded header moves selection down
    cx.dispatch_action(SelectChild);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));
}

#[gpui::test]
async fn test_keyboard_collapse_from_child_selects_parent(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(1, &project, cx).await;
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Focus sidebar (selection starts at None), then navigate down to the thread (child)
    focus_sidebar(&sidebar, cx);
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Thread 1  <== selected",
        ]
    );

    // Pressing left on a child collapses the parent group and selects it
    cx.dispatch_action(SelectParent);
    cx.run_until_parked();

    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]  <== selected",
        ]
    );
}

#[gpui::test]
async fn test_keyboard_navigation_on_empty_list(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/empty-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // An empty project has only the header (no auto-created draft).
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [empty-project]"]
    );

    // Focus sidebar — focus_in does not set a selection
    focus_sidebar(&sidebar, cx);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), None);

    // First SelectNext from None starts at index 0 (header)
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));

    // SelectNext with only one entry stays at index 0
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));

    // SelectPrevious from first entry clears selection (returns to editor)
    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), None);

    // SelectPrevious from None selects the last entry
    cx.dispatch_action(SelectPrevious);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(0));
}

#[gpui::test]
async fn test_new_entry_noops_without_open_project(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let project = project::Project::test(fs, [], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    assert!(
        !sidebar.read_with(cx, |sidebar, _cx| sidebar.contents.has_open_projects),
        "empty workspaces should be treated as having no open projects"
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.create_new_entry(&workspace, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(
            panel.active_conversation_view().is_none(),
            "sidebar should not create an agent thread without an open project"
        );
    });
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        Vec::<String>::new()
    );
}

#[gpui::test]
async fn test_selection_clamps_after_entry_removal(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_n_test_threads(1, &project, cx).await;
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Focus sidebar (selection starts at None), navigate down to the thread (index 1)
    focus_sidebar(&sidebar, cx);
    cx.dispatch_action(SelectNext);
    cx.dispatch_action(SelectNext);
    assert_eq!(sidebar.read_with(cx, |s, _| s.selection), Some(1));

    // Collapse the group, which removes the thread from the list
    cx.dispatch_action(SelectParent);
    cx.run_until_parked();

    // Selection should be clamped to the last valid index (0 = header)
    let selection = sidebar.read_with(cx, |s, _| s.selection);
    let entry_count = sidebar.read_with(cx, |s, _| s.contents.entries.len());
    assert!(
        selection.unwrap_or(0) < entry_count,
        "selection {} should be within bounds (entries: {})",
        selection.unwrap_or(0),
        entry_count,
    );
}

async fn init_test_project_with_agent_panel(
    worktree_path: &str,
    cx: &mut TestAppContext,
) -> Entity<project::Project> {
    use_unique_metadata_databases(cx);
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(worktree_path, serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    project::Project::test(fs, [worktree_path.as_ref()], cx).await
}

fn add_agent_panel(
    workspace: &Entity<Workspace>,
    cx: &mut gpui::VisualTestContext,
) -> Entity<AgentPanel> {
    workspace.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
        workspace.add_panel(panel.clone(), window, cx);
        panel
    })
}

fn setup_sidebar_with_agent_panel(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut gpui::VisualTestContext,
) -> (Entity<Sidebar>, Entity<AgentPanel>) {
    let sidebar = setup_sidebar(multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let panel = add_agent_panel(&workspace, cx);
    (sidebar, panel)
}

#[gpui::test]
async fn test_delayed_terminal_panel_load_preserves_workspace_focus(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Saved terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    fake.add_session(&session_name);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let editor_focus = workspace.update_in(cx, |workspace, window, cx| {
        assert!(workspace.panel::<AgentPanel>(cx).is_none());
        let editor = cx.new(|cx| editor::Editor::single_line(window, cx));
        workspace.active_pane().update(cx, |pane, cx| {
            pane.add_item(Box::new(editor.clone()), true, false, None, window, cx);
        });
        editor.focus_handle(cx)
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.focus_handle.focus(window, cx);
        sidebar.load_agent_terminal_in_workspace(&workspace, &metadata, true, window, cx);
        editor_focus.focus(window, cx);
    });
    cx.run_until_parked();

    workspace.read_with(cx, |workspace, cx| {
        let panel = workspace.panel::<AgentPanel>(cx).unwrap();
        assert!(panel.read(cx).has_terminal(terminal_id));
        assert_eq!(panel.read(cx).active_terminal_id(), None);
    });
    assert!(fake.attach_history().contains(&session_name));
    cx.update(|window, _| assert!(editor_focus.is_focused(window)));
}

#[gpui::test]
async fn test_clicking_dormant_terminal_tab_activates_on_first_click_with_open_editor(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let terminal_2 = TerminalId::new();
    let terminal_3 = TerminalId::new();
    let worktree_paths = project.read_with(cx, |project, cx| project.worktree_paths(cx));
    let metadata_2 = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id: terminal_2,
        title: "Dormant terminal 2".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: worktree_paths.clone(),
        remote_connection: None,
        working_directory: None,
    };
    let metadata_3 = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id: terminal_3,
        title: "Dormant terminal 3".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths,
        remote_connection: None,
        working_directory: None,
    };
    fake.add_session(&terminal_2.session_name());
    fake.add_session(&terminal_3.session_name());
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata_2.clone(), cx);
            store.save(metadata_3.clone(), cx);
        });
    });

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let editor_focus = workspace.update_in(cx, |workspace, window, cx| {
        let editor = cx.new(|cx| editor::Editor::single_line(window, cx));
        workspace.active_pane().update(cx, |pane, cx| {
            pane.add_item(Box::new(editor.clone()), true, false, None, window, cx);
        });
        editor.focus_handle(cx)
    });
    let terminal_1 = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Active terminal", true, window, cx)
        })
        .expect("active terminal should be inserted");
    cx.run_until_parked();
    assert_eq!(panel.read_with(cx, |panel, _| panel.active_terminal_id()), Some(terminal_1));

    // Gate shpool attach so terminal_2 stays async across frames.
    fake.state.lock().probe_delay = Some(Duration::from_secs(1));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.focus_handle.focus(window, cx);
        sidebar.activate_terminal_entry(
            metadata_2.clone(),
            ThreadEntryWorkspace::Open(workspace.clone()),
            false,
            window,
            cx,
        );
    });
    panel.update(cx, |_, cx| {
        cx.emit(AgentPanelEvent::ActiveViewFocused);
        cx.emit(AgentPanelEvent::EntryChanged);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _| {
        assert_eq!(
            sidebar.active_entry,
            Some(ActiveEntry::Terminal {
                terminal_id: terminal_2,
                workspace: workspace.clone(),
            })
        );
    });
    cx.update(|window, _| assert!(!editor_focus.is_focused(window)));

    fake.state.lock().probe_delay = None;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    let terminal_view = panel.read_with(cx, |panel, _| {
        assert!(panel.has_terminal(terminal_2));
        assert_eq!(panel.active_terminal_id(), Some(terminal_2));
        panel
            .visible_terminal_view()
            .expect("terminal_2 view should be visible")
            .clone()
    });
    cx.update(|window, cx| {
        assert!(terminal_view.focus_handle(cx).is_focused(window));
        assert!(!editor_focus.is_focused(window));
    });
    sidebar.read_with(cx, |sidebar, _| {
        assert_eq!(
            sidebar.active_entry,
            Some(ActiveEntry::Terminal {
                terminal_id: terminal_2,
                workspace: workspace.clone(),
            })
        );
    });

    // Moving focus back to the editor while another dormant attach is pending
    // must still keep focus on the editor and avoid switching away from terminal_2.
    fake.state.lock().probe_delay = Some(Duration::from_secs(1));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.focus_handle.focus(window, cx);
        sidebar.activate_terminal_entry(
            metadata_3,
            ThreadEntryWorkspace::Open(workspace.clone()),
            false,
            window,
            cx,
        );
        editor_focus.focus(window, cx);
    });
    cx.run_until_parked();
    fake.state.lock().probe_delay = None;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    panel.read_with(cx, |panel, _| {
        assert!(panel.has_terminal(terminal_3));
        assert_eq!(panel.active_terminal_id(), Some(terminal_2));
    });
    cx.update(|window, _| assert!(editor_focus.is_focused(window)));
}

#[gpui::test]
async fn test_clicking_dormant_terminal_in_other_workspace_without_loaded_panel_activates_on_first_click(
    cx: &mut TestAppContext,
) {
    let project_a = init_test_project_with_agent_panel("/project-a", cx).await;
    let project_b = init_test_project_with_agent_panel("/project-b", cx).await;
    let fake_b = project_b.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Remote workspace terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: project_b.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    fake_b.add_session(&session_name);
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata.clone(), cx));
    });

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let workspace_b = multi_workspace
        .update_in(cx, |mw, window, cx| mw.test_add_workspace(project_b, window, cx));
    let workspace_a =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().cloned().unwrap());
    let editor_b_focus = workspace_b.update_in(cx, |workspace, window, cx| {
        assert!(workspace.panel::<AgentPanel>(cx).is_none());
        let editor = cx.new(|cx| editor::Editor::single_line(window, cx));
        workspace.active_pane().update(cx, |pane, cx| {
            pane.add_item(Box::new(editor.clone()), true, false, None, window, cx);
        });
        editor.focus_handle(cx)
    });
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a, None, window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    fake_b.state.lock().probe_delay = Some(Duration::from_secs(1));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.focus_handle.focus(window, cx);
        sidebar.activate_terminal_entry(
            metadata,
            ThreadEntryWorkspace::Open(workspace_b.clone()),
            false,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    fake_b.state.lock().probe_delay = None;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b
    );
    let terminal_view = workspace_b.read_with(cx, |workspace, cx| {
        let panel = workspace
            .panel::<AgentPanel>(cx)
            .expect("AgentPanel should load for target workspace");
        assert!(panel.read(cx).has_terminal(terminal_id));
        assert_eq!(panel.read(cx).active_terminal_id(), Some(terminal_id));
        panel
            .read(cx)
            .visible_terminal_view()
            .expect("activated terminal view should be visible")
            .clone()
    });
    cx.update(|window, cx| {
        assert!(terminal_view.focus_handle(cx).is_focused(window));
        assert!(!editor_b_focus.is_focused(window));
    });
    assert!(fake_b.attach_history().contains(&session_name));
}

#[gpui::test]
async fn test_agent_panel_terminals_appear_in_sidebar_and_search(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Dev Server"]
    );
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Terminal { terminal_id: active_terminal_id, .. }) if *active_terminal_id == terminal_id),
            "expected active terminal entry, got {:?}",
            sidebar.active_entry,
        );
        assert!(
            sidebar.contents.entries.iter().any(|entry| {
                matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id && terminal.metadata.display_title().as_ref() == "Dev Server")
            }),
            "expected the inserted terminal to appear in sidebar contents",
        );
    });
    sidebar.read_with(cx, |_sidebar, cx| {
        let store = TerminalThreadMetadataStore::global(cx).read(cx);
        let metadata = store
            .entry(terminal_id)
            .expect("terminal metadata should be persisted");
        assert_eq!(metadata.title.as_ref(), "");
        assert_eq!(
            metadata.custom_title.as_ref().map(|title| title.as_ref()),
            Some("Dev Server")
        );
        assert_eq!(metadata.display_title().as_ref(), "Dev Server");
        assert!(
            metadata
                .folder_paths()
                .paths()
                .iter()
                .any(|path| path.as_path() == Path::new("/my-project"))
        );
    });

    type_in_search(&sidebar, "server", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Dev Server  <== selected"]
    );

    type_in_search(&sidebar, "missing", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        Vec::<String>::new()
    );
}

#[gpui::test]
async fn test_sidebar_shows_live_dragged_terminal_without_persisting_it(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let fake_shpool = project.update(cx, |project, _cx| project.enable_fake_shpool(&[]));
    let (multi_workspace, visual_context) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    visual_context.update(|_window, cx| {
        cx.update_flags(true, vec!["agent-panel-terminal".to_string()]);
    });
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, visual_context);
    let workspace = multi_workspace.read_with(visual_context, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    let (source_pane, terminal_view, dragged_tab) =
        workspace.update_in(visual_context, |workspace, window, cx| {
            let source_pane = workspace.active_pane().clone();
            let project = workspace.project().clone();
            let terminal_settings =
                terminal::terminal_settings::TerminalSettings::get_global(cx).clone();
            let path_style = project.read(cx).path_style(cx);
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    terminal_settings.cursor_shape,
                    terminal_settings.alternate_scroll,
                    terminal_settings.max_scroll_history_lines,
                    0,
                    cx.background_executor(),
                    path_style,
                )
                .subscribe(cx)
            });
            let terminal_view = cx.new(|cx| {
                let mut terminal_view = terminal_view::TerminalView::new(
                    terminal,
                    workspace.weak_handle(),
                    workspace.database_id(),
                    project.downgrade(),
                    window,
                    cx,
                );
                terminal_view.set_custom_title(Some("Moved Terminal".to_string()), cx);
                terminal_view
            });
            source_pane.update(cx, |pane, cx| {
                pane.add_item(
                    Box::new(terminal_view.clone()),
                    true,
                    false,
                    None,
                    window,
                    cx,
                );
            });
            let dragged_tab = workspace::DraggedTab {
                pane: source_pane.clone(),
                item: Box::new(terminal_view.clone()),
                ix: 0,
                detail: 0,
                is_active: true,
            };
            (source_pane, terminal_view, dragged_tab)
        });

    let handled = panel.update_in(visual_context, |panel, window, cx| {
        panel.handle_test_dragged_terminal_tab(&dragged_tab, window, cx)
    });
    assert!(handled, "the live terminal drop should be handled");
    visual_context.run_until_parked();
    assert_eq!(
        source_pane.read_with(visual_context, |pane, _cx| pane.items_len()),
        0,
        "the accepted drop should detach the terminal from its source pane"
    );

    let terminal_id = panel
        .read_with(visual_context, |panel, _cx| panel.active_terminal_id())
        .expect("dragged terminal should become active");
    assert!(
        visible_entries_as_strings(&sidebar, visual_context)
            .iter()
            .any(|entry| entry.contains("Moved Terminal")),
        "the live terminal should appear in the sidebar without a database row"
    );
    sidebar.read_with(visual_context, |_sidebar, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none(),
            "the dragged terminal must remain absent from persistent metadata"
        );
    });

    terminal_view.update(visual_context, |terminal_view, cx| {
        terminal_view.set_custom_title(Some("Renamed Live Terminal".to_string()), cx);
    });
    visual_context.run_until_parked();
    assert!(
        visible_entries_as_strings(&sidebar, visual_context)
            .iter()
            .any(|entry| entry.contains("Renamed Live Terminal")),
        "live metadata refresh should update the sidebar row"
    );
    sidebar.read_with(visual_context, |_sidebar, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        );
    });

    let other_terminal_id = panel
        .update_in(visual_context, |panel, window, cx| {
            panel.insert_test_terminal("Other", true, window, cx)
        })
        .expect("persistent test terminal should be inserted");
    visual_context.run_until_parked();
    assert_eq!(
        panel.read_with(visual_context, |panel, _cx| panel.active_terminal_id()),
        Some(other_terminal_id)
    );

    let other_row_count = sidebar.read_with(visual_context, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    ListEntry::Terminal(terminal)
                        if terminal.metadata.terminal_id == other_terminal_id
                )
            })
            .count()
    });
    assert_eq!(
        other_row_count, 1,
        "the persistent row should be deduplicated"
    );

    let (live_metadata, live_workspace) = sidebar.read_with(visual_context, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("live terminal row should remain visible")
    });
    sidebar.update_in(visual_context, |sidebar, window, cx| {
        sidebar.activate_terminal_entry(live_metadata, live_workspace, false, window, cx);
    });
    visual_context.run_until_parked();
    panel.read_with(visual_context, |panel, _cx| {
        assert_eq!(panel.active_terminal_id(), Some(terminal_id));
        assert_eq!(
            panel
                .visible_terminal_view()
                .map(|terminal_view| terminal_view.entity_id()),
            Some(terminal_view.entity_id()),
            "sidebar activation should return to the same terminal view"
        );
    });

    // This terminal was loaded without a persistent session. Closing it from
    // the sidebar must not attempt a shpool kill, even if kills would fail.
    fake_shpool.state.lock().kill_error = Some("shpool unavailable".into());
    close_terminal_from_sidebar(&sidebar, terminal_id, visual_context);
    visual_context.run_until_parked();
    assert!(
        fake_shpool.kill_history().is_empty(),
        "a loaded nonpersistent terminal must not attempt a session kill"
    );
    assert!(
        !visible_entries_as_strings(&sidebar, visual_context)
            .iter()
            .any(|entry| entry.contains("Renamed Live Terminal"))
    );
    panel.read_with(visual_context, |panel, _cx| {
        assert!(!panel.has_terminal(terminal_id));
        assert!(panel.has_terminal(other_terminal_id));
    });
    sidebar.read_with(visual_context, |sidebar_value, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_none());
        assert!(store.read(cx).entry(other_terminal_id).is_some());
        assert_eq!(
            sidebar_value
                .contents
                .entries
                .iter()
                .filter(|entry| {
                    matches!(
                        entry,
                        ListEntry::Terminal(terminal)
                            if terminal.metadata.terminal_id == other_terminal_id
                    )
                })
                .count(),
            1
        );
    });
    assert!(fake_shpool.attach_history().is_empty());
    assert!(fake_shpool.kill_history().is_empty());
}

#[gpui::test]
async fn test_sidebar_close_restored_unavailable_terminal_preserves_session_metadata(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let fake_shpool = project.update(cx, |project, _cx| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Managed terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/my-project",
        )])),
        remote_connection: None,
        working_directory: None,
    };
    fake_shpool.add_session(terminal_id.session_name());
    {
        let mut state = fake_shpool.state.lock();
        state.available = false;
        state.kill_error = Some("shpool unavailable".into());
    }
    cx.update(|_window, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    panel.update_in(cx, |panel, window, cx| {
        panel.restore_terminal(
            metadata,
            true,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();

    assert_eq!(fake_shpool.kill_history(), vec![terminal_id.session_name()]);
    assert!(fake_shpool.has_session(&terminal_id.session_name()));
    assert!(
        visible_entries_as_strings(&sidebar, cx)
            .iter()
            .any(|entry| entry.contains("Managed terminal"))
    );
    sidebar.read_with(cx, |_sidebar, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some()
        );
    });
    assert!(panel.read_with(cx, |panel, _cx| panel.has_terminal(terminal_id)));
}

#[gpui::test]
async fn test_delayed_terminal_close_does_not_reopen_detached_neighbor(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/closing-project", cx).await;
    let fs = project.read_with(cx, |project, _| project.fs().clone());
    fs.as_fake()
        .insert_tree("/neighbor-project", serde_json::json!({}))
        .await;
    let neighbor_project = project::Project::test(fs, ["/neighbor-project".as_ref()], cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let closing_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let neighbor_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        let state = mw.workspace().read(cx).app_state().clone();
        let workspace = cx.new(|cx| Workspace::new(None, neighbor_project, state, window, cx));
        mw.add(workspace.clone(), window, cx);
        workspace
    });
    let neighbor_panel = add_agent_panel(&neighbor_workspace, cx);
    let neighbor_id = neighbor_panel.update_in(cx, |panel, window, cx| {
        panel
            .insert_test_terminal("Neighbor", false, window, cx)
            .unwrap()
    });
    let closing_id = panel.update_in(cx, |panel, window, cx| {
        panel
            .insert_test_terminal("Closing", true, window, cx)
            .unwrap()
    });
    let session = closing_id.session_name();
    fake.add_session(&session);
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));
    cx.run_until_parked();
    sidebar.read_with(cx, |sidebar, cx| {
        let closing = sidebar.contents.entries.iter().position(|entry| {
            matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == closing_id)
        }).unwrap();
        assert!(matches!(sidebar.neighboring_activatable_entry(closing, cx),
            Some(ActivatableEntry::Terminal { metadata, workspace: ThreadEntryWorkspace::Open(workspace) })
                if metadata.terminal_id == neighbor_id && workspace == neighbor_workspace));
    });

    close_terminal_from_sidebar(&sidebar, closing_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session.clone()]);
    let neighbor_key =
        neighbor_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
    assert!(
        multi_workspace
            .update_in(cx, |mw, window, cx| {
                mw.remove_project_group(&neighbor_key, window, cx)
            })
            .await
            .unwrap()
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session));
    assert!(!panel.read_with(cx, |panel, _| panel.has_terminal(closing_id)));
    multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(mw.workspace(), &closing_workspace);
        assert!(
            mw.workspaces()
                .all(|workspace| workspace != &neighbor_workspace)
        );
    });
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(neighbor_id)
                .is_some()
        );
    });
}

#[gpui::test]
async fn test_closing_last_agent_panel_terminal_restores_empty_header(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    assert_project_header_has_threads(&sidebar, "my-project", false, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    assert_project_header_has_threads(&sidebar, "my-project", true, cx);

    let (terminal_metadata, terminal_workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("terminal should be visible in sidebar")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&terminal_metadata, &terminal_workspace, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, cx| {
        assert!(!panel.has_terminal(terminal_id));
        assert!(
            panel.active_view_is_new_draft(cx),
            "closing the active terminal should leave the panel on its empty draft"
        );
    });
    // Closing the terminal drops the user back onto the panel's empty
    // draft. The sidebar mirrors that with a "New {agent} Thread"
    // placeholder row, so the header reports having threads.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  New Zed Agent Thread"]
    );
    assert_project_header_has_threads(&sidebar, "my-project", true, cx);

    let project_group_key = multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace.workspace().read(cx).project_group_key(cx)
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.toggle_collapse(&project_group_key, window, cx);
    });
    cx.run_until_parked();

    // Collapsed: header hides children but still reports the placeholder
    // as a thread present in the group.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["> [my-project]"]
    );
    assert_project_header_has_threads(&sidebar, "my-project", true, cx);
}

#[gpui::test]
async fn test_agent_panel_terminal_metadata_remains_visible_after_panel_is_removed(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.remove_panel(&panel, window, cx);
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert!(workspace.read_with(cx, |workspace, cx| {
        workspace.panel::<AgentPanel>(cx).is_none()
    }));
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Dev Server"]
    );

    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(sidebar.contents.entries.iter().any(|entry| {
            matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
        }));
    });
}

#[gpui::test]
async fn test_terminal_metadata_is_deduped_across_project_groups(cx: &mut TestAppContext) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx);
    });
    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Original", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    workspace_a.update_in(cx, |workspace, window, cx| {
        workspace.remove_panel(&panel, window, cx);
    });
    let now = Utc::now();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Dev Server".into(),
        custom_title: None,
        created_at: now,
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/project-a")]),
            PathList::new(&[PathBuf::from("/project-b")]),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };

    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(
            sidebar
                .contents
                .entries
                .iter()
                .filter(|entry| {
                    matches!(
                        entry,
                        ListEntry::Terminal(terminal)
                            if terminal.metadata.terminal_id == terminal_id
                    )
                })
                .count(),
            1
        );
    });
}

#[gpui::test]
async fn test_agent_panel_terminal_shows_project_and_linked_worktree(cx: &mut TestAppContext) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", serde_json::json!({ ".git": {}, "src": {} }))
        .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let worktree_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(worktree_project.clone(), window, cx)
    });
    let panel = add_agent_panel(&worktree_workspace, cx);

    panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Dev Server {wt-feature-a}"]
    );

    type_in_search(&sidebar, "wt-feature-a", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Dev Server {wt-feature-a}  <== selected"]
    );
}

async fn assert_retained_linked_checkout(
    fs: &FakeFs,
    root: &Path,
    registration: &Path,
    file: &str,
    contents: &str,
) {
    let dot_git = root.join(".git");
    assert_eq!(
        fs.load(&dot_git).await.unwrap(),
        format!("gitdir: {}", registration.display())
    );
    assert_eq!(
        fs.load(&registration.join("gitdir")).await.unwrap(),
        dot_git.to_str().unwrap()
    );
    assert_eq!(fs.load(&root.join(file)).await.unwrap(), contents);
    let repo_git = registration.parent().unwrap().parent().unwrap();
    fs.with_git_state(repo_git, false, |state| {
        assert!(
            !state
                .refs
                .keys()
                .any(|name| name.starts_with("refs/archived-worktrees/")),
            "logical archival must not create an archive ref"
        );
    })
    .unwrap();
}

#[gpui::test]
async fn test_closing_terminal_on_archived_linked_worktree_removes_workspace(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_removes_archived_workspace(TerminalCloseSource::Sidebar, cx).await;
}

#[gpui::test]
async fn test_terminal_close_event_on_archived_linked_worktree_removes_workspace(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_removes_archived_workspace(TerminalCloseSource::AgentPanel, cx).await;
}

async fn assert_closing_terminal_removes_archived_workspace(
    source: TerminalCloseSource,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "retained terminal edits" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-a/project".as_ref()],
        cx,
    )
    .await;

    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let worktree_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(worktree_project.clone(), window, cx)
    });
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);

    let archived_session_id = acp::SessionId::new(Arc::from("archived-wt-thread"));
    save_thread_metadata(
        archived_session_id.clone(),
        Some("Archived Worktree Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );
    let archived_thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&archived_session_id)
            .expect("archived thread metadata should exist")
            .thread_id
    });
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.archive(archived_thread_id, None, cx);
        });
    });
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );
    let empty_draft_id = save_draft_metadata_with_main_paths(
        None,
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        assert!(
            agent_ui::draft_prompt_store::read(empty_draft_id, cx).is_none(),
            "empty draft should not have persisted prompt content"
        );
    });

    let terminal_id = worktree_panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();
    let fake = worktree_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_error = Some("connection lost".into());
    let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    worktree_workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
    });

    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        2,
        "should start with main and linked worktree workspaces"
    );
    let entries_before = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries_before
            .iter()
            .any(|entry| entry.contains("Dev Server") && entry.contains('{')),
        "expected linked worktree terminal before closing, got: {entries_before:?}"
    );

    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    cx.run_until_parked();
    assert!(
        !cx.has_pending_prompt(),
        "closing the terminal should not prompt to save an editor that stays open"
    );
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some(),
            "failed kill must retain terminal metadata"
        );
    });
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        2,
        "failed kill must retain the linked worktree workspace"
    );
    assert!(
        fs.is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await,
        "failed kill must retain the linked checkout"
    );

    fake.state.lock().kill_error = None;
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));
    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history().len(), 2);
    assert!(fake.has_session(&session_name));

    let added_folder = Path::new("/another-folder");
    fs.insert_tree(added_folder, serde_json::json!({})).await;
    let opened = worktree_workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_paths(
            vec![added_folder.to_path_buf()],
            workspace::OpenOptions {
                visible: Some(workspace::OpenVisible::All),
                ..Default::default()
            },
            None,
            window,
            cx,
        )
    });
    assert!(opened.await.into_iter().all(|item| item.is_none()));
    let added_worktree_id = worktree_project.read_with(cx, |project, cx| {
        let added = project
            .visible_worktrees(cx)
            .find(|worktree| worktree.read(cx).abs_path().as_ref() == added_folder)
            .expect("opening a folder must add a visible worktree");
        added.read(cx).id()
    });

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    assert!(!worktree_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    assert!(multi_workspace.read_with(cx, |multi_workspace, _| {
        multi_workspace
            .workspaces()
            .any(|workspace| workspace == &worktree_workspace)
    }));
    assert!(worktree_project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .any(|worktree| worktree.read(cx).id() == added_worktree_id)
    }));
    assert!(
        fs.is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await,
        "adding a folder during terminal stop must retain both worktrees"
    );
    cx.update(|_, cx| {
        assert!(
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entry(empty_draft_id)
                .is_some()
        );
    });

    worktree_project.update(cx, |project, cx| {
        project.remove_worktree(added_worktree_id, cx)
    });
    cx.run_until_parked();
    let terminal_id = worktree_panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .unwrap();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    cx.run_until_parked();
    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history().last(), Some(&session_name));
    assert!(fake.has_session(&session_name));

    let new_thread_session_id = acp::SessionId::new(Arc::from("started-during-terminal-stop"));
    save_thread_metadata(
        new_thread_session_id.clone(),
        Some("Started During Stop".into()),
        Utc::now(),
        None,
        None,
        &worktree_project,
        cx,
    );
    let new_thread_id = cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let thread = store
            .entry_by_session(&new_thread_session_id)
            .expect("new thread must reference the linked worktree before the stop completes");
        assert_eq!(thread.folder_paths(), &worktree_folder_paths);
        thread.thread_id
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    assert!(!worktree_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    assert!(multi_workspace.read_with(cx, |multi_workspace, _| {
        multi_workspace
            .workspaces()
            .any(|workspace| workspace == &worktree_workspace)
    }));
    assert!(
        fs.is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await
    );
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(empty_draft_id).is_some());
        assert!(!store.read(cx).entry(new_thread_id).unwrap().archived);
        store.update(cx, |store, cx| store.delete_all(vec![new_thread_id], cx));
    });

    fake.state.lock().kill_delay = None;
    let main_workspace = multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace
            .workspaces()
            .find(|workspace| workspace.read(cx).project() == &main_project)
            .unwrap()
            .clone()
    });
    let main_panel = main_workspace
        .read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx))
        .unwrap_or_else(|| add_agent_panel(&main_workspace, cx));
    let main_terminal_ids = main_panel.update_in(cx, |panel, window, cx| {
        ["Main Build", "Main Shell"]
            .map(|title| panel.insert_test_terminal(title, true, window, cx).unwrap())
    });
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace.clone(), None, window, cx);
    });
    let terminal_id = worktree_panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .unwrap();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    cx.run_until_parked();
    let neighbor_id = sidebar.read_with(cx, |sidebar, cx| {
        let position = sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
            })
            .unwrap();
        let Some(ActivatableEntry::Terminal { metadata, .. }) =
            sidebar.neighboring_activatable_entry(position, cx)
        else {
            panic!("expected a main terminal as the closing terminal's neighbor");
        };
        metadata.terminal_id
    });
    assert!(main_terminal_ids.contains(&neighbor_id));
    let other_main_terminal = main_terminal_ids
        .into_iter()
        .find(|id| *id != neighbor_id)
        .unwrap();
    main_panel.update_in(cx, |panel, window, cx| {
        panel.activate_terminal(other_main_terminal, false, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        main_panel.read_with(cx, |panel, _| panel.active_terminal_id()),
        Some(other_main_terminal)
    );
    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    cx.run_until_parked();

    assert!(!fake.has_session(&session_name));
    assert_eq!(fake.kill_history().last(), Some(&session_name));
    assert!(!worktree_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));

    let terminal_metadata_deleted = cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .read(cx)
            .entry(terminal_id)
            .is_none()
    });
    assert!(
        terminal_metadata_deleted,
        "terminal metadata should be deleted after close"
    );
    let empty_draft_metadata_kept = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(empty_draft_id)
            .is_some()
    });
    assert!(
        empty_draft_metadata_kept,
        "closing the terminal should retain an unrelated empty draft"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        2,
        "closing the terminal should retain the linked worktree workspace"
    );
    assert_eq!(
        main_panel.read_with(cx, |panel, _| panel.active_terminal_id()),
        Some(neighbor_id),
        "the automatic replacement must still select the closing terminal's neighbor"
    );
    let archived_rows = cx
        .update(|_, cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .get_archived_worktrees_for_thread(archived_thread_id, cx)
        })
        .await
        .unwrap();
    assert!(archived_rows.is_empty());
    assert!(
        !visible_entries_as_strings(&sidebar, cx)
            .iter()
            .any(|entry| entry.contains("Dev Server"))
    );
    worktree_workspace.read_with(cx, |workspace, cx| {
        assert!(
            workspace
                .items(cx)
                .any(|item| item.item_id() == dirty_item.entity_id())
        );
    });
    dirty_item.read_with(cx, |item, _| {
        assert!(item.is_dirty);
        assert_eq!(item.save_count, 0);
    });
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained terminal edits",
    )
    .await;
}

#[gpui::test]
async fn test_closing_terminal_deletes_empty_draft_when_linked_worktree_has_no_archive_root(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_deletes_empty_draft(TerminalCloseSource::Sidebar, cx).await;
}

#[gpui::test]
async fn test_terminal_close_event_deletes_empty_draft_when_linked_worktree_has_no_archive_root(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_deletes_empty_draft(TerminalCloseSource::AgentPanel, cx).await;
}

async fn assert_closing_terminal_deletes_empty_draft(
    source: TerminalCloseSource,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/unrelated", serde_json::json!({})).await;
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.insert_branches(Path::new("/project/.git"), &["main", "feature-a"]);
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/external-worktree"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let unrelated_project = project::Project::test(fs.clone(), ["/unrelated".as_ref()], cx).await;
    let worktree_project =
        project::Project::test(fs.clone(), ["/external-worktree".as_ref()], cx).await;

    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let main_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let main_panel = add_agent_panel(&main_workspace, cx);
    let main_terminal_id = main_panel.update_in(cx, |panel, window, cx| {
        panel
            .insert_test_terminal("Main Shell", true, window, cx)
            .unwrap()
    });
    let worktree_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(worktree_project.clone(), window, cx)
    });
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    let worktree_folder_paths = PathList::new(&[PathBuf::from("/external-worktree")]);
    let empty_draft_id = save_draft_metadata_with_main_paths(
        None,
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );

    let terminal_id = worktree_panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    let fake = worktree_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    let item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    worktree_workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
    });
    let unrelated_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(unrelated_project, window, cx)
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        let position = sidebar.contents.entries.iter().position(|entry| {
            matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
        }).unwrap();
        assert!(matches!(
            sidebar.neighboring_activatable_entry(position, cx),
            Some(ActivatableEntry::Terminal { metadata, .. }) if metadata.terminal_id == main_terminal_id
        ));
    });
    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    assert!(!worktree_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(mw.workspace(), &unrelated_workspace);
    });
    assert!(worktree_workspace.read_with(cx, |workspace, cx| {
        workspace
            .items(cx)
            .any(|open| open.item_id() == item.entity_id())
    }));
    item.read_with(cx, |item, _| {
        assert!(item.is_dirty);
        assert_eq!(item.save_count, 0);
    });

    let empty_draft_metadata_kept = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(empty_draft_id)
            .is_some()
    });
    assert!(
        empty_draft_metadata_kept,
        "closing a terminal should retain an unrelated draft"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_some(),
        "closing a terminal should retain the linked worktree workspace"
    );
    assert!(
        fs.is_dir(Path::new("/external-worktree")).await,
        "external linked worktree directory should remain on disk when no archive root is produced"
    );
}

#[gpui::test]
async fn test_closing_terminal_keeps_linked_worktree_workspace_with_live_editor_draft(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_keeps_live_draft(TerminalCloseSource::Sidebar, cx).await;
}

#[gpui::test]
async fn test_terminal_close_event_keeps_linked_worktree_workspace_with_live_editor_draft(
    cx: &mut TestAppContext,
) {
    assert_closing_terminal_keeps_live_draft(TerminalCloseSource::AgentPanel, cx).await;
}

async fn assert_closing_terminal_keeps_live_draft(
    source: TerminalCloseSource,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-a/project".as_ref()],
        cx,
    )
    .await;

    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let worktree_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(worktree_project.clone(), window, cx)
    });
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    let draft_id = save_draft_metadata_with_main_paths(
        Some("Worktree Draft".into()),
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );

    worktree_panel.update_in(cx, |panel, window, cx| {
        panel.load_agent_thread(
            Agent::Stub,
            draft_id,
            Some(worktree_folder_paths.clone()),
            None,
            false,
            AgentThreadSource::AgentPanel,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    let editor_text =
        worktree_panel.read_with(cx, |panel, cx| panel.editor_text_if_in_memory(draft_id, cx));
    assert_eq!(
        editor_text,
        Some(None),
        "draft should be in memory with empty editor text before editing"
    );

    let message_editor = worktree_panel.read_with(cx, |panel, cx| {
        panel
            .active_thread_view(cx)
            .expect("draft should be loaded in the agent panel")
            .read(cx)
            .message_editor
            .clone()
    });
    message_editor.update_in(cx, |editor, window, cx| {
        editor.set_text("keep this draft", window, cx);
    });

    let terminal_id = worktree_panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();
    let live_blocks = worktree_panel.read_with(cx, |panel, cx| {
        panel.draft_prompt_blocks_if_in_memory(draft_id, cx)
    });
    assert!(
        matches!(
            live_blocks.as_deref(),
            Some([acp_v2::ContentBlock::Text(text)]) if text.text == "keep this draft"
        ),
        "edited draft should still be readable from the panel after opening the terminal"
    );

    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        2,
        "should start with main and linked worktree workspaces"
    );

    source.close(&sidebar, &worktree_panel, terminal_id, cx);
    for _ in 0..4 {
        cx.run_until_parked();
    }

    let terminal_metadata_deleted = cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .read(cx)
            .entry(terminal_id)
            .is_none()
    });
    assert!(
        terminal_metadata_deleted,
        "terminal metadata should be deleted after close"
    );
    let unarchived_worktree_threads = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries_for_path(&worktree_folder_paths, None)
            .count()
    });
    assert_eq!(
        unarchived_worktree_threads, 1,
        "edited draft should remain as a worktree thread reference"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_some(),
        "linked worktree workspace should stay open while an edited draft references it"
    );
    assert!(
        fs.is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await,
        "linked worktree directory should remain on disk while an edited draft references it"
    );
}

#[gpui::test]
async fn test_archive_selected_draft_archives_linked_worktree_after_last_draft(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "retained draft edits" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-a/project".as_ref()],
        cx,
    )
    .await;

    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let worktree_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(worktree_project.clone(), window, cx)
    });
    add_agent_panel(&worktree_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    let first_draft_id = save_draft_metadata_with_main_paths(
        Some("First Draft".into()),
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );
    let second_draft_id = save_draft_metadata_with_main_paths(
        Some("Second Draft".into()),
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 4, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        agent_ui::draft_prompt_store::write(
            first_draft_id,
            &[acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "first draft",
            ))],
            cx,
        )
    })
    .await
    .expect("first draft prompt should persist");
    cx.update(|_, cx| {
        agent_ui::draft_prompt_store::write(
            second_draft_id,
            &[acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "second draft",
            ))],
            cx,
        )
    })
    .await
    .expect("second draft prompt should persist");
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let first_draft_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == first_draft_id
                )
            })
            .expect("first draft should be visible in sidebar")
    });
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(first_draft_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    let first_draft_metadata_deleted = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(first_draft_id)
            .is_none()
    });
    assert!(
        first_draft_metadata_deleted,
        "first discarded draft metadata should be deleted"
    );
    let second_draft_metadata_kept = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(second_draft_id)
            .is_some()
    });
    assert!(
        second_draft_metadata_kept,
        "discarding the first draft should retain the second draft"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_some(),
        "linked worktree workspace should remain while another draft references it"
    );
    assert!(
        fs.is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await,
        "linked worktree directory should remain while another draft references it"
    );

    let second_draft_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == second_draft_id
                )
            })
            .expect("second draft should be visible in sidebar")
    });
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(second_draft_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    let second_draft_metadata_deleted = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(second_draft_id)
            .is_none()
    });
    assert!(
        second_draft_metadata_deleted,
        "last discarded draft metadata should be deleted"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_some(),
        "discarding the last draft should retain the open workspace"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained draft edits",
    )
    .await;
}

#[gpui::test]
async fn test_archive_selected_draft_archives_closed_linked_worktree(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "retained draft edits" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    let draft_id = save_draft_metadata_with_main_paths(
        Some("Closed Worktree Draft".into()),
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        agent_ui::draft_prompt_store::write(
            draft_id,
            &[acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "closed draft",
            ))],
            cx,
        )
    })
    .await
    .expect("draft prompt should persist");
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let draft_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id
                )
            })
            .expect("closed worktree draft should be visible in sidebar")
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        match &sidebar.contents.entries[draft_index] {
            ListEntry::Thread(thread) => match &thread.workspace {
                ThreadEntryWorkspace::Closed { folder_paths, .. } => {
                    assert_eq!(folder_paths, &worktree_folder_paths);
                }
                ThreadEntryWorkspace::Open(_) => {
                    panic!("linked worktree draft should start closed")
                }
            },
            _ => panic!("expected draft row"),
        }
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(draft_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    let draft_metadata_deleted = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(draft_id)
            .is_none()
    });
    assert!(
        draft_metadata_deleted,
        "discarded closed worktree draft metadata should be deleted"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "discarding a closed draft should leave its workspace closed"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1,
        "discarding a closed linked worktree draft should leave only the main workspace"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained draft edits",
    )
    .await;
}

#[gpui::test]
async fn test_forget_legacy_terminal_record_does_not_stop_a_session(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    let metadata = TerminalThreadMetadata {
        terminal_id,
        title: "Legacy".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project",
        )])),
        remote_connection: None,
        working_directory: None,
        shpool_context: None,
    };
    let session = terminal_id.session_name();
    fake.add_session(&session);
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.forget_terminal_record(metadata.clone(), window, cx);
    });
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some()
        );
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.forget_terminal_record(metadata, window, cx);
    });
    cx.simulate_prompt_answer("Forget");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        );
    });
    assert!(fake.kill_history().is_empty());
    assert!(fake.has_session(&session));
}

#[gpui::test]
async fn test_failed_forget_keeps_terminal_record_and_view_until_retry(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project", cx).await;
    project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let db_name = cx.update(|cx| TestTerminalMetadataDbName::global(cx));
    let db = db::open_test_db::<()>(&db_name).await;
    let metadata = TerminalThreadMetadata {
        terminal_id: TerminalId::new(),
        title: "Legacy".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
        shpool_context: None,
    };
    let terminal_id = metadata.terminal_id;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let store = cx.update(|_, cx| TerminalThreadMetadataStore::global(cx));
    store.update(cx, |store, cx| store.save(metadata.clone(), cx));
    panel.update_in(cx, |panel, window, cx| {
        panel.restore_terminal(metadata, false, AgentThreadSource::AgentPanel, None, window, cx);
    });
    cx.run_until_parked();
    panel.read_with(cx, |panel, cx| {
        assert!(panel.has_terminal(terminal_id));
        assert!(!panel.has_live_or_pending_terminal(terminal_id, cx));
    });
    let metadata = store.read_with(cx, |store, _| store.entry(terminal_id).unwrap().clone());
    let error_notification = NotificationId::unique::<String>();
    workspace.update(cx, |workspace, cx| {
        workspace.dismiss_notification(&error_notification, cx);
    });
    let has_row = |cx: &VisualTestContext| {
        sidebar.read_with(cx, |sidebar, _| {
            sidebar.contents.entries.iter().any(|entry| {
                matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
            })
        })
    };
    assert!(has_row(cx));

    db.write(|conn| {
        conn.exec(
            "CREATE TRIGGER reject_terminal_forget BEFORE DELETE ON sidebar_terminal_threads \
             BEGIN SELECT RAISE(ABORT, 'injected terminal record deletion failure'); END",
        )?()
    })
    .await
    .unwrap();
    let confirm_forget = |cx: &mut VisualTestContext| {
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.forget_terminal_record(metadata.clone(), window, cx);
        });
        cx.simulate_prompt_answer("Forget");
        cx.run_until_parked();
    };
    confirm_forget(cx);
    assert!(workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&error_notification)
    }));
    store.read_with(cx, |store, _| {
        assert_eq!(store.entry(terminal_id), Some(&metadata));
    });
    assert!(has_row(cx));
    assert!(panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));

    db.write(|conn| conn.exec("DROP TRIGGER reject_terminal_forget")?())
        .await
        .unwrap();
    confirm_forget(cx);
    assert!(store.read_with(cx, |store, _| store.entry(terminal_id).is_none()));
    assert!(!has_row(cx));
    assert!(!panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
}

#[gpui::test]
async fn test_terminal_close_event_closes_sidebar_terminal(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Dev Server"]
    );

    TerminalCloseSource::AgentPanel.close(&sidebar, &panel, terminal_id, cx);
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(!panel.has_terminal(terminal_id));
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(sidebar.contents.entries.iter().all(|entry| {
            !matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
        }));
    });
    sidebar.read_with(cx, |_sidebar, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none(),
            "terminal metadata should be deleted when the terminal requests close"
        );
    });
}

#[gpui::test]
async fn test_terminal_close_event_activates_neighbor(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let build_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal_with_persistence("Build", true, false, window, cx)
        })
        .expect("build test terminal should be inserted");
    let server_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Server", true, window, cx)
        })
        .expect("server test terminal should be inserted");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(build_terminal_id)
                .is_none(),
            "the live fallback terminal must have no persisted row"
        );
    });

    TerminalCloseSource::AgentPanel.close(&sidebar, &panel, server_terminal_id, cx);
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(!panel.has_terminal(server_terminal_id));
        assert_eq!(panel.active_terminal_id(), Some(build_terminal_id));
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Terminal { terminal_id, .. }) if *terminal_id == build_terminal_id),
            "expected remaining terminal to become active, got {:?}",
            sidebar.active_entry,
        );
    });
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Build"]
    );

    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (alternate_id, closing_id) = panel.update_in(cx, |panel, window, cx| {
        (
            panel
                .insert_test_terminal("Alternate", true, window, cx)
                .unwrap(),
            panel
                .insert_test_terminal("Closing", true, window, cx)
                .unwrap(),
        )
    });
    let session_name = closing_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));
    cx.run_until_parked();
    let selected_id = sidebar.read_with(cx, |sidebar, cx| {
        assert!(
            sidebar
                .active_entry
                .as_ref()
                .is_some_and(|entry| entry.is_active_terminal(closing_id))
        );
        let position = sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == closing_id)
            })
            .unwrap();
        let Some(ActivatableEntry::Terminal { metadata, .. }) =
            sidebar.neighboring_activatable_entry(position, cx)
        else {
            panic!("the closing terminal must have a fallback terminal");
        };
        if metadata.terminal_id == build_terminal_id {
            alternate_id
        } else {
            build_terminal_id
        }
    });

    TerminalCloseSource::AgentPanel.close(&sidebar, &panel, closing_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    panel.update_in(cx, |panel, window, cx| {
        panel.activate_terminal(selected_id, true, window, cx);
    });
    cx.run_until_parked();

    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    panel.read_with(cx, |panel, _| {
        assert!(!panel.has_terminal(closing_id));
        assert_eq!(panel.active_terminal_id(), Some(selected_id));
    });
    sidebar.read_with(cx, |sidebar, _| {
        assert!(
            sidebar
                .active_entry
                .as_ref()
                .is_some_and(|entry| entry.is_active_terminal(selected_id)),
            "stop completion must preserve the terminal selected while waiting"
        );
    });
}

#[gpui::test]
async fn test_terminal_process_exit_keeps_terminal_thread(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    panel.update(cx, |panel, cx| {
        panel.emit_test_terminal_exit(terminal_id, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(panel.has_terminal(terminal_id));
        assert_eq!(panel.active_terminal_id(), Some(terminal_id));
    });
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Dev Server"]
    );
    sidebar.read_with(cx, |_sidebar, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some(),
            "terminal metadata should survive its process exiting"
        );
    });
}

#[gpui::test]
async fn test_agent_panel_terminal_notifications_update_sidebar(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let build_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Build", true, window, cx)
        })
        .expect("build test terminal should be inserted");
    let server_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Server", true, window, cx)
        })
        .expect("server test terminal should be inserted");
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert_eq!(panel.active_terminal_id(), Some(server_terminal_id));
    });

    panel.update(cx, |panel, cx| {
        panel.emit_test_terminal_bell(build_terminal_id, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        assert!(sidebar.has_notifications(cx));
        assert!(sidebar.contents.notified_terminals.contains(&build_terminal_id));
        assert!(sidebar.contents.entries.iter().any(|entry| {
            matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == build_terminal_id && terminal.has_notification)
        }));
    });

    panel.update_in(cx, |panel, window, cx| {
        panel.activate_terminal(build_terminal_id, true, window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        assert!(!sidebar.has_notifications(cx));
        assert!(
            !sidebar
                .contents
                .notified_terminals
                .contains(&build_terminal_id)
        );
    });
}

#[gpui::test]
async fn test_thread_switcher_can_activate_agent_panel_terminal(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let build_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Build", true, window, cx)
        })
        .expect("build test terminal should be inserted");
    let server_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Server", true, window, cx)
        })
        .expect("server test terminal should be inserted");
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    let (entry_terminal_ids, selected_terminal_id) = sidebar.read_with(cx, |sidebar, cx| {
        let switcher = sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open");
        let switcher = switcher.read(cx);
        let entry_terminal_ids = switcher
            .entries()
            .iter()
            .map(|entry| {
                entry
                    .terminal_id()
                    .expect("expected terminal switcher entry")
            })
            .collect::<Vec<_>>();
        let selected_terminal_id = switcher
            .selected_entry()
            .expect("switcher should have selected entry")
            .terminal_id()
            .expect("expected selected terminal switcher entry");
        (entry_terminal_ids, selected_terminal_id)
    });

    assert_eq!(entry_terminal_ids.len(), 2);
    assert!(entry_terminal_ids.contains(&build_terminal_id));
    assert!(entry_terminal_ids.contains(&server_terminal_id));

    sidebar.update_in(cx, |sidebar, window, cx| {
        let switcher = sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open");
        let focus = switcher.focus_handle(cx);
        focus.dispatch_action(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert_eq!(panel.active_terminal_id(), Some(selected_terminal_id));
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Terminal { terminal_id, .. }) if *terminal_id == selected_terminal_id),
            "expected selected terminal to become active, got {:?}",
            sidebar.active_entry,
        );
    });
}

#[gpui::test]
async fn test_thread_switcher_includes_terminal_metadata_for_open_project_group(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Feature Terminal", true, window, cx)
        })
        .expect("test terminal should be inserted");
    panel.update_in(cx, |panel, window, cx| {
        panel.close_terminal(terminal_id, window, cx);
    });
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-newer")),
        Some("Newer Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-older")),
        Some("Older Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );

    let created_at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Feature Terminal".into(),
        custom_title: None,
        created_at,
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/project")]),
            PathList::new(&[PathBuf::from("/project-feature")]),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        let switcher = sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open");
        assert!(
            switcher
                .read(cx)
                .entries()
                .iter()
                .any(|entry| entry.terminal_id() == Some(terminal_id)),
            "terminal metadata row should be included like a closed thread row"
        );
    });
}

#[gpui::test]
async fn test_thread_switcher_preserves_closed_terminal_linked_worktree_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Feature Terminal", true, window, cx)
        })
        .expect("test terminal should be inserted");
    panel.update_in(cx, |panel, window, cx| {
        panel.close_terminal(terminal_id, window, cx);
    });
    let created_at = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap();
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Feature Terminal".into(),
        custom_title: None,
        created_at,
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/project")]),
            worktree_folder_paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    });
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "linked worktree workspace should start closed"
    );

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        let switcher = sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open");
        match switcher
            .read(cx)
            .selected_entry()
            .expect("switcher should select the terminal row by default")
        {
            ThreadSwitcherEntry::Terminal(entry) => {
                assert_eq!(entry.metadata.terminal_id, terminal_id);
                match &entry.workspace {
                    ThreadEntryWorkspace::Closed {
                        folder_paths,
                        project_group_key,
                    } => {
                        assert_eq!(folder_paths, &worktree_folder_paths);
                        assert_eq!(
                            project_group_key.path_list(),
                            &PathList::new(&[PathBuf::from("/project")])
                        );
                    }
                    ThreadEntryWorkspace::Open(_) => {
                        panic!("closed terminal row should retain its linked worktree target")
                    }
                }
            }
            ThreadSwitcherEntry::Thread(_) => {
                panic!("terminal row should be selected by default")
            }
        }
    });
}

#[gpui::test]
async fn test_thread_switcher_opens_closed_linked_worktree_thread_in_its_worktree(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                    "feature-b": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-b",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-b/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-b",
            "src": {},
        }),
    )
    .await;
    for name in ["feature-a", "feature-b"] {
        fs.add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            false,
            git::repository::Worktree {
                path: PathBuf::from(format!("/worktrees/project/{name}/project")),
                ref_name: Some(format!("refs/heads/{name}").into()),
                sha: "aaa".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
    }
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let main_paths = PathList::new(&[PathBuf::from("/project")]);
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    save_thread_metadata_with_main_paths(
        "feature-thread",
        "Feature Thread",
        worktree_folder_paths.clone(),
        main_paths.clone(),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        cx,
    );
    save_thread_metadata_with_main_paths(
        "main-thread",
        "Main Thread",
        main_paths.clone(),
        main_paths,
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );

    let sibling_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-b/project".as_ref()],
        cx,
    )
    .await;
    sibling_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        MultiWorkspace::test_new(sibling_project.clone(), window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();
    let feature_selection = sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open")
            .read(cx)
            .entries()
            .iter()
            .find_map(|entry| match entry {
                ThreadSwitcherEntry::Thread(thread)
                    if thread.metadata.title.as_ref().map(|title| title.as_ref())
                        == Some("Feature Thread") =>
                {
                    Some(entry.selection())
                }
                _ => None,
            })
            .expect("the closed worktree thread should be listed")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.confirm_switcher_selection(&feature_selection, window, cx);
    });
    cx.run_until_parked();

    let active_root_paths = multi_workspace.read_with(cx, |multi_workspace, cx| {
        PathList::new(&multi_workspace.workspace().read(cx).root_paths(cx))
    });
    assert_eq!(active_root_paths, worktree_folder_paths);
}

#[gpui::test]
async fn test_archive_selected_terminal_archives_closed_linked_worktree(cx: &mut TestAppContext) {
    assert_archiving_closed_terminal_worktree(false, cx).await;
}

#[gpui::test]
async fn test_terminal_archive_rolls_back_when_owner_arrives_during_persistence(
    cx: &mut TestAppContext,
) {
    assert_archiving_closed_terminal_worktree(true, cx).await;
}

async fn assert_archiving_closed_terminal_worktree(
    add_archive_owner: bool,
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "edits beside saved terminal" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let linked_project = if add_archive_owner {
        let root = Path::new("/worktrees/project/feature-a/project");
        let project = project::Project::test(fs.clone(), [root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        Some(project)
    } else {
        None
    };
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Feature Terminal".into(),
        custom_title: None,
        created_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/project")]),
            worktree_folder_paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    let late_owner = TerminalThreadMetadata {
        terminal_id: TerminalId::new(),
        ..metadata.clone()
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    });
    let block_archive_ref = add_archive_owner.then(|| {
        let session_id = "archived-worktree-thread";
        save_thread_metadata_with_main_paths(
            session_id,
            "Previously archived thread",
            worktree_folder_paths.clone(),
            PathList::new(&[PathBuf::from("/project")]),
            Utc::now(),
            cx,
        );
        let thread_id = cx.update(|_, cx| {
            let store = ThreadMetadataStore::global(cx);
            let thread_id = store
                .read(cx)
                .entry_by_session(&acp::SessionId::new(Arc::from(session_id)))
                .unwrap()
                .thread_id;
            store.update(cx, |store, cx| store.archive(thread_id, None, cx));
            thread_id
        });
        let repo = main_project.read_with(cx, |project, cx| {
            project.repositories(cx).values().next().unwrap().clone()
        });
        let (tx, rx) = async_channel::bounded::<()>(1);
        let gate = repo.update(cx, |repo, _| {
            repo.send_job("hold archive ref write", None, move |_, _| async move {
                rx.recv().await.unwrap();
            })
        });
        (thread_id, repo, tx, gate)
    });
    let empty_draft_id = save_draft_metadata_with_main_paths(
        None,
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        assert!(
            agent_ui::draft_prompt_store::read(empty_draft_id, cx).is_none(),
            "empty draft should not have persisted prompt content"
        );
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let terminal_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id))
            .expect("terminal should be visible in sidebar")
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        match &sidebar.contents.entries[terminal_index] {
            ListEntry::Terminal(terminal) => match &terminal.workspace {
                ThreadEntryWorkspace::Closed { folder_paths, .. } => {
                    assert_eq!(folder_paths, &worktree_folder_paths);
                }
                ThreadEntryWorkspace::Open(_) => {
                    panic!("linked worktree terminal should start closed")
                }
            },
            _ => panic!("expected terminal row"),
        }
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(terminal_index);
    });
    let fake = main_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));

    let terminal_metadata_deleted = cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .read(cx)
            .entry(terminal_id)
            .is_none()
    });
    assert!(
        terminal_metadata_deleted,
        "terminal metadata should be deleted after closing from the sidebar"
    );
    let empty_draft_metadata_kept = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(empty_draft_id)
            .is_some()
    });
    assert!(
        empty_draft_metadata_kept,
        "closing a terminal should retain an unrelated empty draft"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "stopping a closed terminal should leave its workspace closed"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1,
        "closing a closed linked worktree terminal should leave only the main workspace"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "edits beside saved terminal",
    )
    .await;

    if let Some((thread_id, repo, release_ref, ref_gate)) = block_archive_ref {
        let read_archive = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                ThreadMetadataStore::global(cx)
                    .read(cx)
                    .get_archived_worktrees_for_thread(thread_id, cx)
            })
        };
        assert!(read_archive(cx).await.unwrap().is_empty());

        // Exercise the former Git rollback separately from the terminal close action.
        let root = Path::new("/worktrees/project/feature-a/project");
        let linked_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
            mw.test_add_workspace(linked_project.unwrap(), window, cx)
        });
        sidebar.update(cx, |sidebar, cx| {
            let plan =
                thread_worktree_archive::build_root_plan(root, None, &[linked_workspace], cx)
                    .expect("historical terminal cleanup needs a linked worktree plan");
            sidebar.start_detached_archive_worktree_task(
                vec![plan],
                ArchiveRootOwners {
                    thread: None,
                    terminal: Some(terminal_id),
                    detached_workspaces: Vec::new(),
                },
                cx,
            );
        });
        let is_job_pending = |description: &str, cx: &gpui::VisualTestContext| {
            repo.read_with(cx, |repo, _| {
                let jobs = repo.job_debug_queue().to_debug_value();
                jobs["entries"].as_array().unwrap().iter().any(|job| {
                    job["description"].as_str() == Some(description)
                        && job["status"].as_str() == Some("Pending")
                })
            })
        };
        cx.run_until_parked();
        assert!(read_archive(cx).await.unwrap().is_empty());
        assert!(is_job_pending("edit_ref", cx));
        let (release_remove, remove_gate_rx) = async_channel::bounded::<()>(1);
        let remove_gate = repo.update(cx, |repo, _| {
            repo.send_job("hold worktree removal", None, move |_, _| async move {
                remove_gate_rx.recv().await.unwrap();
            })
        });
        release_ref.send(()).await.unwrap();
        ref_gate.await.unwrap();
        cx.run_until_parked();
        assert!(is_job_pending("remove_worktree", cx));
        assert_eq!(read_archive(cx).await.unwrap().len(), 1);

        cx.update(|_, cx| {
            TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
                assert!(store.entry(terminal_id).is_none());
                store.save(late_owner, cx);
            });
        });
        release_remove.send(()).await.unwrap();
        remove_gate.await.unwrap();
        cx.run_until_parked();
        assert!(read_archive(cx).await.unwrap().is_empty());
        assert_retained_linked_checkout(
            &fs,
            root,
            Path::new("/project/.git/worktrees/feature-a"),
            "src/main.rs",
            "edits beside saved terminal",
        )
        .await;
    }
}

#[gpui::test]
async fn test_worktree_archive_keeps_checkpoint_after_git_cleanup_failure(cx: &mut TestAppContext) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::GitCleanup, cx).await;
}

#[gpui::test]
async fn test_worktree_archive_keeps_checkpoint_after_partial_directory_removal(
    cx: &mut TestAppContext,
) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::PartialDirectoryRemoval, cx)
        .await;
}

#[gpui::test]
async fn test_worktree_archive_keeps_first_checkpoint_after_second_root_failure(
    cx: &mut TestAppContext,
) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::BeforeDeletion, cx).await;
}

#[gpui::test]
async fn test_worktree_archive_keeps_first_checkpoint_after_second_root_cancellation(
    cx: &mut TestAppContext,
) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::Cancellation, cx).await;
}

#[gpui::test]
async fn test_thread_archive_rechecks_owners_before_queued_removal(cx: &mut TestAppContext) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::QueuedOwner, cx).await;
}

#[gpui::test]
async fn test_thread_archive_preserves_edits_after_checkpoint(cx: &mut TestAppContext) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::QueuedEdit, cx).await;
}

#[gpui::test]
async fn test_worktree_restore_retries_after_partial_archive_removal(cx: &mut TestAppContext) {
    assert_interrupted_worktree_archive(SecondRootArchiveFailure::RestoreAfterPartialRemoval, cx)
        .await;
}

#[derive(Clone, Copy)]
enum SecondRootArchiveFailure {
    GitCleanup,
    PartialDirectoryRemoval,
    RestoreAfterPartialRemoval,
    BeforeDeletion,
    Cancellation,
    QueuedOwner,
    QueuedEdit,
}

async fn assert_interrupted_worktree_archive(
    failure: SecondRootArchiveFailure,
    app: &mut TestAppContext,
) {
    init_test(app);
    let fs = FakeFs::new(app.executor());
    let repo_paths = [Path::new("/first"), Path::new("/second")];
    let roots = [
        Path::new("/worktrees/first/feature/first"),
        Path::new("/worktrees/second/feature/second"),
    ];
    for (repo_path, root) in repo_paths.into_iter().zip(roots) {
        let git_dir = repo_path.join(".git");
        fs.insert_tree(repo_path, serde_json::json!({ ".git": {} }))
            .await;
        fs.add_linked_worktree_for_repo(
            &git_dir,
            false,
            git::repository::Worktree {
                path: root.to_path_buf(),
                ref_name: Some("refs/heads/feature".into()),
                sha: "feature-head".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
        fs.set_head_for_repo(&git_dir, &[], "main-head");
        agent_ui::test_support::record_zed_created_worktree(fs.as_ref(), root, None, app).await;
    }
    let archived_file = "archived.txt";
    let archived_contents = "edits in the archived checkout";
    if matches!(
        failure,
        SecondRootArchiveFailure::GitCleanup
            | SecondRootArchiveFailure::RestoreAfterPartialRemoval
            | SecondRootArchiveFailure::QueuedEdit
    ) {
        fs.insert_file(
            roots[1].join(archived_file),
            archived_contents.as_bytes().to_vec(),
        )
        .await;
    }
    app.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project =
        project::Project::test(fs.clone(), repo_paths.into_iter().chain(roots), app).await;
    project
        .update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    let (multi_workspace, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let mut plans = roots.map(|root| {
        sidebar.read_with(cx, |_, cx| {
            thread_worktree_archive::build_root_plan(
                root,
                None,
                std::slice::from_ref(&workspace),
                cx,
            )
            .expect("each linked root must be eligible for archive")
        })
    });
    match failure {
        SecondRootArchiveFailure::GitCleanup => fs.set_remove_dir_error(
            repo_paths[1].join(".git/worktrees/feature"),
            "Git metadata cleanup failed".into(),
        ),
        SecondRootArchiveFailure::PartialDirectoryRemoval
        | SecondRootArchiveFailure::RestoreAfterPartialRemoval => fs.set_partial_remove_dir_error(
            roots[1],
            ".git",
            "worktree directory removal failed".into(),
        ),
        SecondRootArchiveFailure::BeforeDeletion => {
            plans[1].recorded_created_at += Duration::from_secs(1);
        }
        SecondRootArchiveFailure::Cancellation
        | SecondRootArchiveFailure::QueuedOwner
        | SecondRootArchiveFailure::QueuedEdit => {}
    }
    let session_id = "two-worktree-archive";
    save_thread_metadata_with_main_paths(
        session_id,
        "Two worktrees",
        PathList::new(&roots.map(Path::to_path_buf)),
        PathList::new(&repo_paths.map(Path::to_path_buf)),
        Utc::now(),
        cx,
    );
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let session_id = acp::SessionId::new(Arc::from(session_id));
    let thread_id = store.read_with(cx, |store, _| {
        store.entry_by_session(&session_id).unwrap().thread_id
    });
    let hold_second_ref = matches!(
        failure,
        SecondRootArchiveFailure::Cancellation
            | SecondRootArchiveFailure::QueuedOwner
            | SecondRootArchiveFailure::QueuedEdit
    )
    .then(|| {
        let repo = project.read_with(cx, |project, cx| {
            project
                .repositories(cx)
                .values()
                .find(|repo| {
                    repo.read(cx).snapshot().work_directory_abs_path.as_ref() == repo_paths[1]
                })
                .unwrap()
                .clone()
        });
        let (release, gate) = async_channel::bounded::<()>(1);
        let job = repo.update(cx, |repo, _| {
            repo.send_job("hold second archive ref", None, move |_, _| async move {
                gate.recv().await.unwrap();
            })
        });
        (repo, release, job)
    });
    sidebar.update(cx, |sidebar, cx| {
        let job = sidebar.start_archive_worktree_task(thread_id, plans.into(), Vec::new(), cx);
        store.update(cx, |store, cx| store.archive(thread_id, job, cx));
    });
    let read_rows = |cx: &VisualTestContext| {
        store.read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
    };
    cx.run_until_parked();
    if let Some((repo, release, job)) = hold_second_ref {
        let is_job_pending = |description: &str, cx: &VisualTestContext| {
            repo.read_with(cx, |repo, _| {
                let jobs = repo.job_debug_queue().to_debug_value();
                jobs["entries"].as_array().unwrap().iter().any(|job| {
                    job["description"].as_str() == Some(description)
                        && job["status"].as_str() == Some("Pending")
                })
            })
        };
        assert!(!fs.is_dir(roots[0]).await);
        assert!(fs.is_dir(roots[1]).await);
        let rows = read_rows(cx).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].worktree_path.as_path(), roots[0]);
        assert!(is_job_pending("edit_ref", cx));
        if matches!(failure, SecondRootArchiveFailure::Cancellation) {
            let pending = store.read_with(cx, |store, _| {
                store.cancel_pending_archive(thread_id).unwrap()
            });
            release.send(()).await.unwrap();
            job.await.unwrap();
            pending.await;
        } else {
            let (release_remove, gate) = async_channel::bounded::<()>(1);
            let removal_blocker = repo.update(cx, |repo, _| {
                repo.send_job(
                    "hold second worktree removal",
                    None,
                    move |_, _| async move {
                        gate.recv().await.unwrap();
                    },
                )
            });
            release.send(()).await.unwrap();
            job.await.unwrap();
            cx.run_until_parked();
            assert!(is_job_pending("remove_worktree", cx));
            assert_eq!(read_rows(cx).await.unwrap().len(), 2);
            if matches!(failure, SecondRootArchiveFailure::QueuedEdit) {
                fs.insert_file(
                    roots[1].join(archived_file),
                    b"edit after checkpoint".to_vec(),
                )
                .await;
            } else {
                cx.update(|_, cx| {
                    TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
                        store.save(
                            TerminalThreadMetadata {
                                terminal_id: TerminalId::new(),
                                shpool_context: Some(
                                    project::terminals::ShpoolSessionContext::for_test(),
                                ),
                                title: "New terminal owner".into(),
                                custom_title: None,
                                created_at: Utc::now(),
                                worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(
                                    &[roots[1].to_path_buf()],
                                )),
                                remote_connection: None,
                                working_directory: Some(roots[1].to_path_buf()),
                            },
                            cx,
                        );
                    });
                });
            }
            release_remove.send(()).await.unwrap();
            removal_blocker.await.unwrap();
        }
    }
    cx.run_until_parked();

    assert!(
        store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived),
        "the thread must remain recoverable from the archive",
    );
    let second_deleted = matches!(failure, SecondRootArchiveFailure::GitCleanup);
    let second_partial = matches!(
        failure,
        SecondRootArchiveFailure::PartialDirectoryRemoval
            | SecondRootArchiveFailure::RestoreAfterPartialRemoval
    );
    let second_checkpoint_kept = second_deleted || second_partial;
    assert!(!fs.is_dir(roots[0]).await);
    assert_eq!(fs.is_dir(roots[1]).await, !second_deleted);
    let rows = read_rows(cx).await.unwrap();
    assert_eq!(rows.len(), if second_checkpoint_kept { 2 } else { 1 });
    if second_partial {
        assert!(!fs.is_file(&roots[1].join(".git")).await);
        assert!(!project.read_with(cx, |project, cx| {
            project.has_worktree_at_or_below(roots[1], |_| false, cx)
        }));
    }
    if matches!(failure, SecondRootArchiveFailure::QueuedEdit) {
        assert_eq!(
            fs.load(&roots[1].join(archived_file)).await.unwrap(),
            "edit after checkpoint"
        );
        assert!(project.read_with(cx, |project, cx| {
            project.has_worktree_at_or_below(roots[1], |_| false, cx)
        }));
    }
    for (index, root) in roots.into_iter().enumerate() {
        let row = rows.iter().find(|row| row.worktree_path.as_path() == root);
        assert_eq!(row.is_some(), index == 0 || second_checkpoint_kept);
        fs.with_git_state(&repo_paths[index].join(".git"), false, |state| {
            if let Some(row) = row {
                let name = format!("refs/archived-worktrees/{}", row.id);
                assert_eq!(state.refs.get(&name), Some(&row.unstaged_commit_hash));
            } else {
                assert!(
                    !state
                        .refs
                        .keys()
                        .any(|name| name.starts_with("refs/archived-worktrees/"))
                );
            }
        })
        .unwrap();
    }
    let restore = |row, cx: &mut VisualTestContext| {
        cx.spawn(|mut cx| async move {
            thread_worktree_archive::restore_worktree_via_git(&row, None, &mut cx).await
        })
    };
    if matches!(
        failure,
        SecondRootArchiveFailure::RestoreAfterPartialRemoval
    ) {
        let row = rows
            .iter()
            .find(|row| row.worktree_path.as_path() == roots[1])
            .unwrap();
        fs.insert_file(
            roots[1].join(archived_file),
            b"edit after partial removal".to_vec(),
        )
        .await;
        let restored = restore(row.clone(), cx).await.unwrap();
        assert_ne!(restored.as_path(), roots[1]);
        assert_eq!(
            fs.load(&roots[1].join(archived_file)).await.unwrap(),
            "edit after partial removal"
        );
        assert_eq!(
            fs.load(&restored.join(archived_file)).await.unwrap(),
            archived_contents
        );
        assert_eq!(read_rows(cx).await.unwrap().len(), 2);
    }
    if second_deleted {
        assert!(!project.read_with(cx, |project, cx| {
            project.has_worktree_at_or_below(roots[1], |_| false, cx)
        }));
        let row = rows
            .into_iter()
            .find(|row| row.worktree_path.as_path() == roots[1])
            .unwrap();
        let entry = repo_paths[1].join(".git/worktrees/feature");
        let gitdir = fs.load(&entry.join("gitdir")).await.unwrap();
        let stale_sha = "1111111111111111111111111111111111111111";
        assert_ne!(row.original_commit_hash, stale_sha);
        fs.insert_file(entry.join("HEAD"), stale_sha.as_bytes().to_vec())
            .await;
        let occupied = roots[1].with_file_name("second-restored");
        fs.insert_tree(
            &occupied,
            serde_json::json!({ "keep.txt": "existing edits" }),
        )
        .await;
        let result = restore(row, cx).await;
        let restored_path = result.expect("stale registration should use a replacement path");
        assert_eq!(restored_path, roots[1].with_file_name("second-restored-2"));
        assert_eq!(
            fs.load(&restored_path.join(archived_file)).await.unwrap(),
            archived_contents,
        );
        let restored_pointer = fs.load(&restored_path.join(".git")).await.unwrap();
        let restored_entry = Path::new(restored_pointer.strip_prefix("gitdir:").unwrap().trim());
        assert_ne!(restored_entry, entry.as_path());
        assert!(fs.is_dir(restored_entry).await);
        assert!(!fs.is_dir(roots[1]).await);
        assert_eq!(
            fs.load(&occupied.join("keep.txt")).await.unwrap(),
            "existing edits"
        );
        assert_eq!(fs.load(&entry.join("HEAD")).await.unwrap(), stale_sha);
        assert_eq!(fs.load(&entry.join("gitdir")).await.unwrap(), gitdir);
        assert_eq!(read_rows(cx).await.unwrap().len(), 2);
    }
}

struct SharedWorktreeArchiveFixture {
    fs: Arc<FakeFs>,
    multi_workspace: Entity<MultiWorkspace>,
    store: Entity<ThreadMetadataStore>,
    row: ArchivedGitWorktree,
    threads: Vec<ThreadId>,
}

async fn shared_worktree_archive_fixture<'a>(
    session_ids: &[&str],
    app: &'a mut TestAppContext,
) -> (SharedWorktreeArchiveFixture, &'a mut VisualTestContext) {
    init_test(app);
    let fs = FakeFs::new(app.executor());
    let repo_path = Path::new("/shared-repo");
    let checkout = Path::new("/shared-worktree");
    let dot_git = repo_path.join(".git");
    fs.insert_tree(repo_path, serde_json::json!({ ".git": {} }))
        .await;
    fs.add_linked_worktree_for_repo(
        &dot_git,
        false,
        git::repository::Worktree {
            path: checkout.to_path_buf(),
            ref_name: Some("refs/heads/shared-feature".into()),
            sha: "archived-head".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.set_head_for_repo(&dot_git, &[], "archived-head");
    fs.set_head_for_repo(&checkout.join(".git"), &[], "archived-head");
    fs.insert_file(checkout.join("checkpoint.txt"), b"archived edits".to_vec())
        .await;
    app.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main = project::Project::test(fs.clone(), [repo_path], app).await;
    let linked = project::Project::test(fs.clone(), [checkout], app).await;
    main.update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    linked
        .update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    let repo = linked.read_with(app, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let checkpoint = repo
        .update(app, |repo, _| repo.create_local_archive_checkpoint())
        .await
        .unwrap()
        .unwrap();
    remove_test_checkout_for_restore(&main, checkout.to_str().unwrap(), app).await;
    let (multi_workspace, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(main, window, cx));
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let id = store
        .read_with(cx, |store, cx| {
            store.create_archived_worktree(
                checkout.to_str().unwrap().into(),
                repo_path.to_str().unwrap().into(),
                None,
                checkpoint.staged_sha,
                checkpoint.unstaged_sha.clone(),
                checkpoint.head_sha,
                cx,
            )
        })
        .await
        .unwrap();
    fs.with_git_state(&dot_git, false, |state| {
        state.refs.insert(
            format!("refs/archived-worktrees/{id}"),
            checkpoint.unstaged_sha,
        );
    })
    .unwrap();

    let mut threads = Vec::new();
    for &session_id in session_ids {
        save_thread_metadata_with_main_paths(
            session_id,
            session_id,
            PathList::new(&[checkout.to_path_buf()]),
            PathList::new(&[repo_path.to_path_buf()]),
            Utc::now(),
            cx,
        );
        let thread_id = store.update(cx, |store, cx| {
            let thread_id = store
                .entry_by_session(&acp::SessionId::new(Arc::from(session_id)))
                .unwrap()
                .thread_id;
            store.archive(thread_id, None, cx);
            thread_id
        });
        cx.run_until_parked();
        store
            .read_with(cx, |store, cx| {
                store.link_thread_to_archived_worktree(thread_id, id, cx)
            })
            .await
            .unwrap();
        threads.push(thread_id);
    }
    let row = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(threads[0], cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    (
        SharedWorktreeArchiveFixture {
            fs,
            multi_workspace,
            store,
            row,
            threads,
        },
        cx,
    )
}

#[gpui::test]
async fn test_concurrent_restore_reuses_shared_archive_checkout(app: &mut TestAppContext) {
    let (fixture, cx) = shared_worktree_archive_fixture(&["first", "second", "deleted"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        store,
        row,
        threads,
        ..
    } = fixture;
    fs.insert_tree(
        &row.worktree_path,
        serde_json::json!({ "keep.txt": "new edits" }),
    )
    .await;
    let lock = store.update(cx, |store, _| store.archived_worktree_lock(row.id));
    let guard = lock.lock().await;
    let restore = |thread_id, cx: &mut VisualTestContext| {
        let row = row.clone();
        let (cancel, cancel_rx) = async_channel::bounded::<()>(1);
        cx.spawn(|mut cx| async move {
            let result = thread_worktree_archive::restore_archived_worktree(
                thread_id, &row, None, cancel_rx, &mut cx,
            )
            .await;
            drop(cancel);
            result.map(|restored| restored.map(|(path, _)| path))
        })
    };
    let first = restore(threads[0], cx);
    let second = restore(threads[1], cx);
    let deleted = threads[2];
    let cleanup = cx.spawn(|mut cx| async move {
        thread_worktree_archive::cleanup_thread_archived_worktrees(deleted, None, &mut cx).await
    });
    cx.run_until_parked();
    assert!(
        !fs.is_dir(&row.worktree_path.with_file_name("shared-worktree-restored"))
            .await
    );
    drop(guard);

    let restored = first.await.unwrap().unwrap();
    assert_eq!(second.await.unwrap().as_deref(), Some(restored.as_path()));
    cleanup.await.unwrap();
    assert_ne!(restored, row.worktree_path);
    assert_eq!(
        fs.load(&row.worktree_path.join("keep.txt")).await.unwrap(),
        "new edits"
    );
    assert_eq!(
        fs.load(&restored.join("checkpoint.txt")).await.unwrap(),
        "archived edits"
    );
    assert!(
        !fs.is_dir(
            &row.worktree_path
                .with_file_name("shared-worktree-restored-2")
        )
        .await
    );
    for thread_id in threads.iter().copied().take(2) {
        let paths = store.read_with(cx, |store, _| {
            store.entry(thread_id).unwrap().folder_paths().clone()
        });
        assert_eq!(paths.paths(), &[restored.clone()]);
    }
    let remaining_links = store
        .read_with(cx, |store, cx| {
            store.archived_worktree_thread_ids(row.id, cx)
        })
        .await
        .unwrap();
    assert!(remaining_links.is_empty());
    fs.with_git_state(&row.main_repo_path.join(".git"), false, |state| {
        assert!(
            !state
                .refs
                .contains_key(&format!("refs/archived-worktrees/{}", row.id))
        );
    })
    .unwrap();
}

#[gpui::test]
async fn test_shared_archive_checkout_survives_head_change_but_rejects_replacement(
    app: &mut TestAppContext,
) {
    let (fixture, cx) =
        shared_worktree_archive_fixture(&["first", "second", "third", "fourth"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        store,
        row,
        threads,
        ..
    } = fixture;
    let restore = |thread_id, cx: &mut VisualTestContext| {
        let row = row.clone();
        let (cancel, cancel_rx) = async_channel::bounded::<()>(1);
        cx.spawn(|mut cx| async move {
            let result = thread_worktree_archive::restore_archived_worktree(
                thread_id, &row, None, cancel_rx, &mut cx,
            )
            .await;
            drop(cancel);
            result.map(|restored| restored.map(|(path, _)| path))
        })
    };

    let original_file = row.worktree_path.join("keep.txt");
    fs.insert_tree(
        &row.worktree_path,
        serde_json::json!({ "keep.txt": "user files at archive path" }),
    )
    .await;
    let restored = restore(threads[0], cx).await.unwrap().unwrap();
    assert_eq!(
        restored,
        row.worktree_path.with_file_name("shared-worktree-restored")
    );
    let dot_git = restored.join(".git");
    let git_pointer = fs.load(&dot_git).await.unwrap();
    let git_dir = Path::new(git_pointer.strip_prefix("gitdir:").unwrap().trim());
    let new_head = "new-head";
    fs.set_head_for_repo(&dot_git, &[], new_head);
    fs.insert_file(git_dir.join("HEAD"), new_head.as_bytes().to_vec())
        .await;
    let checkpoint_file = restored.join("checkpoint.txt");
    fs.insert_file(&checkpoint_file, b"edits after first restore".to_vec())
        .await;

    assert_eq!(
        restore(threads[1], cx).await.unwrap().as_deref(),
        Some(restored.as_path())
    );
    assert_eq!(fs.load(&git_dir.join("HEAD")).await.unwrap(), new_head);
    assert_eq!(
        fs.load(&checkpoint_file).await.unwrap(),
        "edits after first restore",
    );

    let repo = fs
        .open_repo(&row.main_repo_path.join(".git"), None)
        .unwrap();
    repo.remove_worktree(restored.clone(), true).await.unwrap();
    repo.create_worktree(
        git::repository::CreateWorktreeTarget::Detached {
            base_sha: Some(row.original_commit_hash.clone()),
        },
        restored.clone(),
    )
    .await
    .unwrap();
    assert_eq!(fs.load(&dot_git).await.unwrap(), git_pointer);
    fs.insert_file(&checkpoint_file, b"replacement checkout".to_vec())
        .await;

    let recovered = restore(threads[2], cx).await.unwrap().unwrap();
    assert_eq!(
        recovered,
        row.worktree_path
            .with_file_name("shared-worktree-restored-2")
    );
    assert_eq!(
        fs.load(&recovered.join("checkpoint.txt")).await.unwrap(),
        "archived edits",
    );
    assert_eq!(
        fs.load(&checkpoint_file).await.unwrap(),
        "replacement checkout",
    );
    let retained = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(threads[3], cx)
        })
        .await
        .unwrap();
    assert_eq!(retained[0].restored_path.as_ref(), Some(&recovered));
    assert_eq!(
        store.read_with(cx, |store, _| store
            .entry(threads[3])
            .unwrap()
            .folder_paths()
            .clone()),
        PathList::new(&[&recovered]),
    );

    repo.remove_worktree(recovered, true).await.unwrap();
    let recovered = restore(threads[3], cx).await.unwrap().unwrap();
    assert_eq!(
        recovered,
        row.worktree_path
            .with_file_name("shared-worktree-restored-3")
    );
    assert_eq!(
        fs.load(&recovered.join("checkpoint.txt")).await.unwrap(),
        "archived edits",
    );
    assert_eq!(
        fs.load(&original_file).await.unwrap(),
        "user files at archive path",
    );
    assert_eq!(
        fs.load(&checkpoint_file).await.unwrap(),
        "replacement checkout",
    );
    assert_eq!(
        store.read_with(cx, |store, _| store
            .entry(threads[3])
            .unwrap()
            .folder_paths()
            .clone()),
        PathList::new(&[&recovered]),
    );
    assert_eq!(
        store
            .read_with(cx, |store, cx| {
                store.archived_worktree_thread_ids(row.id, cx)
            })
            .await
            .unwrap(),
        Vec::<ThreadId>::new(),
    );
}

#[gpui::test]
async fn test_legacy_archive_restore_reuses_registered_checkout_with_matching_head(
    app: &mut TestAppContext,
) {
    let (fixture, cx) = shared_worktree_archive_fixture(&["legacy", "replacement"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        store,
        row,
        threads,
        ..
    } = fixture;
    fs.insert_tree(
        &row.worktree_path,
        serde_json::json!({ "keep.txt": "user files at archive path" }),
    )
    .await;

    let checkout = row.clone();
    let restored = cx
        .spawn(|mut cx| async move {
            thread_worktree_archive::restore_worktree_via_git(&checkout, None, &mut cx).await
        })
        .await
        .unwrap();
    let restore = |thread_id, cx: &mut VisualTestContext| {
        let row = row.clone();
        let (cancel, cancel_rx) = async_channel::bounded::<()>(1);
        cx.spawn(|mut cx| async move {
            let result = thread_worktree_archive::restore_archived_worktree(
                thread_id, &row, None, cancel_rx, &mut cx,
            )
            .await;
            drop(cancel);
            result.map(|restored| restored.map(|(path, _)| path))
        })
    };
    let cleanup = |thread_id, cx: &mut VisualTestContext| {
        cx.spawn(|mut cx| async move {
            thread_worktree_archive::cleanup_thread_archived_worktrees(thread_id, None, &mut cx)
                .await
        })
    };
    let owners = |cx: &VisualTestContext| {
        store.read_with(cx, |store, cx| store.archived_worktree_thread_ids(row.id, cx))
    };
    assert_eq!(
        restored,
        row.worktree_path.with_file_name("shared-worktree-restored")
    );
    let user_file = restored.join("checkpoint.txt");
    assert_eq!(fs.load(&user_file).await.unwrap(), "archived edits");
    fs.insert_file(&user_file, b"user edits in legacy checkout".to_vec())
        .await;

    cx.update(|_, cx| {
        agent_ui::test_support::record_legacy_restored_worktree(&store, &row, &restored, cx)
    })
    .await
    .unwrap();

    let dot_git = restored.join(".git");
    let main_git_dir = row.main_repo_path.join(".git");
    let archive_ref = format!("refs/archived-worktrees/{}", row.id);
    // Keep the checkout registered while making HEAD resolution fail.
    fs.with_git_state(&dot_git, false, |state| {
        assert_eq!(
            state.refs.remove("HEAD").as_ref(),
            Some(&row.original_commit_hash)
        );
    })
    .unwrap();

    let error = restore(threads[0], cx).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("could not resolve restored worktree HEAD")
    );
    assert!(
        !fs.is_dir(&row.worktree_path.with_file_name("shared-worktree-restored-2"))
            .await
    );
    assert_eq!(
        fs.load(&user_file).await.unwrap(),
        "user edits in legacy checkout"
    );
    for &thread_id in &threads {
        let archived = store
            .read_with(cx, |store, cx| {
                store.get_archived_worktrees_for_thread(thread_id, cx)
            })
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(archived.id, row.id);
        assert_eq!(archived.restored_path.as_ref(), Some(&restored));
        assert_eq!(archived.restored_created_at, None);
        let paths = store.read_with(cx, |store, _| {
            store.entry(thread_id).unwrap().folder_paths().clone()
        });
        assert_eq!(paths, PathList::new(&[&restored]));
    }
    fs.with_git_state(&main_git_dir, false, |state| {
        assert_eq!(state.refs.get(&archive_ref), Some(&row.unstaged_commit_hash));
    })
    .unwrap();

    fs.with_git_state(&dot_git, false, |state| {
        state
            .refs
            .insert("HEAD".into(), row.original_commit_hash.clone());
    })
    .unwrap();
    assert_eq!(
        restore(threads[0], cx).await.unwrap().as_deref(),
        Some(restored.as_path())
    );
    assert_eq!(
        fs.load(&user_file).await.unwrap(),
        "user edits in legacy checkout"
    );
    let updated_row = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(threads[1], cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(updated_row.restored_path.as_deref(), Some(restored.as_path()));
    assert_eq!(updated_row.restored_created_at, None);
    let linked = owners(cx).await.unwrap();
    assert_eq!(linked.len(), 2);
    assert!(linked.contains(&threads[0]));
    assert!(linked.contains(&threads[1]));
    cleanup(threads[0], cx).await.unwrap();

    let git_pointer = fs.load(&dot_git).await.unwrap();
    let repo = fs.open_repo(&main_git_dir, None).unwrap();
    repo.remove_worktree(restored.clone(), true).await.unwrap();
    repo.create_worktree(
        git::repository::CreateWorktreeTarget::Detached {
            base_sha: Some(row.original_commit_hash.clone()),
        },
        restored.clone(),
    )
    .await
    .unwrap();
    assert_eq!(fs.load(&dot_git).await.unwrap(), git_pointer);
    fs.insert_file(&user_file, b"user edits in replacement checkout".to_vec())
        .await;

    assert_eq!(
        restore(threads[1], cx).await.unwrap().as_deref(),
        Some(restored.as_path())
    );
    assert_eq!(
        fs.load(&user_file).await.unwrap(),
        "user edits in replacement checkout"
    );
    assert_eq!(owners(cx).await.unwrap(), vec![threads[1]]);
    fs.with_git_state(&main_git_dir, false, |state| {
        assert_eq!(
            state.refs.get(&format!("refs/archived-worktrees/{}", row.id)),
            Some(&row.unstaged_commit_hash)
        );
    })
    .unwrap();

    cleanup(threads[1], cx).await.unwrap();
    assert!(owners(cx).await.unwrap().is_empty());
    fs.with_git_state(&main_git_dir, false, |state| {
        assert!(
            !state
                .refs
                .contains_key(&format!("refs/archived-worktrees/{}", row.id))
        );
    })
    .unwrap();
}

#[gpui::test]
async fn test_duplicate_archive_cleanup_preserves_other_threads_checkpoint(
    app: &mut TestAppContext,
) {
    let (fixture, cx) = shared_worktree_archive_fixture(&["deleted", "retained"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        store,
        row,
        threads,
        ..
    } = fixture;
    let lock = store.update(cx, |store, _| store.archived_worktree_lock(row.id));
    let guard = lock.lock().await;
    let cleanup = |thread_id, cx: &mut VisualTestContext| {
        cx.spawn(|mut cx| async move {
            thread_worktree_archive::cleanup_thread_archived_worktrees(thread_id, None, &mut cx)
                .await
        })
    };
    let first = cleanup(threads[0], cx);
    let second = cleanup(threads[0], cx);
    cx.run_until_parked();
    drop(guard);
    first.await.unwrap();
    second.await.unwrap();

    let remaining_links = store
        .read_with(cx, |store, cx| {
            store.archived_worktree_thread_ids(row.id, cx)
        })
        .await
        .unwrap();
    assert_eq!(remaining_links, vec![threads[1]]);
    fs.with_git_state(&row.main_repo_path.join(".git"), false, |state| {
        assert_eq!(
            state
                .refs
                .get(&format!("refs/archived-worktrees/{}", row.id)),
            Some(&row.unstaged_commit_hash)
        );
    })
    .unwrap();
}

#[gpui::test]
async fn test_cancel_archive_restore_before_checkout_creation(app: &mut TestAppContext) {
    let (fixture, cx) = shared_worktree_archive_fixture(&["cancelled"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        multi_workspace,
        store,
        row,
        threads,
    } = fixture;
    let (sidebar, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let (sidebar_b, mut cx_b) = setup_other_archive_window(&multi_workspace, cx);
    let thread_id = threads[0];
    let metadata = store.read_with(cx, |store, _| store.entry(thread_id).unwrap().clone());
    let lock = store.update(cx, |store, _| store.archived_worktree_lock(row.id));
    let guard = lock.lock().await;
    let archive = open_sidebar_archive(&sidebar, cx);
    let archive_b = open_sidebar_archive(&sidebar_b, &mut cx_b);
    cx.run_until_parked();
    archive.update(cx, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::Activate { thread: metadata })
    });
    cx.run_until_parked();
    assert!(sidebar.read_with(cx, |sidebar, _| {
        sidebar.restoring_tasks.contains_key(&thread_id)
    }));
    archive.update(cx, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::CancelRestore { thread_id })
    });
    cx.run_until_parked();
    assert!(sidebar.read_with(cx, |sidebar, _| {
        sidebar.restoring_tasks.contains_key(&thread_id)
    }));
    assert!(archive_b.update(&mut cx_b, |archive, cx| {
        archive.test_delete_thread(thread_id, cx).is_none()
    }));
    assert!(!store.read_with(cx, |store, _| {
        store
            .test_archive_cleanup_pending_on_disk(thread_id)
            .unwrap()
    }));
    drop(guard);
    cx.run_until_parked();
    assert!(sidebar.read_with(cx, |sidebar, _| {
        !sidebar.restoring_tasks.contains_key(&thread_id)
    }));

    assert!(!fs.is_dir(&row.worktree_path).await);
    assert!(
        !fs.is_dir(&row.worktree_path.with_file_name("shared-worktree-restored"))
            .await
    );
    assert!(store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived));
    let rows = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, row.id);
    assert_eq!(rows[0].restored_path, None);

    archive_b
        .update(&mut cx_b, |archive, cx| {
            archive.test_delete_thread(thread_id, cx)
        })
        .expect("the archive can be deleted after the canceled restore settles")
        .await
        .unwrap();
    assert!(store.read_with(cx, |store, _| store.entry(thread_id).is_none()));
}

fn open_sidebar_archive(
    sidebar: &Entity<Sidebar>,
    cx: &mut VisualTestContext,
) -> Entity<ThreadsArchiveView> {
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.show_archive(window, cx);
        let SidebarView::Archive(archive) = &sidebar.view else {
            panic!("archive view must be open");
        };
        archive.clone()
    })
}

fn setup_other_archive_window(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut VisualTestContext,
) -> (Entity<Sidebar>, VisualTestContext) {
    let (project, app_state) = multi_workspace.read_with(cx, |mw, cx| {
        let workspace = mw.workspace().read(cx);
        (workspace.project().clone(), workspace.app_state().clone())
    });
    let window = cx.add_window(|window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });
    let multi_workspace = window.root(cx).unwrap();
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let (sidebar, _) = setup_sidebar_with_agent_panel(&multi_workspace, &mut cx);
    (sidebar, cx)
}

fn workspace_connection_modal(
    workspace: &Entity<Workspace>,
    cx: &TestAppContext,
) -> Option<Entity<remote_connection::RemoteConnectionModal>> {
    workspace.read_with(cx, |workspace, cx| workspace.active_modal(cx))
}

fn show_workspace_connection_modal(
    workspace: &Entity<Workspace>,
    options: &RemoteConnectionOptions,
    cx: &mut VisualTestContext,
) -> Entity<remote_connection::RemoteConnectionModal> {
    assert!(workspace_connection_modal(workspace, cx).is_none());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            remote_connection::RemoteConnectionModal::new(options, Vec::new(), window, cx)
        });
    });
    workspace_connection_modal(workspace, cx).unwrap()
}

fn archived_remote_thread_metadata(
    session_id: &str,
    paths: &PathList,
    options: &RemoteConnectionOptions,
) -> ThreadMetadata {
    ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(Arc::from(session_id))),
        agent_id: ZED_AGENT_ID.clone(),
        title: Some("Remote archived thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(paths),
        archived: true,
        remote_connection: Some(options.clone()),
    }
}

#[gpui::test]
async fn test_cancel_archive_restore_dismisses_original_workspace_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let project_a = init_test_project("/project-a", cx).await;
    let fs = cx.read(|cx| <dyn Fs>::global(cx));
    fs.as_fake()
        .insert_tree("/project-b", serde_json::json!({"src": {}}))
        .await;
    let project_b = project::Project::test(fs, [Path::new("/project-b")], cx).await;
    let (options, _server, _hold_connection) = remote::RemoteClient::fake_server(cx, server_cx);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (sidebar, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace_b = mw.test_add_workspace(project_b, window, cx);
        mw.activate(workspace_a.clone(), None, window, cx);
        workspace_b
    });
    let metadata = archived_remote_thread_metadata(
        "cancel-remote-restore",
        &PathList::new(&[PathBuf::from("/remote-project")]),
        &options,
    );
    let thread_id = metadata.thread_id;
    seed_thread_metadata(metadata.clone(), cx);
    let archive = open_sidebar_archive(&sidebar, cx);
    archive.update(cx, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::Activate { thread: metadata });
    });
    cx.run_until_parked();
    assert!(workspace_connection_modal(&workspace_a, cx).is_some());

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_b.clone(), None, window, cx);
    });
    let modal_b = show_workspace_connection_modal(&workspace_b, &options, cx);
    assert!(workspace_connection_modal(&workspace_a, cx).is_some());
    archive.update(cx, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::CancelRestore { thread_id });
    });
    cx.run_until_parked();

    assert!(workspace_connection_modal(&workspace_a, cx).is_none());
    assert_eq!(workspace_connection_modal(&workspace_b, cx), Some(modal_b));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b
    );
    assert!(sidebar.read_with(cx, |sidebar, _| {
        !sidebar.restoring_tasks.contains_key(&thread_id)
    }));
    assert!(cx.read(|cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .unwrap()
            .archived
    }));
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        assert!(store.update(cx, |store, _| {
            store.begin_archive_restore(thread_id).is_some()
        }));
    });
}

#[gpui::test]
async fn test_cancel_archive_restore_preserves_replacement_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert_archive_restore_preserves_replacement_modal(true, cx, server_cx).await;
}

#[gpui::test]
async fn test_archive_restore_settlement_preserves_replacement_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert_archive_restore_preserves_replacement_modal(false, cx, server_cx).await;
}

async fn assert_archive_restore_preserves_replacement_modal(
    cancel: bool,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let project = init_test_project("/source", cx).await;
    let (options, _server, _hold_connection) = remote::RemoteClient::fake_server(cx, server_cx);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let source = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let (sidebar, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let metadata = archived_remote_thread_metadata(
        "replace-archive-connection-modal",
        &PathList::new(&[PathBuf::from("/remote-project")]),
        &options,
    );
    let thread_id = metadata.thread_id;
    seed_thread_metadata(metadata.clone(), cx);
    let archive = open_sidebar_archive(&sidebar, cx);
    archive.update(cx, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::Activate { thread: metadata });
    });
    cx.run_until_parked();

    let original = workspace_connection_modal(&source, cx).expect("restore should open its modal");
    // Keep the dismissed dialog alive until B is installed; dropping it cancels the connection.
    original.update(cx, |modal, cx| modal.finished(cx));
    let replacement = show_workspace_connection_modal(&source, &options, cx);
    assert_ne!(original, replacement);
    assert!(sidebar.read_with(cx, |sidebar, _| {
        sidebar.restoring_tasks.contains_key(&thread_id)
    }));

    if cancel {
        archive.update(cx, |_, cx| {
            cx.emit(ThreadsArchiveViewEvent::CancelRestore { thread_id });
        });
    }
    cx.update(|_, _| drop(original));
    cx.run_until_parked();

    assert_eq!(workspace_connection_modal(&source, cx), Some(replacement));
    assert!(sidebar.read_with(cx, |sidebar, _| {
        !sidebar.restoring_tasks.contains_key(&thread_id)
    }));
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(thread_id).unwrap().archived);
        assert!(store.update(cx, |store, _| {
            store.begin_archive_restore(thread_id).is_some()
        }));
    });
}

#[gpui::test]
async fn test_delete_archived_thread_in_other_window_waits_for_restore(app: &mut TestAppContext) {
    let (fixture, cx_a) = shared_worktree_archive_fixture(&["restore-before-delete"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        multi_workspace,
        store,
        row,
        threads,
    } = fixture;
    let thread_id = threads[0];
    let (sidebar_a, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx_a);
    let (sidebar_b, mut cx_b) = setup_other_archive_window(&multi_workspace, cx_a);
    let archive_a = open_sidebar_archive(&sidebar_a, cx_a);
    let archive_b = open_sidebar_archive(&sidebar_b, &mut cx_b);
    let metadata = store.read_with(cx_a, |store, _| store.entry(thread_id).unwrap().clone());
    let row_lock = store.update(cx_a, |store, _| store.archived_worktree_lock(row.id));
    let hold_restore = row_lock.lock().await;
    archive_a.update(cx_a, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::Activate { thread: metadata });
    });
    cx_a.run_until_parked();
    assert!(sidebar_a.read_with(cx_a, |sidebar, _| {
        sidebar.restoring_tasks.contains_key(&thread_id)
    }));

    assert!(archive_b.update(&mut cx_b, |archive, cx| {
        archive.test_delete_thread(thread_id, cx).is_none()
    }));
    store.read_with(&cx_b, |store, _| {
        assert!(store.entry(thread_id).unwrap().archived);
        assert!(!store.is_archive_cleanup_pending(thread_id));
        assert!(
            !store
                .test_archive_cleanup_pending_on_disk(thread_id)
                .unwrap()
        );
    });
    assert!(!fs.is_dir(&row.worktree_path).await);

    drop(hold_restore);
    cx_a.run_until_parked();
    assert!(fs.is_dir(&row.worktree_path).await);
    assert!(store.read_with(cx_a, |store, _| !store.entry(thread_id).unwrap().archived));
    assert!(sidebar_a.read_with(cx_a, |sidebar, _| {
        !sidebar.restoring_tasks.contains_key(&thread_id)
    }));

    // Only archived threads can be deleted from this view.
    store.update(cx_a, |store, cx| store.archive(thread_id, None, cx));
    archive_b
        .update(&mut cx_b, |archive, cx| {
            archive.test_delete_thread(thread_id, cx)
        })
        .expect("permanent deletion should be allowed when no restore is running")
        .await
        .unwrap();
    store.read_with(&cx_b, |store, _| {
        assert!(store.entry(thread_id).is_none());
        assert!(
            !store
                .test_archive_cleanup_pending_on_disk(thread_id)
                .unwrap()
        );
    });
}

#[gpui::test]
async fn test_archive_restore_guard_survives_window_close(app: &mut TestAppContext) {
    let (fixture, cx_a) = shared_worktree_archive_fixture(&["restore-window-close"], app).await;
    let SharedWorktreeArchiveFixture {
        fs,
        multi_workspace,
        store,
        row,
        threads,
    } = fixture;
    let thread_id = threads[0];
    let (sidebar_a, _) = setup_sidebar_with_agent_panel(&multi_workspace, cx_a);
    let (sidebar_b, mut cx_b) = setup_other_archive_window(&multi_workspace, cx_a);
    let archive_a = open_sidebar_archive(&sidebar_a, cx_a);
    let archive_b = open_sidebar_archive(&sidebar_b, &mut cx_b);
    let metadata = store.read_with(cx_a, |store, _| store.entry(thread_id).unwrap().clone());
    let row_lock = store.update(cx_a, |store, _| store.archived_worktree_lock(row.id));
    let hold_restore = row_lock.lock().await;
    archive_a.update(cx_a, |_, cx| {
        cx.emit(ThreadsArchiveViewEvent::Activate { thread: metadata });
    });
    cx_a.run_until_parked();
    assert!(sidebar_a.read_with(cx_a, |sidebar, _| {
        sidebar.restoring_tasks.contains_key(&thread_id)
    }));

    let weak_sidebar = sidebar_a.downgrade();
    drop(archive_a);
    drop(sidebar_a);
    drop(multi_workspace);
    cx_a.update(|window, _cx| window.remove_window());
    cx_b.run_until_parked();
    weak_sidebar.assert_released();

    assert!(archive_b.update(&mut cx_b, |archive, cx| {
        archive.test_delete_thread(thread_id, cx).is_none()
    }));
    store.update(&mut cx_b, |store, _| {
        assert!(store.entry(thread_id).unwrap().archived);
        assert!(!store.is_archive_cleanup_pending(thread_id));
        assert!(
            !store
                .test_archive_cleanup_pending_on_disk(thread_id)
                .unwrap()
        );
        assert!(store.begin_archive_restore(thread_id).is_none());
    });

    drop(hold_restore);
    cx_b.run_until_parked();
    assert!(store.update(&mut cx_b, |store, _| {
        store.begin_archive_restore(thread_id).is_some()
    }));
    assert!(!fs.is_dir(&row.worktree_path).await);
}

#[gpui::test]
async fn test_archive_selected_thread_archives_closed_linked_worktree(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "retained thread edits" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_session_id = acp::SessionId::new(Arc::from("worktree-thread"));
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    save_thread_metadata_with_main_paths(
        "worktree-thread",
        "Worktree Thread",
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );
    let empty_draft_id = save_draft_metadata_with_main_paths(
        None,
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        assert!(
            agent_ui::draft_prompt_store::read(empty_draft_id, cx).is_none(),
            "empty draft should not have persisted prompt content"
        );
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let thread_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Thread(thread) if thread.metadata.session_id.as_ref() == Some(&worktree_session_id)))
            .expect("worktree thread should be visible in sidebar")
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        match &sidebar.contents.entries[thread_index] {
            ListEntry::Thread(thread) => match &thread.workspace {
                ThreadEntryWorkspace::Closed { folder_paths, .. } => {
                    assert_eq!(folder_paths, &worktree_folder_paths);
                }
                ThreadEntryWorkspace::Open(_) => {
                    panic!("linked worktree thread should start closed")
                }
            },
            _ => panic!("expected thread row"),
        }
    });

    focus_sidebar(&sidebar, cx);
    let previous_status = sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(thread_index);
        let Some(ListEntry::Thread(thread)) = sidebar.contents.entries.get_mut(thread_index) else {
            panic!("expected selected thread");
        };
        std::mem::replace(
            &mut Arc::make_mut(thread).status,
            AgentThreadStatus::Unconfirmed,
        )
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();
    assert_eq!(
        cx.update(|_, cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entry_by_session(&worktree_session_id)
                .map(|thread| thread.archived)
        }),
        Some(false),
        "unconfirmed activity must not permit archival"
    );
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        let Some(ListEntry::Thread(thread)) = sidebar.contents.entries.get_mut(thread_index) else {
            panic!("expected selected thread");
        };
        Arc::make_mut(thread).status = previous_status;
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let archived = store.read_with(cx, |store, _| {
        assert!(store.entry(empty_draft_id).is_some());
        store
            .entry_by_session(&worktree_session_id)
            .unwrap()
            .clone()
    });
    assert!(archived.archived);
    assert_eq!(archived.folder_paths(), &worktree_folder_paths);
    assert!(
        store
            .read_with(cx, |store, cx| {
                store.get_archived_worktrees_for_thread(archived.thread_id, cx)
            })
            .await
            .unwrap()
            .is_empty(),
        "logical archival must not create an archive row"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "archiving a closed linked worktree thread should leave its workspace closed"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1,
        "archiving a closed linked worktree thread should leave only the main workspace"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained thread edits",
    )
    .await;
    let thread_id = archived.thread_id;
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(archived, window, cx);
    });
    cx.run_until_parked();

    store.read_with(cx, |store, _| {
        let thread = store.entry(thread_id).unwrap();
        assert!(!thread.archived);
        assert_eq!(thread.folder_paths(), &worktree_folder_paths);
    });
    multi_workspace.read_with(cx, |mw, cx| {
        let original = mw
            .workspace_for_paths(&worktree_folder_paths, None, cx)
            .unwrap();
        assert_eq!(mw.workspace(), &original);
    });
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained thread edits",
    )
    .await;
}

#[gpui::test]
async fn test_archive_thread_with_deleted_closed_linked_worktree(cx: &mut TestAppContext) {
    let (main_project, _fs) = init_test_project_with_git("/project", cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let main_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

    // A thread on a linked worktree that no longer exists on disk.
    let worktree_session_id = acp::SessionId::new(Arc::from("worktree-thread"));
    let worktree_folder_paths =
        PathList::new(&[PathBuf::from("/worktrees/project/feature-a/project")]);
    save_thread_metadata_with_main_paths(
        "worktree-thread",
        "Worktree Thread",
        worktree_folder_paths,
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        let thread = sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Thread(thread)
                    if thread.metadata.session_id.as_ref() == Some(&worktree_session_id) =>
                {
                    Some(thread)
                }
                _ => None,
            })
            .expect("worktree thread should be visible in sidebar");
        assert!(
            matches!(thread.workspace, ThreadEntryWorkspace::Closed { .. }),
            "the missing checkout should be classified as closed"
        );
    });

    // Archiving the thread does not require opening the missing checkout.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&worktree_session_id, window, cx);
    });
    cx.run_until_parked();

    let thread_archived = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&worktree_session_id)
            .map(|thread| thread.archived)
    });
    assert_eq!(
        thread_archived,
        Some(true),
        "thread should be archived even though its worktree no longer exists"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .cloned()
            .collect::<Vec<_>>()),
        vec![main_workspace],
        "archiving should leave only the main workspace open"
    );
}

#[gpui::test]
async fn test_archive_selected_thread_deletes_empty_draft_when_linked_worktree_has_no_archive_root(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    fs.insert_branches(Path::new("/project/.git"), &["main", "feature-a"]);
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/external-worktree"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_session_id = acp::SessionId::new(Arc::from("external-worktree-thread"));
    let worktree_folder_paths = PathList::new(&[PathBuf::from("/external-worktree")]);
    save_thread_metadata_with_main_paths(
        "external-worktree-thread",
        "External Worktree Thread",
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );
    let empty_draft_id = save_draft_metadata_with_main_paths(
        None,
        worktree_folder_paths.clone(),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        cx,
    );
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let thread_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Thread(thread) if thread.metadata.session_id.as_ref() == Some(&worktree_session_id)))
            .expect("worktree thread should be visible in sidebar")
    });
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(thread_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    let thread_archived = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&worktree_session_id)
            .map(|thread| thread.archived)
    });
    assert_eq!(thread_archived, Some(true), "the thread should be archived");
    let empty_draft_metadata_kept = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(empty_draft_id)
            .is_some()
    });
    assert!(
        empty_draft_metadata_kept,
        "archiving should retain the unrelated empty draft"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "the linked worktree workspace should remain closed"
    );
    assert!(
        fs.is_dir(Path::new("/external-worktree")).await,
        "external linked worktree directory should remain on disk when no archive root is produced"
    );
}

#[gpui::test]
async fn test_archive_selected_thread_closes_selected_agent_panel_terminal(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);
    let terminal_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id))
            .expect("terminal should be visible in sidebar")
    });
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(terminal_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(!panel.has_terminal(terminal_id));
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(sidebar.contents.entries.iter().all(|entry| {
            !matches!(entry, ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id)
        }));
    });
    sidebar.read_with(cx, |_sidebar, cx| {
        let store = TerminalThreadMetadataStore::global(cx).read(cx);
        assert!(
            store.entry(terminal_id).is_none(),
            "terminal metadata should be deleted when closing from the sidebar"
        );
    });
}

#[gpui::test]
async fn test_closing_active_agent_panel_terminal_activates_neighbor(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let build_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Build", true, window, cx)
        })
        .expect("build test terminal should be inserted");
    let server_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Server", true, window, cx)
        })
        .expect("server test terminal should be inserted");
    cx.run_until_parked();

    let (server_metadata, server_workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal)
                    if terminal.metadata.terminal_id == server_terminal_id =>
                {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("server terminal should be visible in sidebar")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&server_metadata, &server_workspace, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, _cx| {
        assert!(!panel.has_terminal(server_terminal_id));
        assert_eq!(panel.active_terminal_id(), Some(build_terminal_id));
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Terminal { terminal_id, .. }) if *terminal_id == build_terminal_id),
            "expected remaining terminal to become active, got {:?}",
            sidebar.active_entry,
        );
    });
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Build"]
    );
}

#[gpui::test]
async fn test_close_terminal_entry_on_closed_workspace_kills_session_and_deletes_metadata(
    cx: &mut TestAppContext,
) {
    let main_project = init_test_project_with_agent_panel("/main-project", cx).await;
    let context_fs = main_project.read_with(cx, |project, _| project.fs().clone());
    context_fs
        .as_fake()
        .insert_tree("/worktrees/feature-a", serde_json::json!({}))
        .await;
    let fake = main_project.update(cx, |p, _| p.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);

    let main_paths = PathList::new(&[PathBuf::from("/main-project")]);
    let closed_worktree_paths = PathList::new(&[PathBuf::from("/worktrees/feature-a")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Closed Project Terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            main_paths.clone(),
            closed_worktree_paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata.clone(), cx);
        });
    });
    // Keep another entry associated with this closed linked workspace.
    save_thread_metadata_with_main_paths(
        "blocking-thread",
        "Blocking Thread",
        closed_worktree_paths,
        main_paths,
        chrono::Utc::now(),
        cx,
    );

    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let (terminal_metadata, terminal_workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("closed terminal should be visible in sidebar")
    });

    assert!(matches!(
        terminal_workspace,
        ThreadEntryWorkspace::Closed { .. }
    ));

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&terminal_metadata, &terminal_workspace, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        fake.kill_history(),
        vec![session_name.clone()],
        "closing terminal on closed workspace must kill persistent session"
    );
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none(),
            "metadata must be deleted after close on closed workspace"
        );
    });
}

#[gpui::test]
async fn test_successful_delayed_terminal_kill_deletes_metadata_after_sidebar_is_dropped(
    cx: &mut TestAppContext,
) {
    let main_project = init_test_project_with_agent_panel("/main-project", cx).await;
    let context_fs = main_project.read_with(cx, |project, _| project.fs().clone());
    context_fs
        .as_fake()
        .insert_tree("/worktrees/feature-a", serde_json::json!({}))
        .await;
    let fake = main_project.update(cx, |p, _| p.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));

    let main_paths = PathList::new(&[PathBuf::from("/main-project")]);
    let closed_worktree_paths = PathList::new(&[PathBuf::from("/worktrees/feature-a")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Closed Project Terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            main_paths.clone(),
            closed_worktree_paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata.clone(), cx);
        });
    });
    // Keep another entry associated with this closed linked workspace.
    save_thread_metadata_with_main_paths(
        "blocking-thread",
        "Blocking Thread",
        closed_worktree_paths,
        main_paths,
        chrono::Utc::now(),
        cx,
    );

    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let (terminal_metadata, terminal_workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("closed terminal should be visible in sidebar")
    });

    assert!(matches!(
        terminal_workspace,
        ThreadEntryWorkspace::Closed { .. }
    ));

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&terminal_metadata, &terminal_workspace, window, cx);
    });
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .is_intentionally_closing(terminal_id)
        );
    });
    drop(sidebar);
    drop(multi_workspace);
    cx.update(|window, _cx| window.remove_window());
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();

    assert_eq!(
        fake.kill_history(),
        vec![session_name.clone()],
        "closing terminal on closed workspace must kill persistent session"
    );
    assert!(!fake.has_session(&session_name));
    cx.cx.update(|cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none(),
            "metadata must be deleted after close on closed workspace"
        );
    });
}

#[gpui::test]
async fn test_timed_out_terminal_close_keeps_metadata_and_allows_retry(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let project = init_test_project_with_agent_panel("/main-project", cx).await;
    let context_fs = project.read_with(cx, |project, _| project.fs().clone());
    context_fs
        .as_fake()
        .insert_tree("/worktrees/feature-a", serde_json::json!({}))
        .await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_delay = Some(Duration::from_secs(60));
    let main_paths = PathList::new(&[PathBuf::from("/main-project")]);
    let closed_paths = PathList::new(&[PathBuf::from("/worktrees/feature-a")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Timed out close".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(main_paths.clone(), closed_paths.clone())
            .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    save_thread_metadata_with_main_paths(
        "blocking-thread",
        "Blocking Thread",
        closed_paths.clone(),
        main_paths.clone(),
        chrono::Utc::now(),
        cx,
    );
    // Keep another entry associated with this closed linked workspace.
    save_thread_metadata_with_main_paths(
        "timeout-blocker",
        "Blocking Thread",
        closed_paths.clone(),
        main_paths.clone(),
        chrono::Utc::now(),
        cx,
    );
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .is_intentionally_closing(terminal_id)
        );
    });
    cx.executor().advance_clock(Duration::from_secs(18));
    cx.run_until_parked();
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        let store = store.read(cx);
        assert!(store.entry(terminal_id).is_some());
        assert!(!store.is_intentionally_closing(terminal_id));
        assert!(!store.is_restore_blocked(terminal_id));
    });
    assert!(fake.has_session(&session_name));
    cx.executor().advance_clock(Duration::from_secs(60));
    cx.run_until_parked();
    assert!(
        fake.has_session(&session_name),
        "timed out kill must not finish late"
    );
    fake.state.lock().kill_delay = None;
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history().len(), 2);
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        let store = store.read(cx);
        assert!(store.entry(terminal_id).is_none());
        assert!(!store.is_intentionally_closing(terminal_id));
        assert!(store.is_restore_blocked(terminal_id));
    });
}

#[gpui::test]
async fn test_failed_close_terminal_entry_retains_metadata_until_session_kill_succeeds(
    cx: &mut TestAppContext,
) {
    let main_project = init_test_project_with_agent_panel("/main-project", cx).await;
    let context_fs = main_project.read_with(cx, |project, _| project.fs().clone());
    context_fs
        .as_fake()
        .insert_tree("/worktrees/feature-a", serde_json::json!({}))
        .await;
    let fake = main_project.update(cx, |p, _| p.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_error = Some("connection lost".into());

    let main_paths = PathList::new(&[PathBuf::from("/main-project")]);
    let closed_worktree_paths = PathList::new(&[PathBuf::from("/worktrees/feature-a")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Closed Project Terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            main_paths.clone(),
            closed_worktree_paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata.clone(), cx);
        });
    });
    // Keep another entry associated with this closed linked workspace.
    save_thread_metadata_with_main_paths(
        "blocking-thread",
        "Blocking Thread",
        closed_worktree_paths,
        main_paths,
        chrono::Utc::now(),
        cx,
    );

    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let (terminal_metadata, terminal_workspace) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some((terminal.metadata.clone(), terminal.workspace.clone()))
                }
                _ => None,
            })
            .expect("closed terminal should be visible in sidebar")
    });

    assert!(matches!(
        terminal_workspace,
        ThreadEntryWorkspace::Closed { .. }
    ));

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&terminal_metadata, &terminal_workspace, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        fake.kill_history(),
        vec![session_name.clone()],
        "closing terminal on closed workspace must try to kill its persistent session"
    );
    assert!(fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some(),
            "failed kill must retain metadata so closing can be retried"
        );
    });

    fake.state.lock().kill_error = None;
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&terminal_metadata, &terminal_workspace, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        fake.kill_history(),
        vec![session_name.clone(), session_name.clone()],
        "retrying close must retry the persistent session kill"
    );
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none(),
            "metadata must be deleted only after the session kill succeeds"
        );
    });
}

#[gpui::test]
async fn test_closed_terminal_uses_saved_root_order_and_not_unrelated_same_host_project(
    cx: &mut TestAppContext,
) {
    let unrelated = init_test_project_with_agent_panel("/unrelated", cx).await;
    let wrong = unrelated.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let fs = unrelated.read_with(cx, |project, _| project.fs().clone());
    fs.as_fake()
        .insert_tree("/z-saved", serde_json::json!({}))
        .await;
    fs.as_fake()
        .insert_tree("/a-saved", serde_json::json!({}))
        .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(unrelated, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let id = TerminalId::new();
    let name = id.session_name();
    let target = project::FakeShpoolStore::with_sessions([name.clone()]);
    let created = Rc::new(RefCell::new(Vec::<Entity<project::Project>>::new()));
    let created_observer = created.clone();
    let fake_observer = target.clone();
    let _observation = cx.update(|_, cx| {
        cx.observe_new(
            move |project: &mut project::Project,
                  _: Option<&mut Window>,
                  cx: &mut Context<project::Project>| {
                if project.remote_connection_options(cx).is_none() {
                    project.set_fake_shpool(fake_observer.clone());
                    created_observer.borrow_mut().push(cx.entity());
                }
            },
        )
    });
    let paths = PathList::new(&[PathBuf::from("/z-saved"), PathBuf::from("/a-saved")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: None,
        terminal_id: id,
        title: "Ordered saved context".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(None, paths.clone()),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(wrong.kill_history().is_empty());
    assert_eq!(target.kill_history(), vec![name.clone()]);
    assert!(!target.has_session(&name));
    assert_eq!(created.borrow().len(), 1);
    let model = created.borrow()[0].clone();
    let actual = model.read_with(cx, |project, cx| {
        project
            .worktree_paths(cx)
            .folder_path_list()
            .ordered_paths()
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(
        actual,
        vec![PathBuf::from("/z-saved"), PathBuf::from("/a-saved")]
    );
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(id)
                .is_none()
        )
    });
}

#[gpui::test]
async fn test_unavailable_saved_root_keeps_terminal_metadata_and_session(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/unrelated", cx).await;
    let id = TerminalId::new();
    let name = id.session_name();
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    fake.add_session(&name);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let paths = PathList::new(&[PathBuf::from("/absent-saved-root")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: None,
        terminal_id: id,
        title: "Missing saved context".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(None, paths),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(fake.kill_history().is_empty());
    assert!(fake.has_session(&name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(id).is_some());
        assert!(!store.read(cx).is_intentionally_closing(id));
    });
}

#[gpui::test]
async fn test_close_located_saved_terminal_with_missing_root(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/unrelated", cx).await;
    let fs = project.read_with(cx, |project, _| project.fs().clone());
    let removed_path = Path::new("/worktrees/removed");
    fs.as_fake()
        .insert_tree(removed_path, serde_json::json!({}))
        .await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let active_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let paths = PathList::new(&[removed_path.to_path_buf()]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Saved terminal from removed checkout".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/unrelated")]),
            paths.clone(),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: Some(removed_path.to_path_buf()),
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    fs.remove_dir(removed_path, Default::default())
        .await
        .unwrap();

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths,
                project_group_key: ProjectGroupKey::new(None, metadata.main_worktree_paths().clone()),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_none());
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
    multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(mw.workspace(), &active_workspace);
        assert_eq!(mw.workspaces().count(), 1);
    });
    assert!(!fs.is_dir(removed_path).await);
    assert!(fs.is_dir(Path::new("/unrelated")).await);
}

#[gpui::test]
async fn test_saved_terminal_checks_every_root_and_allows_retry(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/unrelated", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let fs = project.read_with(cx, |project, _| project.fs().clone());
    fs.as_fake()
        .insert_tree("/available-first", serde_json::json!({}))
        .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let active_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    let paths = PathList::new(&[
        PathBuf::from("/available-first"),
        PathBuf::from("/missing-second"),
    ]);
    let metadata = TerminalThreadMetadata {
        shpool_context: None,
        terminal_id,
        title: "Unavailable second root".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    let entry_workspace = ThreadEntryWorkspace::Closed {
        folder_paths: paths.clone(),
        project_group_key: ProjectGroupKey::new(None, paths.clone()),
    };
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &entry_workspace, window, cx);
    });
    cx.run_until_parked();
    assert!(
        fake.kill_history().is_empty(),
        "every saved root must be available before kill"
    );
    assert!(fake.has_session(&session_name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        let saved = store
            .read(cx)
            .entry(terminal_id)
            .expect("failed context keeps metadata");
        assert_eq!(saved.folder_paths(), &paths);
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
    fs.as_fake()
        .insert_tree("/missing-second", serde_json::json!({}))
        .await;
    fs.remove_dir(Path::new("/available-first"), Default::default())
        .await
        .unwrap();
    fs.as_fake()
        .insert_file("/available-first", b"now a regular file".to_vec())
        .await;
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &entry_workspace, window, cx);
    });
    cx.run_until_parked();
    assert!(
        fake.kill_history().is_empty(),
        "a former first directory must not select the global daemon"
    );
    assert!(fake.has_session(&session_name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_some());
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
    fs.remove_file(Path::new("/available-first"), Default::default())
        .await
        .unwrap();
    fs.as_fake()
        .insert_tree("/available-first", serde_json::json!({}))
        .await;
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &entry_workspace, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_none());
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
    multi_workspace.read_with(cx, |multi_workspace, _| {
        assert_eq!(multi_workspace.workspace(), &active_workspace);
        assert_eq!(multi_workspace.workspaces().count(), 1);
    });
}

#[gpui::test]
async fn test_concurrent_legacy_restores_reserve_one_original_client_across_projects(
    cx: &mut TestAppContext,
) {
    let first_project = init_test_project_with_agent_panel("/shared", cx).await;
    let fs = first_project.read_with(cx, |project, _| project.fs().clone());
    let second_project = project::Project::test(fs, [Path::new("/shared")], cx).await;
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let first_fake = first_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let second_fake = second_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    for fake in [&first_fake, &second_fake] {
        fake.add_session(&session_name);
    }
    {
        let mut state = first_fake.state.lock();
        state.program = "/client-a/shpool".into();
        state.probe_delay = Some(Duration::from_secs(1));
    }
    {
        let mut state = second_fake.state.lock();
        state.program = "/client-b/shpool".into();
        state.probe_delay = Some(Duration::from_secs(2));
    }
    let first_window =
        cx.add_window(|window, cx| MultiWorkspace::test_new(first_project.clone(), window, cx));
    let second_window =
        cx.add_window(|window, cx| MultiWorkspace::test_new(second_project.clone(), window, cx));
    let first_multi_workspace = first_window.root(cx).unwrap();
    let second_multi_workspace = second_window.root(cx).unwrap();
    let mut first_context = VisualTestContext::from_window(first_window.into(), cx);
    let mut second_context = VisualTestContext::from_window(second_window.into(), cx);
    let (_, first_panel) =
        setup_sidebar_with_agent_panel(&first_multi_workspace, &mut first_context);
    let (_, second_panel) =
        setup_sidebar_with_agent_panel(&second_multi_workspace, &mut second_context);
    let metadata = TerminalThreadMetadata {
        shpool_context: None,
        terminal_id,
        title: "Legacy concurrent client".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: first_project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    first_panel.update_in(&mut first_context, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        );
    });
    second_panel.update_in(&mut second_context, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(first_fake.attach_history().is_empty());
    assert!(second_fake.attach_history().is_empty());
    // Delay discovery, not the revalidation before attach.
    first_fake.state.lock().probe_delay = None;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    let reserved = first_project.read_with(cx, |project, _| {
        project
            .persistent_terminal_context(&session_name)
            .cloned()
            .unwrap()
    });
    assert_eq!(first_fake.attach_history(), vec![session_name.clone()]);
    cx.update(|cx| {
        assert_eq!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .unwrap()
                .shpool_context
                .as_ref(),
            Some(&reserved)
        )
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(
        second_fake.attach_history().is_empty(),
        "a conflicting client must not attach even from a different Project/window"
    );
    assert!(second_project.read_with(cx, |project, _| {
        project.persistent_terminal_context(&session_name).is_none()
    }));
    assert!(first_fake.kill_history().is_empty());
    assert!(second_fake.kill_history().is_empty());
    assert!(first_fake.has_session(&session_name));
    assert!(second_fake.has_session(&session_name));
    cx.update(|cx| {
        assert_eq!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .unwrap()
                .shpool_context
                .as_ref(),
            Some(&reserved)
        )
    });
}

#[gpui::test]
async fn test_terminal_close_preserves_conflicting_live_daemon_owners(cx: &mut TestAppContext) {
    let first_project = init_test_project_with_agent_panel("/shared", cx).await;
    let fs = first_project.read_with(cx, |project, _| project.fs().clone());
    let second_project = project::Project::test(fs, [Path::new("/shared")], cx).await;
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let first_fake = first_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let second_fake = second_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    second_fake.state.lock().socket = "/tmp/preexisting-other-daemon.socket".into();
    let _first_terminal = first_project
        .update(cx, |project, cx| {
            project.create_persistent_terminal_shell(None, session_name.clone(), None, cx)
        })
        .await
        .unwrap();
    let _second_terminal = second_project
        .update(cx, |project, cx| {
            project.create_persistent_terminal_shell(None, session_name.clone(), None, cx)
        })
        .await
        .unwrap();
    let original_context = first_project.read_with(cx, |project, _| {
        project
            .persistent_terminal_context(&session_name)
            .cloned()
            .unwrap()
    });
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(original_context.clone()),
        terminal_id,
        title: "Conflicting daemon owners".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: first_project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(first_project, window, cx));
    let (sidebar, first_panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let first_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let second_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.retain_active_workspace(cx);
        multi_workspace.test_add_workspace(second_project, window, cx)
    });
    let second_panel = add_agent_panel(&second_workspace, cx);
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    for panel in [&first_panel, &second_panel] {
        panel.update_in(cx, |panel, window, cx| {
            panel
                .restore_test_terminal(
                    metadata.clone(),
                    false,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
                .unwrap();
        });
    }
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Open(first_workspace),
            window,
            cx,
        );
    });
    cx.run_until_parked();
    assert!(first_fake.kill_history().is_empty());
    assert!(second_fake.kill_history().is_empty());
    assert!(first_fake.has_session(&session_name));
    assert!(second_fake.has_session(&session_name));
    for panel in [&first_panel, &second_panel] {
        assert!(panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    }
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert_eq!(
            store
                .read(cx)
                .entry(terminal_id)
                .unwrap()
                .shpool_context
                .as_ref(),
            Some(&original_context)
        );
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.workspaces().count()
        }),
        2
    );
}

#[gpui::test]
async fn test_terminal_close_uses_a_connected_project_on_the_same_host(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let _local = init_test_project_with_agent_panel("/local", cx).await;
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let app_state = cx.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        state
    });
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree("/remote", serde_json::json!({"file.txt": ""}))
        .await;
    let (owner_project, _owner_headless, options) = start_remote_project(
        &server_fs,
        Path::new("/remote"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    // The only project owning the terminals loses its server first. The
    // connection pool reuses a live connection for equal options, so the
    // second project must connect only after the owner's connection is gone;
    // it then gets a fresh connection to the same host.
    owner_project.update(cx, |project, cx| {
        project
            .remote_client()
            .expect("remote project has a client")
            .update(cx, |client: &mut remote::RemoteClient, cx| {
                client.force_server_not_running(cx)
            });
    });
    cx.run_until_parked();
    let (live_project, _live_headless, _) = start_remote_project(
        &server_fs,
        Path::new("/remote"),
        &app_state,
        Some(&options),
        cx,
        server_cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));
    let owner_fake = owner_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let live_fake = live_project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(owner_project.clone(), window, cx));
    let (sidebar, owner_panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let owner_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let live_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.retain_active_workspace(cx);
        multi_workspace.test_add_workspace(live_project.clone(), window, cx)
    });
    let live_panel = add_agent_panel(&live_workspace, cx);
    let worktree_paths = owner_project.read_with(cx, |project, cx| project.worktree_paths(cx));

    // The owner stays disconnected while another workspace has a live
    // connection to the same host.
    assert!(owner_project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .unwrap()
            .read(cx)
            .remote_connection()
            .is_none()
    }));
    assert!(live_project.read_with(cx, |project, cx| {
        project
            .remote_client()
            .unwrap()
            .read(cx)
            .remote_connection()
            .is_some()
    }));

    for entry_in_live_workspace in [false, true] {
        let terminal_id = TerminalId::new();
        let session_name = terminal_id.session_name();
        for fake in [&owner_fake, &live_fake] {
            fake.add_session(&session_name);
        }
        let metadata = TerminalThreadMetadata {
            shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
            terminal_id,
            title: "Terminal with a disconnected owner".into(),
            custom_title: None,
            created_at: chrono::Utc::now(),
            worktree_paths: worktree_paths.clone(),
            remote_connection: Some(options.clone()),
            working_directory: None,
        };
        cx.update(|_, cx| {
            TerminalThreadMetadataStore::global(cx)
                .update(cx, |store, cx| store.save(metadata.clone(), cx))
        });
        owner_panel.update_in(cx, |panel, window, cx| {
            panel
                .restore_test_terminal(
                    metadata.clone(),
                    false,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
                .unwrap();
        });
        cx.run_until_parked();
        assert!(owner_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
        assert!(!live_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
        let entry_workspace = ThreadEntryWorkspace::Open(if entry_in_live_workspace {
            live_workspace.clone()
        } else {
            owner_workspace.clone()
        });
        sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.close_terminal(&metadata, &entry_workspace, window, cx);
        });
        cx.run_until_parked();
        assert!(
            owner_fake.kill_history().is_empty(),
            "a disconnected project cannot build the shpool kill command"
        );
        assert!(owner_fake.has_session(&session_name));
        assert_eq!(live_fake.kill_history().last(), Some(&session_name));
        assert!(!live_fake.has_session(&session_name));
        assert!(!owner_panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
        cx.update(|_, cx| {
            let store = TerminalThreadMetadataStore::global(cx);
            assert!(store.read(cx).entry(terminal_id).is_none());
            assert!(!store.read(cx).is_intentionally_closing(terminal_id));
        });
    }
}

#[gpui::test]
async fn test_terminal_close_coordinates_sole_same_window_owner(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/shared", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let owner_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let non_owner_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.retain_active_workspace(cx);
        multi_workspace.test_add_workspace(project.clone(), window, cx)
    });
    for closed_entry in [false, true] {
        for pending in [false, true] {
            let terminal_id = TerminalId::new();
            let session_name = terminal_id.session_name();
            fake.add_session(&session_name);
            fake.state.lock().probe_delay = pending.then_some(Duration::from_secs(1));
            let metadata = TerminalThreadMetadata {
                shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
                terminal_id,
                title: "Sole same-window owner".into(),
                custom_title: None,
                created_at: chrono::Utc::now(),
                worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
                remote_connection: None,
                working_directory: None,
            };
            cx.update(|_, cx| {
                TerminalThreadMetadataStore::global(cx)
                    .update(cx, |store, cx| store.save(metadata.clone(), cx))
            });
            panel.update_in(cx, |panel, window, cx| {
                panel.restore_terminal(
                    metadata.clone(),
                    false,
                    AgentThreadSource::AgentPanel,
                    None,
                    window,
                    cx,
                )
            });
            cx.run_until_parked();
            assert_eq!(
                panel.read_with(cx, |panel, _| panel.is_terminal_spawn_pending(terminal_id)),
                pending
            );
            if !pending {
                assert!(panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
            }
            let entry_workspace = if closed_entry {
                let paths = metadata.folder_paths().clone();
                ThreadEntryWorkspace::Closed {
                    folder_paths: paths.clone(),
                    project_group_key: ProjectGroupKey::new(None, paths),
                }
            } else {
                ThreadEntryWorkspace::Open(non_owner_workspace.clone())
            };
            let kills_before = fake.kill_history().len();
            sidebar.update_in(cx, |sidebar, window, cx| {
                sidebar.close_terminal(&metadata, &entry_workspace, window, cx);
            });
            cx.run_until_parked();
            if pending {
                assert_eq!(
                    fake.kill_history().len(),
                    kills_before,
                    "startup must settle before kill"
                );
                cx.update(|_, cx| {
                    assert!(
                        TerminalThreadMetadataStore::global(cx)
                            .read(cx)
                            .is_intentionally_closing(terminal_id)
                    )
                });
                cx.executor().advance_clock(Duration::from_secs(1));
                cx.run_until_parked();
            }
            assert_eq!(
                &fake.kill_history()[kills_before..],
                &[session_name.clone()]
            );
            assert!(!fake.has_session(&session_name));
            assert!(!panel.read_with(cx, |panel, _| {
                panel.has_terminal(terminal_id) || panel.is_terminal_spawn_pending(terminal_id)
            }));
            multi_workspace.read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &non_owner_workspace);
                assert_eq!(multi_workspace.workspaces().count(), 2);
                assert!(
                    multi_workspace
                        .workspaces()
                        .any(|workspace| workspace == &owner_workspace)
                );
            });
            cx.update(|_, cx| {
                let store = TerminalThreadMetadataStore::global(cx);
                assert!(store.read(cx).entry(terminal_id).is_none());
                assert!(!store.read(cx).is_intentionally_closing(terminal_id));
            });
        }
    }
}

#[gpui::test]
async fn test_terminal_close_coordinates_live_owners_in_all_windows(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/shared", cx).await;
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    fake.add_session(&session_name);
    let origin_window_handle =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let origin_multi_workspace = origin_window_handle.root(cx).unwrap();
    let shared_app_state = origin_multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace.workspace().read(cx).app_state().clone()
    });
    let target_window_handle = cx.add_window(|window, cx| {
        let workspace =
            cx.new(|cx| Workspace::new(None, project.clone(), shared_app_state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });
    let target_multi_workspace = target_window_handle.root(cx).unwrap();
    let mut origin_context = VisualTestContext::from_window(origin_window_handle.into(), cx);
    let mut target_context = VisualTestContext::from_window(target_window_handle.into(), cx);
    let (sidebar, origin_panel) =
        setup_sidebar_with_agent_panel(&origin_multi_workspace, &mut origin_context);
    let (_, target_panel) =
        setup_sidebar_with_agent_panel(&target_multi_workspace, &mut target_context);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Shared terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    origin_panel.update_in(&mut origin_context, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        )
    });
    origin_context.run_until_parked();
    assert!(origin_panel.read_with(&origin_context, |panel, _| panel.has_terminal(terminal_id)));
    target_panel.update_in(&mut target_context, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        )
    });
    origin_context.run_until_parked();
    assert!(origin_panel.read_with(&origin_context, |panel, _| panel.has_terminal(terminal_id)));
    assert!(target_panel.read_with(&target_context, |panel, _| panel.has_terminal(terminal_id)));
    let origin_workspace = origin_multi_workspace
        .read_with(&origin_context, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
    let target_workspace = target_multi_workspace
        .read_with(&target_context, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
    let paths = metadata.folder_paths().clone();
    sidebar.update_in(&mut origin_context, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(None, paths),
            },
            window,
            cx,
        )
    });
    origin_context.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    assert!(!origin_panel.read_with(&origin_context, |panel, _| panel.has_terminal(terminal_id)));
    assert!(!target_panel.read_with(&target_context, |panel, _| panel.has_terminal(terminal_id)));
    assert_eq!(
        origin_multi_workspace.read_with(&origin_context, |multi_workspace, _| multi_workspace
            .workspace()
            .clone()),
        origin_workspace
    );
    assert_eq!(
        target_multi_workspace.read_with(&target_context, |multi_workspace, _| multi_workspace
            .workspace()
            .clone()),
        target_workspace
    );
    assert_eq!(
        origin_multi_workspace.read_with(&origin_context, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1
    );
    assert_eq!(
        target_multi_workspace.read_with(&target_context, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1
    );
    cx.update(|cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        )
    });
}

#[gpui::test]
async fn test_terminal_close_coordinates_same_window_live_and_pending_owners(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/shared", cx).await;
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    fake.add_session(&session_name);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, first) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let first_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Same-window shared session".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    first.update_in(cx, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(first.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    let second_workspace = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.retain_active_workspace(cx);
        multi_workspace.test_add_workspace(project.clone(), window, cx)
    });
    let second = add_agent_panel(&second_workspace, cx);
    fake.state.lock().probe_delay = Some(Duration::from_secs(1));
    second.update_in(cx, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(second.read_with(cx, |panel, _| panel.is_terminal_spawn_pending(terminal_id)));
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        2
    );
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Open(first_workspace.clone()),
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(
        fake.kill_history().is_empty(),
        "the second workspace's startup must settle before killing the shared session"
    );
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_some());
        assert!(store.read(cx).is_intentionally_closing(terminal_id));
    });
    // Only the discovery probe needs to remain in flight when close begins.
    fake.state.lock().probe_delay = None;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    for panel in [first, second] {
        assert!(
            !panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)
                || panel.is_terminal_spawn_pending(terminal_id))
        );
    }
    multi_workspace.read_with(cx, |multi_workspace, _| {
        assert_eq!(multi_workspace.workspace(), &second_workspace);
        assert_eq!(multi_workspace.workspaces().count(), 2);
        assert!(
            multi_workspace
                .workspaces()
                .any(|workspace| workspace == &first_workspace)
        );
        assert!(
            multi_workspace
                .workspaces()
                .any(|workspace| workspace == &second_workspace)
        );
    });
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_none());
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
}

#[gpui::test]
async fn test_terminal_close_waits_for_pending_owner_in_another_window(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/shared", cx).await;
    let terminal_id = TerminalId::new();
    let session_name = terminal_id.session_name();
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    fake.add_session(&session_name);
    fake.state.lock().probe_delay = Some(Duration::from_secs(1));
    let origin_window_handle =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let origin_multi_workspace = origin_window_handle.root(cx).unwrap();
    let shared_app_state = origin_multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace.workspace().read(cx).app_state().clone()
    });
    let target_window_handle = cx.add_window(|window, cx| {
        let workspace =
            cx.new(|cx| Workspace::new(None, project.clone(), shared_app_state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });
    let target_multi_workspace = target_window_handle.root(cx).unwrap();
    let mut origin_context = VisualTestContext::from_window(origin_window_handle.into(), cx);
    let mut target_context = VisualTestContext::from_window(target_window_handle.into(), cx);
    let (sidebar, _) = setup_sidebar_with_agent_panel(&origin_multi_workspace, &mut origin_context);
    let (_, panel) = setup_sidebar_with_agent_panel(&target_multi_workspace, &mut target_context);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Pending shared terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: project.read_with(cx, |project, cx| project.worktree_paths(cx)),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    panel.update_in(&mut target_context, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        )
    });
    origin_context.run_until_parked();
    assert!(panel.read_with(&target_context, |panel, _| {
        panel.is_terminal_spawn_pending(terminal_id)
    }));
    let paths = metadata.folder_paths().clone();
    sidebar.update_in(&mut origin_context, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(None, paths),
            },
            window,
            cx,
        )
    });
    origin_context.run_until_parked();
    assert!(fake.kill_history().is_empty());
    cx.update(|cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .is_intentionally_closing(terminal_id)
        )
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    origin_context.run_until_parked();
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(!fake.has_session(&session_name));
    assert!(
        !panel.read_with(&target_context, |panel, _| panel.has_terminal(terminal_id)
            || panel.is_terminal_spawn_pending(terminal_id))
    );
    cx.update(|cx| {
        let store = TerminalThreadMetadataStore::global(cx);
        assert!(store.read(cx).entry(terminal_id).is_none());
        assert!(!store.read(cx).is_intentionally_closing(terminal_id));
    });
}

#[gpui::test]
async fn test_close_local_saved_terminal_from_remote_workspace_without_opening_workspace(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let app_state = cx.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        state
    });
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree("/remote-active", serde_json::json!({"file.txt": ""}))
        .await;
    let (remote_project, _headless, _options) = start_remote_project(
        &server_fs,
        Path::new("/remote-active"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(remote_project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let active = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let fs = active.read_with(cx, |workspace, _| workspace.app_state().fs.clone());
    fs.as_fake()
        .insert_tree("/saved-local", serde_json::json!({"file.txt": ""}))
        .await;
    assert!(sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .find_project_for_remote_connection(None, cx)
            .is_none()
    }));
    let id = TerminalId::new();
    let name = id.session_name();
    let fake = project::FakeShpoolStore::with_sessions([name.clone()]);
    let created = Rc::new(RefCell::new(Vec::<Entity<project::Project>>::new()));
    let created_observer = created.clone();
    let fake_observer = fake.clone();
    let _observation = cx.update(|_, cx| {
        cx.observe_new(
            move |project: &mut project::Project,
                  _: Option<&mut Window>,
                  cx: &mut Context<project::Project>| {
                if project.remote_connection_options(cx).is_none() {
                    project.set_fake_shpool(fake_observer.clone());
                    created_observer.borrow_mut().push(cx.entity());
                }
            },
        )
    });
    let paths = PathList::new(&[PathBuf::from("/saved-local")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id: id,
        title: "Saved local terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    let before = multi_workspace.read_with(cx, |mw, _| mw.workspaces().count());
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(None, paths),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![name.clone()]);
    assert!(!fake.has_session(&name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(id)
                .is_none()
        )
    });
    assert_eq!(created.borrow().len(), 1);
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        active
    );
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        before
    );
}

#[gpui::test]
async fn test_close_remote_saved_terminal_connects_without_opening_workspace(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let local = init_test_project_with_agent_panel("/active-local", cx).await;
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree("/saved-remote", serde_json::json!({"file.txt": ""}))
        .await;
    let (options, server_session, _) = remote::RemoteClient::fake_server(cx, server_cx);
    server_cx.update(remote_server::HeadlessProject::init);
    let server_executor = server_cx.executor();
    let _headless = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session,
                fs: server_fs,
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor.clone())),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(local, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let active = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    assert!(sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .find_project_for_remote_connection(Some(&options), cx)
            .is_none()
    }));
    let id = TerminalId::new();
    let name = id.session_name();
    let fake = project::FakeShpoolStore::with_sessions([name.clone()]);
    let created = Rc::new(RefCell::new(Vec::<Entity<project::Project>>::new()));
    let created_observer = created.clone();
    let fake_observer = fake.clone();
    let expected = options.clone();
    let _observation = cx.update(|_, cx| {
        cx.observe_new(
            move |project: &mut project::Project,
                  _: Option<&mut Window>,
                  cx: &mut Context<project::Project>| {
                if same_terminal_remote_connection(
                    project.remote_connection_options(cx),
                    Some(&expected),
                ) {
                    project.set_fake_shpool(fake_observer.clone());
                    created_observer.borrow_mut().push(cx.entity());
                }
            },
        )
    });
    let paths = PathList::new(&[PathBuf::from("/saved-remote")]);
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id: id,
        title: "Saved remote terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        remote_connection: Some(options.clone()),
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx))
    });
    let before = multi_workspace.read_with(cx, |mw, _| mw.workspaces().count());
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: paths.clone(),
                project_group_key: ProjectGroupKey::new(Some(options), paths),
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![name.clone()]);
    assert!(!fake.has_session(&name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(id)
                .is_none()
        )
    });
    assert_eq!(created.borrow().len(), 1);
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        active
    );
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        before
    );
}

#[gpui::test]
async fn test_close_terminal_entry_without_matching_project_retains_metadata(
    cx: &mut TestAppContext,
) {
    let main_project = init_test_project_with_agent_panel("/main-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project, window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = TerminalId::new();
    let main_paths = PathList::new(&[PathBuf::from("/remote-main")]);
    let closed_paths = PathList::new(&[PathBuf::from("/remote-worktree")]);
    let remote_connection =
        remote::RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 99 });
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Unavailable Remote Terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(main_paths.clone(), closed_paths.clone())
            .unwrap(),
        remote_connection: Some(remote_connection.clone()),
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata.clone(), cx);
        });
    });
    save_thread_metadata_with_main_paths(
        "remote-blocking-thread",
        "Remote Blocking Thread",
        closed_paths,
        main_paths.clone(),
        chrono::Utc::now(),
        cx,
    );
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(
            &metadata,
            &ThreadEntryWorkspace::Closed {
                folder_paths: metadata.folder_paths().clone(),
                project_group_key: ProjectGroupKey::new(Some(remote_connection), main_paths),
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some(),
            "unavailable saved host must retain terminal metadata"
        );
        assert!(
            !TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .is_intentionally_closing(terminal_id)
        );
    });
}

#[gpui::test]
async fn test_parallel_threads_shown_with_live_status(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Open thread A and keep it generating.
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&panel, connection.clone(), cx);
    send_message(&panel, cx);

    let session_id_a = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id_a, &project, cx).await;

    cx.update(|_, cx| {
        connection.send_update(
            session_id_a.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "working...".into(),
            )),
            cx,
        );
    });
    cx.run_until_parked();

    // Open thread B (idle, default response) — thread A goes to background.
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let session_id_b = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id_b, &project, cx).await;

    cx.run_until_parked();

    let mut entries = visible_entries_as_strings(&sidebar, cx);
    entries[1..].sort();
    assert_eq!(
        entries,
        vec![
            //
            "v [my-project]",
            "  Hello *",
            "  Hello * (running)",
        ]
    );
}

#[gpui::test]
async fn test_subagent_permission_request_marks_parent_sidebar_thread_waiting(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let connection = StubAgentConnection::new().with_supports_load_session(true);
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let parent_session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&parent_session_id, &project, cx).await;

    let subagent_session_id = acp::SessionId::new("subagent-session");
    let parent_thread = cx.update(|_, cx| panel.read(cx).active_agent_thread(cx).unwrap());
    let subagent = cx
        .update(|_, cx| {
            let parent = parent_thread.read(cx);
            parent.connection().clone().load_session(
                subagent_session_id.clone(),
                parent.project().clone(),
                PathList::default(),
                None,
                cx,
            )
        })
        .await
        .expect("subagent session");
    parent_thread.update(cx, |thread: &mut AcpThread, cx| {
        thread.register_subagent(subagent, cx);
    });
    cx.run_until_parked();

    let subagent_thread = panel.read_with(cx, |panel, cx| {
        panel
            .active_conversation_view()
            .and_then(|conversation| conversation.read(cx).thread_view(&subagent_session_id))
            .map(|thread_view| thread_view.read(cx).thread.clone())
            .expect("Expected subagent thread to be loaded into the conversation")
    });
    request_test_tool_authorization(&subagent_thread, "subagent-tool-call", "allow-subagent", cx);

    let parent_status = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Thread(thread)
                    if thread.metadata.session_id.as_ref() == Some(&parent_session_id) =>
                {
                    Some(thread.status)
                }
                _ => None,
            })
            .expect("Expected parent thread entry in sidebar")
    });

    assert_eq!(parent_status, AgentThreadStatus::WaitingForConfirmation);
}

#[gpui::test]
async fn test_elicitation_marks_sidebar_thread_waiting_until_responded(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    open_thread_with_connection(&panel, StubAgentConnection::new(), cx);
    send_message(&panel, cx);
    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    let thread = cx.update(|_, cx| panel.read(cx).active_agent_thread(cx).unwrap());
    let thread_status = |cx: &mut VisualTestContext| {
        sidebar.read_with(cx, |sidebar, _cx| {
            sidebar
                .contents
                .entries
                .iter()
                .find_map(|entry| match entry {
                    ListEntry::Thread(thread)
                        if thread.metadata.session_id.as_ref() == Some(&session_id) =>
                    {
                        Some(thread.status)
                    }
                    _ => None,
                })
                .expect("Expected thread entry in sidebar")
        })
    };
    assert_eq!(thread_status(cx), AgentThreadStatus::Running);

    for action in [
        acp_v2::ElicitationAction::Accept(acp_v2::ElicitationAcceptAction::new().content(
            agent_client_protocol::schema::IndexMap::from([(
                "choice".to_string(),
                acp_v2::ElicitationContentValue::from("first"),
            )]),
        )),
        acp_v2::ElicitationAction::Decline,
        acp_v2::ElicitationAction::Cancel,
    ] {
        let (elicitation_id, response_task) = thread.update(cx, |thread, cx| {
            thread
                .request_elicitation_with_id(
                    acp_v2::CreateElicitationRequest::new(
                        acp_v2::ElicitationFormMode::new(
                            acp_v2::ElicitationSessionScope::new(session_id.clone()),
                            serde_json::from_value(serde_json::json!({
                                "type": "object",
                                "required": ["choice"],
                                "properties": {
                                    "choice": {
                                        "type": "string",
                                        "oneOf": [
                                            { "const": "first", "title": "First" },
                                            { "const": "second", "title": "Second" }
                                        ]
                                    }
                                }
                            }))
                            .expect("Valid single-select schema"),
                        ),
                        "Choose one",
                    ),
                    cx,
                )
                .expect("Elicitation should be accepted")
        });
        cx.run_until_parked();
        assert_eq!(thread_status(cx), AgentThreadStatus::WaitingForConfirmation);

        thread.update(cx, |thread, cx| {
            thread.respond_to_elicitation(
                &elicitation_id,
                acp_v2::CreateElicitationResponse::new(action),
                cx,
            );
        });
        response_task.await;
        cx.run_until_parked();
        assert_eq!(thread_status(cx), AgentThreadStatus::Running);
    }
}

#[gpui::test]
async fn test_background_thread_completion_triggers_notification(cx: &mut TestAppContext) {
    let project_a = init_test_project_with_agent_panel("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let (sidebar, panel_a) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Open thread on workspace A and keep it generating.
    let connection_a = StubAgentConnection::new();
    open_thread_with_connection(&panel_a, connection_a.clone(), cx);
    send_message(&panel_a, cx);

    let session_id_a = active_session_id(&panel_a, cx);
    save_test_thread_metadata(&session_id_a, &project_a, cx).await;

    cx.update(|_, cx| {
        connection_a.send_update(
            session_id_a.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("chunk".into())),
            cx,
        );
    });
    cx.run_until_parked();

    // Add a second workspace and activate it (making workspace A the background).
    let fs = cx.update(|_, cx| <dyn fs::Fs>::global(cx));
    let project_b = project::Project::test(fs, [], cx).await;
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx);
    });
    cx.run_until_parked();

    // Thread A is still running; no notification yet.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Hello * (running)",
        ]
    );

    // Complete thread A's turn (transition Running → Completed).
    connection_a.end_turn(session_id_a.clone(), acp_v1::StopReason::EndTurn);
    cx.run_until_parked();

    // The completed background thread shows a notification indicator.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Hello * (!)",
        ]
    );
}

fn type_in_search(sidebar: &Entity<Sidebar>, query: &str, cx: &mut gpui::VisualTestContext) {
    sidebar.update_in(cx, |sidebar, window, cx| {
        window.focus(&sidebar.filter_editor.focus_handle(cx), cx);
        sidebar.filter_editor.update(cx, |editor, cx| {
            editor.set_text(query, window, cx);
        });
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn test_search_narrows_visible_threads_to_matches(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for (id, title, hour) in [
        ("t-1", "Fix crash in project panel", 3),
        ("t-2", "Add inline diff view", 2),
        ("t-3", "Refactor settings module", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project,
            cx,
        );
    }
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix crash in project panel",
            "  Add inline diff view",
            "  Refactor settings module",
        ]
    );

    // User types "diff" in the search box — only the matching thread remains,
    // with its workspace header preserved for context.
    type_in_search(&sidebar, "diff", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Add inline diff view  <== selected",
        ]
    );

    // User changes query to something with no matches — list is empty.
    type_in_search(&sidebar, "nonexistent", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        Vec::<String>::new()
    );
}

#[gpui::test]
async fn test_search_matches_regardless_of_case(cx: &mut TestAppContext) {
    // Scenario: A user remembers a thread title but not the exact casing.
    // Search should match case-insensitively so they can still find it.
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-1")),
        Some("Fix Crash In Project Panel".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    // Lowercase query matches mixed-case title.
    type_in_search(&sidebar, "fix crash", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix Crash In Project Panel  <== selected",
        ]
    );

    // Uppercase query also matches the same title.
    type_in_search(&sidebar, "FIX CRASH", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix Crash In Project Panel  <== selected",
        ]
    );
}

#[gpui::test]
async fn test_escape_from_search_focuses_first_thread(cx: &mut TestAppContext) {
    // Scenario: A user searches, finds what they need, then presses Escape
    // in the search field to hand keyboard control back to the thread list.
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for (id, title, hour) in [("t-1", "Alpha thread", 2), ("t-2", "Beta thread", 1)] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project,
            cx,
        )
    }
    cx.run_until_parked();

    // Confirm the full list is showing.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Alpha thread",
            "  Beta thread",
        ]
    );

    // User types a search query to filter down.
    focus_sidebar(&sidebar, cx);
    type_in_search(&sidebar, "alpha", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Alpha thread  <== selected",
        ]
    );

    // First Escape clears the search text, restoring the full list.
    // Focus stays on the filter editor.
    cx.dispatch_action(Cancel);
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Alpha thread",
            "  Beta thread",
        ]
    );
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert!(sidebar.filter_editor.read(cx).is_focused(window));
        assert!(!sidebar.focus_handle.is_focused(window));
    });

    // Second Escape moves focus from the empty search field to the thread list.
    cx.dispatch_action(Cancel);
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert_eq!(sidebar.selection, Some(1));
        assert!(sidebar.focus_handle.is_focused(window));
        assert!(!sidebar.filter_editor.read(cx).is_focused(window));
    });
}

#[gpui::test]
async fn test_search_only_shows_workspace_headers_with_matches(cx: &mut TestAppContext) {
    let project_a = init_test_project("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for (id, title, hour) in [
        ("a1", "Fix bug in sidebar", 2),
        ("a2", "Add tests for editor", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project_a,
            cx,
        )
    }

    // Add a second workspace.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.create_test_workspace(window, cx).detach();
    });
    cx.run_until_parked();

    let project_b = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces().nth(1).unwrap().read(cx).project().clone()
    });

    for (id, title, hour) in [
        ("b1", "Refactor sidebar layout", 3),
        ("b2", "Fix typo in README", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project_b,
            cx,
        )
    }
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Fix bug in sidebar",
            "  Add tests for editor",
        ]
    );

    // "sidebar" matches a thread in each workspace — both headers stay visible.
    type_in_search(&sidebar, "sidebar", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Fix bug in sidebar  <== selected",
        ]
    );

    // "typo" only matches in the second workspace — the first header disappears.
    type_in_search(&sidebar, "typo", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        Vec::<String>::new()
    );

    // "project-a" matches the first workspace name — the header appears
    // with all child threads included.
    type_in_search(&sidebar, "project-a", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Fix bug in sidebar  <== selected",
            "  Add tests for editor",
        ]
    );
}

#[gpui::test]
async fn test_search_matches_workspace_name(cx: &mut TestAppContext) {
    let project_a = init_test_project("/alpha-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for (id, title, hour) in [
        ("a1", "Fix bug in sidebar", 2),
        ("a2", "Add tests for editor", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project_a,
            cx,
        )
    }

    // Add a second workspace.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.create_test_workspace(window, cx).detach();
    });
    cx.run_until_parked();

    let project_b = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces().nth(1).unwrap().read(cx).project().clone()
    });

    for (id, title, hour) in [
        ("b1", "Refactor sidebar layout", 3),
        ("b2", "Fix typo in README", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project_b,
            cx,
        )
    }
    cx.run_until_parked();

    // "alpha" matches the workspace name "alpha-project" but no thread titles.
    // The workspace header should appear with all child threads included.
    type_in_search(&sidebar, "alpha", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [alpha-project]",
            "  Fix bug in sidebar  <== selected",
            "  Add tests for editor",
        ]
    );

    // "sidebar" matches thread titles in both workspaces but not workspace names.
    // Both headers appear with their matching threads.
    type_in_search(&sidebar, "sidebar", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [alpha-project]",
            "  Fix bug in sidebar  <== selected",
        ]
    );

    // "alpha sidebar" matches the workspace name "alpha-project" (fuzzy: a-l-p-h-a-s-i-d-e-b-a-r
    // doesn't match) — but does not match either workspace name or any thread.
    // Actually let's test something simpler: a query that matches both a workspace
    // name AND some threads in that workspace. Matching threads should still appear.
    type_in_search(&sidebar, "fix", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [alpha-project]",
            "  Fix bug in sidebar  <== selected",
        ]
    );

    // A query that matches a workspace name AND a thread in that same workspace.
    // Both the header (highlighted) and all child threads should appear.
    type_in_search(&sidebar, "alpha", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [alpha-project]",
            "  Fix bug in sidebar  <== selected",
            "  Add tests for editor",
        ]
    );

    // Now search for something that matches only a workspace name when there
    // are also threads with matching titles — the non-matching workspace's
    // threads should still appear if their titles match.
    type_in_search(&sidebar, "alp", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [alpha-project]",
            "  Fix bug in sidebar  <== selected",
            "  Add tests for editor",
        ]
    );
}

#[gpui::test]
async fn test_search_finds_threads_inside_collapsed_groups(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-1")),
        Some("Important thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    // User focuses the sidebar and collapses the group using keyboard:
    // manually select the header, then press SelectParent to collapse.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(0);
    });
    cx.dispatch_action(SelectParent);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]  <== selected",
        ]
    );

    // User types a search — the thread appears even though its group is collapsed.
    type_in_search(&sidebar, "important", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "> [my-project]",
            "  Important thread  <== selected",
        ]
    );
}

#[gpui::test]
async fn test_search_then_keyboard_navigate_and_confirm(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    for (id, title, hour) in [
        ("t-1", "Fix crash in panel", 3),
        ("t-2", "Fix lint warnings", 2),
        ("t-3", "Add new feature", 1),
    ] {
        save_thread_metadata(
            acp::SessionId::new(Arc::from(id)),
            Some(title.into()),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, hour, 0, 0).unwrap(),
            None,
            None,
            &project,
            cx,
        )
    }
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);

    // User types "fix" — two threads match.
    type_in_search(&sidebar, "fix", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix crash in panel  <== selected",
            "  Fix lint warnings",
        ]
    );

    // Selection starts on the first matching thread. User presses
    // SelectNext to move to the second match.
    cx.dispatch_action(SelectNext);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix crash in panel",
            "  Fix lint warnings  <== selected",
        ]
    );

    // User can also jump back with SelectPrevious.
    cx.dispatch_action(SelectPrevious);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Fix crash in panel  <== selected",
            "  Fix lint warnings",
        ]
    );
}

#[gpui::test]
async fn test_confirm_on_historical_thread_activates_workspace(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.create_test_workspace(window, cx).detach();
    });
    cx.run_until_parked();

    let (workspace_0, workspace_1) = multi_workspace.read_with(cx, |mw, _| {
        (
            mw.workspaces().next().unwrap().clone(),
            mw.workspaces().nth(1).unwrap().clone(),
        )
    });

    save_thread_metadata(
        acp::SessionId::new(Arc::from("hist-1")),
        Some("Historical Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Historical Thread",
        ]
    );

    // Switch to workspace 1 so we can verify the confirm switches back.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().nth(1).unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_1
    );

    // Confirm on the historical (non-live) thread at index 1.
    // Before a previous fix, the workspace field was Option<usize> and
    // historical threads had None, so activate_thread early-returned
    // without switching the workspace.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.selection = Some(1);
        sidebar.confirm(&Confirm, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_0
    );
}

#[gpui::test]
async fn test_confirm_on_historical_thread_preserves_historical_timestamp_and_order(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let newer_session_id = acp::SessionId::new(Arc::from("newer-historical-thread"));
    let newer_timestamp = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 2, 0, 0, 0).unwrap();
    save_thread_metadata(
        newer_session_id,
        Some("Newer Historical Thread".into()),
        newer_timestamp,
        Some(newer_timestamp),
        None,
        &project,
        cx,
    );

    let older_session_id = acp::SessionId::new(Arc::from("older-historical-thread"));
    let older_timestamp = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 1, 0, 0, 0).unwrap();
    save_thread_metadata(
        older_session_id.clone(),
        Some("Older Historical Thread".into()),
        older_timestamp,
        Some(older_timestamp),
        None,
        &project,
        cx,
    );

    cx.run_until_parked();
    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    let historical_entries_before: Vec<_> = visible_entries_as_strings(&sidebar, cx)
        .into_iter()
        .filter(|entry| entry.contains("Historical Thread"))
        .collect();
    assert_eq!(
        historical_entries_before,
        vec![
            "  Newer Historical Thread".to_string(),
            "  Older Historical Thread".to_string(),
        ],
        "expected the sidebar to sort historical threads by their saved timestamp before activation"
    );

    let older_entry_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(entry, ListEntry::Thread(thread)
                    if thread.metadata.session_id.as_ref() == Some(&older_session_id))
            })
            .expect("expected Older Historical Thread to appear in the sidebar")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.selection = Some(older_entry_index);
        sidebar.confirm(&Confirm, window, cx);
    });
    cx.run_until_parked();

    let older_metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&older_session_id)
            .cloned()
            .expect("expected metadata for Older Historical Thread after activation")
    });
    assert_eq!(
        older_metadata.created_at,
        Some(older_timestamp),
        "activating a historical thread should not rewrite its saved created_at timestamp"
    );

    let historical_entries_after: Vec<_> = visible_entries_as_strings(&sidebar, cx)
        .into_iter()
        .filter(|entry| entry.contains("Historical Thread"))
        .collect();
    assert_eq!(
        historical_entries_after,
        vec![
            "  Newer Historical Thread".to_string(),
            "  Older Historical Thread  <== selected".to_string(),
        ],
        "activating an older historical thread should not reorder it ahead of a newer historical thread"
    );
}

#[gpui::test]
async fn test_confirm_on_historical_thread_in_new_project_group_opens_real_thread(
    cx: &mut TestAppContext,
) {
    use workspace::ProjectGroup;

    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let project_b_key = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: project_b_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let session_id = acp::SessionId::new(Arc::from("historical-new-project-group"));
    save_thread_metadata(
        session_id.clone(),
        Some("Historical Thread in New Group".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project_b,
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    let entries_before = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(
        entries_before,
        vec![
            "v [project-a]",
            "v [project-b]",
            "  Historical Thread in New Group",
        ],
        "expected the closed project group to show the historical thread before first open"
    );

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "should start without an open workspace for the new project group"
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.selection = Some(2);
        sidebar.confirm(&Confirm, window, cx);
    });

    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "confirming the historical thread should open a workspace for the new project group"
    );

    let workspace_b = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces()
            .find(|workspace| {
                PathList::new(&workspace.read(cx).root_paths(cx))
                    == project_b_key.path_list().clone()
            })
            .cloned()
            .expect("expected workspace for project-b after opening the historical thread")
    });

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b,
        "opening the historical thread should activate the new project's workspace"
    );

    let panel = workspace_b.read_with(cx, |workspace, cx| {
        workspace
            .panel::<AgentPanel>(cx)
            .expect("expected first-open activation to bootstrap the agent panel")
    });

    let expected_thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("metadata should still map session id to thread id")
    });

    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.active_thread_id(cx)),
        Some(expected_thread_id),
        "expected the agent panel to activate the real historical thread rather than a draft"
    );

    let entries_after = visible_entries_as_strings(&sidebar, cx);
    let matching_rows: Vec<_> = entries_after
        .iter()
        .filter(|entry| entry.contains("Historical Thread in New Group") || entry.contains("Draft"))
        .cloned()
        .collect();
    assert_eq!(
        matching_rows.len(),
        1,
        "expected only one matching row after first open into a new project group, got entries: {entries_after:?}"
    );
    assert!(
        matching_rows[0].contains("Historical Thread in New Group"),
        "expected the surviving row to be the real historical thread, got entries: {entries_after:?}"
    );
    assert!(
        !matching_rows[0].contains("Draft"),
        "expected no draft row after first open into a new project group, got entries: {entries_after:?}"
    );
}

struct SidebarClickFixture {
    sidebar: Entity<Sidebar>,
    panel: Entity<AgentPanel>,
}

impl SidebarClickFixture {
    fn new(multi_workspace: &Entity<MultiWorkspace>, cx: &mut gpui::VisualTestContext) -> Self {
        let (sidebar, panel) = setup_sidebar_with_agent_panel(multi_workspace, cx);
        Self { sidebar, panel }
    }

    fn insert_terminal(&self, title: &str, cx: &mut gpui::VisualTestContext) -> TerminalId {
        let terminal_id = self
            .panel
            .update_in(cx, |panel, window, cx| {
                panel.insert_test_terminal(title, true, window, cx)
            })
            .expect("test terminal should be inserted");
        cx.run_until_parked();
        terminal_id
    }

    fn terminal_index(&self, terminal_id: TerminalId, cx: &mut gpui::VisualTestContext) -> usize {
        self.sidebar.read_with(cx, |sidebar, _cx| {
            sidebar
                .contents
                .entries
                .iter()
                .position(|entry| {
                    matches!(
                        entry,
                        ListEntry::Terminal(terminal)
                            if terminal.metadata.terminal_id == terminal_id
                    )
                })
                .expect("terminal should be visible in sidebar")
        })
    }

    fn thread_index(&self, session_id: &acp::SessionId, cx: &mut gpui::VisualTestContext) -> usize {
        self.sidebar.read_with(cx, |sidebar, _cx| {
            sidebar
                .contents
                .entries
                .iter()
                .position(|entry| {
                    matches!(
                        entry,
                        ListEntry::Thread(thread)
                            if thread.metadata.session_id.as_ref() == Some(session_id)
                    )
                })
                .expect("thread should be visible in sidebar")
        })
    }

    fn select_and_focus(&self, entry_index: usize, cx: &mut gpui::VisualTestContext) {
        self.sidebar.update_in(cx, |sidebar, window, cx| {
            sidebar.selection = Some(entry_index);
            sidebar.focus_handle.focus(window, cx);
            cx.notify();
        });
        cx.run_until_parked();
    }

    fn click(&self, entry_index: usize, cx: &mut gpui::VisualTestContext) {
        cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(400.), px(400.)),
            |_, _| self.sidebar.clone().into_any_element(),
        );
        let entry_bounds = self.sidebar.read_with(cx, |sidebar, _cx| {
            sidebar
                .list_state
                .bounds_for_item(entry_index)
                .expect("sidebar entry should be measured")
        });
        cx.simulate_click(entry_bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    }
}

#[gpui::test]
async fn test_keyboard_confirm_on_terminal_preserves_selection(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let fixture = SidebarClickFixture::new(&multi_workspace, cx);
    let terminal_id = fixture.insert_terminal("Terminal A", cx);
    let other_terminal_id = fixture.insert_terminal("Terminal B", cx);
    let terminal_index = fixture.terminal_index(terminal_id, cx);
    fixture.select_and_focus(terminal_index, cx);

    fixture.sidebar.update_in(cx, |sidebar, window, _cx| {
        assert!(sidebar.focus_handle.is_focused(window));
        assert_eq!(sidebar.selection, Some(terminal_index));
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id: active_terminal_id, .. })
                    if *active_terminal_id == other_terminal_id
            ),
            "Terminal B should be active before confirming Terminal A, got {:?}",
            sidebar.active_entry,
        );
    });

    // Confirm switches from Terminal B to Terminal A without clearing selection.
    cx.dispatch_action(Confirm);
    cx.run_until_parked();
    fixture.sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.selection, Some(terminal_index));
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id: active_terminal_id, .. })
                    if *active_terminal_id == terminal_id
            ),
            "confirmed terminal should be active, got {:?}",
            sidebar.active_entry,
        );
    });
}

#[gpui::test]
async fn test_keyboard_confirm_on_thread_preserves_selection(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let fixture = SidebarClickFixture::new(&multi_workspace, cx);
    let session_id = acp::SessionId::new(Arc::from("thread-a"));
    save_thread_metadata(
        session_id.clone(),
        Some("Thread A".into()),
        Utc::now(),
        None,
        None,
        &project,
        cx,
    );
    let thread_index = fixture.thread_index(&session_id, cx);
    fixture.select_and_focus(thread_index, cx);

    // Confirm must preserve selection without the test setting it again.
    cx.dispatch_action(Confirm);
    cx.run_until_parked();
    fixture.sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.selection, Some(thread_index));
        assert_active_thread(sidebar, &session_id, "confirmed thread should be active");
    });
}

#[gpui::test]
async fn test_clicking_different_terminal_clears_sidebar_selection(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let fixture = SidebarClickFixture::new(&multi_workspace, cx);
    let terminal_a_id = fixture.insert_terminal("Terminal A", cx);
    let terminal_b_id = fixture.insert_terminal("Terminal B", cx);
    let terminal_a_index = fixture.terminal_index(terminal_a_id, cx);
    let terminal_b_index = fixture.terminal_index(terminal_b_id, cx);

    fixture.panel.update_in(cx, |panel, window, cx| {
        panel.activate_terminal(terminal_a_id, true, window, cx);
    });
    cx.run_until_parked();
    fixture.select_and_focus(terminal_a_index, cx);

    fixture.sidebar.update_in(cx, |sidebar, window, _cx| {
        assert!(sidebar.focus_handle.is_focused(window));
        assert_eq!(sidebar.selection, Some(terminal_a_index));
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id, .. })
                    if *terminal_id == terminal_a_id
            ),
            "Terminal A should be active before clicking Terminal B, got {:?}",
            sidebar.active_entry,
        );
    });

    // Clicking a different terminal clears keyboard selection and activates that terminal.
    fixture.click(terminal_b_index, cx);

    fixture.sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.selection, None);
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id, .. })
                    if *terminal_id == terminal_b_id
            ),
            "Terminal B should be active after the click, got {:?}",
            sidebar.active_entry,
        );
    });
}

#[gpui::test]
async fn test_clicking_active_terminal_clears_sidebar_selection(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let fixture = SidebarClickFixture::new(&multi_workspace, cx);
    let terminal_id = fixture.insert_terminal("Terminal A", cx);
    let terminal_index = fixture.terminal_index(terminal_id, cx);
    fixture.select_and_focus(terminal_index, cx);

    fixture.sidebar.update_in(cx, |sidebar, window, _cx| {
        assert!(sidebar.focus_handle.is_focused(window));
        assert_eq!(sidebar.selection, Some(terminal_index));
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id: active_terminal_id, .. })
                    if *active_terminal_id == terminal_id
            ),
            "Terminal A should be active before clicking it, got {:?}",
            sidebar.active_entry,
        );
    });

    // Clicking the active terminal clears keyboard selection without changing the active terminal.
    fixture.click(terminal_index, cx);

    fixture.sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.selection, None);
        assert!(
            matches!(
                &sidebar.active_entry,
                Some(ActiveEntry::Terminal { terminal_id: active_terminal_id, .. })
                    if *active_terminal_id == terminal_id
            ),
            "Terminal A should remain active after the click, got {:?}",
            sidebar.active_entry,
        );
    });
}

#[gpui::test]
async fn test_clicking_different_thread_clears_sidebar_selection(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let fixture = SidebarClickFixture::new(&multi_workspace, cx);
    let thread_a_session_id = acp::SessionId::new(Arc::from("thread-a"));
    let thread_b_session_id = acp::SessionId::new(Arc::from("thread-b"));
    save_thread_metadata(
        thread_a_session_id.clone(),
        Some("Thread A".into()),
        Utc::now() + chrono::Duration::days(2),
        None,
        None,
        &project,
        cx,
    );
    save_thread_metadata(
        thread_b_session_id.clone(),
        Some("Thread B".into()),
        Utc::now() + chrono::Duration::days(1),
        None,
        None,
        &project,
        cx,
    );
    let thread_a_index = fixture.thread_index(&thread_a_session_id, cx);
    let thread_b_index = fixture.thread_index(&thread_b_session_id, cx);
    fixture.select_and_focus(thread_a_index, cx);
    cx.dispatch_action(Confirm);
    cx.run_until_parked();
    fixture.select_and_focus(thread_a_index, cx);

    fixture.sidebar.update_in(cx, |sidebar, window, _cx| {
        assert!(sidebar.focus_handle.is_focused(window));
        assert_eq!(sidebar.selection, Some(thread_a_index));
        assert_active_thread(
            sidebar,
            &thread_a_session_id,
            "Thread A should be active before clicking Thread B",
        );
    });

    // Clicking a different thread clears keyboard selection and activates that thread.
    fixture.click(thread_b_index, cx);

    fixture.sidebar.read_with(cx, |sidebar, _cx| {
        assert_eq!(sidebar.selection, None);
        assert_active_thread(
            sidebar,
            &thread_b_session_id,
            "Thread B should be active after the click",
        );
    });
}

#[gpui::test]
async fn test_thread_title_update_propagates_to_sidebar(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Hi there!".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Hello *",
        ]
    );

    // Simulate the agent generating a title. The notification chain is:
    // AcpThread::set_title emits TitleUpdated →
    // ConnectionView::handle_thread_event calls cx.notify() →
    // AgentPanel observer fires and emits AgentPanelEvent →
    // Sidebar subscription calls update_entries / rebuild_contents.
    //
    // Before the fix, handle_thread_event did NOT call cx.notify() for
    // TitleUpdated, so the AgentPanel observer never fired and the
    // sidebar kept showing the old title.
    let thread = panel.read_with(cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
    thread.update(cx, |thread, cx| {
        thread
            .set_title("Friendly Greeting with AI".into(), cx)
            .detach();
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Friendly Greeting with AI *",
        ]
    );
}

#[gpui::test]
async fn test_rename_thread_from_sidebar_updates_title_override(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Hi there!".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    let (entry_ix, thread_id, title) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .enumerate()
            .find_map(|(ix, entry)| match entry {
                ListEntry::Thread(thread) => Some((
                    ix,
                    thread.metadata.thread_id,
                    thread.metadata.display_title(),
                )),
                ListEntry::ProjectHeader { .. } | ListEntry::Terminal(_) => None,
            })
            .expect("sidebar should have a thread entry")
    });

    let renamed_title = "abcdefghijklmnopqrstuvwxyé renamed";
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.start_renaming_entry(entry_ix, RenameTarget::Thread(thread_id), title, window, cx);
    });
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.rename_editor.update(cx, |editor, cx| {
            editor.set_text(renamed_title, window, cx);
        });
    });
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.finish_entry_rename(window, cx);
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("thread metadata should exist")
    });
    assert_eq!(metadata.title_override.as_deref(), Some(renamed_title));
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  abcdefghijklmnopqrstuvwxyé renamed *  <== selected",
        ]
    );

    let active_thread = panel.read_with(cx, |panel, cx| panel.active_agent_thread(cx).unwrap());
    assert_eq!(
        active_thread.read_with(cx, |thread, _| thread.title()),
        Some(renamed_title.into())
    );
    let active_thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
    let title_editor_text =
        active_thread_view.read_with(cx, |view, cx| view.title_editor.read(cx).text(cx));
    assert_eq!(title_editor_text, renamed_title);

    active_thread.update(cx, |thread, cx| {
        thread
            .set_title("abcdefghijklmnopqrstuvwxyz0".into(), cx)
            .detach();
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  abcdefghijklmnopqrstuvwxyé renamed *  <== selected",
        ]
    );

    type_in_search(&sidebar, "0", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        Vec::<String>::new()
    );

    type_in_search(&sidebar, "é", cx);
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  abcdefghijklmnopqrstuvwxyé renamed *  <== selected",
        ]
    );
    sidebar.read_with(cx, |sidebar, _cx| {
        let thread = sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Thread(thread) => Some(thread),
                ListEntry::ProjectHeader { .. } | ListEntry::Terminal(_) => None,
            })
            .expect("renamed thread should match the search");
        let title = thread.metadata.display_title();
        assert!(
            thread
                .highlight_positions
                .iter()
                .all(|position| { title.is_char_boundary(*position) })
        );
    });
}

#[gpui::test]
async fn test_rename_selected_thread_action_renames_selected_thread(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Hi there!".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    let (entry_ix, thread_id) = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .enumerate()
            .find_map(|(ix, entry)| match entry {
                ListEntry::Thread(thread) => Some((ix, thread.metadata.thread_id)),
                ListEntry::ProjectHeader { .. } | ListEntry::Terminal(_) => None,
            })
            .expect("sidebar should have a thread entry")
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(entry_ix);
    });
    cx.dispatch_action(RenameSelectedThread);
    cx.run_until_parked();

    let renamed_title = "Renamed via action";
    enter_renamed_title(&sidebar, RenameTarget::Thread(thread_id), renamed_title, cx);

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("thread metadata should exist")
    });
    assert_eq!(metadata.title_override.as_deref(), Some(renamed_title));
}

#[gpui::test]
async fn test_rename_selected_thread_action_renames_terminal(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    let entry_ix = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Terminal(terminal)
                        if terminal.metadata.terminal_id == terminal_id
                )
            })
            .expect("sidebar should have a terminal entry")
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(entry_ix);
    });
    cx.dispatch_action(RenameSelectedThread);
    cx.run_until_parked();

    let renamed_title = "Renamed Terminal";
    enter_renamed_title(
        &sidebar,
        RenameTarget::Terminal(terminal_id),
        renamed_title,
        cx,
    );

    panel.read_with(cx, |panel, cx| {
        let terminal = panel
            .terminals(cx)
            .into_iter()
            .find(|terminal| terminal.id == terminal_id)
            .expect("terminal should remain open after renaming");
        assert_eq!(terminal.custom_title.as_deref(), Some(renamed_title));
    });
    sidebar.read_with(cx, |_sidebar, cx| {
        let metadata = TerminalThreadMetadataStore::global(cx)
            .read(cx)
            .entry(terminal_id)
            .cloned()
            .expect("renamed terminal metadata should exist");
        assert_eq!(metadata.custom_title.as_deref(), Some(renamed_title));
    });
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  Renamed Terminal  <== selected"]
    );
}

#[gpui::test]
async fn test_compact_hover_keeps_thread_and_terminal_rename_editors(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{"agent":{"threads_sidebar":{"compact":true}}}"#, cx)
                .unwrap();
        });
    });
    save_n_test_threads(1, &project, cx).await;
    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Server", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    let thread_id = sidebar.read_with(cx, |sidebar, _| {
        sidebar.contents.entries.iter().find_map(|entry| match entry {
            ListEntry::Thread(thread) => Some(thread.metadata.thread_id),
            _ => None,
        }).expect("rendered thread")
    });
    for (target, title, renamed_title) in [
        (RenameTarget::Thread(thread_id), "Thread 1", "Renamed thread"),
        (RenameTarget::Terminal(terminal_id), "Dev Server", "Renamed terminal"),
    ] {
        let (ix, bounds) = sidebar.read_with(cx, |sidebar, cx| {
            assert!(Sidebar::is_compact(cx));
            let ix = sidebar.contents.entries.iter().position(|entry| match (entry, &target) {
                (ListEntry::Thread(thread), RenameTarget::Thread(id)) => thread.metadata.thread_id == *id,
                (ListEntry::Terminal(terminal), RenameTarget::Terminal(id)) => terminal.metadata.terminal_id == *id,
                _ => false,
            }).expect("sidebar row should exist");
            (ix, sidebar.list_state.bounds_for_item(ix).expect("rendered row"))
        });
        cx.simulate_mouse_move(bounds.center(), None, Modifiers::default());
        cx.run_until_parked();
        sidebar.update_in(cx, |sidebar, window, cx| {
            assert_eq!(sidebar.hovered_thread_index, Some(ix));
            sidebar.start_renaming_entry(ix, target, title.into(), window, cx);
        });
        cx.run_until_parked();
        sidebar.update_in(cx, |sidebar, window, cx| {
            assert_eq!(sidebar.hovered_thread_index, Some(ix));
            assert!(sidebar.rename_editor.read(cx).is_focused(window));
        });
        // Input and confirmation must dispatch through the rendered editor, not its entity alone.
        cx.simulate_input(renamed_title);
        cx.dispatch_action(editor::actions::Newline);
        cx.run_until_parked();
        sidebar.read_with(cx, |sidebar, _| assert!(sidebar.rename_target.is_none()));
    }

    cx.update(|_, cx| {
        let threads = ThreadMetadataStore::global(cx);
        let thread = threads.read(cx).entry(thread_id).unwrap();
        assert_eq!(thread.title_override.as_deref(), Some("Renamed thread"));
        let terminals = TerminalThreadMetadataStore::global(cx);
        let terminal = terminals.read(cx).entry(terminal_id).unwrap();
        assert_eq!(terminal.custom_title.as_deref(), Some("Renamed terminal"));
    });
}

#[gpui::test]
async fn test_focused_thread_tracks_user_intent(cx: &mut TestAppContext) {
    let project_a = init_test_project_with_agent_panel("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let (sidebar, panel_a) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Save a thread so it appears in the list.
    let connection_a = StubAgentConnection::new();
    connection_a.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel_a, connection_a, cx);
    send_message(&panel_a, cx);
    let session_id_a = active_session_id(&panel_a, cx);
    save_test_thread_metadata(&session_id_a, &project_a, cx).await;

    // Add a second workspace with its own agent panel.
    let fs = cx.update(|_, cx| <dyn fs::Fs>::global(cx));
    fs.as_fake()
        .insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    let project_b = project::Project::test(fs, ["/project-b".as_ref()], cx).await;
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    let workspace_a =
        multi_workspace.read_with(cx, |mw, _cx| mw.workspaces().next().unwrap().clone());

    // ── 1. Initial state: focused thread derived from active panel ─────
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_a,
            "The active panel's thread should be focused on startup",
        );
    });

    let thread_metadata_a = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&session_id_a)
            .cloned()
            .expect("session_id_a should exist in metadata store")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.activate_thread(thread_metadata_a, &workspace_a, false, None, window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_a,
            "After clicking a thread, it should be the focused thread",
        );
        assert!(
            has_thread_entry(sidebar, &session_id_a),
            "The clicked thread should be present in the entries"
        );
    });

    workspace_a.read_with(cx, |workspace, cx| {
        assert!(
            workspace.panel::<AgentPanel>(cx).is_some(),
            "Agent panel should exist"
        );
        let dock = workspace.left_dock().read(cx);
        assert!(
            dock.is_open(),
            "Clicking a thread should open the agent panel dock"
        );
    });

    let connection_b = StubAgentConnection::new();
    connection_b.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Thread B".into()),
    )]);
    open_thread_with_connection(&panel_b, connection_b, cx);
    send_message(&panel_b, cx);
    let session_id_b = active_session_id(&panel_b, cx);
    save_test_thread_metadata(&session_id_b, &project_b, cx).await;
    cx.run_until_parked();

    // Workspace A is currently active. Click a thread in workspace B,
    // which also triggers a workspace switch.
    let thread_metadata_b = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&session_id_b)
            .cloned()
            .expect("session_id_b should exist in metadata store")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.activate_thread(thread_metadata_b, &workspace_b, false, None, window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_b,
            "Clicking a thread in another workspace should focus that thread",
        );
        assert!(
            has_thread_entry(sidebar, &session_id_b),
            "The cross-workspace thread should be present in the entries"
        );
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_a,
            "Switching workspace should seed focused_thread from the new active panel",
        );
        assert!(
            has_thread_entry(sidebar, &session_id_a),
            "The seeded thread should be present in the entries"
        );
    });

    let connection_b2 = StubAgentConnection::new();
    connection_b2.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new(DEFAULT_THREAD_TITLE.into()),
    )]);
    open_thread_with_connection(&panel_b, connection_b2, cx);
    send_message(&panel_b, cx);
    let session_id_b2 = active_session_id(&panel_b, cx);
    save_test_thread_metadata(&session_id_b2, &project_b, cx).await;
    cx.run_until_parked();

    // Panel B is not the active workspace's panel (workspace A is
    // active), so opening a thread there should not change focused_thread.
    // This prevents running threads in background workspaces from causing
    // the selection highlight to jump around.
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_a,
            "Opening a thread in a non-active panel should not change focused_thread",
        );
    });

    workspace_b.update_in(cx, |workspace, window, cx| {
        workspace.focus_handle(cx).focus(window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_a,
            "Defocusing the sidebar should not change focused_thread",
        );
    });

    // Switching workspaces via the multi_workspace (simulates clicking
    // a workspace header) should clear focused_thread.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().find(|w| *w == &workspace_b).cloned();
        if let Some(workspace) = workspace {
            mw.activate(workspace, None, window, cx);
        }
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_b2,
            "Switching workspace should seed focused_thread from the new active panel",
        );
        assert!(
            has_thread_entry(sidebar, &session_id_b2),
            "The seeded thread should be present in the entries"
        );
    });

    // ── 8. Focusing the agent panel thread keeps focused_thread ────
    // Workspace B still has session_id_b2 loaded in the agent panel.
    // Clicking into the thread (simulated by focusing its view) should
    // keep focused_thread since it was already seeded on workspace switch.
    panel_b.update_in(cx, |panel, window, cx| {
        if let Some(thread_view) = panel.active_conversation_view() {
            thread_view.read(cx).focus_handle(cx).focus(window, cx);
        }
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id_b2,
            "Focusing the agent panel thread should set focused_thread",
        );
        assert!(
            has_thread_entry(sidebar, &session_id_b2),
            "The focused thread should be present in the entries"
        );
    });
}

#[gpui::test]
async fn test_new_thread_button_works_after_adding_folder(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project-a", cx).await;
    let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Start a thread and send a message so it has history.
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);
    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    // Verify the thread appears in the sidebar.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project-a]",
            "  Hello *",
        ]
    );

    // The "New Thread" button should NOT be in "active/draft" state
    // because the panel has a thread with messages.
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { .. })),
            "Panel has a thread with messages, so active_entry should be Thread, got {:?}",
            sidebar.active_entry,
        );
    });

    // Now add a second folder to the workspace, changing the path_list.
    fs.as_fake()
        .insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    // The workspace path_list is now [project-a, project-b]. The active
    // thread's metadata was re-saved with the new paths by the agent panel's
    // project subscription. The old [project-a] key is replaced by the new
    // key since no other workspace claims it.
    let entries = visible_entries_as_strings(&sidebar, cx);
    // After adding a worktree, the thread migrates to the new group key.
    // A reconciliation draft may appear during the transition.
    assert!(
        entries.contains(&"  Hello *".to_string()),
        "thread should still be present after adding folder: {entries:?}"
    );
    assert_eq!(entries[0], "v [project-a, project-b]");

    // The "New Thread" button must still be clickable (not stuck in
    // "active/draft" state). Verify that `active_thread_is_draft` is
    // false — the panel still has the old thread with messages.
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { .. })),
            "After adding a folder the panel still has a thread with messages, \
                 so active_entry should be Thread, got {:?}",
            sidebar.active_entry,
        );
    });

    // Actually click "New Thread" by calling create_new_thread and
    // verify a new draft is created.
    let workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.create_new_thread(&workspace, window, cx);
    });
    cx.run_until_parked();

    // After creating a new thread, the panel should now be in draft
    // state (no messages on the new thread).
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_draft(
            sidebar,
            &workspace,
            "After creating a new thread active_entry should be Draft",
        );
    });
}

#[gpui::test]
async fn test_draft_title_updates_from_editor_text(cx: &mut TestAppContext) {
    // When the user types into a draft, the parked draft entry's title in
    // the sidebar should reflect the editor's text — both while the
    // draft's `ConversationView` is still loaded (source: live message
    // editor) and after it has been evicted (source: kvp draft prompt
    // store, the same path used when drafts are restored from disk).
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Open an ephemeral draft via a stub connection so the conversation
    // view reaches Connected synchronously and the panel's draft_thread
    // pointer is populated.
    let connection = StubAgentConnection::new();
    agent_ui::test_support::open_draft_with_connection(&panel, connection, cx);
    cx.run_until_parked();
    let draft_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

    // Type into the (active) draft's message editor. The helper drains the
    // kvp-write debounce, so by the time it returns the prompt is on disk
    // — important for Phase 2 below, which exercises the kvp fallback.
    agent_ui::test_support::type_draft_prompt(&panel, "Fix the login bug", cx);

    // Park the draft by pressing Cmd-N while it has content.
    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    cx.run_until_parked();

    let draft_title = |sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext| {
        sidebar.read_with(cx, |sidebar, _cx| {
            sidebar
                .contents
                .entries
                .iter()
                .find_map(|entry| match entry {
                    ListEntry::Thread(thread)
                        if thread.draft.is_some() && thread.metadata.thread_id == draft_id =>
                    {
                        Some(thread.metadata.display_title())
                    }
                    _ => None,
                })
                .expect("parked draft entry should be present")
        })
    };

    // Phase 1: ConversationView is still loaded in `retained_threads`;
    // the title comes from its live message editor.
    assert_eq!(
        draft_title(&sidebar, cx).as_ref(),
        "Fix the login bug",
        "parked draft title should match its editor text while loaded"
    );
    panel.read_with(cx, |panel, _cx| {
        assert!(
            panel.retained_threads().contains_key(&draft_id),
            "draft should be in retained_threads while loaded"
        );
    });

    // Phase 2: drop the draft's ConversationView from memory, mirroring
    // the state the sidebar sees immediately after a process restart
    // — the metadata row and the kvp draft prompt are on disk, but no
    // ConversationView has been rehydrated yet.
    let unloaded = panel.update(cx, |panel, _cx| panel.test_unload_retained_thread(draft_id));
    assert!(unloaded, "draft should have been present before unload");
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert_eq!(
        draft_title(&sidebar, cx).as_ref(),
        "Fix the login bug",
        "parked draft title should still come from the kvp draft prompt store \
         even after its ConversationView is unloaded"
    );
}

#[gpui::test]
async fn test_thread_switcher_includes_parked_draft(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-existing")),
        Some("Existing Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );

    let connection = StubAgentConnection::new();
    agent_ui::test_support::open_draft_with_connection(&panel, connection, cx);
    cx.run_until_parked();
    let draft_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
    agent_ui::test_support::type_draft_prompt(&panel, "Fix the login bug", cx);

    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(sidebar.contents.entries.iter().any(|entry| {
            matches!(entry, ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id)
        }));
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, cx| {
        let switcher = sidebar
            .thread_switcher
            .as_ref()
            .expect("switcher should be open");
        assert!(switcher.read(cx).entries().iter().any(|entry| {
            matches!(entry.thread_id(), Some(thread_id) if thread_id == draft_id)
        }));
    });
}

#[gpui::test]
async fn test_plus_button_reuses_empty_draft(cx: &mut TestAppContext) {
    // Clicking `+` when an empty draft is already active should focus it
    // instead of creating and parking a new one.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Open an initial draft against a stub so it connects synchronously.
    let connection = StubAgentConnection::new();
    agent_ui::test_support::open_draft_with_connection(&panel, connection, cx);
    cx.run_until_parked();

    let first_id = panel.read_with(cx, |panel, cx| {
        panel
            .active_thread_id(cx)
            .expect("draft should be active after open_draft_with_connection")
    });

    // Cmd-N with an empty draft should reuse it.
    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    cx.run_until_parked();

    let second_id = panel.read_with(cx, |panel, cx| {
        panel
            .active_thread_id(cx)
            .expect("draft should still be active after Cmd-N")
    });
    assert_eq!(
        first_id, second_id,
        "an empty draft should be reused, not replaced"
    );
    // The active empty draft is surfaced in the sidebar as a single
    // "New {agent} Thread" placeholder so the sidebar mirrors the panel.
    let draft_rows: Vec<_> = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::Thread(t) if t.draft.is_some() => Some(t.clone()),
                _ => None,
            })
            .collect()
    });
    assert_eq!(
        draft_rows.len(),
        1,
        "active empty draft should appear as exactly one placeholder row"
    );
    assert_eq!(
        draft_rows[0].draft,
        Some(DraftKind::Empty),
        "the row should be the empty-draft placeholder"
    );
    assert_eq!(draft_rows[0].metadata.thread_id, first_id);
}

#[gpui::test]
async fn test_plus_button_parks_nonempty_draft(cx: &mut TestAppContext) {
    // Clicking `+` while the current draft has content should park the
    // current draft (surface it as a sidebar row) and create a new empty
    // draft as active.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Open a draft via a stub so the ConversationView reaches Connected and
    // we can type into its editor.
    let connection = StubAgentConnection::new();
    agent_ui::test_support::open_draft_with_connection(&panel, connection, cx);
    cx.run_until_parked();
    let first_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
    let thread_view = panel.read_with(cx, |panel, cx| panel.active_thread_view(cx).unwrap());
    let editor = thread_view.read_with(cx, |view, _| view.message_editor.clone());
    editor.update_in(cx, |editor, window, cx| {
        editor.set_text("something the user typed", window, cx);
    });
    cx.run_until_parked();

    // Cmd-N parks the first draft and creates a new empty draft.
    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    cx.run_until_parked();

    let second_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
    assert_ne!(
        first_id, second_id,
        "non-empty draft should be parked and a fresh draft activated"
    );

    // Both drafts now appear as sidebar rows: the parked one with its
    // editor-derived title (real user state), and the newly-created empty
    // draft as a "New {agent} Thread" placeholder. The placeholder mirrors
    // the panel's current view; the parked row preserves typed content.
    let draft_rows: Vec<_> = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::Thread(t) if t.draft.is_some() => Some(t.clone()),
                _ => None,
            })
            .collect()
    });
    assert_eq!(
        draft_rows.len(),
        2,
        "expected two draft rows (parked + new empty placeholder), got {:?}",
        draft_rows
            .iter()
            .map(|t| t.metadata.display_title())
            .collect::<Vec<_>>()
    );
    let parked = draft_rows
        .iter()
        .find(|t| t.metadata.thread_id == first_id)
        .expect("parked draft should be present");
    assert_eq!(
        parked.draft,
        Some(DraftKind::WithContent),
        "the parked draft has user content and is not an empty placeholder"
    );
    let new_empty = draft_rows
        .iter()
        .find(|t| t.metadata.thread_id == second_id)
        .expect("new empty draft should be present");
    assert_eq!(
        new_empty.draft,
        Some(DraftKind::Empty),
        "the freshly-created draft should be an empty placeholder"
    );
    assert_eq!(
        parked.metadata.display_title().as_ref(),
        "something the user typed"
    );

    // Reproduce the real-world inversion deterministically: parking
    // re-saves the filled draft, which can leave its display time newer
    // than the brand-new empty draft's. Force that here by pushing the
    // parked draft's `updated_at` into the future.
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        let mut parked_meta = store
            .read(cx)
            .entry(first_id)
            .expect("parked draft metadata should exist")
            .clone();
        parked_meta.interacted_at = None;
        parked_meta.updated_at = Utc::now() + chrono::Duration::hours(1);
        store.update(cx, |store, cx| store.save(parked_meta, cx));
    });
    cx.run_until_parked();

    // The empty-draft placeholder must still sort ABOVE the parked draft
    // despite the parked draft's newer timestamp — it's pinned to the top.
    let (empty_ix, parked_ix) = sidebar.read_with(cx, |sidebar, _| {
        let position = |id: ThreadId| {
            sidebar.contents.entries.iter().position(
                |entry| matches!(entry, ListEntry::Thread(t) if t.metadata.thread_id == id),
            )
        };
        (
            position(second_id).expect("empty draft row should be present"),
            position(first_id).expect("parked draft row should be present"),
        )
    });
    assert!(
        empty_ix < parked_ix,
        "the new empty draft (ix {empty_ix}) should sort above the parked filled draft (ix {parked_ix})"
    );
}

#[gpui::test]
async fn test_remove_draft_deletes_metadata_row(cx: &mut TestAppContext) {
    // The close-draft button deletes the metadata row and the kvp draft prompt,
    // and the draft disappears from the sidebar.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Open a draft with content, park it by pressing Cmd-N.
    let connection = StubAgentConnection::new();
    agent_ui::test_support::open_draft_with_connection(&panel, connection, cx);
    cx.run_until_parked();
    let draft_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
    agent_ui::test_support::type_draft_prompt(&panel, "will be discarded", cx);
    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    cx.run_until_parked();

    // The parked draft is visible.
    let draft_index = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|e| matches!(e, ListEntry::Thread(t) if t.metadata.thread_id == draft_id))
            .expect("parked draft should be visible before removal")
    });

    // Select the parked draft and dispatch the action a real user would
    // (Shift-Backspace, bound to `ArchiveSelectedThread`). The handler
    // routes to `remove_draft` for parked drafts.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.selection = Some(draft_index);
        sidebar.archive_selected_thread(&agent_ui::ArchiveSelectedThread, window, cx);
    });
    cx.run_until_parked();

    // Metadata row and persisted draft prompt should both be gone.
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert!(
            store.entry(draft_id).is_none(),
            "removed draft metadata should be deleted"
        );
        assert!(
            agent_ui::draft_prompt_store::read(draft_id, cx).is_none(),
            "removed draft's kvp prompt should also be deleted"
        );
    });
    // And the row should be gone from the sidebar.
    let still_visible = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .any(|e| matches!(e, ListEntry::Thread(t) if t.metadata.thread_id == draft_id))
    });
    assert!(
        !still_visible,
        "removed draft should no longer appear in the sidebar"
    );
}

#[gpui::test]
async fn test_sending_message_from_draft_promotes_in_place(cx: &mut TestAppContext) {
    // Sending a message from a draft should keep the same ThreadId, set the
    // session_id on its metadata row, and clear the `draft_thread` pointer.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (_sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("ok".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    let draft_id = panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());

    // Before sending: draft metadata row exists with session_id = None.
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let entry = store.entry(draft_id).expect("draft metadata row");
        assert!(entry.is_draft(), "expected draft row before sending");
    });

    send_message(&panel, cx);
    cx.run_until_parked();

    // After sending: draft_thread is cleared, metadata row has a session_id.
    panel.read_with(cx, |panel, cx| {
        assert!(
            !panel.active_thread_is_draft(cx),
            "should no longer be a draft after send"
        );
        assert!(
            panel.ephemeral_draft_thread_id(cx).is_none(),
            "ephemeral draft pointer should be cleared after promotion"
        );
        assert_eq!(
            panel.active_thread_id(cx),
            Some(draft_id),
            "ThreadId stays the same across promotion"
        );
    });
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let entry = store.entry(draft_id).expect("promoted metadata row");
        assert!(
            !entry.is_draft(),
            "promoted thread should have a session_id"
        );
    });
}

#[gpui::test]
async fn test_cmd_n_shows_new_thread_entry(cx: &mut TestAppContext) {
    // When the user presses Cmd-N (NewThread action) while viewing a
    // non-empty thread, the panel should switch to the draft thread and
    // the sidebar should surface a "New {agent} Thread" placeholder row
    // that mirrors the active empty draft.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Create a non-empty thread (has messages).
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);

    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [my-project]",
            "  Hello *",
        ]
    );

    // Simulate cmd-n
    let workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<AgentPanel>(window, cx);
    });
    cx.run_until_parked();

    // After Cmd-N the sidebar surfaces the active empty draft as a
    // placeholder row above the real thread.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [my-project]", "  New stub Thread", "  Hello *"],
        "After Cmd-N the sidebar should show a placeholder row for the active empty draft"
    );

    // The panel should be on the draft and active_entry should track it.
    panel.read_with(cx, |panel, cx| {
        assert!(
            panel.active_thread_is_draft(cx),
            "panel should be showing the draft after Cmd-N",
        );
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_draft(
            sidebar,
            &workspace,
            "active_entry should be Draft after Cmd-N",
        );
    });
}

#[gpui::test]
async fn test_cmd_n_shows_new_thread_entry_in_absorbed_worktree(cx: &mut TestAppContext) {
    // When the active workspace is an absorbed git worktree, cmd-n
    // should activate the draft thread in the panel and the sidebar
    // should surface a placeholder row for the active empty draft.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    // Main repo with a linked worktree.
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    // Worktree checkout pointing back to the main repo.
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Switch to the worktree workspace.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().nth(1).unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });

    // Create a non-empty thread in the worktree workspace.
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&worktree_panel, connection, cx);
    send_message(&worktree_panel, cx);

    let session_id = active_session_id(&worktree_panel, cx);
    save_test_thread_metadata(&session_id, &worktree_project, cx).await;
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  Hello {wt-feature-a} *",
        ]
    );

    // Simulate Cmd-N in the worktree workspace.
    worktree_panel.update_in(cx, |panel, window, cx| {
        panel.new_thread(&NewThread, window, cx);
    });
    worktree_workspace.update_in(cx, |workspace, window, cx| {
        workspace.focus_panel::<AgentPanel>(window, cx);
    });
    cx.run_until_parked();

    // After Cmd-N the sidebar surfaces the active empty draft as a
    // placeholder row. Its worktree chip identifies which workspace it
    // belongs to (the linked worktree).
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  New stub Thread {wt-feature-a}",
            "  Hello {wt-feature-a} *",
        ],
        "After Cmd-N the sidebar should show a placeholder row for the active empty draft"
    );

    // The panel should be on the draft and active_entry should track it.
    worktree_panel.read_with(cx, |panel, cx| {
        assert!(
            panel.active_thread_is_draft(cx),
            "panel should be showing the draft after Cmd-N",
        );
    });
    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_draft(
            sidebar,
            &worktree_workspace,
            "active_entry should be Draft after Cmd-N",
        );
    });
}

#[gpui::test]
async fn test_only_actively_viewed_empty_draft_is_visible_in_sidebar(cx: &mut TestAppContext) {
    // The sidebar surfaces an empty-draft placeholder row only for the
    // draft that the *active workspace's panel* is currently viewing.
    // Specifically:
    //   1. Empty ephemeral drafts in non-active workspaces (e.g. a
    //      sibling linked-worktree panel) are hidden.
    //   2. An empty ephemeral that is parked in its slot while the user
    //      is viewing a real thread is hidden (it's not the active view).
    //   3. When the active workspace switches, the placeholder follows
    //      the new active panel's current view.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let (sidebar, main_panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    // `mw.workspace()` returns the *currently active* workspace, so we
    // capture the main one here before adding the worktree workspace
    // (which would make it the active one).
    let main_workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);
    cx.run_until_parked();

    // Give the main panel a real thread we can park the draft behind
    // later. Send a message to promote the draft→real thread.
    let real_connection = StubAgentConnection::new();
    real_connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&main_panel, real_connection, cx);
    agent_ui::test_support::send_message(&main_panel, cx);
    let main_real_thread_id =
        main_panel.read_with(cx, |panel, cx| panel.active_thread_id(cx).unwrap());
    cx.run_until_parked();

    // Now open a fresh ephemeral draft in the main panel.
    agent_ui::test_support::open_draft_with_connection(&main_panel, StubAgentConnection::new(), cx);
    cx.run_until_parked();

    // And an ephemeral draft in the worktree panel as well.
    agent_ui::test_support::open_draft_with_connection(
        &worktree_panel,
        StubAgentConnection::new(),
        cx,
    );
    cx.run_until_parked();

    // `open_draft_with_connection` focuses the panel it's called on,
    // which makes that workspace active. Explicitly re-activate the main
    // workspace so the baseline assertions below describe the
    // "main-workspace-is-active" case independently of call order above.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(main_workspace.clone(), None, window, cx);
    });
    cx.run_until_parked();

    // The invariant under test is: at most one empty-draft placeholder is
    // visible at a time, and it corresponds to the active workspace's
    // panel's currently-active draft. Counting `is_empty_draft` rows is
    // more robust than tracking specific thread_ids because draft
    // creation flows can leave behind orphan ephemeral metadata that's
    // also hidden by the filter.
    let empty_draft_rows =
        |sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext| -> Vec<ThreadId> {
            sidebar.read_with(cx, |sidebar, _| {
                sidebar
                    .contents
                    .entries
                    .iter()
                    .filter_map(|entry| match entry {
                        ListEntry::Thread(t) if t.draft == Some(DraftKind::Empty) => {
                            Some(t.metadata.thread_id)
                        }
                        _ => None,
                    })
                    .collect()
            })
        };
    let active_panel_draft_id =
        |panel: &Entity<AgentPanel>, cx: &mut gpui::VisualTestContext| -> Option<ThreadId> {
            panel.read_with(cx, |panel, cx| {
                panel
                    .active_thread_id(cx)
                    .filter(|_| panel.active_thread_is_draft(cx))
            })
        };

    // Baseline: main workspace active, main panel viewing its draft.
    // Exactly one placeholder visible, matching the main panel's draft.
    let main_active_draft =
        active_panel_draft_id(&main_panel, cx).expect("main panel should be viewing a draft");
    let visible = empty_draft_rows(&sidebar, cx);
    assert_eq!(
        visible,
        vec![main_active_draft],
        "exactly the main panel's active empty draft should be visible"
    );

    // Navigate the main panel AWAY from its draft to the real thread.
    // The draft is no longer the active view of its panel, so its
    // placeholder must disappear from the sidebar.
    main_panel.update_in(cx, |panel, window, cx| {
        panel.load_agent_thread(
            agent_ui::Agent::NativeAgent,
            main_real_thread_id,
            None,
            None,
            false,
            agent_ui::AgentThreadSource::AgentPanel,
            window,
            cx,
        );
    });
    cx.run_until_parked();

    main_panel.read_with(cx, |panel, cx| {
        assert_eq!(
            panel.active_thread_id(cx),
            Some(main_real_thread_id),
            "main panel should now be viewing the real thread"
        );
    });
    assert!(
        empty_draft_rows(&sidebar, cx).is_empty(),
        "no placeholder should be visible: main panel is on a real thread and worktree workspace is inactive"
    );

    // Switch the active workspace to the worktree. Now the worktree
    // panel's draft is the active view, so its placeholder appears.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace.clone(), None, window, cx);
    });
    cx.run_until_parked();

    let worktree_active_draft = active_panel_draft_id(&worktree_panel, cx)
        .expect("worktree panel should be viewing a draft");
    let visible = empty_draft_rows(&sidebar, cx);
    assert_eq!(
        visible,
        vec![worktree_active_draft],
        "exactly the worktree panel's active empty draft should be visible after switching workspaces"
    );
}

async fn init_test_project_with_git(
    worktree_path: &str,
    cx: &mut TestAppContext,
) -> (Entity<project::Project>, Arc<dyn fs::Fs>) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        worktree_path,
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project = project::Project::test(fs.clone(), [worktree_path.as_ref()], cx).await;
    (project, fs)
}

#[gpui::test]
async fn test_search_matches_worktree_name(cx: &mut TestAppContext) {
    let (project, fs) = init_test_project_with_git("/project", cx).await;

    fs.as_fake()
        .add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            false,
            git::repository::Worktree {
                path: std::path::PathBuf::from("/wt/rosewood"),
                ref_name: Some("refs/heads/rosewood".into()),
                sha: "abc".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let worktree_project = project::Project::test(fs.clone(), ["/wt/rosewood".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_named_thread_metadata("main-t", "Unrelated Thread", &project, cx).await;
    save_named_thread_metadata("wt-t", "Fix Bug", &worktree_project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Search for "rosewood" — should match the worktree name, not the title.
    type_in_search(&sidebar, "rosewood", cx);

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  Fix Bug {rosewood}  <== selected",
        ],
    );
}

#[gpui::test]
async fn test_git_worktree_added_live_updates_sidebar(cx: &mut TestAppContext) {
    let (project, fs) = init_test_project_with_git("/project", cx).await;

    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let worktree_project = project::Project::test(fs.clone(), ["/wt/rosewood".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a thread against a worktree path with the correct main
    // worktree association (as if the git state had been resolved).
    save_thread_metadata_with_main_paths(
        "wt-thread",
        "Worktree Thread",
        PathList::new(&[PathBuf::from("/wt/rosewood")]),
        PathList::new(&[PathBuf::from("/project")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Thread is visible because its main_worktree_paths match the group.
    // The chip name is derived from the path even before git discovery.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Worktree Thread {rosewood}"]
    );

    // Now add the worktree to the git state and trigger a rescan.
    fs.as_fake()
        .add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            git::repository::Worktree {
                path: std::path::PathBuf::from("/wt/rosewood"),
                ref_name: Some("refs/heads/rosewood".into()),
                sha: "abc".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  Worktree Thread {rosewood}",
        ]
    );
}

#[gpui::test]
async fn test_two_worktree_workspaces_absorbed_when_main_added(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    // Create the main repo directory (not opened as a workspace yet).
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
            },
            "src": {},
        }),
    )
    .await;

    // Two worktree checkouts whose .git files point back to the main repo.
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-b"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "bbb".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/wt-feature-b".as_ref()], cx).await;

    project_a.update(cx, |p, cx| p.git_scans_complete(cx)).await;
    project_b.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    // Open both worktrees as workspaces — no main repo yet.
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-a")),
        Some("Thread A".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project_a,
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-b")),
        Some("Thread B".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 1).unwrap(),
        None,
        None,
        &project_b,
        cx,
    );

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Without the main repo, each worktree has its own header.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  Thread B {wt-feature-b}",
            "  Thread A {wt-feature-a}",
        ]
    );

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(main_project.clone(), window, cx);
    });
    cx.run_until_parked();

    // Both worktree workspaces should now be absorbed under the main
    // repo header, with worktree chips.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  Thread B {wt-feature-b}",
            "  Thread A {wt-feature-a}",
        ]
    );
}

#[gpui::test]
async fn test_threadless_workspace_shows_new_thread_with_worktree_chip(cx: &mut TestAppContext) {
    // When a group has two workspaces — one with threads and one
    // without — the threadless workspace should appear as a
    // "New Thread" button with its worktree chip.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    // Main repo with two linked worktrees.
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-b"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "bbb".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Workspace A: worktree feature-a (has threads).
    let project_a = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    project_a.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    // Workspace B: worktree feature-b (no threads).
    let project_b = project::Project::test(fs.clone(), ["/wt-feature-b".as_ref()], cx).await;
    project_b.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Only save a thread for workspace A.
    save_named_thread_metadata("thread-a", "Thread A", &project_a, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Workspace A's thread appears normally. Workspace B (threadless)
    // appears as a "New Thread" button with its worktree chip.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Thread A {wt-feature-a}",]
    );
}

#[gpui::test]
async fn test_multi_worktree_thread_shows_multiple_chips(cx: &mut TestAppContext) {
    // A thread created in a workspace with roots from different git
    // worktrees should show a chip for each distinct worktree name.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    // Two main repos.
    fs.insert_tree(
        "/project_a",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/project_b",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    // Worktree checkouts.
    for repo in &["project_a", "project_b"] {
        let git_path = format!("/{repo}/.git");
        for branch in &["olivetti", "selectric"] {
            fs.add_linked_worktree_for_repo(
                Path::new(&git_path),
                false,
                git::repository::Worktree {
                    path: std::path::PathBuf::from(format!("/worktrees/{repo}/{branch}/{repo}")),
                    ref_name: Some(format!("refs/heads/{branch}").into()),
                    sha: "aaa".into(),
                    is_main: false,
                    is_bare: false,
                },
            )
            .await;
        }
    }

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Open a workspace with the worktree checkout paths as roots
    // (this is the workspace the thread was created in).
    let project = project::Project::test(
        fs.clone(),
        [
            "/worktrees/project_a/olivetti/project_a".as_ref(),
            "/worktrees/project_b/selectric/project_b".as_ref(),
        ],
        cx,
    )
    .await;
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a thread under the same paths as the workspace roots.
    save_named_thread_metadata("wt-thread", "Cross Worktree Thread", &project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Should show two distinct worktree chips.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project_a, project_b]",
            "  Cross Worktree Thread {project_a:olivetti}, {project_b:selectric}",
        ]
    );
}

#[gpui::test]
async fn test_same_named_worktree_chips_are_deduplicated(cx: &mut TestAppContext) {
    // When a thread's roots span multiple repos but share the same
    // worktree name (e.g. both in "olivetti"), only one chip should
    // appear.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project_a",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/project_b",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    for repo in &["project_a", "project_b"] {
        let git_path = format!("/{repo}/.git");
        fs.add_linked_worktree_for_repo(
            Path::new(&git_path),
            false,
            git::repository::Worktree {
                path: std::path::PathBuf::from(format!("/worktrees/{repo}/olivetti/{repo}")),
                ref_name: Some("refs/heads/olivetti".into()),
                sha: "aaa".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
    }

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project = project::Project::test(
        fs.clone(),
        [
            "/worktrees/project_a/olivetti/project_a".as_ref(),
            "/worktrees/project_b/olivetti/project_b".as_ref(),
        ],
        cx,
    )
    .await;
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Thread with roots in both repos' "olivetti" worktrees.
    save_named_thread_metadata("wt-thread", "Same Branch Thread", &project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Both worktree paths have the name "olivetti", so only one chip.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project_a, project_b]",
            "  Same Branch Thread {olivetti}",
        ]
    );
}

#[gpui::test]
async fn test_absorbed_worktree_running_thread_shows_live_status(cx: &mut TestAppContext) {
    // When a worktree workspace is absorbed under the main repo, a
    // running thread in the worktree's agent panel should still show
    // live status (spinner + "(running)") in the sidebar.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    // Main repo with a linked worktree.
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    // Worktree checkout pointing back to the main repo.
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    // Create the MultiWorkspace with both projects.
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Add an agent panel to the worktree workspace so we can run a
    // thread inside it.
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Switch back to the main workspace before setting up the sidebar.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });

    // Start a thread in the worktree workspace's panel and keep it
    // generating (don't resolve it).
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&worktree_panel, connection.clone(), cx);
    send_message(&worktree_panel, cx);

    let session_id = active_session_id(&worktree_panel, cx);

    // Save metadata so the sidebar knows about this thread.
    save_test_thread_metadata(&session_id, &worktree_project, cx).await;

    // Keep the thread generating by sending a chunk without ending
    // the turn.
    cx.update(|_, cx| {
        connection.send_update(
            session_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "working...".into(),
            )),
            cx,
        );
    });
    cx.run_until_parked();

    // The worktree thread should be absorbed under the main project
    // and show live running status.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(
        entries,
        vec!["v [project]", "  Hello {wt-feature-a} * (running)",]
    );
}

#[gpui::test]
async fn test_absorbed_worktree_completion_triggers_notification(cx: &mut TestAppContext) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });

    let connection = StubAgentConnection::new();
    open_thread_with_connection(&worktree_panel, connection.clone(), cx);
    send_message(&worktree_panel, cx);

    let session_id = active_session_id(&worktree_panel, cx);
    save_test_thread_metadata(&session_id, &worktree_project, cx).await;

    cx.update(|_, cx| {
        connection.send_update(
            session_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "working...".into(),
            )),
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Hello {wt-feature-a} * (running)",]
    );

    connection.end_turn(session_id, acp_v1::StopReason::EndTurn);
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project]", "  Hello {wt-feature-a} * (!)",]
    );
}

#[gpui::test]
async fn test_clicking_worktree_thread_opens_workspace_when_none_exists(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Only open the main repo — no workspace for the worktree.
    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a thread for the worktree path (no workspace for it).
    save_named_thread_metadata("thread-wt", "WT Thread", &worktree_project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Thread should appear under the main repo with a worktree chip.
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  WT Thread {wt-feature-a}",
        ],
    );

    // Only 1 workspace should exist.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
    );

    // Focus the sidebar and select the worktree thread.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(1); // index 0 is header, 1 is the thread
    });

    // Confirm to open the worktree thread.
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    // A new workspace should have been created for the worktree path.
    let new_workspace = multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(
            mw.workspaces().count(),
            2,
            "confirming a worktree thread without a workspace should open one",
        );
        mw.workspaces().nth(1).unwrap().clone()
    });

    let new_path_list =
        new_workspace.read_with(cx, |_, cx| workspace_path_list(&new_workspace, cx));
    assert_eq!(
        new_path_list,
        PathList::new(&[std::path::PathBuf::from("/wt-feature-a")]),
        "the new workspace should have been opened for the worktree path",
    );
}

#[gpui::test]
async fn test_clicking_worktree_thread_does_not_briefly_render_as_separate_project(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_named_thread_metadata("thread-wt", "WT Thread", &worktree_project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [project]",
            "  WT Thread {wt-feature-a}",
        ],
    );

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(1); // index 0 is header, 1 is the thread
    });

    let assert_sidebar_state = |sidebar: &mut Sidebar, _cx: &mut Context<Sidebar>| {
        let mut project_headers = sidebar.contents.entries.iter().filter_map(|entry| {
            if let ListEntry::ProjectHeader { label, .. } = entry {
                Some(label.as_ref())
            } else {
                None
            }
        });

        let Some(project_header) = project_headers.next() else {
            panic!("expected exactly one sidebar project header named `project`, found none");
        };
        assert_eq!(
            project_header, "project",
            "expected the only sidebar project header to be `project`"
        );
        if let Some(unexpected_header) = project_headers.next() {
            panic!(
                "expected exactly one sidebar project header named `project`, found extra header `{unexpected_header}`"
            );
        }

        let mut saw_expected_thread = false;
        for entry in &sidebar.contents.entries {
            match entry {
                ListEntry::ProjectHeader { label, .. } => {
                    assert_eq!(
                        label.as_ref(),
                        "project",
                        "expected the only sidebar project header to be `project`"
                    );
                }
                ListEntry::Thread(thread)
                    if thread.metadata.title.as_ref().map(|t| t.as_ref()) == Some("WT Thread")
                        && thread
                            .worktrees
                            .first()
                            .and_then(|wt| wt.worktree_name.as_ref().map(|n| n.as_ref()))
                            == Some("wt-feature-a") =>
                {
                    saw_expected_thread = true;
                }
                ListEntry::Thread(thread) => {
                    let title = thread.metadata.display_title();
                    let worktree_name = thread
                        .worktrees
                        .first()
                        .and_then(|wt| wt.worktree_name.as_ref().map(|n| n.as_ref()))
                        .unwrap_or("<none>");
                    panic!(
                        "unexpected sidebar thread while opening linked worktree thread: title=`{}`, worktree=`{}`",
                        title, worktree_name
                    );
                }
                ListEntry::Terminal(terminal) => {
                    panic!(
                        "unexpected sidebar terminal while opening linked worktree thread: title=`{}`",
                        terminal.metadata.title
                    );
                }
            }
        }

        assert!(
            saw_expected_thread,
            "expected the sidebar to keep showing `WT Thread {{wt-feature-a}}` under `project`"
        );
    };

    sidebar
        .update(cx, |_, cx| cx.observe_self(assert_sidebar_state))
        .detach();

    let window = cx.windows()[0];
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(Confirm.boxed_clone(), cx);
    })
    .unwrap();

    cx.run_until_parked();

    sidebar.update(cx, assert_sidebar_state);
}

#[gpui::test]
async fn test_clicking_absorbed_worktree_thread_activates_worktree_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Activate the main workspace before setting up the sidebar.
    let main_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace.clone(), None, window, cx);
        workspace
    });

    save_named_thread_metadata("thread-main", "Main Thread", &main_project, cx).await;
    save_named_thread_metadata("thread-wt", "WT Thread", &worktree_project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // The worktree workspace should be absorbed under the main repo.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0], "v [project]");
    assert!(entries.contains(&"  Main Thread".to_string()));
    assert!(entries.contains(&"  WT Thread {wt-feature-a}".to_string()));

    let wt_thread_index = entries
        .iter()
        .position(|e| e.contains("WT Thread"))
        .expect("should find the worktree thread entry");

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        main_workspace,
        "main workspace should be active initially"
    );

    // Focus the sidebar and select the absorbed worktree thread.
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(wt_thread_index);
    });

    // Confirm to activate the worktree thread.
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    // The worktree workspace should now be active, not the main one.
    let active_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    assert_eq!(
        active_workspace, worktree_workspace,
        "clicking an absorbed worktree thread should activate the worktree workspace"
    );
}

// Reproduces the core of the user-reported bug: a thread belonging to
// a multi-root workspace that mixes a standalone project and a linked
// git worktree can become invisible in the sidebar when its stored
// `main_worktree_paths` don't match the workspace's project group
// key. The metadata still exists and Thread History still shows it,
// but the sidebar rebuild's lookups all miss.
//
// Real-world setup: a single multi-root workspace whose roots are
// `[/cloud, /worktrees/zed/wt_a/zed]`, where:
//   - `/cloud` is a standalone git repo (main == folder).
//   - `/worktrees/zed/wt_a/zed` is a linked worktree of `/zed`.
//
// Once git scans complete the project group key is
// `[/cloud, /zed]` — the main paths of the two roots. A thread
// created in this workspace is written with
// `main=[/cloud, /zed], folder=[/cloud, /worktrees/zed/wt_a/zed]`
// and the sidebar finds it via `entries_for_main_worktree_path`.
//
// If some other code path (stale data on reload, a path-less archive
// restored via the project picker, a legacy write …) persists the
// thread with `main == folder` instead, the stored
// `main_worktree_paths` is
// `[/cloud, /worktrees/zed/wt_a/zed]` ≠ `[/cloud, /zed]`. The three
// lookups in `rebuild_contents` all miss:
//
//   1. `entries_for_main_worktree_path([/cloud, /zed])` — the
//      thread's stored main doesn't equal the group key.
//   2. `entries_for_path([/cloud, /zed])` — the thread's folder paths
//      don't equal the group key either.
//   3. The linked-worktree fallback iterates the group's workspaces'
//      `linked_worktrees()` snapshots. Those yield *sibling* linked
//      worktrees of the repo, not the workspace's own roots, so the
//      thread's folder `/worktrees/zed/wt_a/zed` doesn't match.
//
// The row falls out of the sidebar entirely — matching the user's
// symptom of a thread visible in the agent panel but missing from
// the sidebar. It only reappears once something re-writes the
// thread's metadata in the good shape (e.g. `handle_conversation_event`
// firing after the user sends a message).
//
// We directly persist the bad shape via `store.save(...)` rather
// than trying to reproduce the original writer. The bug is
// ultimately about the sidebar's tolerance for any stale row whose
// folder paths correspond to an open workspace's roots, regardless
// of how that row came to be in the store.
#[gpui::test]
async fn test_sidebar_keeps_multi_root_thread_with_stale_main_paths(cx: &mut TestAppContext) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    // Standalone repo — one of the workspace's two roots, main
    // worktree of its own .git.
    fs.insert_tree(
        "/cloud",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    // Separate /zed repo whose linked worktree will form the second
    // workspace root. /zed itself is NOT opened as a workspace root.
    fs.insert_tree(
        "/zed",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/zed/wt_a/zed",
        serde_json::json!({
            ".git": "gitdir: /zed/.git/worktrees/wt_a",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/zed/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/worktrees/zed/wt_a/zed"),
            ref_name: Some("refs/heads/wt_a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Single multi-root project with both /cloud and the linked
    // worktree of /zed.
    let project = project::Project::test(
        fs.clone(),
        ["/cloud".as_ref(), "/worktrees/zed/wt_a/zed".as_ref()],
        cx,
    )
    .await;
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let _panel = add_agent_panel(&workspace, cx);
    cx.run_until_parked();

    // Sanity-check the shapes the rest of the test depends on.
    let group_key = workspace.read_with(cx, |ws, cx| ws.project_group_key(cx));
    let expected_main_paths = PathList::new(&[PathBuf::from("/cloud"), PathBuf::from("/zed")]);
    assert_eq!(
        group_key.path_list(),
        &expected_main_paths,
        "expected the multi-root workspace's project group key to normalize to \
         [/cloud, /zed] (main of the standalone repo + main of the linked worktree)"
    );

    let folder_paths = PathList::new(&[
        PathBuf::from("/cloud"),
        PathBuf::from("/worktrees/zed/wt_a/zed"),
    ]);
    let workspace_root_paths = workspace.read_with(cx, |ws, cx| PathList::new(&ws.root_paths(cx)));
    assert_eq!(
        workspace_root_paths, folder_paths,
        "expected the workspace's root paths to equal [/cloud, /worktrees/zed/wt_a/zed]"
    );

    let session_id = acp::SessionId::new(Arc::from("multi-root-stale-paths"));
    let thread_id = ThreadId::new();

    // Persist the thread in the "bad" shape that the bug manifests as:
    // main == folder for every root. Any stale row where
    // `main_worktree_paths` no longer equals the group key produces
    // the same user-visible symptom; this is the concrete shape
    // produced by `WorktreePaths::from_folder_paths` on the workspace
    // roots.
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some(session_id.clone()),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Stale Multi-Root Thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&folder_paths),
                    archived: false,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let entries = visible_entries_as_strings(&sidebar, cx);
    let visible = sidebar.read_with(cx, |sidebar, _cx| has_thread_entry(sidebar, &session_id));

    // If this assert fails, we've reproduced the bug: the sidebar's
    // rebuild queries can't locate the thread under the current
    // project group, even though the metadata is intact and the
    // thread's folder paths exactly equal the open workspace's roots.
    assert!(
        visible,
        "thread disappeared from the sidebar when its main_worktree_paths \
         ({folder_paths:?}) diverged from the project group key ({expected_main_paths:?}); \
         sidebar entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_activate_archived_thread_with_saved_paths_activates_matching_workspace(
    cx: &mut TestAppContext,
) {
    // Thread has saved metadata in ThreadMetadataStore. A matching workspace
    // is already open. Expected: activates the matching workspace.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    let workspace_a =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());

    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(Arc::from("archived-1"))),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Archived Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project-b",
        )])),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx);

    // Ensure workspace A is active.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_a
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b,
        "should have switched to the workspace matching the saved paths"
    );
}

#[gpui::test]
async fn test_archive_restore_notices_use_activated_workspace(app: &mut TestAppContext) {
    init_test(app);
    let fs = FakeFs::new(app.executor());
    fs.insert_tree("/first", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/restored", serde_json::json!({ "src": {} }))
        .await;
    app.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let first_project = project::Project::test(fs.clone(), ["/first".as_ref()], app).await;
    let restored_project = project::Project::test(fs, ["/restored".as_ref()], app).await;
    let (multi_workspace, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(first_project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let (first, restored) = multi_workspace.update_in(cx, |mw, window, cx| {
        let first = mw.workspace().clone();
        mw.retain_active_workspace(cx);
        let restored = mw.test_add_workspace(restored_project.clone(), window, cx);
        mw.retain_active_workspace(cx);
        assert!(mw.is_workspace_retained(&first));
        assert!(mw.is_workspace_retained(&restored));
        assert_eq!(mw.workspaces().collect::<Vec<_>>(), vec![&first, &restored]);
        assert_eq!(mw.workspace(), &restored);
        (first, restored)
    });

    let session_id = acp::SessionId::new(Arc::from("archived-with-notices"));
    save_test_thread_metadata(&session_id, &restored_project, cx).await;
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let (metadata, guard) = store.update(cx, |store, cx| {
        let thread_id = store.entry_by_session(&session_id).unwrap().thread_id;
        store.archive(thread_id, None, cx);
        (
            store.entry(thread_id).unwrap().clone(),
            store.begin_archive_restore(thread_id).unwrap(),
        )
    });
    let thread_id = metadata.thread_id;
    let paths = metadata.folder_paths().clone();
    let key = restored.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
    multi_workspace.update_in(cx, |mw, window, cx| mw.activate(first.clone(), None, window, cx));
    let options = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "unrelated".into(),
        ..Default::default()
    });
    let unrelated_modal = show_workspace_connection_modal(&first, &options, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_workspace_and_activate_thread(
            metadata,
            paths,
            &key,
            Some(guard),
            vec![
                "First restored branch".into(),
                "Second restored branch".into(),
            ],
            window,
            cx,
        );
    });
    cx.run_until_parked();

    assert!(!store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        restored
    );
    assert_eq!(
        workspace_connection_modal(&first, cx),
        Some(unrelated_modal)
    );
    let shows_notice = |workspace: &Entity<Workspace>, index| {
        let key = format!("{}-{index}", thread_id.to_key_string());
        workspace.read_with(cx, |workspace, _| {
            workspace.notification_ids().iter().any(|id| {
                matches!(id, NotificationId::Composite(_, gpui::ElementId::Name(name))
                    if name.as_ref() == key.as_str())
            })
        })
    };
    for index in 0..2 {
        assert!(shows_notice(&restored, index));
        assert!(!shows_notice(&first, index));
    }
}

#[gpui::test]
async fn test_archive_restore_pooled_open_preserves_unrelated_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert_thread_open_preserves_unrelated_modal(false, true, cx, server_cx).await;
}

#[gpui::test]
async fn test_archive_restore_reused_workspace_preserves_unrelated_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert_thread_open_preserves_unrelated_modal(true, true, cx, server_cx).await;
}

#[gpui::test]
async fn test_open_thread_in_reused_workspace_preserves_unrelated_modal(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    assert_thread_open_preserves_unrelated_modal(true, false, cx, server_cx).await;
}

async fn assert_thread_open_preserves_unrelated_modal(
    reuse_workspace: bool,
    archived: bool,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let project = init_test_project("/source", cx).await;
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let (source, app_state) = multi_workspace.read_with(cx, |mw, cx| {
        let source = mw.workspace().clone();
        let app_state = source.read(cx).app_state().clone();
        (source, app_state)
    });
    let remote_root = PathBuf::from("/remote-project");
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(&remote_root, serde_json::json!({"src": {}}))
        .await;
    let (existing, _headless, options, pooled) = if reuse_workspace {
        let (project, headless, options) =
            start_remote_project(&server_fs, &remote_root, &app_state, None, cx, server_cx).await;
        let target = multi_workspace.update_in(cx, |mw, window, cx| {
            let target = mw.test_add_workspace(project, window, cx);
            mw.activate(source.clone(), None, window, cx);
            target
        });
        (Some(target), headless, options, None)
    } else {
        let (headless, options) = start_remote_server(&server_fs, None, None, cx, server_cx);
        // The mock server has one channel. Prime the pool without opening a RemoteClient.
        let pooled =
            remote::connect(options.clone(), Arc::new(remote::MockDelegate), &mut cx.to_async())
                .await
                .unwrap();
        (None, headless, options, Some(pooled))
    };
    let unrelated_modal = show_workspace_connection_modal(&source, &options, cx);
    let paths = PathList::new(&[remote_root]);
    let metadata = ThreadMetadata {
        archived,
        ..archived_remote_thread_metadata("archive-no-connection-modal", &paths, &options)
    };
    let thread_id = metadata.thread_id;
    let key = ProjectGroupKey::new(Some(options.clone()), paths.clone());
    seed_thread_metadata(metadata.clone(), cx);
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    sidebar.update_in(cx, |sidebar, window, cx| {
        let mw = multi_workspace.read(cx);
        assert_eq!(mw.workspace(), &source);
        assert_eq!(mw.workspace_for_paths(&paths, Some(&options), cx), existing);
        if let Some(pooled) = &pooled {
            assert!(Arc::ptr_eq(
                &remote::active_connection(&options, cx).unwrap(),
                pooled
            ));
        }
        let guard = archived.then(|| {
            store.update(cx, |store, _| store.begin_archive_restore(thread_id).unwrap())
        });
        sidebar.open_workspace_and_activate_thread(
            metadata,
            paths.clone(),
            &key,
            guard,
            Vec::new(),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        let target = mw
            .workspace_for_paths(&paths, Some(&options), cx)
            .expect("restore should open or reuse the requested remote workspace");
        assert_eq!(mw.workspace(), &target);
        if let Some(existing) = existing {
            assert_eq!(target, existing);
        }
        if !archived {
            assert!(sidebar.read(cx).is_thread_active_in_workspace(&thread_id, &target, cx));
        }
    });
    assert_eq!(workspace_connection_modal(&source, cx), Some(unrelated_modal));
    assert!(!store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived));
    assert!(sidebar.read_with(cx, |sidebar, _| {
        !sidebar.restoring_tasks.contains_key(&thread_id)
    }));
}

#[gpui::test]
async fn test_activate_archived_thread_cwd_fallback_with_matching_workspace(
    cx: &mut TestAppContext,
) {
    // Store only the cwd as a path hint in the thread metadata. Expected:
    // activates the already-open workspace matching that path.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    let workspace_a =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());

    // Start with workspace A active.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_a
    );

    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(Arc::from("unknown-session"))),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("CWD Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project-b",
        )])),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx);

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b,
        "should have activated the workspace matching the cwd"
    );
}

#[gpui::test]
async fn test_activate_archived_thread_no_paths_no_cwd_uses_active_workspace(
    cx: &mut TestAppContext,
) {
    // Thread has no saved metadata and no cwd. Expected: falls back to
    // the currently active workspace.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });

    // Activate workspace B (index 1) to make it the active one.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().nth(1).unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b
    );

    // No saved thread, no cwd – should fall back to the active workspace.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(
            ThreadMetadata {
                thread_id: ThreadId::new(),
                session_id: Some(acp::SessionId::new(Arc::from("no-context-session"))),
                agent_id: agent::ZED_AGENT_ID.clone(),
                title: Some("Contextless Thread".into()),
                title_override: None,
                updated_at: Utc::now(),
                created_at: None,
                interacted_at: None,
                worktree_paths: WorktreePaths::default(),
                archived: false,
                remote_connection: None,
            },
            window,
            cx,
        );
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b,
        "should have stayed on the active workspace when no path info is available"
    );
}

#[gpui::test]
async fn test_restore_rootless_local_thread_uses_held_workspace_when_remote_is_active(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let local_project = project::Project::test(fs, [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
    let multi_workspace = window.root(cx).unwrap();
    let (local_workspace, app_state) = multi_workspace.read_with(cx, |mw, cx| {
        let workspace = mw.workspace();
        (workspace.clone(), workspace.read(cx).app_state().clone())
    });
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree("/remote-project", serde_json::json!({"src": {}}))
        .await;
    let (remote_project, _headless, _) = start_remote_project(
        &server_fs,
        Path::new("/remote-project"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let remote_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(remote_project, window, cx)
    });
    multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(mw.workspace(), &remote_workspace);
        assert!(
            mw.workspaces()
                .any(|workspace| workspace == &local_workspace)
        );
    });
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(Arc::from("rootless-local"))),
        agent_id: ZED_AGENT_ID.clone(),
        title: Some("Rootless local thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::default(),
        archived: true,
        remote_connection: None,
    };
    let thread_id = metadata.thread_id;
    seed_thread_metadata(metadata.clone(), cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert!(local_workspace.read(cx).panel::<AgentPanel>(cx).is_none());
        sidebar.open_thread_from_archive(metadata, window, cx);
        assert_eq!(multi_workspace.read(cx).workspace(), &local_workspace);
        let store = ThreadMetadataStore::global(cx);
        assert!(store.update(cx, |store, _| {
            store.begin_archive_restore(thread_id).is_none()
        }));
    });
    cx.run_until_parked();
    assert!(local_workspace.read_with(cx, |workspace, cx| {
        workspace.panel::<AgentPanel>(cx).is_some()
    }));
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        assert!(!store.read(cx).entry(thread_id).unwrap().archived);
        assert!(store.update(cx, |store, _| {
            store.begin_archive_restore(thread_id).is_some()
        }));
    });
}

#[gpui::test]
async fn test_activate_archived_thread_saved_paths_opens_new_workspace(cx: &mut TestAppContext) {
    // Thread has saved metadata pointing to a path with no open workspace.
    // Expected: opens a new workspace for that path.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a thread with path_list pointing to project-b – which has no
    // open workspace.
    let path_list_b = PathList::new(&[std::path::PathBuf::from("/project-b")]);
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new(Arc::from("archived-new-ws"))),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("New WS Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&path_list_b),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx);

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "should start with one workspace"
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "should have opened a second workspace for the archived thread's saved paths"
    );
}

#[gpui::test]
async fn test_find_workspace_across_windows_ignores_detached_and_staged_workspaces(
    cx: &mut TestAppContext,
) {
    let project = init_test_project("/workspace", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let (held, detached, staged) = multi_workspace.update_in(cx, |mw, window, cx| {
        let held = mw.workspace().clone();
        let app_state = held.read(cx).app_state().clone();
        let detached =
            cx.new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
        mw.add(detached.clone(), window, cx);
        let staged = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        (held, detached, staged)
    });
    assert!(
        multi_workspace
            .update_in(cx, |mw, window, cx| {
                mw.remove([detached.clone()], RemovalIntent::CloseProject, window, cx)
            })
            .await
            .unwrap()
    );
    sidebar.update_in(cx, |sidebar, window, cx| {
        assert!(detached.read(cx).multi_workspace().is_some());
        assert!(staged.read(cx).multi_workspace() == Some(&multi_workspace.downgrade()));
        let registered = Sidebar::registered_workspaces(&sidebar.workspace_stores(cx), cx);
        for workspace in [&detached, &staged] {
            assert!(
                !multi_workspace
                    .read(cx)
                    .workspaces()
                    .any(|candidate| candidate == workspace)
            );
            assert!(
                registered
                    .iter()
                    .any(|(_, candidate)| candidate == workspace)
            );
            assert!(
                sidebar
                    .find_workspace_across_windows(cx, |candidate, _| candidate == workspace)
                    .is_none()
            );
        }
        let (target, workspace) = sidebar
            .find_workspace_across_windows(cx, |candidate, _| candidate == &held)
            .unwrap();
        assert_eq!(target.window_id(), window.window_handle().window_id());
        assert_eq!(workspace, held);
    });
}

#[gpui::test]
async fn test_activate_archived_thread_reuses_workspace_in_another_window(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;

    let multi_workspace_a =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let multi_workspace_a_entity = multi_workspace_a.root(cx).unwrap();
    let app_state = multi_workspace_a_entity
        .read_with(cx, |mw, cx| mw.workspace().read(cx).app_state().clone());
    let project_b = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        )
    });
    let (worktree, _) = project_b
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .unwrap();
    worktree
        .read_with(cx, |tree, _| tree.as_local().unwrap().scan_complete())
        .await;
    let multi_workspace_b = cx.add_window(|window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project_b, app_state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });

    let multi_workspace_b_entity = multi_workspace_b.root(cx).unwrap();

    let cx_b = &mut gpui::VisualTestContext::from_window(multi_workspace_b.into(), cx);
    let _sidebar_b = setup_sidebar(&multi_workspace_b_entity, cx_b);

    let cx_a = &mut gpui::VisualTestContext::from_window(multi_workspace_a.into(), cx);
    let sidebar = setup_sidebar(&multi_workspace_a_entity, cx_a);

    let session_id = acp::SessionId::new(Arc::from("archived-cross-window"));
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(session_id.clone()),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Cross Window Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project-b",
        )])),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx_a);

    sidebar.update_in(cx_a, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx_a.run_until_parked();

    assert_eq!(
        multi_workspace_a
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "should not add the other window's workspace into the current window"
    );
    assert_eq!(
        multi_workspace_b
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "should reuse the existing workspace in the other window"
    );
    assert!(
        cx_a.read(|cx| cx.active_window().unwrap()) == *multi_workspace_b,
        "should activate the window that already owns the matching workspace"
    );
    sidebar.read_with(cx_a, |sidebar, _| {
            assert!(
                !is_active_session(&sidebar, &session_id),
                "source window's sidebar should not eagerly claim focus for a thread opened in another window"
            );
        });
}

#[gpui::test]
async fn test_activate_archived_thread_reuses_workspace_in_another_window_with_target_sidebar(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;

    let multi_workspace_a =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let multi_workspace_a_entity = multi_workspace_a.root(cx).unwrap();
    let app_state = multi_workspace_a_entity
        .read_with(cx, |mw, cx| mw.workspace().read(cx).app_state().clone());
    let project_b = cx.update(|cx| {
        project::Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        )
    });
    let (worktree, _) = project_b
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .unwrap();
    worktree
        .read_with(cx, |tree, _| tree.as_local().unwrap().scan_complete())
        .await;
    let multi_workspace_b = cx.add_window(|window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project_b, app_state, window, cx));
        MultiWorkspace::new(workspace, window, cx)
    });

    let multi_workspace_b_entity = multi_workspace_b.root(cx).unwrap();

    let cx_a = &mut gpui::VisualTestContext::from_window(multi_workspace_a.into(), cx);
    let sidebar_a = setup_sidebar(&multi_workspace_a_entity, cx_a);

    let cx_b = &mut gpui::VisualTestContext::from_window(multi_workspace_b.into(), cx);
    let sidebar_b = setup_sidebar(&multi_workspace_b_entity, cx_b);
    let workspace_b = multi_workspace_b_entity.read_with(cx_b, |mw, _| mw.workspace().clone());
    let _panel_b = add_agent_panel(&workspace_b, cx_b);

    let session_id = acp::SessionId::new(Arc::from("archived-cross-window-with-sidebar"));
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(session_id.clone()),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Cross Window Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project-b",
        )])),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx_a);

    sidebar_a.update_in(cx_a, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx_a.run_until_parked();

    assert_eq!(
        multi_workspace_a
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "should not add the other window's workspace into the current window"
    );
    assert_eq!(
        multi_workspace_b
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "should reuse the existing workspace in the other window"
    );
    assert!(
        cx_a.read(|cx| cx.active_window().unwrap()) == *multi_workspace_b,
        "should activate the window that already owns the matching workspace"
    );
    sidebar_a.read_with(cx_a, |sidebar, _| {
            assert!(
                !is_active_session(&sidebar, &session_id),
                "source window's sidebar should not eagerly claim focus for a thread opened in another window"
            );
        });
    sidebar_b.read_with(cx_b, |sidebar, _| {
        assert_active_thread(
            sidebar,
            &session_id,
            "target window's sidebar should eagerly focus the activated archived thread",
        );
    });
}

#[gpui::test]
async fn test_activate_archived_thread_prefers_current_window_for_matching_paths(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_b = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;

    let multi_workspace_b =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_b, window, cx));
    let multi_workspace_a =
        cx.add_window(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let multi_workspace_a_entity = multi_workspace_a.root(cx).unwrap();
    let multi_workspace_b_entity = multi_workspace_b.root(cx).unwrap();

    let cx_b = &mut gpui::VisualTestContext::from_window(multi_workspace_b.into(), cx);
    let _sidebar_b = setup_sidebar(&multi_workspace_b_entity, cx_b);

    let cx_a = &mut gpui::VisualTestContext::from_window(multi_workspace_a.into(), cx);
    let sidebar_a = setup_sidebar(&multi_workspace_a_entity, cx_a);

    let session_id = acp::SessionId::new(Arc::from("archived-current-window"));
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(session_id.clone()),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Current Window Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project-a",
        )])),
        archived: false,
        remote_connection: None,
    };
    seed_thread_metadata(metadata.clone(), cx_a);

    sidebar_a.update_in(cx_a, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx_a.run_until_parked();

    assert!(
        cx_a.read(|cx| cx.active_window().unwrap()) == *multi_workspace_a,
        "should keep activation in the current window when it already has a matching workspace"
    );
    sidebar_a.read_with(cx_a, |sidebar, _| {
        assert_active_thread(
            sidebar,
            &session_id,
            "current window's sidebar should eagerly focus the activated archived thread",
        );
    });
    assert_eq!(
        multi_workspace_a
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "current window should continue reusing its existing workspace"
    );
    assert_eq!(
        multi_workspace_b
            .read_with(cx_a, |mw, _| mw.workspaces().count())
            .unwrap(),
        1,
        "other windows should not be activated just because they also match the saved paths"
    );
}

#[gpui::test]
async fn test_archive_thread_uses_next_threads_own_workspace(cx: &mut TestAppContext) {
    // Regression test: archive_thread previously always loaded the next thread
    // through group_workspace (the main workspace's ProjectHeader), even when
    // the next thread belonged to an absorbed linked-worktree workspace. That
    // caused the worktree thread to be loaded in the main panel, which bound it
    // to the main project and corrupted its stored folder_paths.
    //
    // The fix: use next.workspace (ThreadEntryWorkspace::Open) when available,
    // falling back to group_workspace only for Closed workspaces.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Activate main workspace so the sidebar tracks the main panel.
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = mw.workspaces().next().unwrap().clone();
        mw.activate(workspace, None, window, cx);
    });

    let main_workspace =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let main_panel = add_agent_panel(&main_workspace, cx);
    let _worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Open Thread 2 in the main panel and keep it running.
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&main_panel, connection.clone(), cx);
    send_message(&main_panel, cx);

    let thread2_session_id = active_session_id(&main_panel, cx);

    cx.update(|_, cx| {
        connection.send_update(
            thread2_session_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                "working...".into(),
            )),
            cx,
        );
    });

    // Save thread 2's metadata with a newer timestamp so it sorts above thread 1.
    save_thread_metadata(
        thread2_session_id.clone(),
        Some("Thread 2".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    // Save thread 1's metadata with the worktree path and an older timestamp so
    // it sorts below thread 2. archive_thread will find it as the "next" candidate.
    let thread1_session_id = acp::SessionId::new(Arc::from("thread1-worktree-session"));
    save_thread_metadata(
        thread1_session_id,
        Some("Thread 1".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    cx.run_until_parked();

    // Verify the sidebar absorbed thread 1 under [project] with the worktree chip.
    let entries_before = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries_before.iter().any(|s| s.contains("{wt-feature-a}")),
        "Thread 1 should appear with the linked-worktree chip before archiving: {:?}",
        entries_before
    );

    // The sidebar should track T2 as the focused thread (derived from the
    // main panel's active view).
    sidebar.read_with(cx, |s, _| {
        assert_active_thread(
            s,
            &thread2_session_id,
            "focused thread should be Thread 2 before archiving",
        );
    });

    // Archive thread 2.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&thread2_session_id, window, cx);
    });

    cx.run_until_parked();

    // The main panel's active thread must still be thread 2.
    let main_active = main_panel.read_with(cx, |panel, cx| {
        panel
            .active_agent_thread(cx)
            .map(|t| t.read(cx).session_id().clone())
    });
    assert_eq!(
        main_active,
        Some(thread2_session_id.clone()),
        "main panel should not have been taken over by loading the linked-worktree thread T1; \
             before the fix, archive_thread used group_workspace instead of next.workspace, \
             causing T1 to be loaded in the wrong panel"
    );

    // Thread 1 should still appear in the sidebar with its worktree chip
    // (Thread 2 was archived so it is gone from the list).
    let entries_after = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries_after.iter().any(|s| s.contains("{wt-feature-a}")),
        "T1 should still carry its linked-worktree chip after archiving T2: {:?}",
        entries_after
    );
}

#[gpui::test]
async fn test_archive_last_worktree_thread_removes_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": { "main.rs": "retained worktree edits" },
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "abc".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-a/project".as_ref()],
        cx,
    )
    .await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let main_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Save a thread for the main project.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    // Save a thread for the linked worktree.
    let wt_thread_id = acp::SessionId::new(Arc::from("worktree-thread"));
    save_thread_metadata(
        wt_thread_id.clone(),
        Some("Worktree Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );
    cx.run_until_parked();

    let remote_host =
        remote::RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 99 });
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(workspace::ProjectGroup {
            key: ProjectGroupKey::new(
                Some(remote_host.clone()),
                PathList::new(&[PathBuf::from("/remote/project")]),
            ),
            workspaces: Vec::new(),
            expanded: true,
        });
    });
    cx.update(|_window, cx| {
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(acp::SessionId::new(Arc::from("remote-thread"))),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Remote Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/remote/project",
            )])),
            archived: false,
            remote_connection: Some(remote_host),
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Should have 2 workspaces.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "should start with 2 workspaces (main + linked worktree)"
    );

    // Archive the worktree thread (the only thread for /wt-feature-a).
    sidebar.update_in(cx, |sidebar: &mut Sidebar, window, cx| {
        sidebar.archive_thread(&wt_thread_id, window, cx);
    });

    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, _| {
        assert!(
            mw.workspaces()
                .any(|workspace| workspace == &worktree_workspace)
        );
        assert!(
            mw.workspaces()
                .any(|workspace| workspace == &main_workspace)
        );
    });
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "retained worktree edits",
    )
    .await;

    // The main thread should still be visible.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Main Thread")),
        "main thread should still be visible: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.contains("Worktree Thread")),
        "archived worktree thread should not be visible: {entries:?}"
    );

    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let archived = store.read_with(cx, |store, _| {
        store.entry_by_session(&wt_thread_id).unwrap().clone()
    });
    assert!(archived.archived);
    assert_eq!(
        archived.folder_paths().paths(),
        &[PathBuf::from("/worktrees/project/feature-a/project")]
    );
    assert!(
        store
            .read_with(cx, |store, cx| {
                store.get_archived_worktrees_for_thread(archived.thread_id, cx)
            })
            .await
            .unwrap()
            .is_empty(),
        "logical archival must not create an archive row"
    );
}

#[gpui::test]
async fn test_restore_worktree_when_branch_has_moved(cx: &mut TestAppContext) {
    // restore_worktree_via_git should succeed when the branch has moved
    // to a different SHA since archival. The worktree stays in detached
    // HEAD and the moved branch is left untouched.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/wt-feature-a",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "original-sha".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.set_head_for_repo(Path::new("/wt-feature-a/.git"), &[], "original-sha");
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (_multi_workspace, _cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let wt_repo = worktree_project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let checkpoint = cx
        .update(|cx| wt_repo.update(cx, |repo, _| repo.create_local_archive_checkpoint()))
        .await
        .unwrap()
        .unwrap();

    // Move the branch to a different SHA.
    remove_test_checkout_for_restore(&main_project, "/wt-feature-a", cx).await;
    fs.with_git_state(Path::new("/project/.git"), false, |state| {
        state
            .refs
            .insert("refs/heads/feature-a".into(), "moved-sha".into());
    })
    .unwrap();

    let result = cx
        .spawn(|mut cx| async move {
            agent_ui::thread_worktree_archive::restore_worktree_via_git(
                &agent_ui::thread_metadata_store::ArchivedGitWorktree {
                    id: 1,
                    worktree_path: PathBuf::from("/wt-feature-a"),
                    restored_path: None,
                    restored_created_at: None,
                    main_repo_path: PathBuf::from("/project"),
                    branch_name: Some("feature-a".to_string()),
                    staged_commit_hash: checkpoint.staged_sha,
                    unstaged_commit_hash: checkpoint.unstaged_sha,
                    original_commit_hash: checkpoint.head_sha,
                },
                None,
                &mut cx,
            )
            .await
        })
        .await;

    assert!(
        result.is_ok(),
        "restore should succeed even when branch has moved: {:?}",
        result.err()
    );

    // The moved branch ref should be completely untouched.
    let branch_sha = fs
        .with_git_state(Path::new("/project/.git"), false, |state| {
            state.refs.get("refs/heads/feature-a").cloned()
        })
        .unwrap();
    assert_eq!(
        branch_sha.as_deref(),
        Some("moved-sha"),
        "the moved branch ref should not be modified by the restore"
    );
    let main_repo = fs.open_repo(Path::new("/project/.git"), None).unwrap();
    let restored = main_repo
        .worktrees()
        .await
        .unwrap()
        .into_iter()
        .find(|worktree| worktree.path == Path::new("/wt-feature-a"))
        .expect("restored worktree");
    assert!(restored.ref_name.is_none());
    assert_eq!(restored.sha.as_ref(), "original-sha");
}

#[gpui::test]
async fn test_restore_worktree_when_branch_has_not_moved(cx: &mut TestAppContext) {
    // restore_worktree_via_git should succeed when the branch still
    // points at the same SHA as at archive time.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-b": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-b",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/wt-feature-b",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-b",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-b"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "original-sha".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.set_head_for_repo(Path::new("/wt-feature-b/.git"), &[], "original-sha");
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-b".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (_multi_workspace, _cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let wt_repo = worktree_project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let checkpoint = cx
        .update(|cx| wt_repo.update(cx, |repo, _| repo.create_local_archive_checkpoint()))
        .await
        .unwrap()
        .unwrap();

    // refs/heads/feature-b already points at "original-sha" (set by
    // add_linked_worktree_for_repo), matching original_commit_hash.
    remove_test_checkout_for_restore(&main_project, "/wt-feature-b", cx).await;

    let result = cx
        .spawn(|mut cx| async move {
            agent_ui::thread_worktree_archive::restore_worktree_via_git(
                &agent_ui::thread_metadata_store::ArchivedGitWorktree {
                    id: 1,
                    worktree_path: PathBuf::from("/wt-feature-b"),
                    restored_path: None,
                    restored_created_at: None,
                    main_repo_path: PathBuf::from("/project"),
                    branch_name: Some("feature-b".to_string()),
                    staged_commit_hash: checkpoint.staged_sha,
                    unstaged_commit_hash: checkpoint.unstaged_sha,
                    original_commit_hash: checkpoint.head_sha,
                },
                None,
                &mut cx,
            )
            .await
        })
        .await;

    assert!(
        result.is_ok(),
        "restore should succeed when branch has not moved: {:?}",
        result.err()
    );
    let main_repo = fs.open_repo(Path::new("/project/.git"), None).unwrap();
    let restored = main_repo
        .worktrees()
        .await
        .unwrap()
        .into_iter()
        .find(|worktree| worktree.path == Path::new("/wt-feature-b"))
        .expect("restored worktree");
    assert_eq!(restored.ref_name.as_deref(), Some("refs/heads/feature-b"));
    assert_eq!(restored.sha.as_ref(), "original-sha");
}

#[gpui::test]
async fn test_restore_worktree_when_branch_does_not_exist(cx: &mut TestAppContext) {
    // restore_worktree_via_git should succeed when the branch no longer
    // exists (e.g. it was deleted while the thread was archived). The
    // code should attempt to recreate the branch.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-d": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-d",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/wt-feature-d",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-d",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-d"),
            ref_name: Some("refs/heads/feature-d".into()),
            sha: "original-sha".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    fs.set_head_for_repo(Path::new("/wt-feature-d/.git"), &[], "original-sha");
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-d".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (_multi_workspace, _cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let wt_repo = worktree_project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    let checkpoint = cx
        .update(|cx| wt_repo.update(cx, |repo, _| repo.create_local_archive_checkpoint()))
        .await
        .unwrap()
        .unwrap();

    // Remove the branch ref so change_branch will fail.
    remove_test_checkout_for_restore(&main_project, "/wt-feature-d", cx).await;
    fs.with_git_state(Path::new("/project/.git"), false, |state| {
        state.refs.remove("refs/heads/feature-d");
    })
    .unwrap();

    let result = cx
        .spawn(|mut cx| async move {
            agent_ui::thread_worktree_archive::restore_worktree_via_git(
                &agent_ui::thread_metadata_store::ArchivedGitWorktree {
                    id: 1,
                    worktree_path: PathBuf::from("/wt-feature-d"),
                    restored_path: None,
                    restored_created_at: None,
                    main_repo_path: PathBuf::from("/project"),
                    branch_name: Some("feature-d".to_string()),
                    staged_commit_hash: checkpoint.staged_sha,
                    unstaged_commit_hash: checkpoint.unstaged_sha,
                    original_commit_hash: checkpoint.head_sha,
                },
                None,
                &mut cx,
            )
            .await
        })
        .await;

    assert!(
        result.is_ok(),
        "restore should succeed when branch does not exist: {:?}",
        result.err()
    );
}

async fn remove_test_checkout_for_restore(
    project: &Entity<project::Project>,
    path: &str,
    cx: &mut TestAppContext,
) {
    let repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().unwrap().clone()
    });
    repo.update(cx, |repo, _| {
        repo.remove_worktree(PathBuf::from(path), true)
    })
    .await
    .unwrap()
    .unwrap();
}

#[gpui::test]
async fn test_restore_worktree_thread_uses_main_repo_project_group_key(cx: &mut TestAppContext) {
    // Activating an archived linked worktree thread whose directory has
    // been deleted should reuse the existing main repo workspace, not
    // create a new one. The provisional ProjectGroupKey must be derived
    // from main_worktree_paths so that find_or_create_local_workspace
    // matches the main repo workspace when the worktree path is absent.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-c": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-c",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/wt-feature-c",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-c",
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-c"),
            ref_name: Some("refs/heads/feature-c".into()),
            sha: "original-sha".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-c".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Save thread metadata for the linked worktree.
    let wt_session_id = acp::SessionId::new(Arc::from("wt-thread-c"));
    save_thread_metadata(
        wt_session_id.clone(),
        Some("Worktree Thread C".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );
    cx.run_until_parked();

    let thread_id = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&wt_session_id)
            .unwrap()
            .thread_id
    });

    // Archive the thread without creating ArchivedGitWorktree records.
    let store = cx.update(|_window, cx| ThreadMetadataStore::global(cx));
    cx.update(|_window, cx| {
        store.update(cx, |store, cx| store.archive(thread_id, None, cx));
    });
    cx.run_until_parked();

    // Remove the worktree workspace and delete the worktree from disk.
    let remove_task = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.remove(
            vec![worktree_workspace],
            RemovalIntent::KeepProject,
            window,
            cx,
        )
    });
    remove_task.await.ok();
    cx.run_until_parked();
    cx.run_until_parked();
    fs.remove_dir(
        Path::new("/wt-feature-c"),
        fs::RemoveOptions {
            recursive: true,
            ignore_if_not_exists: true,
        },
    )
    .await
    .unwrap();

    let workspace_count_before = multi_workspace.read_with(cx, |mw, _| mw.workspaces().count());
    assert_eq!(
        workspace_count_before, 1,
        "should have only the main workspace"
    );

    // Activate the archived thread. The worktree path is missing from
    // disk, so find_or_create_local_workspace falls back to the
    // provisional ProjectGroupKey to find a matching workspace.
    let metadata = cx.update(|_window, cx| store.read(cx).entry(thread_id).unwrap().clone());
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    // The provisional key should use [/project] (the main repo),
    // which matches the existing main workspace. If it incorrectly
    // used [/wt-feature-c] (the linked worktree path), no workspace
    // would match and a spurious new one would be created.
    let workspace_count_after = multi_workspace.read_with(cx, |mw, _| mw.workspaces().count());
    assert_eq!(
        workspace_count_after, 1,
        "restoring a linked worktree thread should reuse the main repo workspace, \
         not create a new one (workspace count went from {workspace_count_before} to \
         {workspace_count_after})"
    );
}

#[gpui::test]
async fn test_archive_last_worktree_thread_not_blocked_by_remote_thread_at_same_path(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/wt-feature-a",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "abc".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let _worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Save a thread for the main project.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    // Save a local thread for the linked worktree.
    let wt_thread_id = acp::SessionId::new(Arc::from("worktree-thread"));
    save_thread_metadata(
        wt_thread_id.clone(),
        Some("Local Worktree Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    // Save a remote thread at the same /wt-feature-a path but on a
    // different host. This should NOT count as a remaining thread for
    // the local linked worktree workspace.
    let remote_host =
        remote::RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 99 });
    cx.update(|_window, cx| {
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(acp::SessionId::new(Arc::from("remote-wt-thread"))),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Remote Worktree Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/wt-feature-a",
            )])),
            archived: false,
            remote_connection: Some(remote_host),
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata, cx);
        });
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "should start with 2 workspaces (main + linked worktree)"
    );

    // The remote thread should NOT appear in the sidebar (it belongs
    // to a different host and no matching remote project group exists).
    let entries_before = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries_before
            .iter()
            .any(|e| e.contains("Remote Worktree Thread")),
        "remote thread should not appear in local sidebar: {entries_before:?}"
    );

    // Archive the local worktree thread.
    sidebar.update_in(cx, |sidebar: &mut Sidebar, window, cx| {
        sidebar.archive_thread(&wt_thread_id, window, cx);
    });

    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "archiving the local thread should retain its workspace"
    );
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert!(store.entry_by_session(&wt_thread_id).unwrap().archived);
        assert!(
            store.entries().any(|entry| {
                entry.display_title() == "Remote Worktree Thread" && !entry.archived
            })
        );
    });

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Main Thread")),
        "main thread should still be visible: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.contains("Local Worktree Thread")),
        "archived local worktree thread should not be visible: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.contains("Remote Worktree Thread")),
        "remote thread should still not appear in local sidebar: {entries:?}"
    );
}

#[gpui::test]
async fn test_linked_worktree_threads_not_duplicated_across_groups(cx: &mut TestAppContext) {
    // When a multi-root workspace (e.g. [/other, /project]) shares a
    // repo with a single-root workspace (e.g. [/project]), linked
    // worktree threads from the shared repo should only appear under
    // the dedicated group [project], not under [other, project].
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });
    let fs = FakeFs::new(cx.executor());

    // Two independent repos, each with their own git history.
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/other",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    // Register the linked worktree in the main repo.
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Workspace 1: just /project.
    let project_only = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    project_only
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    // Workspace 2: /other and /project together (multi-root).
    let multi_root =
        project::Project::test(fs.clone(), ["/other".as_ref(), "/project".as_ref()], cx).await;
    multi_root
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    // Save a thread under the linked worktree path BEFORE setting up
    // the sidebar and panels, so that reconciliation sees the [project]
    // group as non-empty and doesn't create a spurious draft there.
    let wt_session_id = acp::SessionId::new(Arc::from("wt-thread"));
    save_thread_metadata(
        wt_session_id,
        Some("Worktree Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_only.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let multi_root_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(multi_root.clone(), window, cx)
    });
    add_agent_panel(&multi_root_workspace, cx);
    cx.run_until_parked();

    // The thread should appear only under [project] (the dedicated
    // group for the /project repo), not under [other, project].
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            //
            "v [other, project]",
            "v [project]",
            "  Worktree Thread {wt-feature-a}",
        ]
    );
}

fn thread_id_for(session_id: &acp::SessionId, cx: &mut TestAppContext) -> ThreadId {
    cx.read(|cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(session_id)
            .map(|m| m.thread_id)
            .expect("thread metadata should exist")
    })
}

#[gpui::test]
async fn test_thread_switcher_ordering(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let switcher_ids =
        |sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext| -> Vec<ThreadId> {
            sidebar.read_with(cx, |sidebar, cx| {
                let switcher = sidebar
                    .thread_switcher
                    .as_ref()
                    .expect("switcher should be open");
                switcher
                    .read(cx)
                    .entries()
                    .iter()
                    .map(|entry| entry.thread_id().expect("expected thread switcher entry"))
                    .collect()
            })
        };

    let switcher_selected_id =
        |sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext| -> ThreadId {
            sidebar.read_with(cx, |sidebar, cx| {
                let switcher = sidebar
                    .thread_switcher
                    .as_ref()
                    .expect("switcher should be open");
                let s = switcher.read(cx);
                s.selected_entry()
                    .expect("should have selection")
                    .thread_id()
                    .expect("expected selected thread entry")
            })
        };

    // ── Setup: create three threads with distinct created_at times ──────
    // Thread C (oldest), Thread B, Thread A (newest) — by created_at.
    // We send messages in each so they also get last_message_sent_or_queued timestamps.
    let connection_c = StubAgentConnection::new();
    connection_c.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done C".into()),
    )]);
    open_thread_with_connection(&panel, connection_c, cx);
    send_message(&panel, cx);
    let session_id_c = active_session_id(&panel, cx);
    let thread_id_c = active_thread_id(&panel, cx);
    save_thread_metadata(
        session_id_c.clone(),
        Some("Thread C".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        Some(chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap()),
        None,
        &project,
        cx,
    );

    let connection_b = StubAgentConnection::new();
    connection_b.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done B".into()),
    )]);
    open_thread_with_connection(&panel, connection_b, cx);
    send_message(&panel, cx);
    let session_id_b = active_session_id(&panel, cx);
    let thread_id_b = active_thread_id(&panel, cx);
    save_thread_metadata(
        session_id_b.clone(),
        Some("Thread B".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        Some(chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap()),
        None,
        &project,
        cx,
    );

    let connection_a = StubAgentConnection::new();
    connection_a.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done A".into()),
    )]);
    open_thread_with_connection(&panel, connection_a, cx);
    send_message(&panel, cx);
    let session_id_a = active_session_id(&panel, cx);
    let thread_id_a = active_thread_id(&panel, cx);
    save_thread_metadata(
        session_id_a.clone(),
        Some("Thread A".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap(),
        Some(chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 3, 0, 0, 0).unwrap()),
        None,
        &project,
        cx,
    );

    // All three threads are now live. Thread A was opened last, so it's
    // the one being viewed. Opening each thread called record_thread_access,
    // so all three have last_accessed_at set.
    // Access order is: A (most recent), B, C (oldest).

    // ── 1. Open switcher: threads sorted by last_accessed_at ─────────────────
    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    // All three have last_accessed_at, so they sort by access time.
    // A was accessed most recently (it's the currently viewed thread),
    // then B, then C.
    assert_eq!(
        switcher_ids(&sidebar, cx),
        vec![thread_id_a, thread_id_b, thread_id_c,],
    );
    // First ctrl-tab selects the second entry (B).
    assert_eq!(switcher_selected_id(&sidebar, cx), thread_id_b);

    // Dismiss the switcher without confirming.
    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.dismiss_thread_switcher(cx);
    });
    cx.run_until_parked();

    // ── 2. Confirm on Thread C: it becomes most-recently-accessed ──────
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    // Cycle twice to land on Thread C (index 2).
    sidebar.read_with(cx, |sidebar, cx| {
        let switcher = sidebar.thread_switcher.as_ref().unwrap();
        assert_eq!(switcher.read(cx).selected_index(), 1);
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar
            .thread_switcher
            .as_ref()
            .unwrap()
            .update(cx, |s, cx| s.select_next(&menu::SelectNext, window, cx));
    });
    cx.run_until_parked();
    assert_eq!(switcher_selected_id(&sidebar, cx), thread_id_c);

    assert!(sidebar.update(cx, |sidebar, _cx| sidebar.thread_last_accessed.is_empty()));

    // Confirm on Thread C.
    sidebar.update_in(cx, |sidebar, window, cx| {
        let switcher = sidebar.thread_switcher.as_ref().unwrap();
        let focus = switcher.focus_handle(cx);
        focus.dispatch_action(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();

    // Switcher should be dismissed after confirm.
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            sidebar.thread_switcher.is_none(),
            "switcher should be dismissed"
        );
    });

    sidebar.update(cx, |sidebar, _cx| {
        let last_accessed = sidebar
            .thread_last_accessed
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(last_accessed.len(), 1);
        assert!(last_accessed.contains(&thread_id_c));
        assert!(
            is_active_session(&sidebar, &session_id_c),
            "active_entry should be Thread({session_id_c:?})"
        );
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        switcher_ids(&sidebar, cx),
        vec![thread_id_c, thread_id_a, thread_id_b],
    );

    // Confirm on Thread A.
    sidebar.update_in(cx, |sidebar, window, cx| {
        let switcher = sidebar.thread_switcher.as_ref().unwrap();
        let focus = switcher.focus_handle(cx);
        focus.dispatch_action(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();

    sidebar.update(cx, |sidebar, _cx| {
        let last_accessed = sidebar
            .thread_last_accessed
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(last_accessed.len(), 2);
        assert!(last_accessed.contains(&thread_id_c));
        assert!(last_accessed.contains(&thread_id_a));
        assert!(
            is_active_session(&sidebar, &session_id_a),
            "active_entry should be Thread({session_id_a:?})"
        );
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        switcher_ids(&sidebar, cx),
        vec![thread_id_a, thread_id_c, thread_id_b,],
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        let switcher = sidebar.thread_switcher.as_ref().unwrap();
        switcher.update(cx, |switcher, cx| {
            switcher.select_next(&menu::SelectNext, window, cx)
        });
    });
    cx.run_until_parked();

    // Confirm on Thread B.
    sidebar.update_in(cx, |sidebar, window, cx| {
        let switcher = sidebar.thread_switcher.as_ref().unwrap();
        let focus = switcher.focus_handle(cx);
        focus.dispatch_action(&menu::Confirm, window, cx);
    });
    cx.run_until_parked();

    sidebar.update(cx, |sidebar, _cx| {
        let last_accessed = sidebar
            .thread_last_accessed
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(last_accessed.len(), 3);
        assert!(last_accessed.contains(&thread_id_c));
        assert!(last_accessed.contains(&thread_id_a));
        assert!(last_accessed.contains(&thread_id_b));
        assert!(
            is_active_session(&sidebar, &session_id_b),
            "active_entry should be Thread({session_id_b:?})"
        );
    });

    // ── 3. Add a historical thread (no last_accessed_at, no message sent) ──
    // This thread was never opened in a panel — it only exists in metadata.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-historical")),
        Some("Historical Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 1, 0, 0, 0).unwrap(),
        Some(chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 6, 1, 0, 0, 0).unwrap()),
        None,
        &project,
        cx,
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    // Historical Thread has no last_accessed_at and no last_message_sent_or_queued,
    // so it falls to tier 3 (sorted by created_at). It should appear after all
    // accessed threads, even though its created_at (June 2024) is much later
    // than the others.
    //
    // But the live threads (A, B, C) each had send_message called which sets
    // last_message_sent_or_queued. So for the accessed threads (tier 1) the
    // sort key is last_accessed_at; for Historical Thread (tier 3) it's created_at.
    let session_id_hist = acp::SessionId::new(Arc::from("thread-historical"));
    let thread_id_hist = thread_id_for(&session_id_hist, cx);

    let ids = switcher_ids(&sidebar, cx);
    assert_eq!(
        ids,
        vec![thread_id_b, thread_id_a, thread_id_c, thread_id_hist],
    );

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.dismiss_thread_switcher(cx);
    });
    cx.run_until_parked();

    // ── 4. Add another historical thread with older created_at ─────────
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-old-historical")),
        Some("Old Historical Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2023, 6, 1, 0, 0, 0).unwrap(),
        Some(chrono::TimeZone::with_ymd_and_hms(&Utc, 2023, 6, 1, 0, 0, 0).unwrap()),
        None,
        &project,
        cx,
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();

    // Both historical threads have no access or message times. They should
    // appear after accessed threads, sorted by created_at (newest first).
    let session_id_old_hist = acp::SessionId::new(Arc::from("thread-old-historical"));
    let thread_id_old_hist = thread_id_for(&session_id_old_hist, cx);
    let ids = switcher_ids(&sidebar, cx);
    assert_eq!(
        ids,
        vec![
            thread_id_b,
            thread_id_a,
            thread_id_c,
            thread_id_hist,
            thread_id_old_hist,
        ],
    );

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.dismiss_thread_switcher(cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
async fn test_thread_switcher_menu_navigation_wraps_without_confirming(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Opened oldest first, so the switcher lists them as A, B, C.
    let mut session_ids = Vec::new();
    for (day, title) in [(1, "Thread C"), (2, "Thread B"), (3, "Thread A")] {
        let connection = StubAgentConnection::new();
        connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
            acp_v1::ContentChunk::new("Done".into()),
        )]);
        open_thread_with_connection(&panel, connection, cx);
        send_message(&panel, cx);
        let session_id = active_session_id(&panel, cx);
        let timestamp = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, day, 0, 0, 0).unwrap();
        save_thread_metadata(
            session_id.clone(),
            Some(title.into()),
            timestamp,
            Some(timestamp),
            None,
            &project,
            cx,
        );
        session_ids.push(session_id);
    }
    let [session_id_c, session_id_b, session_id_a] =
        session_ids.try_into().expect("three threads were opened");

    let selected_session_id = |cx: &mut gpui::VisualTestContext| -> acp::SessionId {
        sidebar.read_with(cx, |sidebar, cx| {
            let switcher = sidebar
                .thread_switcher
                .as_ref()
                .expect("switcher should be open");
            switcher
                .read(cx)
                .selected_entry()
                .and_then(|entry| match entry {
                    ThreadSwitcherEntry::Thread(entry) => entry.metadata.session_id.clone(),
                    ThreadSwitcherEntry::Terminal(_) => None,
                })
                .expect("a thread should be selected")
        })
    };
    let dispatch_to_switcher = |action: &dyn gpui::Action, cx: &mut gpui::VisualTestContext| {
        sidebar.update_in(cx, |sidebar, window, cx| {
            let switcher = sidebar
                .thread_switcher
                .as_ref()
                .expect("switcher should be open");
            switcher
                .focus_handle(cx)
                .dispatch_action(action, window, cx);
        });
        cx.run_until_parked();
    };

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.on_toggle_thread_switcher(&ToggleThreadSwitcher::default(), window, cx);
    });
    cx.run_until_parked();
    assert_eq!(selected_session_id(cx), session_id_b);

    dispatch_to_switcher(&menu::SelectNext, cx);
    assert_eq!(selected_session_id(cx), session_id_c);
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            is_active_session(sidebar, &session_id_c),
            "stepping should preview the newly selected thread"
        );
    });

    dispatch_to_switcher(&menu::SelectNext, cx);
    assert_eq!(selected_session_id(cx), session_id_a);

    dispatch_to_switcher(&menu::SelectPrevious, cx);
    assert_eq!(selected_session_id(cx), session_id_c);

    dispatch_to_switcher(&menu::SelectPrevious, cx);
    assert_eq!(selected_session_id(cx), session_id_b);

    dispatch_to_switcher(&menu::SelectLast, cx);
    assert_eq!(selected_session_id(cx), session_id_c);

    dispatch_to_switcher(&menu::SelectFirst, cx);
    assert_eq!(selected_session_id(cx), session_id_a);

    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(
            sidebar.thread_switcher.is_some(),
            "navigating should not confirm or dismiss the switcher"
        );
        assert!(
            sidebar.thread_last_accessed.is_empty(),
            "navigating should not record a thread access"
        );
    });

    dispatch_to_switcher(&menu::Confirm, cx);
    sidebar.read_with(cx, |sidebar, _cx| {
        assert!(sidebar.thread_switcher.is_none());
        assert!(is_active_session(sidebar, &session_id_a));
    });
}

#[gpui::test]
async fn test_archive_thread_keeps_metadata_but_hides_from_sidebar(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-to-archive")),
        Some("Thread To Archive".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Thread To Archive")),
        "expected thread to be visible before archiving, got: {entries:?}"
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(
            &acp::SessionId::new(Arc::from("thread-to-archive")),
            window,
            cx,
        );
    });
    cx.run_until_parked();

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries.iter().any(|e| e.contains("Thread To Archive")),
        "expected thread to be hidden after archiving, got: {entries:?}"
    );

    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        let archived: Vec<_> = store.read(cx).archived_entries().collect();
        assert_eq!(archived.len(), 1);
        assert_eq!(
            archived[0].session_id.as_ref().unwrap().0.as_ref(),
            "thread-to-archive"
        );
        assert!(archived[0].archived);
    });
}

#[gpui::test]
async fn test_archive_thread_drops_retained_conversation_view(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);
    let session_id = active_session_id(&panel, cx);
    let thread_id = active_thread_id(&panel, cx);
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _| {
        assert!(
            is_active_session(sidebar, &session_id),
            "expected the newly created thread to be active before archiving",
        );
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&session_id, window, cx);
    });
    cx.run_until_parked();

    panel.read_with(cx, |panel, _| {
        assert!(
            !panel.is_retained_thread(&thread_id),
            "archiving a thread must drop its ConversationView from retained_threads, \
             but the archived thread id {thread_id:?} is still retained",
        );
    });
}

#[gpui::test]
async fn test_archive_thread_active_entry_management(cx: &mut TestAppContext) {
    // Tests two archive scenarios:
    // 1. Archiving a thread in a non-active workspace leaves active_entry
    //    as the current draft.
    // 2. Archiving the thread the user is looking at falls back to a draft
    //    on the same workspace.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let (sidebar, panel_a) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    // Explicitly create a draft on workspace_b so the sidebar tracks one.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.create_new_thread(&workspace_b, window, cx);
    });
    cx.run_until_parked();

    // --- Scenario 1: archive a thread in the non-active workspace ---

    // Create a thread in project-a (non-active — project-b is active).
    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel_a, connection, cx);
    agent_ui::test_support::send_message(&panel_a, cx);
    let thread_a = agent_ui::test_support::active_session_id(&panel_a, cx);
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&thread_a, window, cx);
    });
    cx.run_until_parked();

    // active_entry should still be a draft on workspace_b (the active one).
    sidebar.read_with(cx, |sidebar, _| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { workspace: ws, .. }) if ws == &workspace_b),
            "expected Draft(workspace_b) after archiving non-active thread, got: {:?}",
            sidebar.active_entry,
        );
    });

    // --- Scenario 2: archive the thread the user is looking at ---

    // Create a thread in project-b (the active workspace) and verify it
    // becomes the active entry.
    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel_b, connection, cx);
    agent_ui::test_support::send_message(&panel_b, cx);
    let thread_b = agent_ui::test_support::active_session_id(&panel_b, cx);
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _| {
        assert!(
            is_active_session(&sidebar, &thread_b),
            "expected active_entry to be Thread({thread_b}), got: {:?}",
            sidebar.active_entry,
        );
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&thread_b, window, cx);
    });
    cx.run_until_parked();

    // Archiving the active thread activates a draft on the same workspace
    // (via clear_base_view → activate_draft). The draft is not shown as a
    // sidebar row but active_entry tracks it.
    sidebar.read_with(cx, |sidebar, _| {
        assert!(
            matches!(&sidebar.active_entry, Some(ActiveEntry::Thread { workspace: ws, .. }) if ws == &workspace_b),
            "expected draft on workspace_b after archiving active thread, got: {:?}",
            sidebar.active_entry,
        );
    });
}

#[gpui::test]
async fn test_unarchive_only_shows_restored_thread(cx: &mut TestAppContext) {
    // Full flow: create a thread, archive it (removing the workspace),
    // then unarchive. Only the restored thread should appear — no
    // leftover drafts or previously-serialized threads.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Create a thread and send a message so it's a real thread.
    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Hello".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel, connection, cx);
    agent_ui::test_support::send_message(&panel, cx);
    let session_id = agent_ui::test_support::active_session_id(&panel, cx);
    cx.run_until_parked();

    // Archive it.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&session_id, window, cx);
    });
    cx.run_until_parked();

    // Grab metadata for unarchive.
    let thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("thread should exist")
    });
    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("metadata should exist")
    });

    // Unarchive it — the draft should be replaced by the restored thread.
    let restored_title = metadata.display_title();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    // The restored thread should be visible. A fresh draft may also be
    // visible as a sidebar row: archive_thread auto-activates one via
    // clear_base_view, and the unarchive then parks it by pushing the
    // restored thread into the base view.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains(restored_title.as_ref())),
        "expected the restored thread to be visible, got entries: {entries:?}"
    );
    let thread_count = entries
        .iter()
        .filter(|e| !e.starts_with("v ") && !e.starts_with("> "))
        .count();
    assert!(
        thread_count <= 2,
        "expected at most the restored thread plus a parked draft, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_first_thread_in_group_does_not_create_spurious_draft(
    cx: &mut TestAppContext,
) {
    // When a thread is unarchived into a project group that has no open
    // workspace, the sidebar opens a new workspace and loads the thread.
    // No spurious draft should appear alongside the unarchived thread.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    // Save an archived thread whose folder_paths point to project-b,
    // which has no open workspace.
    let session_id = acp::SessionId::new(Arc::from("archived-thread"));
    let path_list_b = PathList::new(&[std::path::PathBuf::from("/project-b")]);
    let thread_id = ThreadId::new();
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some(session_id.clone()),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Unarchived Thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&path_list_b),
                    archived: true,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    // Verify no workspace for project-b exists yet.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "should start with only the project-a workspace"
    );

    // Un-archive the thread — should open project-b workspace and load it.
    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("metadata should exist")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    // A second workspace should have been created for project-b.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "should have opened a workspace for the unarchived thread"
    );

    // The sidebar should show the unarchived thread without a spurious draft
    // in the project-b group.
    let entries = visible_entries_as_strings(&sidebar, cx);
    let draft_count = entries.iter().filter(|e| e.contains("Draft")).count();
    // project-a gets a draft (it's the active workspace with no threads),
    // but project-b should NOT have one — only the unarchived thread.
    assert!(
        draft_count <= 1,
        "expected at most one draft (for project-a), got entries: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| e.contains("Unarchived Thread")),
        "expected unarchived thread to appear, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_into_new_workspace_does_not_create_duplicate_real_thread(
    cx: &mut TestAppContext,
) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    cx.run_until_parked();

    let session_id = acp::SessionId::new(Arc::from("restore-into-new-workspace"));
    let path_list_b = PathList::new(&[PathBuf::from("/project-b")]);
    let original_thread_id = ThreadId::new();
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id: original_thread_id,
                    session_id: Some(session_id.clone()),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Unarchived Thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&path_list_b),
                    archived: true,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(original_thread_id)
            .cloned()
            .expect("metadata should exist before unarchive")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });

    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "expected unarchive to open the target workspace"
    );

    let restored_workspace = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces()
            .find(|workspace| PathList::new(&workspace.read(cx).root_paths(cx)) == path_list_b)
            .cloned()
            .expect("expected restored workspace for unarchived thread")
    });
    let restored_panel = restored_workspace.read_with(cx, |workspace, cx| {
        workspace
            .panel::<AgentPanel>(cx)
            .expect("expected unarchive to install an agent panel in the new workspace")
    });

    let restored_thread_id = restored_panel.read_with(cx, |panel, cx| panel.active_thread_id(cx));
    assert_eq!(
        restored_thread_id,
        Some(original_thread_id),
        "expected the new workspace's agent panel to target the restored archived thread id"
    );

    let session_entries = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .filter(|entry| entry.session_id.as_ref() == Some(&session_id))
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(
        session_entries.len(),
        1,
        "expected exactly one metadata row for restored session after opening a new workspace, got: {session_entries:?}"
    );
    assert_eq!(
        session_entries[0].thread_id, original_thread_id,
        "expected restore into a new workspace to reuse the original thread id"
    );
    assert!(
        !session_entries[0].archived,
        "expected restored thread metadata to be unarchived, got: {:?}",
        session_entries[0]
    );

    let mapped_thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
    });
    assert_eq!(
        mapped_thread_id,
        Some(original_thread_id),
        "expected session mapping to remain stable after opening the new workspace"
    );

    let entries = visible_entries_as_strings(&sidebar, cx);
    let real_thread_rows = entries
        .iter()
        .filter(|entry| !entry.starts_with("v ") && !entry.starts_with("> "))
        .filter(|entry| !entry.contains("Draft"))
        .count();
    assert_eq!(
        real_thread_rows, 1,
        "expected exactly one visible real thread row after restore into a new workspace, got entries: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.contains("Unarchived Thread")),
        "expected restored thread row to be visible, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_into_existing_workspace_replaces_draft(cx: &mut TestAppContext) {
    // When a workspace already exists with an empty draft and a thread
    // is unarchived into it, the draft should be replaced — not kept
    // alongside the loaded thread.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/my-project", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project = project::Project::test(fs.clone(), ["/my-project".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    // Create a thread and send a message so it's no longer a draft.
    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel, connection, cx);
    agent_ui::test_support::send_message(&panel, cx);
    let session_id = agent_ui::test_support::active_session_id(&panel, cx);
    cx.run_until_parked();

    // Archive the thread — the group is left empty (no draft created).
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&session_id, window, cx);
    });
    cx.run_until_parked();

    // Un-archive the thread.
    let thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("thread should exist in store")
    });
    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("metadata should exist")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    // The draft should be gone — only the unarchived thread remains.
    let entries = visible_entries_as_strings(&sidebar, cx);
    let draft_count = entries.iter().filter(|e| e.contains("Draft")).count();
    assert_eq!(
        draft_count, 0,
        "expected no drafts after unarchiving, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_into_inactive_existing_workspace_does_not_leave_active_draft(
    cx: &mut TestAppContext,
) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let _panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();

    let session_id = acp::SessionId::new(Arc::from("unarchive-into-inactive-existing-workspace"));
    let thread_id = ThreadId::new();
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some(session_id.clone()),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Restored In Inactive Workspace".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[
                        PathBuf::from("/project-b"),
                    ])),
                    archived: true,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("archived metadata should exist before restore")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });

    let panel_b_before_settle = workspace_b.read_with(cx, |workspace, cx| {
        workspace.panel::<AgentPanel>(cx).expect(
            "target workspace should still have an agent panel immediately after activation",
        )
    });
    let immediate_active_thread_id =
        panel_b_before_settle.read_with(cx, |panel, cx| panel.active_thread_id(cx));

    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id,
            "unarchiving into an inactive existing workspace should end on the restored thread",
        );
    });

    let panel_b = workspace_b.read_with(cx, |workspace, cx| {
        workspace
            .panel::<AgentPanel>(cx)
            .expect("target workspace should still have an agent panel")
    });
    assert_eq!(
        panel_b.read_with(cx, |panel, cx| panel.active_thread_id(cx)),
        Some(thread_id),
        "expected target panel to activate the restored thread id"
    );
    assert!(
        immediate_active_thread_id.is_none() || immediate_active_thread_id == Some(thread_id),
        "expected immediate panel state to be either still loading or already on the restored thread, got active_thread_id={immediate_active_thread_id:?}"
    );

    let entries = visible_entries_as_strings(&sidebar, cx);
    let target_rows: Vec<_> = entries
        .iter()
        .filter(|entry| entry.contains("Restored In Inactive Workspace") || entry.contains("Draft"))
        .cloned()
        .collect();
    assert_eq!(
        target_rows.len(),
        1,
        "expected only the restored row and no surviving draft in the target group, got entries: {entries:?}"
    );
    assert!(
        target_rows[0].contains("Restored In Inactive Workspace"),
        "expected the remaining row to be the restored thread, got entries: {entries:?}"
    );
    assert!(
        !target_rows[0].contains("Draft"),
        "expected no surviving draft row after unarchive into inactive existing workspace, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_after_removing_parent_project_group_restores_real_thread(
    cx: &mut TestAppContext,
) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel_b, connection, cx);
    agent_ui::test_support::send_message(&panel_b, cx);
    let session_id = agent_ui::test_support::active_session_id(&panel_b, cx);
    save_test_thread_metadata(&session_id, &project_b, cx).await;
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&session_id, window, cx);
    });

    cx.run_until_parked();

    let archived_metadata = cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let thread_id = store
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("archived thread should still exist in metadata store");
        let metadata = store
            .entry(thread_id)
            .cloned()
            .expect("archived metadata should still exist after archive");
        assert!(
            metadata.archived,
            "thread should be archived before project removal"
        );
        metadata
    });

    let group_key_b =
        project_b.read_with(cx, |project, cx| ProjectGroupKey::from_project(project, cx));
    let remove_task = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.remove_project_group(&group_key_b, window, cx)
    });
    remove_task
        .await
        .expect("remove project group task should complete");
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "removing the archived thread's parent project group should remove its workspace"
    );

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(archived_metadata.clone(), window, cx);
    });
    cx.run_until_parked();

    let restored_workspace = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces()
            .find(|workspace| {
                PathList::new(&workspace.read(cx).root_paths(cx))
                    == PathList::new(&[PathBuf::from("/project-b")])
            })
            .cloned()
            .expect("expected unarchive to recreate the removed project workspace")
    });
    let restored_panel = restored_workspace.read_with(cx, |workspace, cx| {
        workspace
            .panel::<AgentPanel>(cx)
            .expect("expected restored workspace to bootstrap an agent panel")
    });

    let restored_thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("session should still map to restored thread id")
    });
    assert_eq!(
        restored_panel.read_with(cx, |panel, cx| panel.active_thread_id(cx)),
        Some(restored_thread_id),
        "expected unarchive after project removal to activate the restored real thread"
    );

    sidebar.read_with(cx, |sidebar, _cx| {
        assert_active_thread(
            sidebar,
            &session_id,
            "expected sidebar active entry to track the restored thread after project removal",
        );
    });

    let entries = visible_entries_as_strings(&sidebar, cx);
    let restored_title = archived_metadata.display_title().to_string();
    let matching_rows: Vec<_> = entries
        .iter()
        .filter(|entry| entry.contains(&restored_title) || entry.contains("Draft"))
        .cloned()
        .collect();
    assert_eq!(
        matching_rows.len(),
        1,
        "expected only one restored row and no surviving draft after unarchive following project removal, got entries: {entries:?}"
    );
    assert!(
        !matching_rows[0].contains("Draft"),
        "expected no draft row after unarchive following project removal, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_unarchive_does_not_create_duplicate_real_thread_metadata(cx: &mut TestAppContext) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/my-project", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project = project::Project::test(fs.clone(), ["/my-project".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    cx.run_until_parked();

    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel, connection, cx);
    agent_ui::test_support::send_message(&panel, cx);
    let session_id = agent_ui::test_support::active_session_id(&panel, cx);
    cx.run_until_parked();

    let original_thread_id = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .find(|e| e.session_id.as_ref() == Some(&session_id))
            .map(|e| e.thread_id)
            .expect("thread should exist in store before archiving")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&session_id, window, cx);
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(original_thread_id)
            .cloned()
            .expect("metadata should exist after archiving")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    let session_entries = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .filter(|entry| entry.session_id.as_ref() == Some(&session_id))
            .cloned()
            .collect::<Vec<_>>()
    });

    assert_eq!(
        session_entries.len(),
        1,
        "expected exactly one metadata row for the restored session, got: {session_entries:?}"
    );
    assert_eq!(
        session_entries[0].thread_id, original_thread_id,
        "expected unarchive to reuse the original thread id instead of creating a duplicate row"
    );
    assert!(
        session_entries[0].session_id.is_some(),
        "expected restored metadata to be a real thread, got: {:?}",
        session_entries[0]
    );

    let entries = visible_entries_as_strings(&sidebar, cx);
    let real_thread_rows = entries
        .iter()
        .filter(|entry| !entry.starts_with("v ") && !entry.starts_with("> "))
        .filter(|entry| !entry.contains("Draft"))
        // Parked drafts render with the default title until the user types.
        .filter(|entry| !entry.contains(DEFAULT_THREAD_TITLE))
        .count();
    assert_eq!(
        real_thread_rows, 1,
        "expected exactly one visible real thread row after unarchive, got entries: {entries:?}"
    );
    assert!(
        !entries.iter().any(|entry| entry.contains("Draft")),
        "expected no draft rows after restoring, got entries: {entries:?}"
    );
}

#[gpui::test]
async fn test_switch_to_workspace_with_archived_thread_shows_no_active_entry(
    cx: &mut TestAppContext,
) {
    // When a thread is archived while the user is in a different workspace,
    // clear_base_view creates a draft on the archived workspace's panel.
    // Switching back to that workspace shows the draft as active_entry.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let (sidebar, panel_a) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let _panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    // Create a thread in project-a's panel (currently non-active).
    let connection = acp_thread::StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    agent_ui::test_support::open_thread_with_connection(&panel_a, connection, cx);
    agent_ui::test_support::send_message(&panel_a, cx);
    let thread_a = agent_ui::test_support::active_session_id(&panel_a, cx);
    cx.run_until_parked();

    // Archive it while project-b is active.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&thread_a, window, cx);
    });
    cx.run_until_parked();

    // Switch back to project-a. Its panel was cleared during archiving
    // (clear_base_view activated a draft), so active_entry should point
    // to the draft on workspace_a.
    let workspace_a =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, _window, cx| {
        sidebar.update_entries(cx);
    });
    cx.run_until_parked();

    sidebar.read_with(cx, |sidebar, _| {
        assert_active_draft(
            sidebar,
            &workspace_a,
            "after switching to workspace with archived thread, active_entry should be the draft",
        );
    });
}

#[gpui::test]
async fn test_archived_threads_excluded_from_sidebar_entries(cx: &mut TestAppContext) {
    let project = init_test_project("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    save_thread_metadata(
        acp::SessionId::new(Arc::from("visible-thread")),
        Some("Visible Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );

    let archived_thread_session_id = acp::SessionId::new(Arc::from("archived-thread"));
    save_thread_metadata(
        archived_thread_session_id.clone(),
        Some("Archived Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );

    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            let thread_id = store
                .entries()
                .find(|e| e.session_id.as_ref() == Some(&archived_thread_session_id))
                .map(|e| e.thread_id)
                .unwrap();
            store.archive(thread_id, None, cx)
        })
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Visible Thread")),
        "expected visible thread in sidebar, got: {entries:?}"
    );
    assert!(
        !entries.iter().any(|e| e.contains("Archived Thread")),
        "expected archived thread to be hidden from sidebar, got: {entries:?}"
    );

    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        let all: Vec<_> = store.read(cx).entries().collect();
        assert_eq!(
            all.len(),
            2,
            "expected 2 total entries in the store, got: {}",
            all.len()
        );

        let archived: Vec<_> = store.read(cx).archived_entries().collect();
        assert_eq!(archived.len(), 1);
        assert_eq!(
            archived[0].session_id.as_ref().unwrap().0.as_ref(),
            "archived-thread"
        );
    });
}

#[gpui::test]
async fn test_archive_last_thread_on_linked_worktree_does_not_create_new_thread_on_worktree(
    cx: &mut TestAppContext,
) {
    // When a linked worktree has a single thread and that thread is archived,
    // the sidebar must NOT create a new thread on the same worktree (which
    // would prevent the worktree from being cleaned up on disk). Instead,
    // archive_thread switches to a sibling thread on the main workspace (or
    // creates a draft there) before archiving the metadata.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-ochre-drift"),
            ref_name: Some("refs/heads/ochre-drift".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project =
        project::Project::test(fs.clone(), ["/wt-ochre-drift".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Set up both workspaces with agent panels.
    let main_workspace =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let _main_panel = add_agent_panel(&main_workspace, cx);
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Activate the linked worktree workspace so the sidebar tracks it.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace.clone(), None, window, cx);
    });

    // Open a thread in the linked worktree panel and send a message
    // so it becomes the active thread.
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&worktree_panel, connection.clone(), cx);
    send_message(&worktree_panel, cx);

    let worktree_thread_id = active_session_id(&worktree_panel, cx);

    // Give the thread a response chunk so it has content.
    cx.update(|_, cx| {
        connection.send_update(
            worktree_thread_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("done".into())),
            cx,
        );
    });

    // Save the worktree thread's metadata.
    save_thread_metadata(
        worktree_thread_id.clone(),
        Some("Ochre Drift Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    // Also save a thread on the main project so there's a sibling in the
    // group that can be selected after archiving.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-project-thread")),
        Some("Main Project Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    cx.run_until_parked();

    // Verify the linked worktree thread appears with its chip.
    // The live thread title comes from the message text ("Hello"), not
    // the metadata title we saved.
    let entries_before = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries_before
            .iter()
            .any(|s| s.contains("{wt-ochre-drift}")),
        "expected worktree thread with chip before archiving, got: {entries_before:?}"
    );
    assert!(
        entries_before
            .iter()
            .any(|s| s.contains("Main Project Thread")),
        "expected main project thread before archiving, got: {entries_before:?}"
    );

    // Confirm the worktree thread is the active entry.
    sidebar.read_with(cx, |s, _| {
        assert_active_thread(
            s,
            &worktree_thread_id,
            "worktree thread should be active before archiving",
        );
    });

    // Archive the worktree thread — it's the only thread using ochre-drift.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&worktree_thread_id, window, cx);
    });

    cx.run_until_parked();

    // The archived thread should no longer appear in the sidebar.
    let entries_after = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries_after
            .iter()
            .any(|s| s.contains("Ochre Drift Thread")),
        "archived thread should be hidden, got: {entries_after:?}"
    );

    assert!(multi_workspace.read_with(cx, |mw, _| {
        mw.workspaces()
            .any(|workspace| workspace == &worktree_workspace)
    }));

    // Selecting the main thread must not display a draft from the linked workspace.
    assert!(
        !entries_after.iter().any(|s| s.contains("{wt-ochre-drift}")),
        "no entry should reference the archived worktree, got: {entries_after:?}"
    );

    // The main project thread should still be visible.
    assert!(
        entries_after
            .iter()
            .any(|s| s.contains("Main Project Thread")),
        "main project thread should still be visible, got: {entries_after:?}"
    );
}

#[gpui::test]
async fn test_archive_last_thread_on_linked_worktree_with_no_siblings_leaves_group_empty(
    cx: &mut TestAppContext,
) {
    // Archiving the only thread leaves the linked workspace ready for a draft.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-ochre-drift"),
            ref_name: Some("refs/heads/ochre-drift".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project =
        project::Project::test(fs.clone(), ["/wt-ochre-drift".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    let main_workspace =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let _main_panel = add_agent_panel(&main_workspace, cx);
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Activate the linked worktree workspace.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace.clone(), None, window, cx);
    });

    // Open a thread on the linked worktree — this is the ONLY thread.
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&worktree_panel, connection.clone(), cx);
    send_message(&worktree_panel, cx);

    let worktree_thread_id = active_session_id(&worktree_panel, cx);

    cx.update(|_, cx| {
        connection.send_update(
            worktree_thread_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("done".into())),
            cx,
        );
    });

    save_thread_metadata(
        worktree_thread_id.clone(),
        Some("Ochre Drift Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    cx.run_until_parked();

    // Archive it — there are no other threads in the group.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&worktree_thread_id, window, cx);
    });

    cx.run_until_parked();

    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &worktree_workspace));
    sidebar.read_with(cx, |sidebar, _| {
        assert!(!has_thread_entry(sidebar, &worktree_thread_id));
    });
    worktree_panel.read_with(cx, |panel, cx| {
        assert!(panel.active_view_is_new_draft(cx));
        let draft = panel.active_agent_thread(cx).unwrap();
        assert_ne!(draft.read(cx).session_id(), &worktree_thread_id);
    });
}

#[gpui::test]
async fn test_unarchive_linked_worktree_thread_into_project_group_shows_only_restored_real_thread(
    cx: &mut TestAppContext,
) {
    // When an archived thread belongs to a linked worktree whose main repo is
    // already open, unarchiving should reopen the linked workspace into the
    // same project group and show only the restored real thread row.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/wt-ochre-drift",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/ochre-drift",
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-ochre-drift"),
            ref_name: Some("refs/heads/ochre-drift".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project =
        project::Project::test(fs.clone(), ["/wt-ochre-drift".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);
    let main_workspace =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let _main_panel = add_agent_panel(&main_workspace, cx);
    cx.run_until_parked();

    let session_id = acp::SessionId::new(Arc::from("linked-worktree-unarchive"));
    let original_thread_id = ThreadId::new();
    let main_paths = PathList::new(&[PathBuf::from("/project")]);
    let folder_paths = PathList::new(&[PathBuf::from("/wt-ochre-drift")]);

    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id: original_thread_id,
                    session_id: Some(session_id.clone()),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Unarchived Linked Thread".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_path_lists(
                        main_paths.clone(),
                        folder_paths.clone(),
                    )
                    .expect("main and folder paths should be well-formed"),
                    archived: true,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(original_thread_id)
            .cloned()
            .expect("archived linked-worktree metadata should exist before restore")
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "expected unarchive to open the linked worktree workspace into the project group"
    );

    let session_entries = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entries()
            .filter(|entry| entry.session_id.as_ref() == Some(&session_id))
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(
        session_entries.len(),
        1,
        "expected exactly one metadata row for restored linked worktree session, got: {session_entries:?}"
    );
    assert_eq!(
        session_entries[0].thread_id, original_thread_id,
        "expected unarchive to reuse the original linked worktree thread id"
    );
    assert!(
        !session_entries[0].archived,
        "expected restored linked worktree metadata to be unarchived, got: {:?}",
        session_entries[0]
    );

    let assert_no_extra_rows = |entries: &[String]| {
        let real_thread_rows = entries
            .iter()
            .filter(|entry| !entry.starts_with("v ") && !entry.starts_with("> "))
            .filter(|entry| !entry.contains("Draft"))
            .count();
        assert_eq!(
            real_thread_rows, 1,
            "expected exactly one visible real thread row after linked-worktree unarchive, got entries: {entries:?}"
        );
        assert!(
            !entries.iter().any(|entry| entry.contains("Draft")),
            "expected no draft rows after linked-worktree unarchive, got entries: {entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry.contains(DEFAULT_THREAD_TITLE)),
            "expected no default-titled real placeholder row after linked-worktree unarchive, got entries: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.contains("Unarchived Linked Thread")),
            "expected restored linked worktree thread row to be visible, got entries: {entries:?}"
        );
    };

    let entries_after_restore = visible_entries_as_strings(&sidebar, cx);
    assert_no_extra_rows(&entries_after_restore);

    // The reported bug may only appear after an extra scheduling turn.
    cx.run_until_parked();

    let entries_after_extra_turns = visible_entries_as_strings(&sidebar, cx);
    assert_no_extra_rows(&entries_after_extra_turns);
}

#[gpui::test]
async fn test_archive_thread_on_linked_worktree_selects_sibling_thread(cx: &mut TestAppContext) {
    // When a linked worktree thread is archived but the group has other
    // threads (e.g. on the main project), archive_thread should select
    // the nearest sibling.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-ochre-drift"),
            ref_name: Some("refs/heads/ochre-drift".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project =
        project::Project::test(fs.clone(), ["/wt-ochre-drift".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    let main_workspace =
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().next().unwrap().clone());
    let _main_panel = add_agent_panel(&main_workspace, cx);
    let worktree_panel = add_agent_panel(&worktree_workspace, cx);

    // Activate the linked worktree workspace.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace.clone(), None, window, cx);
    });

    // Open a thread on the linked worktree.
    let connection = StubAgentConnection::new();
    open_thread_with_connection(&worktree_panel, connection.clone(), cx);
    send_message(&worktree_panel, cx);

    let worktree_thread_id = active_session_id(&worktree_panel, cx);

    cx.update(|_, cx| {
        connection.send_update(
            worktree_thread_id.clone(),
            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new("done".into())),
            cx,
        );
    });

    save_thread_metadata(
        worktree_thread_id.clone(),
        Some("Ochre Drift Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &worktree_project,
        cx,
    );

    // Save a sibling thread on the main project.
    let main_thread_id = acp::SessionId::new(Arc::from("main-project-thread"));
    save_thread_metadata(
        main_thread_id,
        Some("Main Project Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );

    cx.run_until_parked();

    // Confirm the worktree thread is active.
    sidebar.read_with(cx, |s, _| {
        assert_active_thread(
            s,
            &worktree_thread_id,
            "worktree thread should be active before archiving",
        );
    });

    // Archive the worktree thread.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&worktree_thread_id, window, cx);
    });

    cx.run_until_parked();

    assert!(multi_workspace.read_with(cx, |mw, _| {
        mw.workspaces()
            .any(|workspace| workspace == &worktree_workspace)
    }));

    // Selecting the main thread must not display a draft from the linked workspace.
    let entries_after = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries_after.iter().any(|s| s.contains("{wt-ochre-drift}")),
        "no entry should reference the archived worktree, got: {entries_after:?}"
    );

    // The main project thread should still be visible.
    assert!(
        entries_after
            .iter()
            .any(|s| s.contains("Main Project Thread")),
        "main project thread should still be visible, got: {entries_after:?}"
    );
}

#[gpui::test]
async fn test_linked_worktree_workspace_shows_main_worktree_threads(cx: &mut TestAppContext) {
    // When only a linked worktree workspace is open (not the main repo),
    // threads saved against the main repo should still appear in the sidebar.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    // Create the main repo with a linked worktree.
    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/wt-feature-a",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        std::path::Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "abc".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Only open the linked worktree as a workspace — NOT the main repo.
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        MultiWorkspace::test_new(worktree_project.clone(), window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a thread against the MAIN repo path.
    save_named_thread_metadata("main-thread", "Main Repo Thread", &main_project, cx).await;

    // Save a thread against the linked worktree path.
    save_named_thread_metadata("wt-thread", "Worktree Thread", &worktree_project, cx).await;

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // Both threads should be visible: the worktree thread by direct lookup,
    // and the main repo thread because the workspace is a linked worktree
    // and we also query the main repo path.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Main Repo Thread")),
        "expected main repo thread to be visible in linked worktree workspace, got: {entries:?}"
    );
    assert!(
        entries.iter().any(|e| e.contains("Worktree Thread")),
        "expected worktree thread to be visible, got: {entries:?}"
    );
}

async fn init_multi_project_test(
    paths: &[&str],
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, Entity<project::Project>) {
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });
    let fs = FakeFs::new(cx.executor());
    for path in paths {
        fs.insert_tree(path, serde_json::json!({ ".git": {}, "src": {} }))
            .await;
    }
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project =
        project::Project::test(fs.clone() as Arc<dyn fs::Fs>, [paths[0].as_ref()], cx).await;
    (fs, project)
}

async fn add_test_project(
    path: &str,
    fs: &Arc<FakeFs>,
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut gpui::VisualTestContext,
) -> Entity<Workspace> {
    let project = project::Project::test(fs.clone() as Arc<dyn fs::Fs>, [path.as_ref()], cx).await;
    let workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project, window, cx)
    });
    cx.run_until_parked();
    workspace
}

#[gpui::test]
async fn test_workspace_lifecycle_retains_projects_when_sidebar_is_closed(cx: &mut TestAppContext) {
    let (fs, project_a) =
        init_multi_project_test(&["/project-a", "/project-b", "/project-c"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let _sidebar = setup_sidebar_closed(&multi_workspace, cx);

    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    assert!(!multi_workspace.read_with(cx, |mw, _| mw.sidebar_open()));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_a));

    let workspace_b = add_test_project("/project-b", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_b));
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_a)));

    let workspace_c = add_test_project("/project-c", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        3
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_c));
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_b)));
}

#[gpui::test]
async fn test_workspaces_remain_retained_after_sidebar_closes(cx: &mut TestAppContext) {
    let (fs, project_a) = init_multi_project_test(
        &["/project-a", "/project-b", "/project-c", "/project-d"],
        cx,
    )
    .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let _sidebar = setup_sidebar(&multi_workspace, cx);
    assert!(multi_workspace.read_with(cx, |mw, _| mw.sidebar_open()));
    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let workspace_b = add_test_project("/project-b", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a, None, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_b)));

    multi_workspace.update_in(cx, |mw, window, cx| mw.close_sidebar(window, cx));
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );

    let workspace_c = add_test_project("/project-c", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        3
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_c));

    let workspace_d = add_test_project("/project-d", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        4
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_d));
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_c)));
}

#[gpui::test]
async fn test_sidebar_opening_keeps_existing_retained_workspaces(cx: &mut TestAppContext) {
    let (fs, project_a) =
        init_multi_project_test(&["/project-a", "/project-b", "/project-c"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    setup_sidebar_closed(&multi_workspace, cx);

    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let workspace_b = add_test_project("/project-b", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_b));
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_a)));

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().any(|w| w == &workspace_b)));

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });

    let workspace_c = add_test_project("/project-c", &fs, &multi_workspace, cx).await;
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        3
    );
    assert!(multi_workspace.read_with(cx, |mw, _| mw.workspace() == &workspace_c));
}

#[gpui::test]
async fn test_legacy_thread_with_canonical_path_opens_main_repo_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/wt-feature-a",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {},
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "abc".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Only a linked worktree workspace is open — no workspace for /project.
    let worktree_project = project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        MultiWorkspace::test_new(worktree_project.clone(), window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save a legacy thread: folder_paths = main repo, main_worktree_paths = empty.
    let legacy_session = acp::SessionId::new(Arc::from("legacy-main-thread"));
    cx.update(|_, cx| {
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(legacy_session.clone()),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Legacy Main Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
                "/project",
            )])),
            archived: false,
            remote_connection: None,
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // The legacy thread should appear in the sidebar under the project group.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        entries.iter().any(|e| e.contains("Legacy Main Thread")),
        "legacy thread should be visible: {entries:?}",
    );

    // Verify only 1 workspace before clicking.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
    );

    // Focus and select the legacy thread, then confirm.
    focus_sidebar(&sidebar, cx);
    let thread_index = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|e| e.session_id().is_some_and(|id| id == &legacy_session))
            .expect("legacy thread should be in entries")
    });
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(thread_index);
    });
    cx.dispatch_action(Confirm);
    cx.run_until_parked();

    let new_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let new_path_list =
        new_workspace.read_with(cx, |_, cx| workspace_path_list(&new_workspace, cx));
    assert_eq!(
        new_path_list,
        PathList::new(&[PathBuf::from("/project")]),
        "the new workspace should be for the main repo, not the linked worktree",
    );
}

#[gpui::test]
async fn test_linked_worktree_workspace_reachable_after_adding_unrelated_project(
    cx: &mut TestAppContext,
) {
    // Regression test for a property-test finding:
    //   AddLinkedWorktree { project_group_index: 0 }
    //   AddProject { use_worktree: true }
    //   AddProject { use_worktree: false }
    // After these three steps, the linked-worktree workspace was not
    // reachable from any sidebar entry.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);

        cx.observe_new(
            |workspace: &mut Workspace,
             window: Option<&mut Window>,
             cx: &mut gpui::Context<Workspace>| {
                if let Some(window) = window {
                    let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
                    workspace.add_panel(panel, window, cx);
                }
            },
        )
        .detach();
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/my-project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project =
        project::Project::test(fs.clone() as Arc<dyn fs::Fs>, ["/my-project".as_ref()], cx).await;
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Step 1: Create a linked worktree for the main project.
    let worktree_name = "wt-0";
    let worktree_path = "/worktrees/wt-0";

    fs.insert_tree(
        worktree_path,
        serde_json::json!({
            ".git": "gitdir: /my-project/.git/worktrees/wt-0",
            "src": {},
        }),
    )
    .await;
    fs.insert_tree(
        "/my-project/.git/worktrees/wt-0",
        serde_json::json!({
            "commondir": "../../",
            "HEAD": "ref: refs/heads/wt-0",
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/my-project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from(worktree_path),
            ref_name: Some(format!("refs/heads/{}", worktree_name).into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    let main_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let main_project = main_workspace.read_with(cx, |ws, _| ws.project().clone());
    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    // Step 2: Open the linked worktree as its own workspace.
    let worktree_project =
        project::Project::test(fs.clone() as Arc<dyn fs::Fs>, [worktree_path.as_ref()], cx).await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    let worktree_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });
    cx.run_until_parked();

    // Step 3: Add an unrelated project.
    fs.insert_tree(
        "/other-project",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    let other_project = project::Project::test(
        fs.clone() as Arc<dyn fs::Fs>,
        ["/other-project".as_ref()],
        cx,
    )
    .await;
    other_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(other_project.clone(), window, cx);
    });
    cx.run_until_parked();

    // Force a full sidebar rebuild with all groups expanded.
    sidebar.update_in(cx, |sidebar, _window, cx| {
        if let Some(mw) = sidebar.multi_workspace.upgrade() {
            mw.update(cx, |mw, _cx| mw.test_expand_all_groups());
        }
        sidebar.update_entries(cx);
    });
    cx.run_until_parked();

    // The linked-worktree workspace must be reachable from at least one
    // sidebar entry — otherwise the user has no way to navigate to it.
    let worktree_ws_id = worktree_workspace.entity_id();
    let (all_ids, reachable_ids) = sidebar.read_with(cx, |sidebar, cx| {
        let mw = multi_workspace.read(cx);

        let all: HashSet<gpui::EntityId> = mw.workspaces().map(|ws| ws.entity_id()).collect();
        let reachable: HashSet<gpui::EntityId> = sidebar
            .contents
            .entries
            .iter()
            .flat_map(|entry| entry.reachable_workspaces(mw, cx))
            .map(|ws| ws.entity_id())
            .collect();
        (all, reachable)
    });

    let unreachable = &all_ids - &reachable_ids;
    eprintln!("{}", visible_entries_as_strings(&sidebar, cx).join("\n"));

    assert!(
        unreachable.is_empty(),
        "workspaces not reachable from any sidebar entry: {:?}\n\
         (linked-worktree workspace id: {:?})",
        unreachable,
        worktree_ws_id,
    );
}

#[gpui::test]
async fn test_startup_failed_restoration_shows_no_draft(cx: &mut TestAppContext) {
    // Empty project groups no longer auto-create drafts via reconciliation.
    // A fresh startup with no restorable thread should show only the header.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, _panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    let _workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(
        entries,
        vec!["v [my-project]"],
        "empty group should show only the header, no auto-created draft"
    );
}

#[gpui::test]
async fn test_startup_successful_restoration_no_spurious_draft(cx: &mut TestAppContext) {
    // Rule 5: When the app starts and the AgentPanel successfully loads
    // a thread, no spurious draft should appear.
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Create and send a message to make a real thread.
    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);
    let session_id = active_session_id(&panel, cx);
    save_test_thread_metadata(&session_id, &project, cx).await;
    cx.run_until_parked();

    // Should show the thread, NOT a spurious draft.
    let entries = visible_entries_as_strings(&sidebar, cx);
    assert_eq!(entries, vec!["v [my-project]", "  Hello *"]);

    // active_entry should be Thread, not Draft.
    sidebar.read_with(cx, |sidebar, _| {
        assert_active_thread(sidebar, &session_id, "should be on the thread, not a draft");
    });
}

#[gpui::test]
async fn test_project_header_click_restores_last_viewed(cx: &mut TestAppContext) {
    // Rule 9: Clicking a project header should restore whatever the
    // user was last looking at in that group, not create new drafts
    // or jump to the first entry.
    let project_a = init_test_project_with_agent_panel("/project-a", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let (sidebar, panel_a) = setup_sidebar_with_agent_panel(&multi_workspace, cx);

    // Create two threads in project-a.
    let conn1 = StubAgentConnection::new();
    conn1.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel_a, conn1, cx);
    send_message(&panel_a, cx);
    let thread_a1 = active_session_id(&panel_a, cx);
    save_test_thread_metadata(&thread_a1, &project_a, cx).await;

    let conn2 = StubAgentConnection::new();
    conn2.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel_a, conn2, cx);
    send_message(&panel_a, cx);
    let thread_a2 = active_session_id(&panel_a, cx);
    save_test_thread_metadata(&thread_a2, &project_a, cx).await;
    cx.run_until_parked();

    // The user is now looking at thread_a2.
    sidebar.read_with(cx, |sidebar, _| {
        assert_active_thread(sidebar, &thread_a2, "should be on thread_a2");
    });

    // Add project-b and switch to it.
    let fs = cx.update(|_window, cx| <dyn fs::Fs>::global(cx));
    fs.as_fake()
        .insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    let project_b =
        project::Project::test(fs.clone() as Arc<dyn Fs>, ["/project-b".as_ref()], cx).await;
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let _panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    // Now switch BACK to project-a by activating its workspace.
    let workspace_a = multi_workspace.read_with(cx, |mw, cx| {
        mw.workspaces()
            .find(|ws| {
                ws.read(cx)
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .any(|wt| {
                        wt.read(cx)
                            .abs_path()
                            .to_string_lossy()
                            .contains("project-a")
                    })
            })
            .unwrap()
            .clone()
    });
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();

    // The panel should still show thread_a2 (the last thing the user
    // was viewing in project-a), not a draft or thread_a1.
    sidebar.read_with(cx, |sidebar, _| {
        assert_active_thread(
            sidebar,
            &thread_a2,
            "switching back to project-a should restore thread_a2",
        );
    });

    // No spurious draft entries should have been created in
    // project-a's group (project-b may have a placeholder).
    let entries = visible_entries_as_strings(&sidebar, cx);
    // Find project-a's section and check it has no drafts.
    let project_a_start = entries
        .iter()
        .position(|e| e.contains("project-a"))
        .unwrap();
    let project_a_end = entries[project_a_start + 1..]
        .iter()
        .position(|e| e.starts_with("v "))
        .map(|i| i + project_a_start + 1)
        .unwrap_or(entries.len());
    let project_a_drafts = entries[project_a_start..project_a_end]
        .iter()
        .filter(|e| e.contains("Draft"))
        .count();
    assert_eq!(
        project_a_drafts, 0,
        "switching back to project-a should not create drafts in its group"
    );
}

#[gpui::test]
async fn test_activating_workspace_with_draft_does_not_create_extras(cx: &mut TestAppContext) {
    // When a workspace has a draft (from the panel's load fallback)
    // and the user activates it (e.g. by clicking the placeholder or
    // the project header), no extra drafts should be created.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ ".git": {}, "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ ".git": {}, "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project_a =
        project::Project::test(fs.clone() as Arc<dyn Fs>, ["/project-a".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let _panel_a = add_agent_panel(&workspace_a, cx);
    cx.run_until_parked();

    // Add project-b with its own workspace and agent panel.
    let project_b =
        project::Project::test(fs.clone() as Arc<dyn Fs>, ["/project-b".as_ref()], cx).await;
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });
    let _panel_b = add_agent_panel(&workspace_b, cx);
    cx.run_until_parked();

    // Explicitly create a draft on workspace_b so the sidebar tracks one.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.create_new_thread(&workspace_b, window, cx);
    });
    cx.run_until_parked();

    // Count project-b's drafts.
    let count_b_drafts = |cx: &mut gpui::VisualTestContext| {
        let entries = visible_entries_as_strings(&sidebar, cx);
        entries
            .iter()
            .skip_while(|e| !e.contains("project-b"))
            .take_while(|e| !e.starts_with("v ") || e.contains("project-b"))
            .filter(|e| e.contains("Draft"))
            .count()
    };
    let drafts_before = count_b_drafts(cx);

    // Switch away from project-b, then back.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_b.clone(), None, window, cx);
    });
    cx.run_until_parked();

    let drafts_after = count_b_drafts(cx);
    assert_eq!(
        drafts_before, drafts_after,
        "activating workspace should not create extra drafts"
    );

    // The draft should be highlighted as active after switching back.
    sidebar.read_with(cx, |sidebar, _| {
        assert_active_draft(
            sidebar,
            &workspace_b,
            "draft should be active after switching back to its workspace",
        );
    });
}

#[gpui::test]
async fn test_unused_legacy_delta_headers_follow_their_threads(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let clone = |name: &str| {
        serde_json::json!({
            ".dotfiles.git": {
                "HEAD": "ref: refs/heads/feature\n",
                "config": "[core]\n\tbare = false\n",
                "delta": { "copy-baseline": "" },
                "objects": {
                    "info": {
                        "alternates": format!("{}\n", util::path!("/.dotfiles/.git/objects")),
                    },
                },
            },
            "name": name,
        })
    };
    let checkout = |name: &str| {
        serde_json::json!({
            ".dotfiles": {
                ".git": format!(
                    "gitdir: {}\n",
                    PathBuf::from(util::path!("/.dotfiles/.delta/clones"))
                        .join(name)
                        .join(".dotfiles.git")
                        .display()
                ),
            },
        })
    };
    fs.insert_tree(
        util::path!("/.dotfiles"),
        serde_json::json!({
            ".git": { "HEAD": "ref: refs/heads/main\n" },
            ".delta": {
                "clones": { "one": clone("one"), "two": clone("two"), "three": clone("three") },
                "worktrees": {
                    "one": checkout("one"),
                    "two": checkout("two"),
                    "three": checkout("three"),
                },
            },
        }),
    )
    .await;
    fs.insert_tree(util::path!("/other"), serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let legacy_key_path =
        |name: &str| PathBuf::from(util::path!("/.dotfiles/.delta/clones")).join(name);
    let checkout_path = |name: &str| {
        PathBuf::from(util::path!("/.dotfiles/.delta/worktrees"))
            .join(name)
            .join(".dotfiles")
    };
    for (session_id, folder_path, main_path, minute) in [
        ("one", checkout_path("one"), legacy_key_path("one"), 3),
        ("two", checkout_path("two"), legacy_key_path("two"), 2),
        (
            "container",
            legacy_key_path("two"),
            legacy_key_path("two"),
            1,
        ),
    ] {
        save_thread_metadata_with_main_paths(
            session_id,
            session_id,
            PathList::new(&[folder_path]),
            PathList::new(&[main_path]),
            chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, minute, 0).unwrap(),
            cx,
        );
    }
    let project = project::Project::test(fs.clone(), [Path::new(util::path!("/other"))], cx).await;
    let mut open_checkout_projects = Vec::new();
    for name in ["one", "three"] {
        let open_checkout_project =
            project::Project::test(fs.clone(), [checkout_path(name).as_path()], cx).await;
        open_checkout_project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        open_checkout_projects.push(open_checkout_project);
    }
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        for open_checkout_project in open_checkout_projects {
            multi_workspace.test_add_workspace(open_checkout_project, window, cx);
        }
        multi_workspace.restore_project_groups(
            ["one", "two", "three"]
                .map(|name| workspace::SerializedProjectGroupState {
                    key: ProjectGroupKey::new(None, PathList::new(&[legacy_key_path(name)])),
                    expanded: true,
                })
                .into(),
            cx,
        );
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "v [two]",
            "  two {.dotfiles}",
            "  container",
            "v [.dotfiles]",
            "  one {one}",
            "v [other]",
        ],
        "rows of an open checkout join its source and its unused old header goes; \
         rows of a closed checkout stay under their old header"
    );

    multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(
                &ProjectGroupKey::new(None, PathList::new(&[Path::new(util::path!("/.dotfiles"))])),
                window,
                cx,
            )
        })
        .await
        .unwrap();
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [two]", "  two {.dotfiles}", "  container", "v [other]"]
    );

    let checkout_project =
        project::Project::test(fs.clone(), [checkout_path("two").as_path()], cx).await;
    checkout_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(checkout_project, window, cx);
        multi_workspace.test_add_project_group(workspace::ProjectGroup {
            key: ProjectGroupKey::new(None, PathList::new(&[legacy_key_path("one")])),
            workspaces: Vec::new(),
            expanded: true,
        });
    });
    save_terminal_metadata_with_main_paths(
        "container terminal",
        PathList::new(&[legacy_key_path("one")]),
        PathList::new(&[legacy_key_path("one")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 4, 0).unwrap(),
        cx,
    );
    let entries_with_loaded_stores = updated_entries(&sidebar, cx);
    let mut entries_after_each_load = Vec::new();
    let mut legacy_groups_before_the_stores_load = Vec::new();
    for reload_thread_store in [true, false] {
        cx.update(|_window, cx| {
            if reload_thread_store {
                ThreadMetadataStore::init_global(cx);
            } else {
                TerminalThreadMetadataStore::init_global(cx);
            }
            sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
        });
        legacy_groups_before_the_stores_load.push(multi_workspace.read_with(
            cx,
            |multi_workspace, _| {
                ["one", "two"].map(|name| {
                    multi_workspace
                        .project_group_keys()
                        .contains(&ProjectGroupKey::new(
                            None,
                            PathList::new(&[legacy_key_path(name)]),
                        ))
                })
            },
        ));
        entries_after_each_load.push(updated_entries(&sidebar, cx));
    }
    assert_eq!(
        (
            legacy_groups_before_the_stores_load,
            entries_after_each_load,
        ),
        (
            vec![[true, true], [true, true]],
            vec![
                entries_with_loaded_stores.clone(),
                entries_with_loaded_stores
            ],
        ),
        "a store that has not loaded yet is not evidence that a group is unused"
    );
}

#[gpui::test]
async fn test_delta_checkout_groups_with_its_source(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let source_path = Path::new(util::path!("/repo"));
    let next_source_path = Path::new(util::path!("/next"));
    let first_clone_path = Path::new(util::path!("/repo/.delta/clones/abc/repo.git"));
    let first_checkout_path = Path::new(util::path!("/repo/.delta/worktrees/abc/repo"));
    let second_clone_path = Path::new(util::path!("/repo/.delta/clones/def/repo.git"));
    let second_checkout_path = Path::new(util::path!("/repo/.delta/worktrees/def/repo"));
    let delta_clone = || {
        serde_json::json!({
            "HEAD": "ref: refs/heads/feature\n",
            "config": "[core]\n\tbare = false\n",
            "delta": { "copy-baseline": "" },
            "objects": {
                "info": {
                    "alternates": format!("{}\n", util::path!("/repo/.git/objects")),
                },
            },
        })
    };
    fs.insert_tree(
        source_path,
        serde_json::json!({
            ".git": { "HEAD": "ref: refs/heads/main\n" },
            ".delta": {
                "clones": {
                    "abc": { "repo.git": delta_clone() },
                    "def": { "repo.git": delta_clone() },
                },
                "worktrees": {
                    "abc": {
                        "repo": { ".git": format!("gitdir: {}\n", first_clone_path.display()) },
                    },
                    "def": {
                        "repo": { ".git": format!("gitdir: {}\n", second_clone_path.display()) },
                    },
                },
            },
        }),
    )
    .await;
    fs.insert_tree(
        next_source_path,
        serde_json::json!({ ".git": { "HEAD": "ref: refs/heads/main\n" } }),
    )
    .await;
    save_thread_metadata_with_main_paths(
        "First",
        "First",
        PathList::new(&[first_checkout_path]),
        PathList::new(&[source_path]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );
    let source_project = project::Project::test(fs.clone(), [source_path], cx).await;
    let first_project = project::Project::test(fs.clone(), [first_checkout_path], cx).await;
    let second_project = project::Project::test(fs.clone(), [second_checkout_path], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(source_project, window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.retain_active_workspace(cx);
        multi_workspace.test_add_workspace(first_project, window, cx);
        multi_workspace.test_add_workspace(second_project, window, cx);
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let group_paths = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace
                .project_group_keys()
                .into_iter()
                .map(|key| key.path_list().clone())
                .collect::<Vec<_>>()
        })
    };
    let first_main_paths = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|_, cx| {
            ThreadMetadataStore::global(cx)
                .read(cx)
                .entries()
                .find(|thread| thread.display_title().as_ref() == "First")
                .map(|thread| thread.main_worktree_paths().paths().to_vec())
        })
    };

    let group_paths_with_source = group_paths(cx);
    let entries_with_source = visible_entries_as_strings(&sidebar, cx);
    let mut default_branch_cache_paths = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .worktree_default_branches
            .keys()
            .map(|key| key.path_list().paths().to_vec())
            .collect::<Vec<_>>()
    });
    default_branch_cache_paths.sort();
    let branch_name = |root_path: &Path| {
        format!(
            "origin/{}",
            root_path.to_string_lossy().replace(['/', '\\', ':'], "-")
        )
    };
    let default_branches = sidebar.update(cx, |sidebar, cx| {
        for repository_path in [source_path, first_clone_path, second_clone_path] {
            sidebar.worktree_default_branches.insert(
                ProjectGroupKey::new(None, PathList::new(&[repository_path])),
                DefaultBranchCache::Resolved(RemoteBranchName::parse(&branch_name(
                    repository_path,
                ))),
            );
        }
        let mut default_branches = multi_workspace
            .read(cx)
            .workspaces()
            .map(|workspace| {
                (
                    workspace.read(cx).root_paths(cx)[0].to_path_buf(),
                    sidebar
                        .worktree_default_branch(workspace, cx)
                        .map(|branch| branch.display_name()),
                )
            })
            .collect::<Vec<_>>();
        default_branches.sort();
        default_branches
    });
    let mut menu_labels = cx.update(|_, cx| {
        multi_workspace
            .read(cx)
            .workspaces()
            .flat_map(|workspace| workspace_menu_worktree_labels(workspace, cx))
            .map(|label| label.primary_name.to_string())
            .collect::<Vec<_>>()
    });
    menu_labels.sort();

    fs.insert_file(
        first_clone_path.join("objects/info/alternates"),
        format!("{}\n", util::path!("/next/.git/objects")).into_bytes(),
    )
    .await;
    let group_paths_with_next_source = group_paths(cx);
    let first_main_paths_with_next_source = first_main_paths(cx);
    fs.remove_file(
        &first_clone_path.join("delta/copy-baseline"),
        fs::RemoveOptions::default(),
    )
    .await
    .unwrap();

    assert_eq!(
        (
            group_paths_with_source,
            entries_with_source,
            default_branch_cache_paths,
            default_branches,
            menu_labels,
            group_paths_with_next_source,
            first_main_paths_with_next_source,
            group_paths(cx),
            first_main_paths(cx),
        ),
        (
            vec![PathList::new(&[source_path])],
            vec!["v [repo]".to_string(), "  First {abc}".to_string()],
            vec![
                vec![source_path.to_path_buf()],
                vec![first_clone_path.to_path_buf()],
                vec![second_clone_path.to_path_buf()],
            ],
            vec![
                (source_path.to_path_buf(), Some(branch_name(source_path))),
                (
                    first_checkout_path.to_path_buf(),
                    Some(branch_name(first_clone_path)),
                ),
                (
                    second_checkout_path.to_path_buf(),
                    Some(branch_name(second_clone_path)),
                ),
            ],
            vec!["abc".to_string(), "def".to_string(), "main".to_string()],
            vec![
                PathList::new(&[source_path]),
                PathList::new(&[next_source_path]),
            ],
            Some(vec![next_source_path.to_path_buf()]),
            vec![
                PathList::new(&[source_path]),
                PathList::new(&[first_clone_path]),
            ],
            Some(vec![first_clone_path.to_path_buf()]),
        )
    );
}

#[gpui::test]
async fn test_non_archive_thread_paths_migrate_on_worktree_add_and_remove(cx: &mut TestAppContext) {
    // Historical threads (not open in any agent panel) should have their
    // worktree paths updated when a folder is added to or removed from the
    // project.
    let (_fs, project) = init_multi_project_test(&["/project-a", "/project-b"], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Save two threads directly into the metadata store (not via the agent
    // panel), so they are purely historical — no open views hold them.
    // Use different timestamps so sort order is deterministic.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("hist-1")),
        Some("Historical 1".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("hist-2")),
        Some("Historical 2".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 1).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();
    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    // Sanity-check: both threads exist under the initial key [/project-a].
    let old_key_paths = PathList::new(&[PathBuf::from("/project-a")]);
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert_eq!(
            store
                .entries_for_main_worktree_path(&old_key_paths, None)
                .count(),
            2,
            "should have 2 historical threads under old key before worktree add"
        );
    });

    // Add a second worktree to the project.
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    // The historical threads should now be indexed under the new combined
    // key [/project-a, /project-b].
    let new_key_paths = PathList::new(&[PathBuf::from("/project-a"), PathBuf::from("/project-b")]);
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert_eq!(
            store
                .entries_for_main_worktree_path(&old_key_paths, None)
                .count(),
            0,
            "should have 0 historical threads under old key after worktree add"
        );
        assert_eq!(
            store
                .entries_for_main_worktree_path(&new_key_paths, None)
                .count(),
            2,
            "should have 2 historical threads under new key after worktree add"
        );
    });

    // Sidebar should show threads under the new header.
    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "v [project-a, project-b]",
            "  Historical 2",
            "  Historical 1",
        ]
    );

    // Now remove the second worktree.
    let worktree_id = project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .find(|wt| wt.read(cx).abs_path().as_ref() == Path::new("/project-b"))
            .map(|wt| wt.read(cx).id())
            .expect("should find project-b worktree")
    });
    project.update(cx, |project, cx| {
        project.remove_worktree(worktree_id, cx);
    });
    cx.run_until_parked();

    // Historical threads should migrate back to the original key.
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert_eq!(
            store
                .entries_for_main_worktree_path(&new_key_paths, None)
                .count(),
            0,
            "should have 0 historical threads under new key after worktree remove"
        );
        assert_eq!(
            store
                .entries_for_main_worktree_path(&old_key_paths, None)
                .count(),
            2,
            "should have 2 historical threads under old key after worktree remove"
        );
    });

    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec!["v [project-a]", "  Historical 2", "  Historical 1",]
    );
}

#[gpui::test]
async fn test_worktree_add_only_regroups_threads_for_changed_workspace(cx: &mut TestAppContext) {
    // When two workspaces share the same project group (same main path)
    // but have different folder paths (main repo vs linked worktree),
    // adding a worktree to the main workspace should regroup only that
    // workspace and its threads into the new project group. Threads for the
    // linked worktree workspace should remain under the original group.
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        set_max_idle_retained_threads(1, cx);
        ThreadStore::init_global(cx);
        ThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        prompt_store::init(cx);
    });

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project", serde_json::json!({ ".git": {}, "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ ".git": {}, "src": {} }))
        .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature"),
            ref_name: Some("refs/heads/feature".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Workspace A: main repo at /project.
    let main_project =
        project::Project::test(fs.clone() as Arc<dyn fs::Fs>, ["/project".as_ref()], cx).await;
    // Workspace B: linked worktree of the same repo (same group, different folder).
    let worktree_project =
        project::Project::test(fs.clone() as Arc<dyn fs::Fs>, ["/wt-feature".as_ref()], cx).await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx);
    });
    cx.run_until_parked();

    // Save a thread for each workspace's folder paths.
    let time_main = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 1).unwrap();
    let time_wt = chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 2).unwrap();
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-main")),
        Some("Main Thread".into()),
        time_main,
        Some(time_main),
        None,
        &main_project,
        cx,
    );
    save_thread_metadata(
        acp::SessionId::new(Arc::from("thread-wt")),
        Some("Worktree Thread".into()),
        time_wt,
        Some(time_wt),
        None,
        &worktree_project,
        cx,
    );
    cx.run_until_parked();

    let folder_paths_main = PathList::new(&[PathBuf::from("/project")]);
    let folder_paths_wt = PathList::new(&[PathBuf::from("/wt-feature")]);

    // Sanity-check: each thread is indexed under its own folder paths, but
    // both appear under the shared sidebar group keyed by the main worktree.
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert_eq!(
            store.entries_for_path(&folder_paths_main, None).count(),
            1,
            "one thread under [/project]"
        );
        assert_eq!(
            store.entries_for_path(&folder_paths_wt, None).count(),
            1,
            "one thread under [/wt-feature]"
        );
    });
    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "v [project]",
            "  Worktree Thread {wt-feature}",
            "  Main Thread",
        ]
    );

    // Add /project-b to the main project only.
    main_project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    // Main Thread (folder paths [/project]) should be regrouped to
    // [/project, /project-b]. Worktree Thread should remain under the
    // original [/project] group.
    let folder_paths_main_b =
        PathList::new(&[PathBuf::from("/project"), PathBuf::from("/project-b")]);
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx).read(cx);
        assert_eq!(
            store.entries_for_path(&folder_paths_main, None).count(),
            0,
            "main thread should no longer be under old folder paths [/project]"
        );
        assert_eq!(
            store.entries_for_path(&folder_paths_main_b, None).count(),
            1,
            "main thread should now be under [/project, /project-b]"
        );
        assert_eq!(
            store.entries_for_path(&folder_paths_wt, None).count(),
            1,
            "worktree thread should remain unchanged under [/wt-feature]"
        );
    });

    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    assert_eq!(
        visible_entries_as_strings(&sidebar, cx),
        vec![
            "v [project]",
            "  Worktree Thread {wt-feature}",
            "v [project, project-b]",
            "  Main Thread",
        ]
    );
}

#[gpui::test]
async fn test_linked_worktree_workspace_reachable_after_adding_worktree_to_project(
    cx: &mut TestAppContext,
) {
    // When a linked worktree is opened as its own workspace and then a new
    // folder is added to the main project group, the linked worktree
    // workspace must still be reachable from some sidebar entry.
    let (_fs, project) = init_multi_project_test(&["/my-project"], cx).await;
    let fs = _fs.clone();

    // Set up git worktree infrastructure.
    fs.insert_tree(
        "/my-project/.git/worktrees/wt-0",
        serde_json::json!({
            "commondir": "../../",
            "HEAD": "ref: refs/heads/wt-0",
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/wt-0",
        serde_json::json!({
            ".git": "gitdir: /my-project/.git/worktrees/wt-0",
            "src": {},
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/my-project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/wt-0"),
            ref_name: Some("refs/heads/wt-0".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    // Re-scan so the main project discovers the linked worktree.
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Open the linked worktree as its own workspace.
    let worktree_project = project::Project::test(
        fs.clone() as Arc<dyn fs::Fs>,
        ["/worktrees/wt-0".as_ref()],
        cx,
    )
    .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx);
    });
    cx.run_until_parked();

    // Both workspaces should be reachable.
    let workspace_count = multi_workspace.read_with(cx, |mw, _| mw.workspaces().count());
    assert_eq!(workspace_count, 2, "should have 2 workspaces");

    // Add a new folder to the main project, changing the project group key.
    fs.insert_tree(
        "/other-project",
        serde_json::json!({ ".git": {}, "src": {} }),
    )
    .await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/other-project", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, _window, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    // The linked worktree workspace must still be reachable.
    let entries = visible_entries_as_strings(&sidebar, cx);
    let mw_workspaces: Vec<_> = multi_workspace.read_with(cx, |mw, _| {
        mw.workspaces().map(|ws| ws.entity_id()).collect()
    });
    sidebar.read_with(cx, |sidebar, cx| {
        let multi_workspace = multi_workspace.read(cx);
        let reachable: std::collections::HashSet<gpui::EntityId> = sidebar
            .contents
            .entries
            .iter()
            .flat_map(|entry| entry.reachable_workspaces(multi_workspace, cx))
            .map(|ws| ws.entity_id())
            .collect();
        let all: std::collections::HashSet<gpui::EntityId> =
            mw_workspaces.iter().copied().collect();
        let unreachable = &all - &reachable;
        assert!(
            unreachable.is_empty(),
            "all workspaces should be reachable after adding folder; \
             unreachable: {:?}, entries: {:?}",
            unreachable,
            entries,
        );
    });
}

mod property_test {
    use super::*;
    use gpui::proptest::prelude::*;

    struct UnopenedWorktree {
        path: String,
        main_workspace_path: String,
    }

    struct TestState {
        fs: Arc<FakeFs>,
        thread_counter: u32,
        workspace_counter: u32,
        worktree_counter: u32,
        saved_thread_ids: Vec<acp::SessionId>,
        unopened_worktrees: Vec<UnopenedWorktree>,
    }

    impl TestState {
        fn new(fs: Arc<FakeFs>) -> Self {
            Self {
                fs,
                thread_counter: 0,
                workspace_counter: 1,
                worktree_counter: 0,
                saved_thread_ids: Vec::new(),
                unopened_worktrees: Vec::new(),
            }
        }

        fn next_metadata_only_thread_id(&mut self) -> acp::SessionId {
            let id = self.thread_counter;
            self.thread_counter += 1;
            acp::SessionId::new(Arc::from(format!("prop-thread-{id}")))
        }

        fn next_workspace_path(&mut self) -> String {
            let id = self.workspace_counter;
            self.workspace_counter += 1;
            format!("/prop-project-{id}")
        }

        fn next_worktree_name(&mut self) -> String {
            let id = self.worktree_counter;
            self.worktree_counter += 1;
            format!("wt-{id}")
        }
    }

    #[derive(Debug)]
    enum Operation {
        SaveThread { project_group_index: usize },
        SaveWorktreeThread { worktree_index: usize },
        ToggleAgentPanel,
        CreateDraftThread,
        AddProject { use_worktree: bool },
        ArchiveThread { index: usize },
        SwitchToThread { index: usize },
        SwitchToProjectGroup { index: usize },
        AddLinkedWorktree { project_group_index: usize },
        AddWorktreeToProject { project_group_index: usize },
        RemoveWorktreeFromProject { project_group_index: usize },
    }

    // Distribution (out of 24 slots):
    //   SaveThread:                5 slots (~21%)
    //   SaveWorktreeThread:        2 slots (~8%)
    //   ToggleAgentPanel:          1 slot  (~4%)
    //   CreateDraftThread:         1 slot  (~4%)
    //   AddProject:                1 slot  (~4%)
    //   ArchiveThread:             2 slots (~8%)
    //   SwitchToThread:            2 slots (~8%)
    //   SwitchToProjectGroup:      2 slots (~8%)
    //   AddLinkedWorktree:         4 slots (~17%)
    //   AddWorktreeToProject:      2 slots (~8%)
    //   RemoveWorktreeFromProject: 2 slots (~8%)
    const DISTRIBUTION_SLOTS: u32 = 24;

    impl TestState {
        fn generate_operation(&self, raw: u32, project_group_count: usize) -> Operation {
            let extra = (raw / DISTRIBUTION_SLOTS) as usize;

            match raw % DISTRIBUTION_SLOTS {
                0..=4 => Operation::SaveThread {
                    project_group_index: extra % project_group_count,
                },
                5..=6 if !self.unopened_worktrees.is_empty() => Operation::SaveWorktreeThread {
                    worktree_index: extra % self.unopened_worktrees.len(),
                },
                5..=6 => Operation::SaveThread {
                    project_group_index: extra % project_group_count,
                },
                7 => Operation::ToggleAgentPanel,
                8 => Operation::CreateDraftThread,
                9 => Operation::AddProject {
                    use_worktree: !self.unopened_worktrees.is_empty(),
                },
                10..=11 if !self.saved_thread_ids.is_empty() => Operation::ArchiveThread {
                    index: extra % self.saved_thread_ids.len(),
                },
                10..=11 => Operation::AddProject {
                    use_worktree: !self.unopened_worktrees.is_empty(),
                },
                12..=13 if !self.saved_thread_ids.is_empty() => Operation::SwitchToThread {
                    index: extra % self.saved_thread_ids.len(),
                },
                12..=13 => Operation::SwitchToProjectGroup {
                    index: extra % project_group_count,
                },
                14..=15 => Operation::SwitchToProjectGroup {
                    index: extra % project_group_count,
                },
                16..=19 if project_group_count > 0 => Operation::AddLinkedWorktree {
                    project_group_index: extra % project_group_count,
                },
                16..=19 => Operation::SaveThread {
                    project_group_index: extra % project_group_count,
                },
                20..=21 if project_group_count > 0 => Operation::AddWorktreeToProject {
                    project_group_index: extra % project_group_count,
                },
                20..=21 => Operation::SaveThread {
                    project_group_index: extra % project_group_count,
                },
                22..=23 if project_group_count > 0 => Operation::RemoveWorktreeFromProject {
                    project_group_index: extra % project_group_count,
                },
                22..=23 => Operation::SaveThread {
                    project_group_index: extra % project_group_count,
                },
                _ => unreachable!(),
            }
        }
    }

    fn save_thread_to_path_with_main(
        state: &mut TestState,
        path_list: PathList,
        main_worktree_paths: PathList,
        cx: &mut gpui::VisualTestContext,
    ) {
        let session_id = state.next_metadata_only_thread_id();
        let title: SharedString = format!("Thread {}", session_id).into();
        let updated_at = chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 1, 1, 0, 0, 0)
            .unwrap()
            + chrono::Duration::seconds(state.thread_counter as i64);
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(session_id),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some(title),
            title_override: None,
            updated_at,
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_path_lists(main_worktree_paths, path_list).unwrap(),
            archived: false,
            remote_connection: None,
        };
        cx.update(|_, cx| {
            ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx))
        });
        cx.run_until_parked();
    }

    async fn perform_operation(
        operation: Operation,
        state: &mut TestState,
        multi_workspace: &Entity<MultiWorkspace>,
        sidebar: &Entity<Sidebar>,
        cx: &mut gpui::VisualTestContext,
    ) {
        match operation {
            Operation::SaveThread {
                project_group_index,
            } => {
                // Find a workspace for this project group and create a real
                // thread via its agent panel.
                let (workspace, project) = multi_workspace.read_with(cx, |mw, cx| {
                    let keys = mw.project_group_keys();
                    let key = &keys[project_group_index];
                    let ws = mw
                        .workspaces_for_project_group(key, cx)
                        .next()
                        .cloned()
                        .unwrap_or_else(|| mw.workspace().clone());
                    let project = ws.read(cx).project().clone();
                    (ws, project)
                });

                let panel =
                    workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx));
                if let Some(panel) = panel {
                    let agent_id = AgentId::new(format!("prop-agent-{}", state.thread_counter));
                    let connection = StubAgentConnection::new().with_agent_id(agent_id.clone());
                    open_thread_with_custom_connection(&panel, connection.clone(), cx);
                    let thread_id = active_thread_id(&panel, cx);
                    let session_id = active_session_id(&panel, cx);
                    // Make the thread non-draft without exercising the prompt
                    // send path; these invariants are about sidebar state.
                    cx.update(|_, cx| {
                        connection.send_update(
                            session_id.clone(),
                            acp_v1::SessionUpdate::AgentMessageChunk(acp_v1::ContentChunk::new(
                                "Done".into(),
                            )),
                            cx,
                        );
                    });
                    cx.run_until_parked();
                    state.saved_thread_ids.push(session_id.clone());

                    let title: SharedString = format!("Thread {}", state.thread_counter).into();
                    state.thread_counter += 1;
                    let updated_at =
                        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 1, 1, 0, 0, 0)
                            .unwrap()
                            + chrono::Duration::seconds(state.thread_counter as i64);
                    let metadata = cx.update(|_, cx| ThreadMetadata {
                        thread_id,
                        session_id: Some(session_id),
                        agent_id,
                        title: Some(title),
                        title_override: None,
                        updated_at,
                        created_at: None,
                        interacted_at: None,
                        worktree_paths: project.read(cx).worktree_paths(cx),
                        archived: false,
                        remote_connection: project.read(cx).remote_connection_options(cx).cloned(),
                    });
                    cx.update(|_, cx| {
                        ThreadMetadataStore::global(cx)
                            .update(cx, |store, cx| store.save(metadata, cx))
                    });
                    cx.run_until_parked();
                }
            }
            Operation::SaveWorktreeThread { worktree_index } => {
                let worktree = &state.unopened_worktrees[worktree_index];
                let path_list = PathList::new(&[std::path::PathBuf::from(&worktree.path)]);
                let main_worktree_paths =
                    PathList::new(&[std::path::PathBuf::from(&worktree.main_workspace_path)]);
                save_thread_to_path_with_main(state, path_list, main_worktree_paths, cx);
            }

            Operation::ToggleAgentPanel => {
                let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
                let panel_open =
                    workspace.read_with(cx, |_, cx| AgentPanel::is_visible(&workspace, cx));
                workspace.update_in(cx, |workspace, window, cx| {
                    if panel_open {
                        workspace.close_panel::<AgentPanel>(window, cx);
                    } else {
                        workspace.open_panel::<AgentPanel>(window, cx);
                    }
                });
            }
            Operation::CreateDraftThread => {
                let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
                let panel =
                    workspace.read_with(cx, |workspace, cx| workspace.panel::<AgentPanel>(cx));
                if let Some(panel) = panel {
                    panel.update_in(cx, |panel, window, cx| {
                        panel.new_thread(&NewThread, window, cx);
                    });
                    cx.run_until_parked();
                }
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.focus_panel::<AgentPanel>(window, cx);
                });
            }
            Operation::AddProject { use_worktree } => {
                let path = if use_worktree {
                    // Open an existing linked worktree as a project (simulates Cmd+O
                    // on a worktree directory).
                    state.unopened_worktrees.remove(0).path
                } else {
                    // Create a brand new project.
                    let path = state.next_workspace_path();
                    state
                        .fs
                        .insert_tree(
                            &path,
                            serde_json::json!({
                                ".git": {},
                                "src": {},
                            }),
                        )
                        .await;
                    path
                };
                let project = project::Project::test(
                    state.fs.clone() as Arc<dyn fs::Fs>,
                    [path.as_ref()],
                    cx,
                )
                .await;
                project.update(cx, |p, cx| p.git_scans_complete(cx)).await;
                multi_workspace.update_in(cx, |mw, window, cx| {
                    mw.test_add_workspace(project.clone(), window, cx)
                });
            }

            Operation::ArchiveThread { index } => {
                let session_id = state.saved_thread_ids[index].clone();
                sidebar.update_in(cx, |sidebar: &mut Sidebar, window, cx| {
                    sidebar.archive_thread(&session_id, window, cx);
                });
                cx.run_until_parked();
                state.saved_thread_ids.remove(index);
            }
            Operation::SwitchToThread { index } => {
                let session_id = state.saved_thread_ids[index].clone();
                // Find the thread's position in the sidebar entries and select it.
                let thread_index = sidebar.read_with(cx, |sidebar, _| {
                    sidebar.contents.entries.iter().position(|entry| {
                        matches!(
                            entry,
                            ListEntry::Thread(t) if t.metadata.session_id.as_ref() == Some(&session_id)
                        )
                    })
                });
                if let Some(ix) = thread_index {
                    sidebar.update_in(cx, |sidebar, window, cx| {
                        sidebar.selection = Some(ix);
                        sidebar.confirm(&Confirm, window, cx);
                    });
                    cx.run_until_parked();
                }
            }
            Operation::SwitchToProjectGroup { index } => {
                let workspace = multi_workspace.read_with(cx, |mw, cx| {
                    let keys = mw.project_group_keys();
                    let key = &keys[index];
                    mw.workspaces_for_project_group(key, cx)
                        .next()
                        .cloned()
                        .unwrap_or_else(|| mw.workspace().clone())
                });
                multi_workspace.update_in(cx, |mw, window, cx| {
                    mw.activate(workspace, None, window, cx);
                });
            }
            Operation::AddLinkedWorktree {
                project_group_index,
            } => {
                // Get the main worktree path from the project group key.
                let main_path = multi_workspace.read_with(cx, |mw, _| {
                    let keys = mw.project_group_keys();
                    let key = &keys[project_group_index];
                    key.path_list()
                        .paths()
                        .first()
                        .unwrap()
                        .to_string_lossy()
                        .to_string()
                });
                let dot_git = format!("{}/.git", main_path);
                let worktree_name = state.next_worktree_name();
                let worktree_path = format!("/worktrees/{}", worktree_name);

                state.fs
                    .insert_tree(
                        &worktree_path,
                        serde_json::json!({
                            ".git": format!("gitdir: {}/.git/worktrees/{}", main_path, worktree_name),
                            "src": {},
                        }),
                    )
                    .await;

                // Also create the worktree metadata dir inside the main repo's .git
                state
                    .fs
                    .insert_tree(
                        &format!("{}/.git/worktrees/{}", main_path, worktree_name),
                        serde_json::json!({
                            "commondir": "../../",
                            "HEAD": format!("ref: refs/heads/{}", worktree_name),
                        }),
                    )
                    .await;

                let dot_git_path = std::path::Path::new(&dot_git);
                let worktree_pathbuf = std::path::PathBuf::from(&worktree_path);
                state
                    .fs
                    .add_linked_worktree_for_repo(
                        dot_git_path,
                        false,
                        git::repository::Worktree {
                            path: worktree_pathbuf,
                            ref_name: Some(format!("refs/heads/{}", worktree_name).into()),
                            sha: "aaa".into(),
                            is_main: false,
                            is_bare: false,
                        },
                    )
                    .await;

                // Re-scan the main workspace's project so it discovers the new worktree.
                let main_workspace = multi_workspace.read_with(cx, |mw, cx| {
                    let keys = mw.project_group_keys();
                    let key = &keys[project_group_index];
                    mw.workspaces_for_project_group(key, cx)
                        .next()
                        .cloned()
                        .unwrap()
                });
                let main_project = main_workspace.read_with(cx, |ws, _| ws.project().clone());
                main_project
                    .update(cx, |p, cx| p.git_scans_complete(cx))
                    .await;

                state.unopened_worktrees.push(UnopenedWorktree {
                    path: worktree_path,
                    main_workspace_path: main_path.clone(),
                });
            }
            Operation::AddWorktreeToProject {
                project_group_index,
            } => {
                let workspace = multi_workspace.read_with(cx, |mw, cx| {
                    let keys = mw.project_group_keys();
                    let key = &keys[project_group_index];
                    mw.workspaces_for_project_group(key, cx).next().cloned()
                });
                let Some(workspace) = workspace else { return };
                let project = workspace.read_with(cx, |ws, _| ws.project().clone());

                let new_path = state.next_workspace_path();
                state
                    .fs
                    .insert_tree(&new_path, serde_json::json!({ ".git": {}, "src": {} }))
                    .await;

                let result = project
                    .update(cx, |project, cx| {
                        project.find_or_create_worktree(&new_path, true, cx)
                    })
                    .await;
                if result.is_err() {
                    return;
                }
                cx.run_until_parked();
            }
            Operation::RemoveWorktreeFromProject {
                project_group_index,
            } => {
                let workspace = multi_workspace.read_with(cx, |mw, cx| {
                    let keys = mw.project_group_keys();
                    let key = &keys[project_group_index];
                    mw.workspaces_for_project_group(key, cx).next().cloned()
                });
                let Some(workspace) = workspace else { return };
                let project = workspace.read_with(cx, |ws, _| ws.project().clone());

                let worktree_count = project.read_with(cx, |p, cx| p.visible_worktrees(cx).count());
                if worktree_count <= 1 {
                    return;
                }

                let worktree_id = project.read_with(cx, |p, cx| {
                    p.visible_worktrees(cx).last().map(|wt| wt.read(cx).id())
                });
                if let Some(worktree_id) = worktree_id {
                    project.update(cx, |project, cx| {
                        project.remove_worktree(worktree_id, cx);
                    });
                    cx.run_until_parked();
                }
            }
        }
    }

    fn update_sidebar(sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext) {
        sidebar.update_in(cx, |sidebar, _window, cx| {
            if let Some(mw) = sidebar.multi_workspace.upgrade() {
                mw.update(cx, |mw, _cx| mw.test_expand_all_groups());
            }
            sidebar.update_entries(cx);
        });
    }

    fn validate_sidebar_properties(sidebar: &Sidebar, cx: &App) -> anyhow::Result<()> {
        verify_every_group_in_multiworkspace_is_shown(sidebar, cx)?;
        verify_no_duplicate_threads(sidebar)?;
        verify_all_threads_are_shown(sidebar, cx)?;
        verify_active_state_matches_current_workspace(sidebar, cx)?;
        verify_all_workspaces_are_reachable(sidebar, cx)?;
        verify_workspace_group_key_integrity(sidebar, cx)?;
        Ok(())
    }

    fn verify_no_duplicate_threads(sidebar: &Sidebar) -> anyhow::Result<()> {
        let mut seen: HashSet<acp::SessionId> = HashSet::default();
        let mut duplicates: Vec<(acp::SessionId, String)> = Vec::new();

        for entry in &sidebar.contents.entries {
            if let Some(session_id) = entry.session_id() {
                if !seen.insert(session_id.clone()) {
                    let title = match entry {
                        ListEntry::Thread(thread) => thread.metadata.display_title().to_string(),
                        _ => "<unknown>".to_string(),
                    };
                    duplicates.push((session_id.clone(), title));
                }
            }
        }

        anyhow::ensure!(
            duplicates.is_empty(),
            "threads appear more than once in sidebar: {:?}",
            duplicates,
        );
        Ok(())
    }

    fn verify_every_group_in_multiworkspace_is_shown(
        sidebar: &Sidebar,
        cx: &App,
    ) -> anyhow::Result<()> {
        let Some(multi_workspace) = sidebar.multi_workspace.upgrade() else {
            anyhow::bail!("sidebar should still have an associated multi-workspace");
        };

        let mw = multi_workspace.read(cx);

        // Every project group key in the multi-workspace that has a
        // non-empty path list should appear as a ProjectHeader in the
        // sidebar.
        let all_keys = mw.project_group_keys();
        let expected_keys: HashSet<&ProjectGroupKey> = all_keys
            .iter()
            .filter(|k| !k.path_list().paths().is_empty())
            .collect();

        let sidebar_keys: HashSet<&ProjectGroupKey> = sidebar
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::ProjectHeader { key, .. } => Some(key),
                _ => None,
            })
            .collect();

        let missing = &expected_keys - &sidebar_keys;
        let stray = &sidebar_keys - &expected_keys;

        anyhow::ensure!(
            missing.is_empty() && stray.is_empty(),
            "sidebar project groups don't match multi-workspace.\n\
             Only in multi-workspace (missing): {:?}\n\
             Only in sidebar (stray): {:?}",
            missing,
            stray,
        );

        Ok(())
    }

    fn verify_all_threads_are_shown(sidebar: &Sidebar, cx: &App) -> anyhow::Result<()> {
        let Some(multi_workspace) = sidebar.multi_workspace.upgrade() else {
            anyhow::bail!("sidebar should still have an associated multi-workspace");
        };
        let workspaces = multi_workspace
            .read(cx)
            .workspaces()
            .cloned()
            .collect::<Vec<_>>();
        let thread_store = ThreadMetadataStore::global(cx);

        let sidebar_thread_ids: HashSet<acp::SessionId> = sidebar
            .contents
            .entries
            .iter()
            .filter_map(|entry| entry.session_id().cloned())
            .collect();

        let mut metadata_thread_ids: HashSet<acp::SessionId> = HashSet::default();

        // Query using the same approach as the sidebar: iterate project
        // group keys, then do main + legacy queries per group.
        let mw = multi_workspace.read(cx);
        let mut workspaces_by_group: HashMap<ProjectGroupKey, Vec<Entity<Workspace>>> =
            HashMap::default();
        for workspace in &workspaces {
            let key = workspace.read(cx).project_group_key(cx);
            workspaces_by_group
                .entry(key)
                .or_default()
                .push(workspace.clone());
        }

        for group_key in mw.project_group_keys() {
            let path_list = group_key.path_list().clone();
            if path_list.paths().is_empty() {
                continue;
            }

            let group_workspaces = workspaces_by_group
                .get(&group_key)
                .map(|ws| ws.as_slice())
                .unwrap_or_default();

            // Main code path queries (run for all groups, even without workspaces).
            // Skip drafts (session_id: None) — they are not shown in the
            // sidebar entries.
            for metadata in thread_store
                .read(cx)
                .entries_for_main_worktree_path(&path_list, None)
            {
                if let Some(sid) = metadata.session_id.clone() {
                    metadata_thread_ids.insert(sid);
                }
            }
            for metadata in thread_store.read(cx).entries_for_path(&path_list, None) {
                if let Some(sid) = metadata.session_id.clone() {
                    metadata_thread_ids.insert(sid);
                }
            }

            // Legacy: per-workspace queries for different root paths.
            let covered_paths: HashSet<std::path::PathBuf> = group_workspaces
                .iter()
                .flat_map(|ws| {
                    ws.read(cx)
                        .root_paths(cx)
                        .into_iter()
                        .map(|p| p.to_path_buf())
                })
                .collect();

            for workspace in group_workspaces {
                let ws_path_list = workspace_path_list(workspace, cx);
                if ws_path_list != path_list {
                    for metadata in thread_store.read(cx).entries_for_path(&ws_path_list, None) {
                        if let Some(sid) = metadata.session_id.clone() {
                            metadata_thread_ids.insert(sid);
                        }
                    }
                }
            }

            for workspace in group_workspaces {
                for snapshot in root_repository_snapshots(workspace, cx) {
                    let Some(main_worktree_abs_path) = snapshot.main_worktree_abs_path() else {
                        continue;
                    };
                    let repo_path_list = PathList::new(&[main_worktree_abs_path.to_path_buf()]);
                    if repo_path_list != path_list {
                        continue;
                    }
                    for linked_worktree in snapshot.linked_worktrees() {
                        if covered_paths.contains(&*linked_worktree.path) {
                            continue;
                        }
                        let worktree_path_list =
                            PathList::new(std::slice::from_ref(&linked_worktree.path));
                        for metadata in thread_store
                            .read(cx)
                            .entries_for_path(&worktree_path_list, None)
                        {
                            if let Some(sid) = metadata.session_id.clone() {
                                metadata_thread_ids.insert(sid);
                            }
                        }
                    }
                }
            }
        }

        anyhow::ensure!(
            sidebar_thread_ids == metadata_thread_ids,
            "sidebar threads don't match metadata store: sidebar has {:?}, store has {:?}",
            sidebar_thread_ids,
            metadata_thread_ids,
        );
        Ok(())
    }

    fn verify_active_state_matches_current_workspace(
        sidebar: &Sidebar,
        cx: &App,
    ) -> anyhow::Result<()> {
        let Some(multi_workspace) = sidebar.multi_workspace.upgrade() else {
            anyhow::bail!("sidebar should still have an associated multi-workspace");
        };

        let active_workspace = multi_workspace.read(cx).workspace();

        // 1. active_entry should be Some when the panel has content.
        //    It may be None when the panel is uninitialized (no drafts,
        //    no threads), which is fine.
        //    It may also temporarily point at a different workspace
        //    when the workspace just changed and the new panel has no
        //    content yet.
        let panel = active_workspace.read(cx).panel::<AgentPanel>(cx).unwrap();
        let panel_has_content = panel.read(cx).active_thread_id(cx).is_some()
            || panel.read(cx).active_conversation_view().is_some()
            || panel.read(cx).active_terminal_id().is_some();

        let Some(entry) = sidebar.active_entry.as_ref() else {
            if panel_has_content {
                anyhow::bail!("active_entry is None but panel has content");
            }
            return Ok(());
        };

        // If the entry workspace doesn't match the active workspace
        // and the panel has no content, this is a transient state that
        // will resolve when the panel gets content.
        if entry.workspace().entity_id() != active_workspace.entity_id() && !panel_has_content {
            return Ok(());
        }

        // 2. The entry's workspace must agree with the multi-workspace's
        //    active workspace.
        anyhow::ensure!(
            entry.workspace().entity_id() == active_workspace.entity_id(),
            "active_entry workspace ({:?}) != active workspace ({:?})",
            entry.workspace().entity_id(),
            active_workspace.entity_id(),
        );

        // 3. The entry must match the agent panel's current state.
        if panel.read(cx).active_thread_id(cx).is_some() {
            anyhow::ensure!(
                matches!(entry, ActiveEntry::Thread { .. }),
                "panel shows a tracked draft but active_entry is {:?}",
                entry,
            );
        } else if let Some(thread_id) = panel
            .read(cx)
            .active_conversation_view()
            .map(|cv| cv.read(cx).parent_id())
        {
            anyhow::ensure!(
                matches!(entry, ActiveEntry::Thread { thread_id: tid, .. } if *tid == thread_id),
                "panel has thread {:?} but active_entry is {:?}",
                thread_id,
                entry,
            );
        }

        // 4. Exactly one entry in sidebar contents must be uniquely
        //    identified by the active_entry — unless the panel is showing
        //    the new-draft slot (which is represented by the + button's
        //    active state rather than a sidebar row) or nothing at all.
        // Active terminals must still match a row, so don't treat the absence
        // of a conversation view as "new-draft" when a terminal is active.
        let hidden_from_sidebar = panel.read(cx).active_terminal_id().is_none()
            && (panel.read(cx).active_view_is_new_draft(cx)
                || panel.read(cx).active_conversation_view().is_none());
        if hidden_from_sidebar {
            return Ok(());
        }
        let matching_count = sidebar
            .contents
            .entries
            .iter()
            .filter(|e| entry.matches_entry(e))
            .count();
        if matching_count != 1 {
            let thread_entries: Vec<_> = sidebar
                .contents
                .entries
                .iter()
                .filter_map(|e| match e {
                    ListEntry::Thread(t) => Some(format!(
                        "tid={:?} sid={:?}",
                        t.metadata.thread_id, t.metadata.session_id
                    )),
                    _ => None,
                })
                .collect();
            let store = agent_ui::thread_metadata_store::ThreadMetadataStore::global(cx).read(cx);
            let store_entries: Vec<_> = store
                .entries()
                .map(|m| {
                    format!(
                        "tid={:?} sid={:?} archived={} paths={:?}",
                        m.thread_id,
                        m.session_id,
                        m.archived,
                        m.folder_paths()
                    )
                })
                .collect();
            anyhow::bail!(
                "expected exactly 1 sidebar entry matching active_entry {:?}, found {}. sidebar threads: {:?}. store: {:?}",
                entry,
                matching_count,
                thread_entries,
                store_entries,
            );
        }

        Ok(())
    }

    /// Every workspace in the multi-workspace should be "reachable" from
    /// the sidebar — meaning there is at least one entry (thread, draft,
    /// new-thread, or project header) that, when clicked, would activate
    /// that workspace.
    fn verify_all_workspaces_are_reachable(sidebar: &Sidebar, cx: &App) -> anyhow::Result<()> {
        let Some(multi_workspace) = sidebar.multi_workspace.upgrade() else {
            anyhow::bail!("sidebar should still have an associated multi-workspace");
        };

        let multi_workspace = multi_workspace.read(cx);

        let reachable_workspaces: HashSet<gpui::EntityId> = sidebar
            .contents
            .entries
            .iter()
            .flat_map(|entry| entry.reachable_workspaces(multi_workspace, cx))
            .map(|ws| ws.entity_id())
            .collect();

        let all_workspace_ids: HashSet<gpui::EntityId> = multi_workspace
            .workspaces()
            .map(|ws| ws.entity_id())
            .collect();

        let unreachable = &all_workspace_ids - &reachable_workspaces;

        anyhow::ensure!(
            unreachable.is_empty(),
            "The following workspaces are not reachable from any sidebar entry: {:?}",
            unreachable,
        );

        Ok(())
    }

    fn verify_workspace_group_key_integrity(sidebar: &Sidebar, cx: &App) -> anyhow::Result<()> {
        let Some(multi_workspace) = sidebar.multi_workspace.upgrade() else {
            anyhow::bail!("sidebar should still have an associated multi-workspace");
        };
        multi_workspace
            .read(cx)
            .assert_project_group_key_integrity(cx)
    }

    #[gpui::property_test(config = ProptestConfig {
        cases: 20,
        ..Default::default()
    })]
    async fn test_sidebar_invariants(
        #[strategy = gpui::proptest::collection::vec(0u32..DISTRIBUTION_SLOTS * 10, 1..10)]
        raw_operations: Vec<u32>,
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT_PROPTEST_DB: AtomicUsize = AtomicUsize::new(0);

        let test_db_id = NEXT_PROPTEST_DB.fetch_add(1, Ordering::SeqCst);
        cx.update(|cx| {
            cx.set_global(TestTerminalMetadataDbName(format!(
                "PROPTEST_TERMINAL_THREAD_METADATA_{test_db_id}"
            )));
        });

        agent_ui::test_support::init_test(cx);
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            set_max_idle_retained_threads(1, cx);
            cx.set_global(agent_ui::thread_metadata_store::TestMetadataDbName(
                format!("PROPTEST_THREAD_METADATA_{test_db_id}"),
            ));

            ThreadStore::init_global(cx);
            ThreadMetadataStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            prompt_store::init(cx);

            // Auto-add an AgentPanel to every workspace so that implicitly
            // created workspaces (e.g. from thread activation) also have one.
            cx.observe_new(
                |workspace: &mut Workspace,
                 window: Option<&mut Window>,
                 cx: &mut gpui::Context<Workspace>| {
                    if let Some(window) = window {
                        let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
                        workspace.add_panel(panel, window, cx);
                    }
                },
            )
            .detach();
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/my-project",
            serde_json::json!({
                ".git": {},
                "src": {},
            }),
        )
        .await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project =
            project::Project::test(fs.clone() as Arc<dyn fs::Fs>, ["/my-project".as_ref()], cx)
                .await;
        project.update(cx, |p, cx| p.git_scans_complete(cx)).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let sidebar = setup_sidebar(&multi_workspace, cx);

        let mut state = TestState::new(fs);
        let mut executed: Vec<String> = Vec::new();

        for &raw_op in &raw_operations {
            let project_group_count =
                multi_workspace.read_with(cx, |mw, _| mw.project_group_keys().len());
            let operation = state.generate_operation(raw_op, project_group_count);
            executed.push(format!("{:?}", operation));
            perform_operation(operation, &mut state, &multi_workspace, &sidebar, cx).await;
            cx.run_until_parked();

            update_sidebar(&sidebar, cx);
            cx.run_until_parked();

            let result =
                sidebar.read_with(cx, |sidebar, cx| validate_sidebar_properties(sidebar, cx));
            if let Err(err) = result {
                let log = executed.join("\n  ");
                panic!(
                    "Property violation after step {}:\n{err}\n\nOperations:\n  {log}",
                    executed.len(),
                );
            }
        }
    }
}

#[gpui::test]
async fn test_remote_project_integration_does_not_briefly_render_as_separate_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);

    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let app_state = cx.update(|cx| {
        let app_state = workspace::AppState::test(cx);
        workspace::init(app_state.clone(), cx);
        app_state
    });

    // Set up the remote server side.
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            "/project",
            serde_json::json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;
    server_fs.set_branch_name(Path::new("/project/.git"), Some("main"));

    // Create the linked worktree checkout path on the remote server,
    // but do not yet register it as a git-linked worktree. The real
    // regrouping update in this test should happen only after the
    // sidebar opens the closed remote thread.
    server_fs
        .insert_tree(
            "/project-wt-1",
            serde_json::json!({
                "src": { "main.rs": "fn main() {}" }
            }),
        )
        .await;

    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let (original_opts, server_session, _) = remote::RemoteClient::fake_server(cx, server_cx);

    server_cx.update(remote_server::HeadlessProject::init);
    let server_executor = server_cx.executor();
    let _headless = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session,
                fs: server_fs.clone(),
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor.clone())),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });

    // Connect the client side and build a remote project.
    let remote_client = remote::RemoteClient::connect_mock(original_opts.clone(), cx).await;
    let project = cx.update(|cx| {
        let project_client = client::Client::new(
            Arc::new(clock::FakeSystemClock::new()),
            http_client::FakeHttpClient::with_404_response(),
            cx,
        );
        let user_store = cx.new(|cx| client::UserStore::new(project_client.clone(), cx));
        project::Project::remote(
            remote_client,
            project_client,
            node_runtime::NodeRuntime::unavailable(),
            user_store,
            app_state.languages.clone(),
            app_state.fs.clone(),
            false,
            cx,
        )
    });

    // Open the remote worktree.
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/project"), true, cx)
        })
        .await
        .expect("should open remote worktree");
    cx.run_until_parked();

    // Verify the project is remote.
    project.read_with(cx, |project, cx| {
        assert!(!project.is_local(), "project should be remote");
        assert!(
            project.remote_connection_options(cx).is_some(),
            "project should have remote connection options"
        );
    });

    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));

    // Create MultiWorkspace with the remote project.
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    cx.run_until_parked();

    // Save a thread for the main remote workspace (folder_paths match
    // the open workspace, so it will be classified as Open).
    let main_thread_id = acp::SessionId::new(Arc::from("main-thread"));
    save_thread_metadata(
        main_thread_id.clone(),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    // Save a thread whose folder_paths point to a linked worktree path
    // that doesn't have an open workspace ("/project-wt-1"), but whose
    // main_worktree_paths match the project group key so it appears
    // in the sidebar under the same remote group. This simulates a
    // linked worktree workspace that was closed.
    let remote_thread_id = acp::SessionId::new(Arc::from("remote-thread"));
    let (main_worktree_paths, remote_connection) = project.read_with(cx, |p, cx| {
        (
            p.project_group_key(cx).path_list().clone(),
            p.remote_connection_options(cx).cloned(),
        )
    });
    cx.update(|_window, cx| {
        let metadata = ThreadMetadata {
            thread_id: ThreadId::new(),
            session_id: Some(remote_thread_id.clone()),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Worktree Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 1).unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_path_lists(
                main_worktree_paths,
                PathList::new(&[PathBuf::from("/project-wt-1")]),
            )
            .unwrap(),
            archived: false,
            remote_connection,
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = sidebar.contents.entries.iter().position(|entry| {
            matches!(
                entry,
                ListEntry::Thread(thread) if thread.metadata.session_id.as_ref() == Some(&remote_thread_id)
            )
        });
    });

    let saw_separate_project_header = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_separate_project_header_for_observer = saw_separate_project_header.clone();

    sidebar
        .update(cx, |_, cx| {
            cx.observe_self(move |sidebar, _cx| {
                let mut project_headers = sidebar.contents.entries.iter().filter_map(|entry| {
                    if let ListEntry::ProjectHeader { label, .. } = entry {
                        Some(label.as_ref())
                    } else {
                        None
                    }
                });

                let Some(project_header) = project_headers.next() else {
                    saw_separate_project_header_for_observer
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                };

                if project_header != "project" || project_headers.next().is_some() {
                    saw_separate_project_header_for_observer
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            })
        })
        .detach();

    multi_workspace.update(cx, |multi_workspace, cx| {
        let workspace = multi_workspace.workspace().clone();
        workspace.update(cx, |workspace: &mut Workspace, cx| {
            let remote_client = workspace
                .project()
                .read(cx)
                .remote_client()
                .expect("main remote project should have a remote client");
            remote_client.update(cx, |remote_client: &mut remote::RemoteClient, cx| {
                remote_client.force_server_not_running(cx);
            });
        });
    });
    cx.run_until_parked();

    let (server_session_2, connect_guard_2) =
        remote::RemoteClient::fake_server_with_opts(&original_opts, cx, server_cx);
    let _headless_2 = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session_2,
                fs: server_fs.clone(),
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor.clone())),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    drop(connect_guard_2);

    let window = cx.windows()[0];
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(Confirm.boxed_clone(), cx);
    })
    .unwrap();

    cx.run_until_parked();

    let new_workspace = multi_workspace.read_with(cx, |mw, _| {
        assert_eq!(
            mw.workspaces().count(),
            2,
            "confirming a closed remote thread should open a second workspace"
        );
        mw.workspaces()
            .find(|workspace| workspace.entity_id() != mw.workspace().entity_id())
            .unwrap()
            .clone()
    });

    server_fs
        .add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            true,
            git::repository::Worktree {
                path: PathBuf::from("/project-wt-1"),
                ref_name: Some("refs/heads/feature-wt".into()),
                sha: "abc123".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

    server_cx.run_until_parked();
    cx.run_until_parked();
    server_cx.run_until_parked();
    cx.run_until_parked();

    let entries_after_update = visible_entries_as_strings(&sidebar, cx);
    let group_after_update = new_workspace.read_with(cx, |workspace, cx| {
        workspace.project().read(cx).project_group_key(cx)
    });

    assert_eq!(
        group_after_update,
        project.read_with(cx, |project, cx| ProjectGroupKey::from_project(project, cx)),
        "expected the remote worktree workspace to be grouped under the main remote project after the real update; \
         final sidebar entries: {:?}",
        entries_after_update,
    );

    sidebar.update(cx, |sidebar, _cx| {
        assert_remote_project_integration_sidebar_state(
            sidebar,
            &main_thread_id,
            &remote_thread_id,
        );
    });

    assert!(
        !saw_separate_project_header.load(std::sync::atomic::Ordering::SeqCst),
        "sidebar briefly rendered the remote worktree as a separate project during the real remote open/update sequence; \
         final group: {:?}; final sidebar entries: {:?}",
        group_after_update,
        entries_after_update,
    );
}

#[gpui::test]
async fn test_archive_removes_worktree_even_when_workspace_paths_diverge(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-a": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-a",
                    },
                },
            },
            "src": {},
        }),
    )
    .await;

    fs.insert_tree(
        "/worktrees/project/feature-a/project",
        serde_json::json!({
            ".git": "gitdir: /project/.git/worktrees/feature-a",
            "src": {
                "main.rs": "fn main() {}",
            },
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/project/feature-a/project"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "abc".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        None,
        cx,
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    let worktree_project = project::Project::test(
        fs.clone(),
        ["/worktrees/project/feature-a/project".as_ref()],
        cx,
    )
    .await;

    main_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(main_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project.clone(), window, cx)
    });

    // Save thread metadata using folder_paths that DON'T match the
    // workspace's root paths. This simulates the case where the workspace's
    // paths diverged (e.g. a folder was added after thread creation).
    let wt_thread_id = acp::SessionId::new(Arc::from("worktree-thread"));
    save_thread_metadata_with_main_paths(
        "worktree-thread",
        "Worktree Thread",
        PathList::new(&[
            PathBuf::from("/worktrees/project/feature-a/project"),
            PathBuf::from("/nonexistent"),
        ]),
        PathList::new(&[PathBuf::from("/project"), PathBuf::from("/nonexistent")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );

    // Also save a main thread so the sidebar has something to show.
    save_thread_metadata(
        acp::SessionId::new(Arc::from("main-thread")),
        Some("Main Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        None,
        None,
        &main_project,
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "should start with 2 workspaces (main + linked worktree)"
    );

    // Archive the worktree thread.
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&wt_thread_id, window, cx);
    });

    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        2,
        "archiving should keep the open workspace despite its different paths"
    );

    let still_archived = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&wt_thread_id)
            .map(|t| t.archived)
    });
    assert_eq!(still_archived, Some(true), "the thread should be archived");

    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/project/feature-a/project"),
        Path::new("/project/.git/worktrees/feature-a"),
        "src/main.rs",
        "fn main() {}",
    )
    .await;
}

#[gpui::test]
async fn test_closing_terminal_on_mixed_worktree_cancel_preserves_session_items_and_root(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/main-repo",
        serde_json::json!({
            ".git": { "worktrees": { "feature-b": {
                "commondir": "../../", "HEAD": "ref: refs/heads/feature-b",
            }}},
            "src": { "lib.rs": "" },
        }),
    )
    .await;
    fs.insert_tree(
        "/worktrees/main-repo/feature-b/main-repo",
        serde_json::json!({
            ".git": "gitdir: /main-repo/.git/worktrees/feature-b",
            "src": { "main.rs": "mixed checkout contents" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/main-repo/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/main-repo/feature-b/main-repo"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "def".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        None,
        cx,
    )
    .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project = project::Project::test(
        fs.clone(),
        [
            "/main-repo".as_ref(),
            "/worktrees/main-repo/feature-b/main-repo".as_ref(),
        ],
        cx,
    )
    .await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let panel = add_agent_panel(&workspace, cx);

    let (main_worktree_id, linked_worktree_id) = project.read_with(cx, |project, cx| {
        let worktrees: Vec<_> = project
            .visible_worktrees(cx)
            .map(|worktree| (worktree.read(cx).id(), worktree.read(cx).abs_path()))
            .collect();
        let find = |path: &Path| {
            worktrees
                .iter()
                .find(|(_, candidate)| candidate.as_ref() == path)
                .map(|(id, _)| *id)
                .unwrap()
        };
        (
            find(Path::new("/main-repo")),
            find(Path::new("/worktrees/main-repo/feature-b/main-repo")),
        )
    });
    let linked_item =
        cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_project_items(&[
                TestProjectItem::new_in_worktree(1, "src/main.rs", linked_worktree_id, cx),
            ])
        });
    let unrelated_item =
        cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_project_items(&[
                TestProjectItem::new_in_worktree(2, "src/lib.rs", main_worktree_id, cx),
            ])
        });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(linked_item.clone()), None, true, window, cx);
        workspace.add_item_to_active_pane(Box::new(unrelated_item.clone()), None, true, window, cx);
    });

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Feature Terminal", true, window, cx)
        })
        .unwrap();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Feature Terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/main-repo")]),
            PathList::new(&[PathBuf::from("/worktrees/main-repo/feature-b/main-repo")]),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    let items_are_attached = |cx: &VisualTestContext| {
        workspace.read_with(cx, |workspace, cx| {
            let ids: Vec<_> = workspace
                .panes()
                .iter()
                .flat_map(|pane| pane.read(cx).items().map(|item| item.item_id()))
                .collect();
            ids.contains(&linked_item.entity_id()) && ids.contains(&unrelated_item.entity_id())
        })
    };

    fake.state.lock().kill_error = Some("connection lost".into());
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);
    assert!(fake.has_session(&session_name));
    assert!(items_are_attached(cx));
    assert!(
        fs.is_dir(Path::new("/worktrees/main-repo/feature-b/main-repo"))
            .await
    );
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some()
        )
    });

    fake.state.lock().kill_error = None;
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    assert_eq!(fake.kill_history().len(), 2);
    linked_item.update(cx, |item, cx| {
        item.state = "edited during terminal stop".into();
        item.is_dirty = true;
        cx.emit(workspace::item::ItemEvent::Edit);
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        )
    });
    assert!(items_are_attached(cx));
    assert!(
        fs.is_dir(Path::new("/worktrees/main-repo/feature-b/main-repo"))
            .await
    );
    linked_item.read_with(cx, |item, _| {
        assert_eq!(item.state, "edited during terminal stop");
        assert!(item.is_dirty);
    });
    assert!(
        !cx.has_pending_prompt(),
        "post-kill edits must not prompt again"
    );

    // Stop a second terminal while a conflicted buffer is open and the tabs move.
    let deleted_item = cx.new(|cx| {
        let mut item = TestItem::new(cx)
            .with_dirty(true)
            .with_conflict(true)
            .with_project_items(&[TestProjectItem::new_in_worktree(
                3,
                "src/deleted.rs",
                linked_worktree_id,
                cx,
            )]);
        item.set_has_deleted_file(true);
        item
    });
    workspace.update_in(cx, |workspace, window, cx| {
        let last = workspace.active_pane().read(cx).items_len();
        workspace.add_item_to_active_pane(
            Box::new(deleted_item.clone()),
            Some(last),
            true,
            window,
            cx,
        );
    });
    let second_terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Second Feature Terminal", true, window, cx)
        })
        .unwrap();
    let second_metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id: second_terminal_id,
        title: "Second Feature Terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/main-repo")]),
            PathList::new(&[PathBuf::from("/worktrees/main-repo/feature-b/main-repo")]),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    let archived_session_id = "archived-mixed-worktree-thread";
    save_thread_metadata_with_main_paths(
        archived_session_id,
        "Previously archived thread",
        second_metadata.folder_paths().clone(),
        second_metadata.main_worktree_paths().clone(),
        Utc::now(),
        cx,
    );
    cx.update(|_, cx| {
        let store = ThreadMetadataStore::global(cx);
        let thread_id = store
            .read(cx)
            .entry_by_session(&acp::SessionId::new(Arc::from(archived_session_id)))
            .unwrap()
            .thread_id;
        store.update(cx, |store, cx| store.archive(thread_id, None, cx));
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(second_metadata, cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    let second_session_name = second_terminal_id.session_name();
    fake.add_session(&second_session_name);
    close_terminal_from_sidebar(&sidebar, second_terminal_id, cx);
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    assert_eq!(
        fake.kill_history().last(),
        Some(&second_session_name),
        "the second kill must be pending before the tabs are reordered"
    );
    workspace.update_in(cx, |workspace, window, cx| {
        let pane = workspace.active_pane();
        let before = pane
            .read(cx)
            .items()
            .map(|item| item.item_id())
            .collect::<Vec<_>>();
        assert_eq!(before.len(), 3);
        assert_eq!(before[2], deleted_item.entity_id());
        workspace::move_item(pane, pane, before[2], 0, false, window, cx);
        assert!(
            pane.read(cx)
                .items()
                .map(|item| item.item_id())
                .eq([before[2], before[0], before[1]])
        );
    });
    unrelated_item.update(cx, |item, cx| {
        item.state = "unrelated edit during terminal stop".into();
        item.is_dirty = true;
        cx.emit(workspace::item::ItemEvent::Edit);
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&second_session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(second_terminal_id)
                .is_none()
        )
    });
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        Path::new("/main-repo/.git/worktrees/feature-b"),
        "src/main.rs",
        "mixed checkout contents",
    )
    .await;
    workspace.read_with(cx, |workspace, cx| {
        let ids: Vec<_> = workspace
            .panes()
            .iter()
            .flat_map(|pane| pane.read(cx).items().map(|item| item.item_id()))
            .collect();
        assert!(ids.contains(&linked_item.entity_id()));
        assert!(ids.contains(&deleted_item.entity_id()));
        assert!(ids.contains(&unrelated_item.entity_id()));
    });
    unrelated_item.read_with(cx, |item, _| {
        assert!(item.is_dirty);
        assert_eq!(item.state, "unrelated edit during terminal stop");
        assert_eq!(item.save_count, 0);
    });
    assert!(project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .any(|worktree| worktree.read(cx).id() == main_worktree_id)
    }));
}

#[gpui::test]
async fn test_closing_terminal_on_mixed_worktree_keeps_new_item_opened_during_kill(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/main-repo",
        serde_json::json!({
            ".git": { "worktrees": { "feature-new": {
                "commondir": "../../", "HEAD": "ref: refs/heads/feature-new",
            }}},
            "src": { "lib.rs": "" },
        }),
    )
    .await;
    let linked_path = Path::new("/worktrees/main-repo/feature-new/main-repo");
    fs.insert_tree(
        linked_path,
        serde_json::json!({
            ".git": "gitdir: /main-repo/.git/worktrees/feature-new",
            "src": { "main.rs": "" },
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new("/main-repo/.git"),
        false,
        git::repository::Worktree {
            path: linked_path.into(),
            ref_name: Some("refs/heads/feature-new".into()),
            sha: "def".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(fs.as_ref(), linked_path, None, cx).await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project =
        project::Project::test(fs.clone(), ["/main-repo".as_ref(), linked_path], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let panel = add_agent_panel(&workspace, cx);
    let (main_worktree_id, linked_worktree_id) = project.read_with(cx, |project, cx| {
        let worktrees = project
            .visible_worktrees(cx)
            .map(|worktree| (worktree.read(cx).id(), worktree.read(cx).abs_path()))
            .collect::<Vec<_>>();
        let find = |path: &Path| {
            worktrees
                .iter()
                .find(|(_, candidate)| candidate.as_ref() == path)
                .unwrap()
                .0
        };
        (find(Path::new("/main-repo")), find(linked_path))
    });
    let unrelated_item =
        cx.new(|cx| {
            TestItem::new(cx).with_dirty(true).with_project_items(&[
                TestProjectItem::new_in_worktree(1, "src/lib.rs", main_worktree_id, cx),
            ])
        });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(unrelated_item.clone()), None, true, window, cx);
    });

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Feature Terminal", true, window, cx)
        })
        .unwrap();
    let mut metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Feature Terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_path_lists(
            PathList::new(&[PathBuf::from("/main-repo")]),
            PathList::new(&[linked_path]),
        )
        .unwrap(),
        remote_connection: None,
        working_directory: None,
    };
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    fake.state.lock().kill_delay = Some(Duration::from_secs(1));
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert!(
        !cx.has_pending_prompt(),
        "an empty target needs no consent prompt"
    );
    assert_eq!(fake.kill_history(), vec![session_name.clone()]);

    project.update(cx, |project, cx| {
        project.remove_worktree(linked_worktree_id, cx)
    });
    let (replacement_worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(linked_path, true, cx)
        })
        .await
        .unwrap();
    let replacement_worktree_id = replacement_worktree.read_with(cx, |worktree, _| worktree.id());
    assert_ne!(replacement_worktree_id, linked_worktree_id);
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    assert!(!panel.read_with(cx, |panel, _| panel.has_terminal(terminal_id)));
    assert!(
        fs.is_dir(linked_path).await,
        "closing the terminal must retain the replacement checkout"
    );
    assert!(project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .any(|worktree| worktree.read(cx).id() == replacement_worktree_id)
    }));

    let closing = panel.update_in(cx, |panel, window, cx| {
        panel
            .insert_test_terminal("Closing", true, window, cx)
            .unwrap()
    });
    metadata.terminal_id = closing;
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    let session_name = closing.session_name();
    fake.add_session(&session_name);
    close_terminal_from_sidebar(&sidebar, closing, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history().last(), Some(&session_name));
    let imported = panel.update_in(cx, |panel, window, cx| {
        panel
            .insert_test_terminal_with_persistence("Imported", false, false, window, cx)
            .unwrap()
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!fake.has_session(&session_name));
    assert!(!panel.read_with(cx, |panel, _| panel.has_terminal(closing)));
    assert!(panel.read_with(cx, |panel, _| panel.has_terminal(imported)));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(imported)
                .is_none()
        );
    });
    assert!(
        fs.is_dir(linked_path).await,
        "closing one terminal must retain the checkout used by another terminal"
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.close_terminal_after_session_kill(imported, false, window, cx);
    });
    cx.run_until_parked();

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Feature Terminal", true, window, cx)
        })
        .unwrap();
    metadata.terminal_id = terminal_id;
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    let session_name = terminal_id.session_name();
    fake.add_session(&session_name);
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert_eq!(fake.kill_history().last(), Some(&session_name));
    assert!(fake.has_session(&session_name));

    let linked_worktree_id = replacement_worktree_id;
    let linked_item = cx.new(|cx| {
        let mut item = TestItem::new(cx).with_dirty(true).with_project_items(&[
            TestProjectItem::new_in_worktree(2, "src/main.rs", linked_worktree_id, cx),
        ]);
        item.state = "new contents during terminal stop".into();
        item
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(linked_item.clone()), None, true, window, cx);
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    for _ in 0..4 {
        cx.run_until_parked();
    }

    assert!(!fake.has_session(&session_name));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        );
    });
    assert!(
        !cx.has_pending_prompt(),
        "new work must not trigger a late prompt"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1
    );
    workspace.read_with(cx, |workspace, cx| {
        let ids = workspace
            .panes()
            .iter()
            .flat_map(|pane| pane.read(cx).items().map(|item| item.item_id()))
            .collect::<Vec<_>>();
        assert!(ids.contains(&linked_item.entity_id()));
        assert!(ids.contains(&unrelated_item.entity_id()));
    });
    linked_item.read_with(cx, |item, _| {
        assert!(item.is_dirty);
        assert_eq!(item.state, "new contents during terminal stop");
        assert_eq!(item.save_count, 0);
    });
    unrelated_item.read_with(cx, |item, _| {
        assert!(item.is_dirty);
        assert_eq!(item.save_count, 0);
    });
    assert!(project.read_with(cx, |project, cx| {
        project
            .visible_worktrees(cx)
            .any(|worktree| worktree.read(cx).id() == linked_worktree_id)
    }));
    assert!(fs.is_dir(linked_path).await);
}

#[gpui::test]
async fn test_archive_mixed_workspace_closes_only_archived_worktree_items(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/main-repo",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-b": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-b",
                    },
                },
            },
            "src": {
                "lib.rs": "pub fn hello() {}",
            },
        }),
    )
    .await;

    fs.insert_tree(
        "/worktrees/main-repo/feature-b/main-repo",
        serde_json::json!({
            ".git": "gitdir: /main-repo/.git/worktrees/feature-b",
            "src": {
                "main.rs": "fn main() { hello(); }",
            },
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/main-repo/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/main-repo/feature-b/main-repo"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "def".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        None,
        cx,
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    // Create a single project that contains BOTH the main repo and the
    // linked worktree — this makes it a "mixed" workspace.
    let mixed_project = project::Project::test(
        fs.clone(),
        [
            "/main-repo".as_ref(),
            "/worktrees/main-repo/feature-b/main-repo".as_ref(),
        ],
        cx,
    )
    .await;

    mixed_project
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(mixed_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Open editor items in both worktrees before archiving.
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let worktree_ids: Vec<(WorktreeId, Arc<Path>)> = workspace.read_with(cx, |ws, cx| {
        ws.project()
            .read(cx)
            .visible_worktrees(cx)
            .map(|wt| (wt.read(cx).id(), wt.read(cx).abs_path()))
            .collect()
    });

    let main_repo_wt_id = worktree_ids
        .iter()
        .find(|(_, path)| path.as_ref() == Path::new("/main-repo"))
        .map(|(id, _)| *id)
        .expect("should find main-repo worktree");

    let feature_b_wt_id = worktree_ids
        .iter()
        .find(|(_, path)| path.as_ref() == Path::new("/worktrees/main-repo/feature-b/main-repo"))
        .map(|(id, _)| *id)
        .expect("should find feature-b worktree");

    // Open files from both worktrees.
    let main_repo_path = project::ProjectPath {
        worktree_id: main_repo_wt_id,
        path: Arc::from(rel_path("src/lib.rs")),
    };
    let feature_b_path = project::ProjectPath {
        worktree_id: feature_b_wt_id,
        path: Arc::from(rel_path("src/main.rs")),
    };

    workspace
        .update_in(cx, |ws, window, cx| {
            ws.open_path(main_repo_path.clone(), None, true, window, cx)
        })
        .await
        .expect("should open main-repo file");
    workspace
        .update_in(cx, |ws, window, cx| {
            ws.open_path(feature_b_path.clone(), None, true, window, cx)
        })
        .await
        .expect("should open feature-b file");

    cx.run_until_parked();

    // Verify both items are open.
    let open_paths_before: Vec<project::ProjectPath> = workspace.read_with(cx, |ws, cx| {
        ws.panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items()
                    .filter_map(|item| item.project_path(cx))
            })
            .collect()
    });
    assert!(
        open_paths_before
            .iter()
            .any(|pp| pp.worktree_id == main_repo_wt_id),
        "main-repo file should be open"
    );
    assert!(
        open_paths_before
            .iter()
            .any(|pp| pp.worktree_id == feature_b_wt_id),
        "feature-b file should be open"
    );

    // Save thread metadata for the linked worktree with deliberately
    // different folder paths from the open workspace.
    save_thread_metadata_with_main_paths(
        "feature-b-thread",
        "Feature B Thread",
        PathList::new(&[
            PathBuf::from("/worktrees/main-repo/feature-b/main-repo"),
            PathBuf::from("/nonexistent"),
        ]),
        PathList::new(&[PathBuf::from("/main-repo"), PathBuf::from("/nonexistent")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );

    // A sibling thread still references the main repository.
    save_thread_metadata_with_main_paths(
        "other-thread",
        "Other Thread",
        PathList::new(&[PathBuf::from("/main-repo")]),
        PathList::new(&[PathBuf::from("/main-repo")]),
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 2, 0, 0, 0).unwrap(),
        cx,
    );
    cx.run_until_parked();

    multi_workspace.update_in(cx, |_, _window, cx| cx.notify());
    cx.run_until_parked();

    // There should still be exactly 1 workspace.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "should have 1 workspace (the mixed workspace)"
    );

    // Archive the feature-b thread.
    let fb_session_id = acp::SessionId::new(Arc::from("feature-b-thread"));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&fb_session_id, window, cx);
    });

    cx.run_until_parked();

    // The mixed workspace and both editors stay open.
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1,
        "mixed workspace should be preserved"
    );

    let open_paths_after: Vec<project::ProjectPath> = workspace.read_with(cx, |ws, cx| {
        ws.panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items()
                    .filter_map(|item| item.project_path(cx))
            })
            .collect()
    });
    assert!(
        open_paths_after
            .iter()
            .any(|pp| pp.worktree_id == main_repo_wt_id),
        "main-repo file should still be open"
    );
    assert!(
        open_paths_after
            .iter()
            .any(|pp| pp.worktree_id == feature_b_wt_id),
        "feature-b file should still be open"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        Path::new("/main-repo/.git/worktrees/feature-b"),
        "src/main.rs",
        "fn main() { hello(); }",
    )
    .await;
}

#[gpui::test]
async fn test_discard_mixed_workspace_draft_closes_only_archived_worktree_items(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/main-repo",
        serde_json::json!({
            ".git": {
                "worktrees": {
                    "feature-b": {
                        "commondir": "../../",
                        "HEAD": "ref: refs/heads/feature-b",
                    },
                },
            },
            "src": {
                "lib.rs": "pub fn hello() {}",
            },
        }),
    )
    .await;

    fs.insert_tree(
        "/worktrees/main-repo/feature-b/main-repo",
        serde_json::json!({
            ".git": "gitdir: /main-repo/.git/worktrees/feature-b",
            "src": {
                "main.rs": "fn main() { hello(); }",
            },
        }),
    )
    .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/main-repo/.git"),
        false,
        git::repository::Worktree {
            path: PathBuf::from("/worktrees/main-repo/feature-b/main-repo"),
            ref_name: Some("refs/heads/feature-b".into()),
            sha: "def".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    agent_ui::test_support::record_zed_created_worktree(
        fs.as_ref(),
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        None,
        cx,
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let mixed_project = project::Project::test(
        fs.clone(),
        [
            "/main-repo".as_ref(),
            "/worktrees/main-repo/feature-b/main-repo".as_ref(),
        ],
        cx,
    )
    .await;

    mixed_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(mixed_project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

    let worktree_ids: Vec<(WorktreeId, Arc<Path>)> = workspace.read_with(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| (worktree.read(cx).id(), worktree.read(cx).abs_path()))
            .collect()
    });

    let main_repo_worktree_id = worktree_ids
        .iter()
        .find(|(_, path)| path.as_ref() == Path::new("/main-repo"))
        .map(|(id, _)| *id)
        .expect("should find main-repo worktree");

    let feature_b_worktree_id = worktree_ids
        .iter()
        .find(|(_, path)| path.as_ref() == Path::new("/worktrees/main-repo/feature-b/main-repo"))
        .map(|(id, _)| *id)
        .expect("should find feature-b worktree");

    let main_repo_path = project::ProjectPath {
        worktree_id: main_repo_worktree_id,
        path: Arc::from(rel_path("src/lib.rs")),
    };
    let feature_b_path = project::ProjectPath {
        worktree_id: feature_b_worktree_id,
        path: Arc::from(rel_path("src/main.rs")),
    };

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(main_repo_path.clone(), None, true, window, cx)
        })
        .await
        .expect("should open main-repo file");
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(feature_b_path.clone(), None, true, window, cx)
        })
        .await
        .expect("should open feature-b file");

    let folder_paths = PathList::new(&[
        PathBuf::from("/main-repo"),
        PathBuf::from("/worktrees/main-repo/feature-b/main-repo"),
    ]);
    let main_worktree_paths =
        PathList::new(&[PathBuf::from("/main-repo"), PathBuf::from("/main-repo")]);
    let draft_id = save_draft_metadata_with_main_paths(
        Some("Mixed Workspace Draft".into()),
        folder_paths,
        main_worktree_paths,
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        cx,
    );
    cx.update(|_, cx| {
        agent_ui::draft_prompt_store::write(
            draft_id,
            &[acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
                "mixed workspace draft",
            ))],
            cx,
        )
    })
    .await
    .expect("draft prompt should persist");

    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();

    let draft_index = sidebar.read_with(cx, |sidebar, _cx| {
        sidebar
            .contents
            .entries
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    ListEntry::Thread(thread) if thread.metadata.thread_id == draft_id
                )
            })
            .expect("mixed workspace draft should be visible")
    });

    focus_sidebar(&sidebar, cx);
    sidebar.update_in(cx, |sidebar, _window, _cx| {
        sidebar.selection = Some(draft_index);
    });
    cx.dispatch_action(ArchiveSelectedThread);
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace
            .workspaces()
            .count()),
        1,
        "mixed workspace should be preserved"
    );

    let open_paths_after: Vec<project::ProjectPath> = workspace.read_with(cx, |workspace, cx| {
        workspace
            .panes()
            .iter()
            .flat_map(|pane| {
                pane.read(cx)
                    .items()
                    .filter_map(|item| item.project_path(cx))
            })
            .collect()
    });
    assert!(
        open_paths_after
            .iter()
            .any(|project_path| project_path.worktree_id == main_repo_worktree_id),
        "main-repo file should still be open"
    );
    assert!(
        open_paths_after
            .iter()
            .any(|project_path| project_path.worktree_id == feature_b_worktree_id),
        "feature-b file should still be open"
    );
    assert_retained_linked_checkout(
        &fs,
        Path::new("/worktrees/main-repo/feature-b/main-repo"),
        Path::new("/main-repo/.git/worktrees/feature-b"),
        "src/main.rs",
        "fn main() { hello(); }",
    )
    .await;

    let draft_metadata_deleted = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(draft_id)
            .is_none()
    });
    assert!(
        draft_metadata_deleted,
        "discarded draft metadata should be deleted"
    );
}

#[test]
fn test_worktree_info_branch_names_for_main_worktrees() {
    let folder_paths = PathList::new(&[PathBuf::from("/projects/myapp")]);
    let worktree_paths = WorktreePaths::from_folder_paths(&folder_paths);

    let branch_by_path: HashMap<PathBuf, SharedString> =
        [(PathBuf::from("/projects/myapp"), "feature-x".into())]
            .into_iter()
            .collect();

    let infos = worktree_info_from_thread_paths(&worktree_paths, &branch_by_path);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].kind, ui::WorktreeKind::Main);
    assert_eq!(infos[0].branch_name, Some(SharedString::from("feature-x")));
    assert_eq!(infos[0].worktree_name, Some(SharedString::from("myapp")));
}

#[test]
fn test_worktree_info_branch_names_for_linked_worktrees() {
    let main_paths = PathList::new(&[PathBuf::from("/projects/myapp")]);
    let folder_paths = PathList::new(&[PathBuf::from("/projects/myapp-feature")]);
    let worktree_paths =
        WorktreePaths::from_path_lists(main_paths, folder_paths).expect("same length");

    let branch_by_path: HashMap<PathBuf, SharedString> = [(
        PathBuf::from("/projects/myapp-feature"),
        "feature-branch".into(),
    )]
    .into_iter()
    .collect();

    let infos = worktree_info_from_thread_paths(&worktree_paths, &branch_by_path);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].kind, ui::WorktreeKind::Linked);
    assert_eq!(
        infos[0].branch_name,
        Some(SharedString::from("feature-branch"))
    );
}

#[test]
fn test_worktree_info_names_only_delta_checkouts_after_their_checkout() {
    let worktree_names = |paths: &[(&str, &str, Option<(&str, bool, Option<&str>)>)]| {
        let (main_paths, folder_paths) = paths
            .iter()
            .map(|(main_path, folder_path, _)| {
                (PathBuf::from(main_path), PathBuf::from(folder_path))
            })
            .unzip::<_, _, Vec<_>, Vec<_>>();
        let worktree_paths = WorktreePaths::from_path_lists(
            PathList::new(&main_paths),
            PathList::new(&folder_paths),
        )
        .expect("same length")
        .with_delta_clones(paths.iter().filter_map(|(_, folder_path, clone)| {
            let (clone_path, is_linked_worktree, checkout_path) = clone.as_ref()?;
            Some((
                PathBuf::from(folder_path),
                project::DeltaClone {
                    path: PathBuf::from(clone_path),
                    is_linked_worktree: *is_linked_worktree,
                    checkout_path: checkout_path.map(PathBuf::from),
                },
            ))
        }));
        worktree_info_from_thread_paths(&worktree_paths, &HashMap::<PathBuf, SharedString>::new())
            .into_iter()
            .map(|info| info.worktree_name.unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };

    assert_eq!(
        [
            worktree_names(&[
                (
                    "/repo_a",
                    "/storage/worktrees/red/repo_a/src",
                    Some((
                        "/storage/clones/red/repo_a.git",
                        false,
                        Some("/storage/worktrees/red/repo_a"),
                    )),
                ),
                (
                    "/repo_b",
                    "/storage/worktrees/blue/repo_b/lib",
                    Some((
                        "/storage/clones/blue/repo_b.git",
                        false,
                        Some("/storage/worktrees/blue/repo_b"),
                    )),
                ),
            ]),
            worktree_names(&[(
                "/repos/My Project",
                "/storage/worktrees/checkout-a/My_Project",
                Some((
                    "/storage/clones/checkout-a/My_Project.git",
                    false,
                    Some("/storage/worktrees/checkout-a/My_Project"),
                )),
            )]),
            worktree_names(&[("/repos/My Project", "/checkouts/review/My_Project", None)]),
            worktree_names(&[("/repos/My Project", "/checkouts/review/My Project", None)]),
            worktree_names(&[(
                "/repo",
                "/tmp/review/repo",
                Some(("/repo/.delta/clones/abc/repo.git", true, None)),
            )]),
            worktree_names(&[(
                "/repo",
                "/tmp/review/repo",
                Some(("/repo/.delta/clones/def/repo.git", true, None)),
            )]),
            worktree_names(&[(
                "/repo",
                "/worktrees/red/repo/src",
                Some((
                    "/repo/.delta/clones/abc/repo.git",
                    true,
                    Some("/worktrees/red/repo"),
                )),
            )]),
            worktree_names(&[(
                "/repo",
                "/worktrees/blue/repo/src",
                Some((
                    "/repo/.delta/clones/abc/repo.git",
                    true,
                    Some("/worktrees/blue/repo"),
                )),
            )]),
            worktree_names(&[(
                "/repo",
                "/home/abc/checkouts/red",
                Some(("/repo/.delta/clones/abc/repo.git", false, None)),
            )]),
            worktree_names(&[(
                "/repo",
                "/home/abc/checkouts/blue",
                Some(("/repo/.delta/clones/abc/repo.git", false, None)),
            )]),
        ],
        [
            vec!["repo_a:red".to_string(), "repo_b:blue".to_string()],
            vec!["checkout-a".to_string()],
            vec!["My_Project".to_string()],
            vec!["review".to_string()],
            vec!["abc/repo/review/repo".to_string()],
            vec!["def/repo/review/repo".to_string()],
            vec!["abc/repo/red/repo".to_string()],
            vec!["abc/repo/blue/repo".to_string()],
            vec!["abc/repo/red".to_string()],
            vec!["abc/repo/blue".to_string()],
        ]
    );
}

#[test]
fn test_worktree_info_missing_branch_returns_none() {
    let folder_paths = PathList::new(&[PathBuf::from("/projects/myapp")]);
    let worktree_paths = WorktreePaths::from_folder_paths(&folder_paths);

    let branch_by_path: HashMap<PathBuf, SharedString> = HashMap::new();

    let infos = worktree_info_from_thread_paths(&worktree_paths, &branch_by_path);
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].kind, ui::WorktreeKind::Main);
    assert_eq!(infos[0].branch_name, None);
    assert_eq!(infos[0].worktree_name, Some(SharedString::from("myapp")));
}

#[gpui::test]
async fn test_unarchive_ssh_thread_reuses_only_the_saved_route(
    cx: &mut TestAppContext,
    saved_server_cx: &mut TestAppContext,
    decoy_server_cx: &mut TestAppContext,
) {
    init_test(cx);
    for app in [&mut *cx, &mut *saved_server_cx, &mut *decoy_server_cx] {
        app.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    }
    let app_state = cx.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        <dyn fs::Fs>::set_global(state.fs.clone(), cx);
        state
    });
    let path = Path::new("/ssh-project");
    let saved_fs = FakeFs::new(saved_server_cx.executor());
    let decoy_fs = FakeFs::new(decoy_server_cx.executor());
    for fs in [&saved_fs, &decoy_fs] {
        fs.insert_tree(path, serde_json::json!({})).await;
    }

    let saved = remote::SshConnectionOptions {
        host: "ssh-project.invalid".into(),
        username: Some("developer".into()),
        port: Some(22),
        args: Some(vec!["-J".into(), "saved-proxy".into()]),
        port_forwards: Some(vec![remote::SshPortForwardOption {
            local_host: None,
            local_port: 8000,
            remote_host: None,
            remote_port: 8080,
        }]),
        ..Default::default()
    };
    let other_args = remote::SshConnectionOptions {
        args: Some(vec!["-J".into(), "decoy-proxy".into()]),
        ..saved.clone()
    };
    let other_forwards = remote::SshConnectionOptions {
        port_forwards: Some(vec![remote::SshPortForwardOption {
            local_host: None,
            local_port: 8001,
            remote_host: None,
            remote_port: 8081,
        }]),
        ..saved.clone()
    };
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.remote.ssh_connections = Some(vec![settings::SshConnection {
                host: saved.host.to_string(),
                username: saved.username.clone(),
                port: saved.port,
                args: saved.args.clone().unwrap(),
                port_forwards: saved.port_forwards.clone(),
                ..Default::default()
            }]);
        });
    });
    let legacy = remote::SshConnectionOptions {
        args: None,
        port_forwards: None,
        ..saved.clone()
    };
    let (decoy_project, _decoy_server, _) = start_remote_project_with_reported_options(
        &decoy_fs,
        path,
        &app_state,
        None,
        Some(RemoteConnectionOptions::Ssh(other_args.clone())),
        None,
        cx,
        decoy_server_cx,
    )
    .await;
    let (saved_project, _saved_server, _) = start_remote_project_with_reported_options(
        &saved_fs,
        path,
        &app_state,
        None,
        Some(RemoteConnectionOptions::Ssh(saved.clone())),
        None,
        cx,
        saved_server_cx,
    )
    .await;
    let paths = PathList::new(&[path]);
    let thread = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new("saved-ssh-thread".to_owned())),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Saved SSH thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&paths),
        archived: true,
        remote_connection: Some(RemoteConnectionOptions::Ssh(saved)),
    };
    seed_thread_metadata(thread.clone(), cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(decoy_project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let (decoy, target) = multi_workspace.update_in(cx, |mw, window, cx| {
        let decoy = mw.workspace().clone();
        mw.retain_active_workspace(cx);
        let target = mw.test_add_workspace(saved_project, window, cx);
        mw.retain_active_workspace(cx);
        mw.activate(decoy.clone(), None, window, cx);
        (decoy, target)
    });
    cx.update(|_, cx| {
        assert_eq!(workspace_path_list(&decoy, cx), paths);
        assert_eq!(workspace_path_list(&target, cx), paths);
        assert!(workspace_matches_thread(&target, &thread, cx));
        assert!(!workspace_matches_thread(&decoy, &thread, cx));
        for options in [other_args, other_forwards] {
            let different_route = ThreadMetadata {
                remote_connection: Some(RemoteConnectionOptions::Ssh(options)),
                ..thread.clone()
            };
            assert!(!workspace_matches_thread(&target, &different_route, cx));
        }
        let legacy_thread = ThreadMetadata {
            remote_connection: Some(RemoteConnectionOptions::Ssh(legacy)),
            ..thread.clone()
        };
        assert!(workspace_matches_thread(&target, &legacy_thread, cx));
        assert!(!workspace_matches_thread(&decoy, &legacy_thread, cx));
    });
    let thread_id = thread.thread_id;
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(thread, window, cx);
    });
    cx.run_until_parked();

    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        target
    );
    assert!(cx.update(|_, cx| {
        !ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .unwrap()
            .archived
    }));
}

#[gpui::test]
async fn test_remote_archive_thread_with_active_connection(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
    other_server_cx: &mut TestAppContext,
) {
    // End-to-end test of archiving a remote thread tied to a linked git
    // worktree. Archival should:
    //  1. Mark the thread metadata archived and hide it from the sidebar.
    //  2. Keep the linked worktree directory on the remote filesystem: the
    //     stock GitRemoveWorktree RPC cannot bind a queued path to its
    //     verified checkout identity.
    //  3. Reopen the archived thread against that still-live workspace.
    //
    // The mock remote transport only supports one live `RemoteClient` per
    // connection at a time (each client's `start_proxy` replaces the
    // previous server channel), so we can't split the main repo and the
    // linked worktree across two remote projects the way Zed does in
    // production. Opening both as visible worktrees of a single remote
    // project still exercises every interesting path of the archive flow
    // while staying within the mock's multiplexing limits.
    init_test(cx);

    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let app_state = cx.update(|cx| {
        let app_state = workspace::AppState::test(cx);
        workspace::init(app_state.clone(), cx);
        app_state
    });

    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    other_server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    // Set up the remote filesystem with a main repo and one linked worktree.
    let linked_path = Path::new("/worktrees/project/feature-a/project");
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            "/project",
            serde_json::json!({
                ".git": {
                    "worktrees": {
                        "feature-a": {
                            "commondir": "../../",
                            "HEAD": "ref: refs/heads/feature-a",
                        },
                    },
                },
                "src": { "main.rs": "fn main() {}" },
            }),
        )
        .await;
    server_fs
        .insert_tree(
            "/worktrees/project/feature-a/project",
            serde_json::json!({
                ".git": "gitdir: /project/.git/worktrees/feature-a",
                "src": { "lib.rs": "// feature" },
            }),
        )
        .await;
    server_fs
        .add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            false,
            git::repository::Worktree {
                path: PathBuf::from("/worktrees/project/feature-a/project"),
                ref_name: Some("refs/heads/feature-a".into()),
                sha: "abc".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;
    server_fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    server_fs.set_head_for_repo(
        Path::new("/project/.git"),
        &[("src/main.rs", "fn main() {}".into())],
        "head-sha",
    );

    // Open a single remote project with both the main repo and the linked
    // worktree as visible worktrees. The mock transport doesn't multiplex
    // multiple `RemoteClient`s over one pooled connection cleanly (each
    // client's `start_proxy` clobbers the previous one's server channel).
    // Keeping both worktrees of the host being archived in one project lets
    // `build_root_plan` classify the
    // linked worktree correctly, and `find_or_create_repository` finds
    // the main repo live on that same project — avoiding the temp-project
    // fallback that would also run into the multiplexing limitation.
    let (project, _headless, opts) = start_remote_project(
        &server_fs,
        Path::new("/project"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(
                Path::new("/worktrees/project/feature-a/project"),
                true,
                cx,
            )
        })
        .await
        .expect("should open linked worktree on remote");
    project.update(cx, |p, cx| p.git_scans_complete(cx)).await;
    cx.run_until_parked();

    let other_fs = FakeFs::new(other_server_cx.executor());
    other_fs
        .insert_tree(linked_path, serde_json::json!({"keep.txt": "other host"}))
        .await;
    let (other_project, _other_headless, other_opts) = start_remote_project(
        &other_fs,
        linked_path,
        &app_state,
        None,
        cx,
        other_server_cx,
    )
    .await;
    assert_ne!(opts.identity(), other_opts.identity());

    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let original_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let other_workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        let active_workspace = mw.workspace().clone();
        mw.retain_active_workspace(cx);
        let other = mw.test_add_workspace(other_project.clone(), window, cx);
        mw.retain_active_workspace(cx);
        mw.activate(active_workspace, None, window, cx);
        other
    });

    // The archived thread addresses both visible roots so reopening it can
    // reuse the original remote workspace without opening a second client.
    let remote_connection = project.read_with(cx, |p, cx| p.remote_connection_options(cx).cloned());

    // Record the worktree as Zed-created on the client, keyed by the remote
    // connection identity, with the creation time of the gitdir on the
    // *remote* filesystem (where the archive flow will re-stat it).
    agent_ui::test_support::record_zed_created_worktree(
        server_fs.as_ref(),
        Path::new("/worktrees/project/feature-a/project"),
        remote_connection.as_ref(),
        cx,
    )
    .await;

    sidebar.read_with(cx, |sidebar, cx| {
        let workspaces = sidebar.archive_workspaces(cx);
        assert!(workspaces.contains(&other_workspace));
        let plan = thread_worktree_archive::build_root_plan(
            linked_path,
            remote_connection.as_ref(),
            &workspaces,
            cx,
        )
        .expect("the approved linked root must have an archive plan");
        assert_eq!(plan.affected_projects.len(), 1);
        assert_eq!(plan.affected_projects[0].project, project);
        let mut removed = Vec::new();
        sidebar.plan_archived_worktree_cleanup(&[plan], &mut removed, cx);
        assert!(
            !removed.contains(&other_workspace),
            "a same-path workspace on another host must not be detached"
        );
    });

    let other_worktree_id = other_project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).next().unwrap().read(cx).id()
    });
    other_fs
        .insert_tree("/other-root", serde_json::json!({}))
        .await;
    other_project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(Path::new("/other-root"), true, cx)
        })
        .await
        .expect("should make the other remote workspace mixed");
    let item = other_workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(
                project::ProjectPath {
                    worktree_id: other_worktree_id,
                    path: Arc::from(rel_path("keep.txt")),
                },
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .expect("should open the same-path item on the other remote");

    let wt_thread_id = acp::SessionId::new(Arc::from("worktree-thread"));
    let thread_id = ThreadId::new();
    cx.update(|_window, cx| {
        let metadata = ThreadMetadata {
            thread_id,
            session_id: Some(wt_thread_id.clone()),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Worktree Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 1, 1, 0, 0, 0)
                .unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_path_lists(
                PathList::new(&[Path::new("/project"), Path::new("/project")]),
                PathList::new(&[Path::new("/project"), linked_path]),
            )
            .unwrap(),
            archived: false,
            remote_connection,
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();

    assert!(
        server_fs
            .is_dir(Path::new("/worktrees/project/feature-a/project"))
            .await,
        "linked worktree directory should exist on remote before archiving"
    );

    sidebar.update_in(cx, |sidebar: &mut Sidebar, window, cx| {
        sidebar.archive_thread(&wt_thread_id, window, cx);
    });
    cx.run_until_parked();
    server_cx.run_until_parked();

    let is_archived = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&wt_thread_id)
            .map(|t| t.archived)
            .unwrap_or(false)
    });
    assert!(is_archived, "worktree thread should be archived");
    assert!(
        multi_workspace.read_with(cx, |mw, _| {
            mw.workspaces()
                .any(|workspace| workspace == &other_workspace)
        }),
        "archiving a remote worktree must retain another host's workspace"
    );
    assert!(
        other_workspace.read_with(cx, |workspace, cx| {
            workspace
                .items(cx)
                .any(|open| open.item_id() == item.item_id())
        }),
        "archiving a remote worktree must retain another host's editor at the same path"
    );

    assert_retained_linked_checkout(
        &server_fs,
        linked_path,
        Path::new("/project/.git/worktrees/feature-a"),
        "src/lib.rs",
        "// feature",
    )
    .await;

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries.iter().any(|e| e.contains("Worktree Thread")),
        "archived worktree thread should be hidden from sidebar: {entries:?}"
    );

    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let rows = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap();
    assert!(
        rows.is_empty(),
        "logical archival must not create a checkpoint"
    );
    let archived = store.read_with(cx, |store, _| store.entry(thread_id).unwrap().clone());

    let draft_id = ThreadId::new();
    let mut draft = archived.clone();
    draft.thread_id = draft_id;
    draft.session_id = None;
    draft.archived = false;
    store.update(cx, |store, cx| store.save(draft, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.remove_draft(draft_id, &ThreadEntryWorkspace::Open(workspace), window, cx);
    });
    cx.run_until_parked();
    assert!(store.read_with(cx, |store, _| store.entry(draft_id).is_none()));

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(archived, window, cx);
    });
    cx.run_until_parked();
    assert!(
        cx.update(|_window, cx| {
            !ThreadMetadataStore::global(cx)
                .read(cx)
                .entry_by_session(&wt_thread_id)
                .unwrap()
                .archived
        }),
        "reopening a logically archived remote thread should unarchive it"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        original_workspace
    );
    assert_retained_linked_checkout(
        &server_fs,
        linked_path,
        Path::new("/project/.git/worktrees/feature-a"),
        "src/lib.rs",
        "// feature",
    )
    .await;
}

#[gpui::test]
async fn test_remote_archive_ref_cleanup_retries_on_the_same_route(
    app: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(app);
    app.executor().allow_parking();
    server_cx.executor().allow_parking();
    app.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let app_state = app.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        state
    });
    let local_fs = FakeFs::new(app.executor());
    let remote_fs = fs::RealFs::new(Some(PathBuf::from("git")), server_cx.executor());
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repo_path = root.as_path();
    let git_dir = repo_path.join(".git");
    let archived_path = root.join("archived-worktree");
    let git = async |args: &[&str]| {
        let output = util::command::new_command("git")
            .current_dir(repo_path)
            .args([
                "-c",
                "user.name=Archive Test",
                "-c",
                "user.email=archive-test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--initial-branch=main"]).await;
    git(&["commit", "--allow-empty", "-m", "original"]).await;
    let original = git(&["rev-parse", "HEAD"]).await;
    git(&["commit", "--allow-empty", "-m", "checkpoint"]).await;
    let checkpoint = git(&["rev-parse", "HEAD"]).await;
    local_fs
        .insert_tree(repo_path, serde_json::json!({ ".git": {} }))
        .await;
    let local = project::Project::test(local_fs.clone(), [repo_path], app).await;
    local
        .update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    let (multi_workspace, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(local, window, cx));
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let profile = settings::SshConnection {
        host: "archive-host".into(),
        args: vec!["-J".into(), "archive-bastion".into()],
        port_forwards: Some(vec![remote::SshPortForwardOption {
            local_host: None,
            local_port: 8080,
            remote_host: Some("localhost".into()),
            remote_port: 8080,
        }]),
        ..Default::default()
    };
    let live_route = RemoteConnectionOptions::Ssh(profile.clone().into());
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.remote.ssh_connections = Some(vec![profile]);
        });
    });
    let route = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "archive-host".into(),
        ..Default::default()
    });
    let thread_id = ThreadId::new();
    store.update(cx, |store, cx| {
        store.save(
            ThreadMetadata {
                thread_id,
                session_id: None,
                agent_id: agent::ZED_AGENT_ID.clone(),
                title: Some("Legacy remote archive".into()),
                title_override: None,
                updated_at: Utc::now(),
                created_at: None,
                interacted_at: None,
                worktree_paths: WorktreePaths::from_path_lists(
                    PathList::new(&[repo_path.to_path_buf()]),
                    PathList::new(&[archived_path.clone()]),
                )
                .unwrap(),
                archived: true,
                remote_connection: Some(route.clone()),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let id = store
        .read_with(cx, |store, cx| {
            store.create_archived_worktree(
                archived_path.to_str().unwrap().into(),
                repo_path.to_str().unwrap().into(),
                Some("feature".into()),
                original.clone(),
                checkpoint.clone(),
                original.clone(),
                cx,
            )
        })
        .await
        .unwrap();
    let link = |cx: &VisualTestContext| {
        store.read_with(cx, |store, cx| {
            store.link_thread_to_archived_worktree(thread_id, id, cx)
        })
    };
    link(cx).await.unwrap();
    let ref_name = format!("refs/archived-worktrees/{id}");
    let assert_remote_ref_absent = async || {
        let output = util::command::new_command("git")
            .current_dir(repo_path)
            .args(["show-ref", "--exists", &ref_name])
            .output()
            .await
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["update-ref", &ref_name, &checkpoint]).await;
    local_fs
        .with_git_state(&git_dir, false, |state| {
            state.refs.insert(ref_name.clone(), checkpoint.clone());
        })
        .unwrap();
    let read_local_ref = || {
        local_fs
            .with_git_state(&git_dir, false, |state| state.refs.get(&ref_name).cloned())
            .unwrap()
    };
    let read_rows = |cx: &VisualTestContext| {
        store.read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
    };
    let cleanup = |cx: &mut VisualTestContext| {
        let route = route.clone();
        cx.spawn(|mut cx| async move {
            thread_worktree_archive::cleanup_thread_archived_worktrees(
                thread_id,
                Some(&route),
                &mut cx,
            )
            .await
        })
    };

    let error = cleanup(cx).await.unwrap_err();
    assert!(error.to_string().contains("disconnected remote machine"));
    assert!(store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived));
    assert_eq!(read_rows(cx).await.unwrap()[0].id, id);
    assert_eq!(git(&["rev-parse", &ref_name]).await, checkpoint.as_str());
    assert_eq!(read_local_ref().as_deref(), Some(checkpoint.as_str()));

    let mock_route = RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 9001 });
    let (remote, _headless, actual_route) = start_remote_project_with_reported_options(
        &remote_fs,
        repo_path,
        &app_state,
        Some(&mock_route),
        Some(live_route),
        None,
        cx,
        server_cx,
    )
    .await;
    assert_eq!(actual_route, mock_route);
    remote
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.retain_active_workspace(cx);
        mw.test_add_workspace(remote, window, cx);
    });

    git(&["update-ref", &ref_name, &original]).await;
    let error = cleanup(cx).await.unwrap_err();
    assert!(
        error.to_string().contains("remote Git could not delete"),
        "{error:#}"
    );
    assert_eq!(read_rows(cx).await.unwrap()[0].id, id);
    assert_eq!(git(&["rev-parse", &ref_name]).await, original.as_str());
    assert_eq!(read_local_ref().as_deref(), Some(checkpoint.as_str()));

    git(&["update-ref", &ref_name, &checkpoint]).await;
    store
        .read_with(cx, |store, cx| store.test_block_archive_delete(cx))
        .await
        .unwrap();
    let error = cleanup(cx).await.unwrap_err();
    assert!(format!("{error:#}").contains("injected archive delete failure"));
    assert_remote_ref_absent().await;
    assert_eq!(read_rows(cx).await.unwrap()[0].id, id);
    assert_eq!(read_local_ref().as_deref(), Some(checkpoint.as_str()));

    store
        .read_with(cx, |store, cx| store.test_unblock_archive_delete(cx))
        .await
        .unwrap();
    cleanup(cx).await.unwrap();
    assert!(read_rows(cx).await.unwrap().is_empty());
    assert!(
        link(cx).await.is_err(),
        "the checkpoint row itself must be deleted"
    );
    assert_remote_ref_absent().await;
    assert_eq!(read_local_ref().as_deref(), Some(checkpoint.as_str()));
}

#[cfg(unix)]
#[gpui::test]
async fn test_remote_archive_restore_cancel_aborts_hung_git_and_allows_retry(
    app: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    use std::{os::unix::fs::PermissionsExt as _, time::Instant};

    init_test(app);
    app.executor().allow_parking();
    server_cx.executor().allow_parking();
    app.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let app_state = app.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        state
    });
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let main = root.join("archive");
    let checkout = root.join("checkout");
    std::fs::create_dir(&main).unwrap();
    let git = async |directory: &Path, args: &[&str]| {
        let output = util::command::new_command("git")
            .current_dir(directory)
            .args([
                "-c", "user.name=Archive Test",
                "-c", "user.email=archive-test@example.com",
                "-c", "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
    };
    git(&main, &["init", "--initial-branch=main"]).await;
    git(&main, &["commit", "--allow-empty", "-m", "original"]).await;
    let original = git(&main, &["rev-parse", "HEAD"]).await;
    git(&main, &["worktree", "add", "--detach", checkout.to_str().unwrap()]).await;
    std::fs::write(checkout.join("file.txt"), "staged").unwrap();
    git(&checkout, &["add", "file.txt"]).await;
    std::fs::write(checkout.join("file.txt"), "unstaged").unwrap();
    let fs = fs::RealFs::new(Some(PathBuf::from("git")), server_cx.executor());
    let (staged, unstaged) = fs.open_repo(&checkout.join(".git"), None).unwrap()
        .create_archive_checkpoint().await.unwrap();
    let main_repo = fs.open_repo(&main.join(".git"), None).unwrap();
    main_repo.remove_worktree(checkout.clone(), true).await.unwrap();

    let (birthtime_requests, observed_birthtime_requests) = async_channel::unbounded();
    let (project, headless, route) = start_remote_project_with_reported_options(
        &fs,
        &main,
        &app_state,
        None,
        None,
        Some(birthtime_requests),
        app,
        server_cx,
    )
    .await;
    project
        .read_with(app, |project, cx| project.wait_for_initial_scan(cx))
        .await;
    project.update(app, |project, cx| project.git_scans_complete(cx)).await;
    let (_window, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let id = store.read_with(cx, |store, cx| {
        store.create_archived_worktree(
            checkout.to_str().unwrap().into(), main.to_str().unwrap().into(), None,
            staged, unstaged.clone(), original.clone(), cx,
        )
    }).await.unwrap();
    let archive_ref = format!("refs/archived-worktrees/{id}");
    main_repo.create_ref(archive_ref.clone(), unstaged.clone()).await.unwrap();
    let session_id = "cancel-remote-archive";
    save_thread_metadata_with_main_paths(
        session_id, session_id, PathList::new(&[checkout.clone()]),
        PathList::new(&[main.clone()]), Utc::now(), cx,
    );
    let thread_id = store.update(cx, |store, cx| {
        let thread_id = store.entry_by_session(&acp::SessionId::new(Arc::from(session_id)))
            .unwrap().thread_id;
        store.archive(thread_id, None, cx);
        thread_id
    });
    cx.run_until_parked();
    store.read_with(cx, |store, cx| store.link_thread_to_archived_worktree(thread_id, id, cx))
        .await.unwrap();
    let row = store.read_with(cx, |store, cx| store.get_archived_worktrees_for_thread(thread_id, cx))
        .await.unwrap().pop().unwrap();

    let write_git_wrapper = |wrapper: &Path, blocked_command: &str| {
        std::fs::write(
            wrapper,
            format!(
                r#"#!/bin/sh
case " $* " in
    *'{blocked_command}'*) printf '%s\n' "$$" > "$0.pid"; exec /bin/sleep 60 ;;
    *' worktree add '*)
        git "$@" || exit "$?"
        : > "$0.added"
        attempts=0
        while [ ! -e "$0.opened" ]; do
            [ "$attempts" -lt 500 ] || exit 1
            attempts=$((attempts + 1))
            /bin/sleep 0.02
        done
        exit 0 ;;
esac
exec git "$@"
"#,
            ),
        )
        .unwrap();
        std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    };
    // Open new checkouts before restore tries a second client on the single-session mock.
    let open_added_checkout = async |wrapper: &Path, path: &Path, cx: &mut VisualTestContext| {
        let mut watchdog = std::pin::pin!(cx.executor().timer(Duration::from_secs(10)));
        let open = async {
            let added = wrapper.with_extension("added");
            while !added.exists() {
                cx.executor().timer(Duration::from_millis(20)).await;
            }
            project
                .update(cx, |project, cx| project.find_or_create_worktree(path, true, cx))
                .await
                .expect("should open checkout in the existing remote project");
            project
                .read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
                .await;
            while !project.read_with(cx, |project, cx| {
                project.repositories(cx).values().any(|repo| {
                    repo.read(cx).snapshot().work_directory_abs_path.as_ref() == path
                })
            }) {
                cx.executor().timer(Duration::from_millis(20)).await;
            }
        };
        let mut open = std::pin::pin!(open);
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(watchdog.as_mut(), cx).is_pending(),
                "timed out opening remote checkout {}",
                path.display()
            );
            std::future::Future::poll(open.as_mut(), cx)
        })
        .await;
    };

    let wrapper = root.join("blocked-git");
    let pid_path = wrapper.with_extension("pid");
    write_git_wrapper(&wrapper, " status --porcelain=v1 ");
    cx.update(|_, cx| remote::MockConnection::set_git_program(
        &route, Some(wrapper.to_str().unwrap().to_owned()), cx,
    ));
    let start_restore = |cancel, cx: &mut VisualTestContext| {
        let route = route.clone();
        let row = row.clone();
        cx.spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                thread_id, &row, Some(&route), cancel, &mut cx,
            )
            .await
            .map(|restored| restored.map(|(path, _)| path))
        })
    };
    let (cancel, canceled) = async_channel::bounded::<()>(1);
    let restore = start_restore(canceled, cx);
    open_added_checkout(&wrapper, &checkout, cx).await;
    std::fs::write(wrapper.with_extension("opened"), b"").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid = loop {
        if let Ok(pid) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = pid.trim().parse::<u32>()
        {
            break pid.to_string();
        }
        assert!(Instant::now() < deadline, "remote Git status never started");
        cx.executor().timer(Duration::from_millis(20)).await;
    };
    cancel.close();
    let error = restore.await.unwrap_err();
    assert!(format!("{error:#}").contains("worktree restoration was canceled"), "{error:#}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let alive = util::command::new_command("/bin/kill").args(["-0", &pid])
            .output().await.unwrap().status.success();
        if !alive { break; }
        assert!(Instant::now() < deadline, "canceled Git process {pid} is still running");
        cx.executor().timer(Duration::from_millis(20)).await;
    }
    let kept = store.read_with(cx, |store, cx| store.get_archived_worktrees_for_thread(thread_id, cx))
        .await.unwrap().pop().unwrap();
    assert_eq!(kept.id, id);
    assert!(kept.restored_path.is_none());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    let add_wrapper = root.join("blocked-worktree-add");
    let add_pid_path = add_wrapper.with_extension("pid");
    write_git_wrapper(&add_wrapper, " worktree add ");
    cx.update(|_, cx| remote::MockConnection::set_git_program(
        &route, Some(add_wrapper.to_str().unwrap().to_owned()), cx,
    ));
    {
        let _timeout_guard =
            thread_worktree_archive::set_remote_archive_git_timeout_for_test(Duration::from_secs(3));
        let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
        let restore = start_restore(cancel_rx, cx);
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&add_pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid.to_string();
            }
            assert!(Instant::now() < deadline, "remote Git worktree add never started");
            cx.executor().timer(Duration::from_millis(20)).await;
        };
        let error = restore.await.unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            error.downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
            "{error:#}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive = util::command::new_command("/bin/kill").args(["-0", &pid])
                .output().await.unwrap().status.success();
            if !alive { break; }
            assert!(Instant::now() < deadline, "timed-out worktree add process {pid} is still running");
            cx.executor().timer(Duration::from_millis(20)).await;
        }
    }
    let kept = store.read_with(cx, |store, cx| store.get_archived_worktrees_for_thread(thread_id, cx))
        .await.unwrap().pop().unwrap();
    assert_eq!(kept.id, id);
    assert!(kept.restored_path.is_none());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    let delete_wrapper = root.join("blocked-archive-delete");
    let delete_pid_path = delete_wrapper.with_extension("pid");
    write_git_wrapper(&delete_wrapper, " update-ref --no-deref -d -- ");
    cx.update(|_, cx| remote::MockConnection::set_git_program(
        &route, Some(delete_wrapper.to_str().unwrap().to_owned()), cx,
    ));
    let restored_path = checkout.with_file_name("checkout-restored");
    {
        let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
        let restore = start_restore(cancel_rx, cx);
        open_added_checkout(&delete_wrapper, &restored_path, cx).await;
        let _timeout_guard =
            thread_worktree_archive::set_remote_archive_git_timeout_for_test(Duration::from_secs(3));
        std::fs::write(delete_wrapper.with_extension("opened"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&delete_pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid.to_string();
            }
            assert!(Instant::now() < deadline, "remote Git archive-ref deletion never started");
            cx.executor().timer(Duration::from_millis(20)).await;
        };
        let error = restore.await.unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            error.downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
            "{error:#}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive = util::command::new_command("/bin/kill").args(["-0", &pid])
                .output().await.unwrap().status.success();
            if !alive { break; }
            assert!(Instant::now() < deadline, "timed-out archive-ref deletion process {pid} is still running");
            cx.executor().timer(Duration::from_millis(20)).await;
        }
    }
    let kept = store.read_with(cx, |store, cx| store.get_archived_worktrees_for_thread(thread_id, cx))
        .await.unwrap().pop().unwrap();
    assert_eq!(kept.id, id);
    assert_eq!(kept.restored_path.as_deref(), Some(restored_path.as_path()));
    assert!(kept.restored_created_at.is_some(), "retry must check checkout birthtime");
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    let (main_server_repo, linked_repository_id) = headless.read_with(server_cx, |headless, cx| {
        let repositories = headless.git_store.read(cx).repositories();
        let repository_at = |path: &Path| {
            let (id, repo) = repositories
                .iter()
                .find(|(_, repo)| repo.read(cx).snapshot().work_directory_abs_path.as_ref() == path)
                .unwrap_or_else(|| panic!("server has no repository at {}", path.display()));
            (id.to_proto(), repo.clone())
        };
        let (main_id, main_repo) = repository_at(&main);
        let (linked_id, _) = repository_at(&restored_path);
        assert_ne!(main_id, linked_id);
        (main_repo, linked_id)
    });
    while observed_birthtime_requests.try_recv().is_ok() {}
    cx.update(|_, cx| remote::MockConnection::set_git_program(&route, None, cx));
    let restored = {
        let mut watchdog = std::pin::pin!(cx.executor().timer(Duration::from_secs(10)));
        let retry = async {
            let (entered, hold_started) = async_channel::bounded(1);
            let (release, resume) = async_channel::bounded::<()>(1);
            let hold = main_server_repo.update(server_cx, |repo, _| {
                repo.send_job("hold main repository queue", None, move |_, _| async move {
                    let _ = entered.try_send(());
                    let _ = resume.recv().await;
                })
            });
            hold_started.recv().await.unwrap();

            let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
            let restore = start_restore(cancel_rx, cx);
            // The mock server can answer birthtime reads without using the held queue.
            assert_eq!(
                observed_birthtime_requests.recv().await.unwrap(),
                (
                    linked_repository_id,
                    restored_path.to_str().unwrap().to_owned()
                )
            );
            release.close();
            hold.await.unwrap();
            restore.await.unwrap().unwrap()
        };
        let mut retry = std::pin::pin!(retry);
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(watchdog.as_mut(), cx).is_pending(),
                "restore retry stalled while the main repository queue was held"
            );
            std::future::Future::poll(retry.as_mut(), cx)
        })
        .await
    };
    assert_eq!(restored, restored_path);
    assert_eq!(git(&restored, &["rev-parse", "HEAD"]).await, original);
    assert_eq!(git(&restored, &["show", ":file.txt"]).await, "staged");
    assert_eq!(fs.load(&restored.join("file.txt")).await.unwrap(), "unstaged");
    assert!(store.read_with(cx, |store, cx| store.get_archived_worktrees_for_thread(thread_id, cx))
        .await.unwrap().is_empty());
    let ref_status = util::command::new_command("git").current_dir(&main)
        .args(["show-ref", "--verify", "--quiet", &archive_ref]).status().await.unwrap();
    assert_eq!(ref_status.code(), Some(1));
}

#[cfg(unix)]
#[gpui::test]
async fn test_local_archive_restore_cancel_and_timeout_allow_retry(app: &mut TestAppContext) {
    use std::{os::unix::fs::PermissionsExt as _, time::Instant};

    init_test(app);
    app.executor().allow_parking();
    app.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

    let fs = fs::RealFs::new(Some(PathBuf::from("git")), app.executor());
    app.update(|cx| {
        let mut state = workspace::AppState::test(cx);
        Arc::get_mut(&mut state).unwrap().fs = fs.clone();
        <dyn fs::Fs>::set_global(fs.clone(), cx);
        workspace::init(state, cx);
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let main = root.join("archive");
    let checkout = root.join("checkout");
    std::fs::create_dir(&main).unwrap();
    let git = async |directory: &Path, args: &[&str]| {
        let output = util::command::new_command("git")
            .current_dir(directory)
            .args([
                "-c",
                "user.name=Archive Test",
                "-c",
                "user.email=archive-test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    };
    git(&main, &["init", "--initial-branch=main"]).await;
    git(&main, &["commit", "--allow-empty", "-m", "original"]).await;
    let original = git(&main, &["rev-parse", "HEAD"]).await;
    git(
        &main,
        &["worktree", "add", "--detach", checkout.to_str().unwrap()],
    )
    .await;
    std::fs::write(checkout.join("file.txt"), "staged").unwrap();
    git(&checkout, &["add", "file.txt"]).await;
    std::fs::write(checkout.join("file.txt"), "unstaged").unwrap();
    let (staged, unstaged) = fs
        .open_repo(&checkout.join(".git"), None)
        .unwrap()
        .create_archive_checkpoint()
        .await
        .unwrap();
    let main_repo = fs.open_repo(&main.join(".git"), None).unwrap();
    main_repo
        .remove_worktree(checkout.clone(), true)
        .await
        .unwrap();

    let project = project::Project::test(fs.clone(), [main.as_path()], app).await;
    project
        .update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    let (_window, cx) = app.add_window_view(|window, cx| {
        workspace::MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    let id = store
        .read_with(cx, |store, cx| {
            store.create_archived_worktree(
                checkout.to_str().unwrap().into(),
                main.to_str().unwrap().into(),
                None,
                staged,
                unstaged.clone(),
                original.clone(),
                cx,
            )
        })
        .await
        .unwrap();
    let archive_ref = format!("refs/archived-worktrees/{id}");
    main_repo
        .create_ref(archive_ref.clone(), unstaged.clone())
        .await
        .unwrap();

    let save_archived_thread = |session_id: &str, cx: &mut VisualTestContext| {
        save_thread_metadata_with_main_paths(
            session_id,
            session_id,
            PathList::new(&[checkout.clone()]),
            PathList::new(&[main.clone()]),
            Utc::now(),
            cx,
        );
        store.update(cx, |store, cx| {
            let thread_id = store
                .entry_by_session(&acp::SessionId::new(Arc::from(session_id)))
                .unwrap()
                .thread_id;
            store.archive(thread_id, None, cx);
            thread_id
        })
    };
    let thread_id = save_archived_thread("cancel-local-archive", cx);
    let shared_thread_id = save_archived_thread("cancel-local-archive-shared", cx);
    cx.run_until_parked();
    store
        .read_with(cx, |store, cx| {
            store.link_thread_to_archived_worktree(thread_id, id, cx)
        })
        .await
        .unwrap();
    store
        .read_with(cx, |store, cx| {
            store.link_thread_to_archived_worktree(shared_thread_id, id, cx)
        })
        .await
        .unwrap();
    let row = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();

    let main_project_repo = project.read_with(cx, |project, cx| {
        project.repositories(cx).values().next().cloned().unwrap()
    });
    {
        let list_wrapper = root.join("observe-local-worktree-list");
        let list_started = list_wrapper.with_extension("started");
        std::fs::write(
            &list_wrapper,
            r#"#!/bin/sh
case " $* " in
    *' worktree list --porcelain -z '*) printf '%s\n' started >> "$0.started" ;;
esac
exec git "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&list_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _bin_guard =
            thread_worktree_archive::set_archive_git_binary_for_test(Some(list_wrapper));
        let timeout = Duration::from_secs(3);
        let _timeout_guard =
            thread_worktree_archive::set_remote_archive_git_timeout_for_test(timeout);
        let mut watchdog = std::pin::pin!(cx.executor().timer(Duration::from_secs(10)));
        let operation = async {
            let (entered, hold_started) = async_channel::bounded(1);
            let (release, resume) = async_channel::bounded::<()>(1);
            let hold = main_project_repo.update(cx, |repo, _| {
                repo.send_job("hold archive read queue", None, move |_, _| async move {
                    let _ = entered.try_send(());
                    let _ = resume.recv().await;
                })
            });
            hold_started.recv().await.unwrap();

            let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
            let row_for_restore = row.clone();
            let restore = cx.spawn(|mut cx| async move {
                thread_worktree_archive::restore_archived_worktree(
                    thread_id,
                    &row_for_restore,
                    None,
                    cancel_rx,
                    &mut cx,
                )
                .await
            });
            let error = restore.await.unwrap_err();
            assert!(
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
                "{error:#}"
            );
            assert!(main_project_repo.read_with(cx, |repo, _| {
                let queue = repo.job_debug_queue().to_debug_value();
                queue["entries"].as_array().unwrap().iter().any(|entry| {
                    entry["description"].as_str() == Some("archive_local_worktrees")
                        && entry["status"].as_str() == Some("Pending")
                })
            }));

            release.close();
            hold.await.unwrap();
            let worktrees = main_project_repo
                .update(cx, |repo, _| {
                    repo.archive_local_worktrees(
                        Instant::now() + timeout,
                        None,
                        git::repository::ArchiveJobStartGate::new(),
                    )
                })
                .await
                .unwrap()
                .unwrap();
            assert!(worktrees.iter().any(|worktree| worktree.path == main));
            assert_eq!(
                std::fs::read_to_string(list_started).unwrap(),
                "started\n",
                "only the fresh worktree read may start Git after releasing the queue"
            );
        };
        let mut operation = std::pin::pin!(operation);
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(watchdog.as_mut(), cx).is_pending(),
                "timed out draining the archive read queue"
            );
            std::future::Future::poll(operation.as_mut(), cx)
        })
        .await;
    }

    {
        let _timeout_guard = thread_worktree_archive::set_remote_archive_git_timeout_for_test(
            Duration::from_secs(3),
        );
        let (entered_rx, release_tx) =
            thread_worktree_archive::hold_next_archive_create_queue_for_test();
        let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
        let row_for_restore = row.clone();
        let restore = cx.spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                thread_id,
                &row_for_restore,
                None,
                cancel_rx,
                &mut cx,
            )
            .await
        });
        entered_rx.await.unwrap();
        let error = restore.await.unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
            "{error:#}"
        );
        drop(release_tx);
    }
    main_project_repo
        .update(cx, |repo, _| repo.worktrees())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !checkout.exists(),
        "expired queued create must not create checkout after releasing archive lock"
    );
    let kept = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(kept.restored_path.is_none());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    let status_wrapper = root.join("blocked-local-status-git");
    let status_pid_path = status_wrapper.with_extension("pid");
    std::fs::write(
        &status_wrapper,
        r#"#!/bin/sh
case " $* " in
    *' status --porcelain=v1 '*) printf '%s\n' "$$" > "$0.pid"; exec /bin/sleep 60 ;;
esac
exec git "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&status_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    {
        let _bin_guard =
            thread_worktree_archive::set_archive_git_binary_for_test(Some(status_wrapper.clone()));
        let (cancel, canceled) = async_channel::bounded::<()>(1);
        let row_for_restore = row.clone();
        let restore = cx.spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                thread_id,
                &row_for_restore,
                None,
                canceled,
                &mut cx,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&status_pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid.to_string();
            }
            assert!(Instant::now() < deadline, "local Git status never started");
            cx.executor().timer(Duration::from_millis(20)).await;
        };
        cancel.close();
        let error = restore.await.unwrap_err();
        assert!(
            format!("{error:#}").contains("worktree restoration was canceled"),
            "{error:#}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive = util::command::new_command("/bin/kill")
                .args(["-0", &pid])
                .output()
                .await
                .unwrap()
                .status
                .success();
            if !alive {
                break;
            }
            assert!(Instant::now() < deadline, "canceled Git process {pid} is still running");
            cx.executor().timer(Duration::from_millis(20)).await;
        }
    }
    let kept = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(kept.restored_path.is_none());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    let read_tree_wrapper = root.join("blocked-local-read-tree-git");
    let read_tree_pid_path = read_tree_wrapper.with_extension("pid");
    std::fs::write(
        &read_tree_wrapper,
        r#"#!/bin/sh
case " $* " in
    *' read-tree -m '*) printf '%s\n' "$$" > "$0.pid"; exec /bin/sleep 60 ;;
esac
exec git "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&read_tree_wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    {
        let _bin_guard =
            thread_worktree_archive::set_archive_git_binary_for_test(Some(read_tree_wrapper.clone()));
        let _timeout_guard = thread_worktree_archive::set_remote_archive_git_timeout_for_test(
            Duration::from_secs(3),
        );
        let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
        let row_for_restore = row.clone();
        let restore = cx.spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                thread_id,
                &row_for_restore,
                None,
                cancel_rx,
                &mut cx,
            )
            .await
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(&read_tree_pid_path)
                && let Ok(pid) = pid.trim().parse::<u32>()
            {
                break pid.to_string();
            }
            assert!(Instant::now() < deadline, "local Git read-tree never started");
            cx.executor().timer(Duration::from_millis(20)).await;
        };
        let error = restore.await.unwrap_err();
        assert!(format!("{error:#}").contains("timed out"), "{error:#}");
        assert!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
            "{error:#}"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let alive = util::command::new_command("/bin/kill")
                .args(["-0", &pid])
                .output()
                .await
                .unwrap()
                .status
                .success();
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed-out Git process {pid} is still running"
            );
            cx.executor().timer(Duration::from_millis(20)).await;
        }
    }
    let kept = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(kept.restored_path.is_none());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    thread_worktree_archive::fail_next_restore_created_at_for_test();
    let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
    let row_for_restore = row.clone();
    let (restored, _) = cx
        .spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                thread_id,
                &row_for_restore,
                None,
                cancel_rx,
                &mut cx,
            )
            .await
        })
        .await
        .unwrap()
        .unwrap();
    let expected_restored = checkout.with_file_name("checkout-restored-2");
    assert_eq!(restored, expected_restored);
    assert_eq!(git(&restored, &["rev-parse", "HEAD"]).await, original);
    assert_eq!(git(&restored, &["show", ":file.txt"]).await, "staged");
    assert_eq!(fs.load(&restored.join("file.txt")).await.unwrap(), "unstaged");
    assert!(
        cx.update(|_, cx| {
            git_ui_core::created_worktrees::recorded_created_at(&restored, None, cx)
        })
        .is_some()
    );
    assert!(store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(thread_id, cx)
        })
        .await
        .unwrap()
        .is_empty());
    let shared_row = store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(shared_thread_id, cx)
        })
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(shared_row.restored_path, Some(restored.clone()));
    assert!(shared_row.restored_created_at.is_some());
    assert_eq!(git(&main, &["rev-parse", &archive_ref]).await, unstaged);

    git(&restored, &["commit", "--allow-empty", "-m", "advance"]).await;
    let (_keep_open, cancel_rx) = async_channel::bounded::<()>(1);
    let shared_row_for_restore = shared_row.clone();
    let (reused, _) = cx
        .spawn(|mut cx| async move {
            thread_worktree_archive::restore_archived_worktree(
                shared_thread_id,
                &shared_row_for_restore,
                None,
                cancel_rx,
                &mut cx,
            )
            .await
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reused, restored);
    assert!(store
        .read_with(cx, |store, cx| {
            store.get_archived_worktrees_for_thread(shared_thread_id, cx)
        })
        .await
        .unwrap()
        .is_empty());
    let ref_status = util::command::new_command("git")
        .current_dir(&main)
        .args(["show-ref", "--verify", "--quiet", &archive_ref])
        .status()
        .await
        .unwrap();
    assert_eq!(ref_status.code(), Some(1));
}

async fn restore_with_opened_mock_checkout(
    project: &Entity<project::Project>,
    row: &ArchivedGitWorktree,
    route: &RemoteConnectionOptions,
    cx: &mut VisualTestContext,
) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    use std::{
        future::{pending, poll_fn},
        pin::pin,
        task::Poll,
    };

    let executor = cx.executor();
    let (gate_tx, gate_rx) = async_channel::bounded(1);
    let (row, route) = (row.clone(), route.clone());
    let mut restore = pin!(cx.spawn(move |mut cx| async move {
        anyhow::ensure!(!gate_tx.is_closed(), "checkout observer was dropped");
        let gate = cx.update(|cx| {
            thread_worktree_archive::install_mock_archive_checkout_gate_for_test(route.clone(), cx)
        });
        // Enter restore even if the observer disappears, so it consumes the gate.
        let _ = gate_tx.try_send(gate);
        thread_worktree_archive::restore_worktree_via_git(&row, Some(&route), &mut cx).await
    }));

    let (path, opened) = {
        let mut timeout = pin!(executor.timer(Duration::from_secs(10)));
        let mut open = pin!(async {
            let Ok((added, opened)) = gate_rx.recv().await else {
                return pending().await;
            };
            let Ok(path) = added.await else {
                // Restore can close the sender while returning its original error.
                return pending().await;
            };
            project
                .update(cx, |project, cx| project.find_or_create_worktree(&path, true, cx))
                .await
                .with_context(|| format!("open {} in the existing mock project", path.display()))?;
            project.read_with(cx, |project, cx| project.wait_for_initial_scan(cx)).await;
            while !project.read_with(cx, |project, cx| {
                project.repositories(cx).values().any(|repo| {
                    repo.read(cx).snapshot().work_directory_abs_path.as_ref() == path.as_path()
                })
            }) {
                executor.timer(Duration::from_millis(20)).await;
            }
            Ok::<_, anyhow::Error>((path, opened))
        });
        poll_fn(|cx| {
            if let Poll::Ready(result) = restore.as_mut().poll(cx) {
                return Poll::Ready(Err(match result {
                    Err(error) => error,
                    Ok(path) => anyhow::anyhow!("restore finished before opening {}", path.display()),
                }));
            }
            if let Poll::Ready(result) = open.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            if timeout.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err(anyhow::anyhow!(
                    "timed out opening the new checkout in the existing mock project"
                )));
            }
            Poll::Pending
        }).await?
    };

    let released = opened.send(()).is_ok();
    let restored = restore.await?;
    anyhow::ensure!(released, "checkout gate closed before release");
    assert_eq!(restored, path);
    Ok(restored)
}

#[gpui::test]
async fn test_remote_archive_restore_retries_at_pinned_head(
    app: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(app);
    app.executor().allow_parking();
    server_cx.executor().allow_parking();
    app.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let app_state = app.update(|cx| {
        let state = workspace::AppState::test(cx);
        workspace::init(state.clone(), cx);
        state
    });
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let main = root.join("remote-archive");
    let checkout = root.join("remote checkout");
    std::fs::create_dir(&main).unwrap();
    let git = async |directory: &Path, args: &[&str]| {
        let output = util::command::new_command("git")
            .current_dir(directory)
            .args([
                "-c",
                "user.name=Archive Test",
                "-c",
                "user.email=archive-test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    };
    git(&main, &["init", "--initial-branch=main"]).await;
    git(&main, &["commit", "--allow-empty", "-m", "original"]).await;
    let original = git(&main, &["rev-parse", "HEAD"]).await;
    git(
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "feature",
            checkout.to_str().unwrap(),
        ],
    )
    .await;
    std::fs::write(checkout.join("checkpoint.txt"), "archived remote edits").unwrap();
    std::fs::write(checkout.join("staged.txt"), "archived staged edits").unwrap();
    git(&checkout, &["add", "staged.txt"]).await;
    std::fs::write(checkout.join("staged.txt"), "archived unstaged edits").unwrap();

    let fs = fs::RealFs::new(Some(PathBuf::from("git")), server_cx.executor());
    let (staged, unstaged) = fs
        .open_repo(&checkout.join(".git"), None)
        .unwrap()
        .create_archive_checkpoint()
        .await
        .unwrap();
    let main_repo = fs.open_repo(&main.join(".git"), None).unwrap();
    main_repo
        .create_ref("refs/archived-worktrees/1".into(), unstaged.clone())
        .await
        .unwrap();
    main_repo
        .remove_worktree(checkout.to_path_buf(), true)
        .await
        .unwrap();
    main_repo
        .create_worktree(
            git::repository::CreateWorktreeTarget::Detached {
                base_sha: Some(original.clone()),
            },
            checkout.to_path_buf(),
        )
        .await
        .unwrap();
    std::fs::write(checkout.join("keep.txt"), "new remote edits").unwrap();
    git(&main, &["commit", "--allow-empty", "-m", "moved"]).await;
    let moved = git(&main, &["rev-parse", "HEAD"]).await;
    git(&main, &["branch", "-f", "feature", &moved]).await;

    let (project, _headless, route) =
        start_remote_project(&fs, &main, &app_state, None, app, server_cx).await;
    project
        .read_with(app, |project, cx| project.wait_for_initial_scan(cx))
        .await;
    project
        .update(app, |project, cx| project.git_scans_complete(cx))
        .await;
    let (_window, cx) =
        app.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let archived_ref_target = unstaged.clone();
    let row = ArchivedGitWorktree {
        id: 1,
        worktree_path: checkout.clone(),
        restored_path: None,
        restored_created_at: None,
        main_repo_path: main.clone(),
        branch_name: Some("feature".into()),
        staged_commit_hash: staged,
        unstaged_commit_hash: unstaged,
        original_commit_hash: original.clone(),
    };
    let restored = restore_with_opened_mock_checkout(&project, &row, &route, cx)
        .await
        .unwrap();
    assert_eq!(
        restored,
        checkout.with_file_name("remote checkout-restored")
    );
    assert_eq!(
        fs.load(&checkout.join("keep.txt")).await.unwrap(),
        "new remote edits"
    );
    assert_eq!(
        fs.load(&restored.join("checkpoint.txt")).await.unwrap(),
        "archived remote edits"
    );
    assert_eq!(
        git(&restored, &["show", ":staged.txt"]).await,
        "archived staged edits"
    );
    assert_eq!(
        fs.load(&restored.join("staged.txt")).await.unwrap(),
        "archived unstaged edits"
    );
    let registration = main_repo
        .worktrees()
        .await
        .unwrap()
        .into_iter()
        .find(|worktree| worktree.path == restored)
        .unwrap();
    assert_eq!(registration.sha.as_ref(), original.as_str());
    assert!(registration.ref_name.is_none());
    assert_eq!(
        git(&main, &["rev-parse", "refs/heads/feature"]).await,
        moved
    );
    assert_eq!(
        git(&main, &["rev-parse", "refs/archived-worktrees/1"]).await,
        archived_ref_target
    );

    git(&main, &["branch", "-f", "feature", &original]).await;
    let rejoined = restore_with_opened_mock_checkout(&project, &row, &route, cx)
        .await
        .unwrap();
    assert_eq!(
        git(&rejoined, &["symbolic-ref", "HEAD"]).await,
        "refs/heads/feature"
    );
    assert_eq!(git(&rejoined, &["rev-parse", "HEAD"]).await, original);
    assert_eq!(
        git(&rejoined, &["show", ":staged.txt"]).await,
        "archived staged edits"
    );
    assert_eq!(
        fs.load(&rejoined.join("staged.txt")).await.unwrap(),
        "archived unstaged edits"
    );
    git(&rejoined, &["commit", "-m", "continue restored work"]).await;
    let new_head = git(&rejoined, &["rev-parse", "HEAD"]).await;
    assert_ne!(new_head, original);
    assert_eq!(
        git(&main, &["rev-parse", "refs/heads/feature"]).await,
        new_head
    );

    git(&rejoined, &["switch", "--detach"]).await;
    git(&main, &["branch", "-D", "feature"]).await;
    let recreated = restore_with_opened_mock_checkout(&project, &row, &route, cx)
        .await
        .unwrap();
    assert_eq!(
        git(&recreated, &["symbolic-ref", "HEAD"]).await,
        "refs/heads/feature"
    );
    assert_eq!(
        git(&main, &["rev-parse", "refs/heads/feature"]).await,
        original
    );
    git(&recreated, &["commit", "-m", "continue on recreated branch"]).await;
    let new_head = git(&recreated, &["rev-parse", "HEAD"]).await;
    assert_ne!(new_head, original);
    assert_eq!(
        git(&main, &["rev-parse", "refs/heads/feature"]).await,
        new_head
    );
}

#[gpui::test]
async fn test_remote_linked_worktree_workspace_to_remove_uses_remote_connection(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);

    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let app_state = cx.update(|cx| {
        let app_state = workspace::AppState::test(cx);
        workspace::init(app_state.clone(), cx);
        app_state
    });

    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            "/project",
            serde_json::json!({
                ".git": {},
                "src": {},
            }),
        )
        .await;
    server_fs
        .insert_tree(
            "/external-worktree",
            serde_json::json!({
                ".git": "gitdir: /project/.git/worktrees/feature-a",
                "src": {},
            }),
        )
        .await;
    server_fs.set_branch_name(Path::new("/project/.git"), Some("main"));
    server_fs.insert_branches(Path::new("/project/.git"), &["main", "feature-a"]);
    server_fs
        .add_linked_worktree_for_repo(
            Path::new("/project/.git"),
            false,
            git::repository::Worktree {
                path: PathBuf::from("/external-worktree"),
                ref_name: Some("refs/heads/feature-a".into()),
                sha: "abc".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

    let (worktree_project, _headless, remote_connection) = start_remote_project(
        &server_fs,
        Path::new("/external-worktree"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    worktree_project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;
    cx.run_until_parked();

    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));

    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        MultiWorkspace::test_new(worktree_project.clone(), window, cx)
    });
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let worktree_session_id = acp::SessionId::new(Arc::from("remote-worktree-thread"));
    let worktree_folder_paths = PathList::new(&[PathBuf::from("/external-worktree")]);
    let main_folder_paths = PathList::new(&[PathBuf::from("/project")]);
    let worktree_thread_id = ThreadId::new();
    cx.update(|_window, cx| {
        let metadata = ThreadMetadata {
            thread_id: worktree_thread_id,
            session_id: Some(worktree_session_id.clone()),
            agent_id: agent::ZED_AGENT_ID.clone(),
            title: Some("Remote Worktree Thread".into()),
            title_override: None,
            updated_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
            created_at: None,
            interacted_at: None,
            worktree_paths: WorktreePaths::from_path_lists(
                main_folder_paths,
                worktree_folder_paths.clone(),
            )
            .unwrap(),
            archived: false,
            remote_connection: Some(remote_connection.clone()),
        };
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata, cx));
    });
    cx.run_until_parked();

    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(
                    &worktree_folder_paths,
                    Some(&remote_connection),
                    cx,
                )
            })
            .is_some(),
        "remote linked-worktree workspace should be open before archiving"
    );
    assert!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(&worktree_folder_paths, None, cx)
            })
            .is_none(),
        "the test must exercise a remote-only workspace lookup"
    );
    assert_ne!(
        multi_workspace
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).project_group_key(cx)
            })
            .path_list(),
        &worktree_folder_paths,
        "remote workspace must be classified as a linked worktree under the main project"
    );

    let workspace_to_remove = sidebar.read_with(cx, |sidebar, cx| {
        sidebar
            .linked_worktree_workspace_to_remove(
                &worktree_folder_paths,
                Some(&remote_connection),
                Some(worktree_thread_id),
                None,
                &[],
                cx,
            )
            .map(|workspace| workspace.entity_id())
    });
    let active_workspace_id = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().entity_id()
    });
    assert_eq!(
        workspace_to_remove,
        Some(active_workspace_id),
        "archive helper should resolve the remote linked-worktree workspace"
    );
    assert!(
        server_fs.is_dir(Path::new("/external-worktree")).await,
        "direct helper check should not remove the linked worktree from disk"
    );
}

#[gpui::test]
async fn test_remote_archive_thread_with_disconnected_remote(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    // Remote archival is a metadata operation. Losing connectivity should
    // not block users from clearing a thread from the list.
    init_test(cx);

    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let app_state = cx.update(|cx| {
        let app_state = workspace::AppState::test(cx);
        workspace::init(app_state.clone(), cx);
        app_state
    });

    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });

    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree(
            "/project",
            serde_json::json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}" },
            }),
        )
        .await;
    server_fs.set_branch_name(Path::new("/project/.git"), Some("main"));

    let (project, _headless, _opts) = start_remote_project(
        &server_fs,
        Path::new("/project"),
        &app_state,
        None,
        cx,
        server_cx,
    )
    .await;
    let remote_client = project
        .read_with(cx, |project, _cx| project.remote_client())
        .expect("remote project should expose its client");

    cx.update(|cx| <dyn fs::Fs>::set_global(app_state.fs.clone(), cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);

    let thread_id = acp::SessionId::new(Arc::from("remote-thread"));
    save_thread_metadata(
        thread_id.clone(),
        Some("Remote Thread".into()),
        chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 1, 1, 0, 0, 0).unwrap(),
        None,
        None,
        &project,
        cx,
    );
    cx.run_until_parked();

    // Sanity-check: there is nothing on the remote fs outside the main
    // repo, so archival should not need to touch the server.
    assert!(
        !server_fs.is_dir(Path::new("/worktrees")).await,
        "no linked worktrees on the server before archiving"
    );

    // Disconnect the remote connection before archiving. We don't
    // `run_until_parked` here because the disconnect itself triggers
    // reconnection work that can't complete in the test environment.
    remote_client.update(cx, |client, cx| {
        client.simulate_disconnect(cx).detach();
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.archive_thread(&thread_id, window, cx);
    });
    cx.run_until_parked();

    let is_archived = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&thread_id)
            .map(|t| t.archived)
            .unwrap_or(false)
    });
    assert!(
        is_archived,
        "thread should be archived even when remote is disconnected"
    );

    let entries = visible_entries_as_strings(&sidebar, cx);
    assert!(
        !entries.iter().any(|e| e.contains("Remote Thread")),
        "archived thread should be hidden from sidebar: {entries:?}"
    );
}

#[gpui::test]
async fn test_collab_guest_move_thread_paths_is_noop(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project = project::Project::test(fs, ["/project-a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

    // Set up the sidebar while the project is local. This registers the
    // WorktreePathsChanged subscription for the project.
    let _sidebar = setup_sidebar(&multi_workspace, cx);

    let session_id = acp::SessionId::new(Arc::from("test-thread"));
    save_named_thread_metadata("test-thread", "My Thread", &project, cx).await;

    let thread_id = cx.update(|_window, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry_by_session(&session_id)
            .map(|e| e.thread_id)
            .expect("thread must be in the store")
    });

    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx);
        let entry = store.read(cx).entry(thread_id).unwrap();
        assert_eq!(
            entry.folder_paths().paths(),
            &[PathBuf::from("/project-a")],
            "thread must be saved with /project-a before collab"
        );
    });

    // Transition the project into collab mode. The sidebar's subscription is
    // still active from when the project was local.
    project.update(cx, |project, _cx| {
        project.mark_as_collab_for_testing();
    });

    // Adding a worktree fires WorktreePathsChanged with old_paths = {/project-a}.
    // The sidebar's subscription is still active, so move_thread_paths is called.
    // Without the is_via_collab() guard inside move_thread_paths, this would
    // update the stored thread paths from {/project-a} to {/project-a, /project-b}.
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/project-b", true, cx)
        })
        .await
        .expect("should add worktree");
    cx.run_until_parked();

    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx);
        let entry = store
            .read(cx)
            .entry(thread_id)
            .expect("thread must still exist");
        assert_eq!(
            entry.folder_paths().paths(),
            &[PathBuf::from("/project-a")],
            "thread path must not change when project is via collab"
        );
    });
}

#[gpui::test]
async fn test_local_sidebar_thread_skips_collab_workspace_with_same_paths(cx: &mut TestAppContext) {
    let local_project = init_test_project_with_agent_panel("/project-a", cx).await;
    let fs = local_project.read_with(cx, |project, _| project.fs().clone());
    let collab_project = project::Project::test(fs, ["/project-a".as_ref()], cx).await;
    collab_project.update(cx, |project, _| project.mark_as_collab_for_testing());
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(collab_project, window, cx));
    let collab_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let workspace = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(local_project, window, cx)
    });
    let panel = add_agent_panel(&workspace, cx);

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_updates(vec![acp_v1::SessionUpdate::AgentMessageChunk(
        acp_v1::ContentChunk::new("Done".into()),
    )]);
    open_thread_with_connection(&panel, connection, cx);
    send_message(&panel, cx);
    let thread_id = active_thread_id(&panel, cx);
    let session_id = active_session_id(&panel, cx);
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        assert_eq!(
            workspace_path_list(&collab_workspace, cx),
            workspace_path_list(&workspace, cx)
        );
        assert!(
            collab_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_connection_options(cx)
                .is_none()
        );
        mw.activate(collab_workspace.clone(), None, window, cx);
    });
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, window, cx| {
        let row = sidebar.contents.entries.iter().find(
            |entry| matches!(entry, ListEntry::Thread(row) if row.metadata.thread_id == thread_id),
        );
        let Some(row @ ListEntry::Thread(thread)) = row else {
            panic!("local thread should have a sidebar row");
        };
        assert!(
            matches!(&thread.workspace, ThreadEntryWorkspace::Open(target) if target == &workspace)
        );
        let entry = ActivatableEntry::from_list_entry(row, cx).unwrap();
        assert!(sidebar.activate_entry(&entry, window, cx));
        assert_eq!(sidebar.active_workspace(cx), Some(workspace.clone()));
    });
    cx.run_until_parked();

    sidebar.update_in(cx, |sidebar, window, cx| {
        assert_active_thread(sidebar, &session_id, "local thread should be active");
        sidebar.archive_thread(&session_id, window, cx);
    });
    cx.run_until_parked();

    assert!(panel.read_with(cx, |panel, cx| panel.active_thread_is_draft(cx)));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace
    );
}

#[gpui::test]
async fn test_open_local_archive_does_not_reuse_collab_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let project = project::Project::test(fs, ["/project-a".as_ref()], cx).await;
    project.update(cx, |project, _cx| project.mark_as_collab_for_testing());
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    assert!(multi_workspace.read_with(cx, |multi_workspace, cx| {
        !multi_workspace.workspace().read(cx).project().read(cx).is_local()
    }));

    let path_list = PathList::new(&[PathBuf::from("/project-a")]);
    let thread_id = ThreadId::new();
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                ThreadMetadata {
                    thread_id,
                    session_id: Some(acp::SessionId::new(Arc::from("local-archive"))),
                    agent_id: agent::ZED_AGENT_ID.clone(),
                    title: Some("Local archive".into()),
                    title_override: None,
                    updated_at: Utc::now(),
                    created_at: None,
                    interacted_at: None,
                    worktree_paths: WorktreePaths::from_folder_paths(&path_list),
                    archived: true,
                    remote_connection: None,
                },
                cx,
            )
        });
    });
    cx.run_until_parked();

    let metadata = cx.update(|_, cx| {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(thread_id)
            .cloned()
            .expect("archived metadata should exist before restore")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();

    let restored_workspace = multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace
            .workspaces()
            .find(|workspace| {
                PathList::new(&workspace.read(cx).root_paths(cx)) == path_list
                    && workspace.read(cx).project().read(cx).is_local()
            })
            .cloned()
            .expect("expected local workspace for local archived thread")
    });
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone()),
        restored_workspace,
        "expected local workspace to be active after restoring archive"
    );
}

#[gpui::test]
async fn test_cmd_click_project_header_returns_to_last_active_linked_worktree_workspace(
    cx: &mut TestAppContext,
) {
    // Regression test for: cmd-clicking a project group header should return
    // the user to the workspace they most recently had active in that group,
    // including workspaces rooted at a linked worktree.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());

    fs.insert_tree(
        "/project-a",
        serde_json::json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    fs.insert_tree("/project-b", serde_json::json!({ "src": {} }))
        .await;

    fs.add_linked_worktree_for_repo(
        Path::new("/project-a/.git"),
        false,
        git::repository::Worktree {
            path: std::path::PathBuf::from("/wt-feature-a"),
            ref_name: Some("refs/heads/feature-a".into()),
            sha: "aaa".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;

    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let main_project_a = project::Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let worktree_project_a =
        project::Project::test(fs.clone(), ["/wt-feature-a".as_ref()], cx).await;
    let project_b = project::Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;

    main_project_a
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;
    worktree_project_a
        .update(cx, |p, cx| p.git_scans_complete(cx))
        .await;

    // The multi-workspace starts with the main-paths workspace of group A
    // as the initially active workspace.
    let (multi_workspace, cx) = cx
        .add_window_view(|window, cx| MultiWorkspace::test_new(main_project_a.clone(), window, cx));

    let sidebar = setup_sidebar(&multi_workspace, cx);

    // Capture the initially active workspace (group A's main-paths workspace)
    // *before* registering additional workspaces, since `workspaces()` returns
    // retained workspaces in registration order — not activation order — and
    // the multi-workspace's starting workspace may not be retained yet.
    let main_workspace_a = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    // Register the linked-worktree workspace (group A) and the group-B
    // workspace. Both get retained by the multi-workspace.
    let worktree_workspace_a = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(worktree_project_a.clone(), window, cx)
    });
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b.clone(), window, cx)
    });

    cx.run_until_parked();

    // Step 1: activate the linked-worktree workspace. The MultiWorkspace
    // records this as the last-active workspace for group A on its
    // ProjectGroupState. (We don't assert on the initial active workspace
    // because `test_add_workspace` may auto-activate newly registered
    // workspaces — what matters for this test is the explicit sequence of
    // activations below.)
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(worktree_workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        worktree_workspace_a,
        "linked-worktree workspace should be active after step 1"
    );

    // Step 2: switch to the workspace for group B. Group A's last-active
    // workspace remains the linked-worktree one (group B getting activated
    // records *its own* last-active workspace, not group A's).
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_b.clone(), None, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        workspace_b,
        "group B's workspace should be active after step 2"
    );

    // Step 3: simulate cmd-click on group A's header. The project group key
    // for group A is derived from the *main-paths* workspace (linked-worktree
    // workspaces share the same key because it normalizes to main-worktree
    // paths).
    let group_a_key = main_workspace_a.read_with(cx, |ws, cx| ws.project_group_key(cx));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.activate_or_open_workspace_for_group(&group_a_key, window, cx);
    });
    cx.run_until_parked();

    // Expected: we're back in the linked-worktree workspace, not the
    // main-paths one.
    let active_after_cmd_click = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    assert_eq!(
        active_after_cmd_click, worktree_workspace_a,
        "cmd-click on group A's header should return to the last-active \
         linked-worktree workspace, not the main-paths workspace"
    );
    assert_ne!(
        active_after_cmd_click, main_workspace_a,
        "cmd-click must not fall back to the main-paths workspace when a \
         linked-worktree workspace was the last-active one for the group"
    );
}

#[test]
fn test_split_leading_icon_char() {
    // A leading symbol set off by whitespace is pulled out and trimmed from the
    // title.
    let (icon, title, positions) =
        split_leading_icon_char(&"✳ Implement separate config".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "✳");
    assert_eq!(title.as_ref(), "Implement separate config");
    assert_eq!(positions, Vec::<usize>::new());

    // No prefix when the title starts with a letter.
    assert!(split_leading_icon_char(&"Implement separate config".into(), &[]).is_none());

    // Leading whitespace is not treated as a prefix.
    assert!(split_leading_icon_char(&" leading space".into(), &[]).is_none());

    // An alphanumeric prefix such as a version marker is not treated as an icon.
    assert!(split_leading_icon_char(&"v1 Running".into(), &[]).is_none());
    assert!(split_leading_icon_char(&"1 first".into(), &[]).is_none());

    // A title consisting only of a symbol (no whitespace separator) is left
    // untouched.
    assert!(split_leading_icon_char(&"✳".into(), &[]).is_none());
    assert!(split_leading_icon_char(&"✳Thinking".into(), &[]).is_none());

    // A run of the same symbol collapses to a single glyph.
    let (icon, title, _) = split_leading_icon_char(&">>> Thinking".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), ">");
    assert_eq!(title.as_ref(), "Thinking");

    // Surrounding ASCII brackets are stripped so the inner glyph is used.
    let (icon, title, _) = split_leading_icon_char(&"[!] codex waiting".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "!");
    assert_eq!(title.as_ref(), "codex waiting");

    // A run of dots is condensed into an ellipsis.
    let (icon, title, _) = split_leading_icon_char(&"... working".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "\u{2026}");
    assert_eq!(title.as_ref(), "working");

    let (icon, title, _) = split_leading_icon_char(&"[...] working".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "\u{2026}");
    assert_eq!(title.as_ref(), "working");

    let (icon, title, _) = split_leading_icon_char(&"[…] working".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "\u{2026}");
    assert_eq!(title.as_ref(), "working");

    // Multi-codepoint emoji are kept intact rather than sliced mid-cluster.
    let (icon, title, _) = split_leading_icon_char(&"🇺🇸 flag".into(), &[]).unwrap();
    assert_eq!(icon.as_ref(), "🇺🇸");
    assert_eq!(title.as_ref(), "flag");

    // Highlight positions are shifted to account for the stripped prefix, and
    // positions that fall inside the stripped prefix are dropped.
    let title: SharedString = "# abc".into();
    let abc_offset = title.find('a').unwrap();
    let (icon, trimmed, positions) =
        split_leading_icon_char(&title, &[0, abc_offset, abc_offset + 1]).unwrap();
    assert_eq!(icon.as_ref(), "#");
    assert_eq!(trimmed.as_ref(), "abc");
    assert_eq!(positions, vec![0, 1]);
}

#[gpui::test]
async fn test_find_or_create_workspace_returns_the_created_remote_workspace(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let local_project = init_test_project("/local", cx).await;
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
    let local_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let server_fs = FakeFs::new(server_cx.executor());
    server_fs
        .insert_tree("/remote-project", serde_json::json!({ "src": {} }))
        .await;
    let (opts, server_session, _) = remote::RemoteClient::fake_server(cx, server_cx);
    server_cx.update(remote_server::HeadlessProject::init);
    let server_executor = server_cx.executor();
    let _headless = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session,
                fs: server_fs.clone(),
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor)),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let remote_client = remote::RemoteClient::connect_mock(opts.clone(), cx).await;

    // Stand in for the save prompt from a concurrent workspace removal: as
    // soon as the remote workspace is activated mid-open, activate the local
    // workspace again. The open must still return the workspace it created,
    // not whichever workspace is active once it finishes.
    multi_workspace.update_in(cx, |_, window, cx| {
        let local_workspace = local_workspace.clone();
        cx.subscribe_in(&cx.entity(), window, move |this, _, event, window, cx| {
            if matches!(event, MultiWorkspaceEvent::WorkspaceAdded(_)) {
                this.activate(local_workspace.clone(), None, window, cx);
            }
        })
        .detach();
    });

    let created = multi_workspace
        .update_in(cx, |mw, window, cx| {
            let key = ProjectGroupKey::new(
                Some(opts.clone()),
                PathList::new(&[PathBuf::from("/remote-project")]),
            );
            mw.find_or_create_workspace(
                PathList::new(&[PathBuf::from("/remote-project")]),
                Some(opts),
                Some(key),
                move |_, _, _| Task::ready(Ok(Some(remote_client))),
                None,
                workspace::OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("opening the remote project should succeed");
    cx.run_until_parked();

    assert_eq!(
        created.read_with(cx, |workspace, cx| PathList::new(&workspace.root_paths(cx))),
        PathList::new(&[PathBuf::from("/remote-project")]),
        "the returned workspace should be the remote workspace that was created"
    );
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        local_workspace,
        "the local workspace should have re-activated during the open"
    );
}

#[gpui::test]
async fn test_rootless_remote_group_cold_open_survives_opening_local_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let local_project = init_test_project("/local", cx).await;
    cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    server_cx.update(|cx| {
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
    let local_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    let server_fs = FakeFs::new(server_cx.executor());
    let (options, server_session, _) = remote::RemoteClient::fake_server(cx, server_cx);
    server_cx.update(remote_server::HeadlessProject::init);
    let server_executor = server_cx.executor();
    let _headless = server_cx.new(|cx| {
        remote_server::HeadlessProject::new(
            remote_server::HeadlessAppState {
                session: server_session,
                fs: server_fs,
                http_client: Arc::new(http_client::BlockedHttpClient),
                node_runtime: node_runtime::NodeRuntime::unavailable(),
                languages: Arc::new(language::LanguageRegistry::new(server_executor)),
                extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let remote_client = remote::RemoteClient::connect_mock(options.clone(), cx).await;
    let key = ProjectGroupKey::new(Some(options.clone()), PathList::default());
    let remote_workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.restore_project_groups(
                vec![workspace::SerializedProjectGroupState {
                    key: key.clone(),
                    expanded: false,
                }],
                cx,
            );
            assert!(mw.workspaces_for_project_group(&key, cx).next().is_none());
            mw.find_or_create_workspace(
                PathList::default(),
                Some(options),
                Some(key.clone()),
                move |_, _, _| Task::ready(Ok(Some(remote_client))),
                None,
                workspace::OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("cold opening a rootless remote group should succeed");
    assert_eq!(
        remote_workspace.read_with(cx, |ws, cx| ws.project_group_key(cx)),
        key
    );
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        remote_workspace
    );

    let opened = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from("/local")],
                workspace::OpenMode::Activate,
                window,
                cx,
            )
        })
        .await
        .expect("opening a local project should succeed");
    assert_eq!(opened, local_workspace);
    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(mw.workspace(), &local_workspace);
        assert!(mw.is_workspace_retained(&remote_workspace));
        let groups = mw.project_groups(cx);
        let group = groups.iter().find(|group| group.key == key).unwrap();
        assert!(!group.expanded);
        assert_eq!(group.workspaces, vec![remote_workspace]);
    });
}

fn set_sidebar_test_panel_alpha(alpha: f32, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        let mut theme = cx.theme().as_ref().clone();
        theme.styles.colors.background = Hsla::from(gpui::rgb(0xdcdcdd));
        theme.styles.colors.surface_background = Hsla::from(gpui::rgb(0xff00ff));
        theme.styles.colors.panel_background = Hsla::from(gpui::rgb(0xebebec)).alpha(alpha);
        theme.styles.colors.element_background = Hsla::from(gpui::rgb(0xebebec));
        theme.styles.colors.ghost_element_hover = Hsla::from(gpui::rgb(0xdfdfe0));
        theme::GlobalTheme::update_theme(cx, Arc::new(theme));
        window.refresh();
    });
    cx.run_until_parked();
}

fn assert_sidebar_action_hover(
    selector: &'static str,
    row_bounds: Bounds<Pixels>,
    cx: &mut VisualTestContext,
) {
    cx.simulate_mouse_move(row_bounds.center(), None, Modifiers::default());
    let button_bounds = cx.debug_bounds(selector).expect("visible row action");
    assert_eq!(
        row_bounds.intersect(&button_bounds),
        button_bounds,
        "{selector}: action must belong to the row"
    );
    cx.simulate_mouse_move(button_bounds.center(), None, Modifiers::default());
    let background = sidebar_painted_background_at(button_bounds.center(), cx);
    assert_ne!(
        background,
        sidebar_painted_background_at(row_bounds.center(), cx),
        "{selector}: hovered action must contrast with the row"
    );
}

fn sidebar_painted_background_at(position: Point<Pixels>, cx: &mut VisualTestContext) -> u32 {
    cx.update(|window, _| {
        let position = position.scale(window.scale_factor());
        let color = window
            .painted_quads()
            .into_iter()
            .filter(|quad| {
                !quad.background.is_transparent()
                    && quad
                        .bounds
                        .intersect(&quad.content_mask.bounds)
                        .contains(&position)
            })
            .max_by_key(|quad| quad.order)
            .expect("painted background at pointer")
            .background
            .as_solid()
            .expect("solid background at pointer");
        u32::from(Rgba::from(color))
    })
}

#[derive(Debug, PartialEq)]
enum FocusedRegion {
    TitleBar,
    Sidebar,
    Panel,
    Pane,
}

#[derive(Debug, PartialEq)]
struct WindowCorners {
    top_left: WindowCorner,
    top_right: WindowCorner,
    bottom_left: WindowCorner,
    bottom_right: WindowCorner,
}

#[derive(Debug, PartialEq)]
enum WindowCorner {
    Rounded,
    Square,
    Overflow,
    Gap,
}

fn window_corners(cx: &mut VisualTestContext) -> WindowCorners {
    cx.update(|window, _| {
        let scale_factor = window.scale_factor();
        let frame = Bounds::new(Point::default(), window.viewport_size())
            .inset(theme::CLIENT_SIDE_DECORATION_SHADOW)
            .scale(scale_factor);
        let quads = window.painted_quads();
        let outline = quads
            .iter()
            .find(|quad| quad.bounds == frame && !quad.border_color.is_transparent())
            .expect("window frame border");
        let probe_offset = 1.5 * scale_factor;
        let corner = |x: ScaledPixels, y: ScaledPixels, direction_x: f32, direction_y: f32| {
            let probe = point(
                ScaledPixels(x.0 + direction_x * probe_offset),
                ScaledPixels(y.0 + direction_y * probe_offset),
            );
            let inside_outline =
                rounded_bounds_contain(outline.bounds, outline.corner_radii, probe);
            let painted = quads.iter().any(|quad| {
                !quad.background.is_transparent()
                    && quad.content_mask.bounds.contains(&probe)
                    && rounded_bounds_contain(quad.bounds, quad.corner_radii, probe)
            });
            match (inside_outline, painted) {
                (false, false) => WindowCorner::Rounded,
                (true, true) => WindowCorner::Square,
                (false, true) => WindowCorner::Overflow,
                (true, false) => WindowCorner::Gap,
            }
        };
        WindowCorners {
            top_left: corner(frame.left(), frame.top(), 1., 1.),
            top_right: corner(frame.right(), frame.top(), -1., 1.),
            bottom_right: corner(frame.right(), frame.bottom(), -1., -1.),
            bottom_left: corner(frame.left(), frame.bottom(), 1., -1.),
        }
    })
}

fn rounded_bounds_contain(
    bounds: Bounds<ScaledPixels>,
    corner_radii: Corners<ScaledPixels>,
    position: Point<ScaledPixels>,
) -> bool {
    bounds.contains(&position)
        && [
            (corner_radii.top_left, bounds.left(), bounds.top(), 1., 1.),
            (
                corner_radii.top_right,
                bounds.right(),
                bounds.top(),
                -1.,
                1.,
            ),
            (
                corner_radii.bottom_right,
                bounds.right(),
                bounds.bottom(),
                -1.,
                -1.,
            ),
            (
                corner_radii.bottom_left,
                bounds.left(),
                bounds.bottom(),
                1.,
                -1.,
            ),
        ]
        .into_iter()
        .all(
            |(radius, x, y, direction_x, direction_y): (_, _, _, f32, f32)| {
                let center_x = x.0 + direction_x * radius.0;
                let center_y = y.0 + direction_y * radius.0;
                let distance_x = (center_x - position.x.0) * direction_x;
                let distance_y = (center_y - position.y.0) * direction_y;
                distance_x <= 0. || distance_y <= 0. || distance_x.hypot(distance_y) <= radius.0
            },
        )
}

#[cfg(target_os = "macos")]
struct HeaderSearchOffsets {
    shown: Pixels,
    hidden: Pixels,
    fullscreen: Pixels,
}

#[cfg(target_os = "macos")]
fn header_search_offsets(
    selector: &'static str,
    cx: &mut VisualTestContext,
) -> HeaderSearchOffsets {
    let offset = |visibility, cx: &mut VisualTestContext| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.title_bar.get_or_insert_default().show = Some(visibility);
            });
        });
        cx.run_until_parked();
        cx.debug_bounds(selector)
            .expect("header search is rendered")
            .left()
    };
    let shown = offset(TitleBarVisibility::Always, cx);
    let hidden = offset(TitleBarVisibility::Never, cx);
    cx.update(|window, _| window.toggle_fullscreen());
    cx.run_until_parked();
    let fullscreen = offset(TitleBarVisibility::Always, cx);
    cx.update(|window, _| window.toggle_fullscreen());
    cx.run_until_parked();
    HeaderSearchOffsets {
        shown,
        hidden,
        fullscreen,
    }
}

fn menu_label_names(labels: &[WorkspaceMenuWorktreeLabel]) -> Vec<(String, Option<String>)> {
    labels
        .iter()
        .map(|label| {
            (
                label.primary_name.to_string(),
                label.secondary_name.as_ref().map(|name| name.to_string()),
            )
        })
        .collect()
}

fn project_menu_handle(
    sidebar: &Entity<Sidebar>,
    project_group_key: &ProjectGroupKey,
    cx: &mut gpui::VisualTestContext,
) -> PopoverMenuHandle<ContextMenu> {
    sidebar
        .read_with(cx, |sidebar, _| {
            let header_index = sidebar.contents.entries.iter().position(|entry| {
                matches!(entry, ListEntry::ProjectHeader { key, .. } if key == project_group_key)
            })?;
            sidebar
                .project_header_menu_handles
                .get(&header_index)
                .cloned()
        })
        .unwrap()
}

fn simulate_frames(cx: &mut gpui::VisualTestContext) {
    for _ in 0..2 {
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
    }
}

fn active_root_paths(
    multi_workspace: &Entity<MultiWorkspace>,
    cx: &mut gpui::VisualTestContext,
) -> Vec<PathBuf> {
    multi_workspace.read_with(cx, |multi_workspace, cx| {
        multi_workspace
            .workspace()
            .read(cx)
            .root_paths(cx)
            .iter()
            .map(|root_path| root_path.to_path_buf())
            .collect()
    })
}

async fn entries_after_folder_change(
    sidebar: &Entity<Sidebar>,
    project: &Entity<project::Project>,
    add_tools_folder: bool,
    cx: &mut gpui::VisualTestContext,
) -> Vec<String> {
    let tools_path = Path::new(util::path!("/tools"));
    if add_tools_folder {
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(tools_path, true, cx)
            })
            .await
            .unwrap();
    } else {
        project.update(cx, |project, cx| {
            let worktree_id = project
                .visible_worktrees(cx)
                .find(|worktree| worktree.read(cx).abs_path().as_ref() == tools_path)
                .map(|worktree| worktree.read(cx).id());
            if let Some(worktree_id) = worktree_id {
                project.remove_worktree(worktree_id, cx);
            }
        });
    }
    updated_entries(sidebar, cx)
}

fn save_terminal_metadata_with_main_paths(
    title: &'static str,
    folder_paths: PathList,
    main_worktree_paths: PathList,
    created_at: DateTime<Utc>,
    cx: &mut TestAppContext,
) {
    cx.update(|cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                TerminalThreadMetadata {
                    shpool_context: None,
                    terminal_id: agent_ui::TerminalId::test_new(),
                    title: title.into(),
                    custom_title: None,
                    created_at,
                    worktree_paths: WorktreePaths::from_path_lists(
                        main_worktree_paths,
                        folder_paths,
                    )
                    .unwrap(),
                    remote_connection: None,
                    working_directory: None,
                },
                cx,
            );
        });
    });
    cx.run_until_parked();
}

fn confirm_project_menu_row(
    menu_handle: &PopoverMenuHandle<ContextMenu>,
    row: usize,
    cx: &mut gpui::VisualTestContext,
) -> bool {
    cx.update(|window, cx| {
        menu_handle.hide(cx);
        menu_handle.show(window, cx);
    });
    cx.run_until_parked();
    simulate_frames(cx);
    cx.dispatch_action(SelectFirst);
    for _ in 0..row {
        cx.dispatch_action(SelectNext);
    }
    cx.update(|window, cx| window.dispatch_action(Box::new(Confirm), cx));
    menu_handle.is_deployed()
}

fn updated_entries(sidebar: &Entity<Sidebar>, cx: &mut gpui::VisualTestContext) -> Vec<String> {
    cx.run_until_parked();
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    visible_entries_as_strings(sidebar, cx)
}

fn set_threads_sidebar_in_agent_panel(in_agent_panel: bool, cx: &mut VisualTestContext) {
    cx.update(|_window, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(
                    &format!(r#"{{"agent": {{"threads_sidebar": {{"in_agent_panel": {in_agent_panel}}}}}}}"#),
                    cx,
                )
                .unwrap();
        });
    });
}

#[gpui::test]
async fn test_agent_panel_retains_rootless_remote_workspace(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    let params = cx.update(workspace::AppState::test);
    cx.update(|cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"agent":{"threads_sidebar":{"in_agent_panel":true}}}"#,
                    cx,
                )
                .unwrap();
        })
    });
    let (options, server, guard) = remote::RemoteClient::fake_server(cx, server_cx);
    let ping = server_cx.new(|_| ());
    server.add_request_handler::<client::proto::Ping, _, _, _>(ping.downgrade(), |_, _, _| async {
        Ok(client::proto::Ack {})
    });
    drop(guard);
    let client = remote::RemoteClient::connect_mock(options, cx).await;
    let project = cx.update(|cx| {
        project::Project::remote(
            client,
            params.client.clone(),
            params.node_runtime.clone(),
            params.user_store.clone(),
            params.languages.clone(),
            params.fs.clone(),
            false,
            cx,
        )
    });
    let (multi_workspace, cx) = cx.add_window_view({
        let params = params.clone();
        move |window, cx| {
            let workspace =
                cx.new(|cx| workspace::Workspace::new(None, project, params, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        }
    });
    let remote_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    assert!(remote_workspace.read_with(cx, |workspace, cx| workspace.root_paths(cx).is_empty()));
    assert!(multi_workspace.read_with(cx, |mw, _| mw.is_workspace_retained(&remote_workspace)));
    multi_workspace.read_with(cx, |mw, cx| {
        mw.assert_project_group_key_integrity(cx).unwrap()
    });
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    for enabled in [false, true, false, true] {
        set_threads_sidebar_in_agent_panel(enabled, cx);
        cx.run_until_parked();
        sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
        cx.run_until_parked();
        if enabled {
            assert!(
                multi_workspace.read_with(cx, |mw, _| mw.is_workspace_retained(&remote_workspace))
            );
            multi_workspace.read_with(cx, |mw, cx| {
                mw.assert_project_group_key_integrity(cx).unwrap()
            });
        }
        assert!(sidebar.read_with(cx, |sidebar, _| sidebar.contents.has_open_projects));
    }
    let local = cx.update(|_, cx| {
        project::Project::local(
            params.client.clone(),
            params.node_runtime.clone(),
            params.user_store.clone(),
            params.languages.clone(),
            params.fs.clone(),
            None,
            project::LocalProjectFlags::default(),
            cx,
        )
    });
    multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = cx.new(|cx| workspace::Workspace::new(None, local, params, window, cx));
        mw.activate(workspace, None, window, cx)
    });
    assert!(multi_workspace.read_with(cx, |mw, _| {
        mw.is_workspace_retained(&remote_workspace)
            && mw
                .workspaces()
                .any(|workspace| workspace == &remote_workspace)
    }));
    multi_workspace.read_with(cx, |mw, cx| {
        mw.assert_project_group_key_integrity(cx).unwrap()
    });
    let remote_key =
        remote_workspace.read_with(cx, |workspace, cx| workspace.project_group_key(cx));
    assert!(
        !remote_key.is_empty(),
        "rootless remote workspaces keep their host identity"
    );
    multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.project_group_keys().contains(&remote_key),
            "the retained remote workspace still requires its project-group metadata"
        );
        assert!(
            mw.workspace().read(cx).project_group_key(cx).is_empty(),
            "the local fixture has no project group"
        );
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    assert!(
        sidebar.read_with(cx, |sidebar, _| sidebar.contents.entries.iter().any(
            |entry| { matches!(entry, ListEntry::ProjectHeader { key, .. } if key == &remote_key) }
        ))
    );
    assert!(sidebar.read_with(cx, |sidebar, _| sidebar.contents.has_open_projects));

    // The archived thread still belongs to the remote host without folder paths.
    let metadata = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new("rootless-remote".to_string())),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Rootless Remote Thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::default()),
        archived: true,
        remote_connection: remote_key.host().cloned(),
    };
    cx.update(|_, cx| {
        ThreadMetadataStore::global(cx).update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(metadata, window, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspace().clone()),
        remote_workspace,
        "restoring a rootless remote thread must return to its host",
    );
}

#[gpui::test]
async fn test_rootless_remote_history_is_visible_without_open_project(cx: &mut TestAppContext) {
    init_test(cx);
    let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    let remote_key = |host: &str| {
        ProjectGroupKey::new(
            Some(remote::RemoteConnectionOptions::Ssh(
                remote::SshConnectionOptions {
                    host: host.into(),
                    ..Default::default()
                },
            )),
            PathList::default(),
        )
    };
    let first = remote_key("first-host");
    let second = remote_key("second-host");
    multi_workspace.update(cx, |mw, cx| {
        mw.restore_project_groups(
            vec![
                workspace::SerializedProjectGroupState {
                    key: first.clone(),
                    expanded: true,
                },
                workspace::SerializedProjectGroupState {
                    key: second.clone(),
                    expanded: true,
                },
            ],
            cx,
        )
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    cx.run_until_parked();
    sidebar.read_with(cx, |sidebar, _| {
        assert!(sidebar.contents.has_open_projects);
        let headers = sidebar
            .contents
            .entries
            .iter()
            .filter_map(|entry| match entry {
                ListEntry::ProjectHeader { key, label, .. } => Some((key, label.to_string())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            headers
                .iter()
                .any(|(key, label)| *key == &first && label == "first-host")
        );
        assert!(
            headers
                .iter()
                .any(|(key, label)| *key == &second && label == "second-host")
        );
        assert_ne!(
            first.display_name(&Default::default()),
            second.display_name(&Default::default())
        );
    });
}

#[gpui::test]
async fn test_agent_panel_sidebar_keeps_empty_workspace_transient(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
    let project = project::Project::test(fs, [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());

    for in_agent_panel in [true, false, true] {
        set_threads_sidebar_in_agent_panel(in_agent_panel, cx);
        cx.run_until_parked();
        sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
        cx.run_until_parked();
        multi_workspace.read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspace(), &workspace);
            assert_eq!(mw.workspaces().count(), 1);
            assert!(mw.project_group_keys().is_empty());
            assert!(!mw.active_workspace_is_retained());
        });
    }
}

#[gpui::test]
async fn test_m2_in_agent_panel_does_not_clobber_sidebar_open_state(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);

    assert!(!multi_workspace.read_with(cx, |mw, _| mw.sidebar_open()));

    set_threads_sidebar_in_agent_panel(true, cx);

    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    assert!(
        !multi_workspace.read_with(cx, |mw, _| mw.sidebar_open()),
        "sidebar_open must not be forced to true when in_agent_panel is true"
    );
}

#[gpui::test]
async fn test_m2_in_agent_panel_tab_order_stable_across_thread_updates(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let paths = PathList::new(&[PathBuf::from("/my-project")]);

    let t0 = chrono::DateTime::parse_from_rfc3339("2024-01-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t1 = chrono::DateTime::parse_from_rfc3339("2024-01-01T10:00:10Z")
        .unwrap()
        .with_timezone(&Utc);
    let t2 = chrono::DateTime::parse_from_rfc3339("2024-01-01T10:00:20Z")
        .unwrap()
        .with_timezone(&Utc);

    // Thread 1: legacy thread without created_at, initially updated_at = t0
    let metadata1 = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new("t0".to_string())),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some(SharedString::from("Thread 1")),
        title_override: None,
        updated_at: t0,
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths.clone()).unwrap(),
        archived: false,
        remote_connection: None,
    };
    // Thread 2: created_at = t1, updated_at = t1
    let metadata2 = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new("t1".to_string())),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some(SharedString::from("Thread 2")),
        title_override: None,
        updated_at: t1,
        created_at: Some(t1),
        interacted_at: None,
        worktree_paths: WorktreePaths::from_path_lists(paths.clone(), paths).unwrap(),
        archived: false,
        remote_connection: None,
    };
    cx.update(|cx| {
        let store = ThreadMetadataStore::global(cx);
        store.update(cx, |store, cx| {
            store.save(metadata1, cx);
            store.save(metadata2, cx);
        });
    });

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);

    multi_workspace.update(cx, |mw, cx| {
        mw.retain_active_workspace(cx);
    });

    set_threads_sidebar_in_agent_panel(true, cx);

    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    let initial_tabs = sidebar.read_with(cx, |s, _cx| {
        s.ordered_thread_tab_entries()
            .into_iter()
            .filter_map(|(_, entry)| match entry {
                ListEntry::Thread(t) => t.metadata.title.as_ref().map(|title| title.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(initial_tabs, vec!["Thread 1", "Thread 2"]);

    // Update Thread 1's updated_at to t2 (which is AFTER Thread 2's created_at)
    cx.update(|_window, cx| {
        let store = ThreadMetadataStore::global(cx);
        let mut m = store
            .read(cx)
            .entries()
            .find(|e| e.title.as_deref() == Some("Thread 1"))
            .cloned()
            .unwrap();
        m.updated_at = t2;
        store.update(cx, |store, cx| store.save(m, cx));
    });

    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    let after_tabs = sidebar.read_with(cx, |s, _cx| {
        s.ordered_thread_tab_entries()
            .into_iter()
            .filter_map(|(_, entry)| match entry {
                ListEntry::Thread(t) => t.metadata.title.as_ref().map(|title| title.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(
        after_tabs,
        vec!["Thread 1", "Thread 2"],
        "Tab order must remain stable when thread is updated"
    );
}

#[gpui::test]
async fn test_m2_empty_draft_not_dropped_during_pending_activation(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let paths = PathList::new(&[PathBuf::from("/my-project")]);
    let draft_thread_id =
        save_draft_metadata_with_main_paths(None, paths.clone(), paths, Utc::now(), cx);

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let sidebar = setup_sidebar_closed(&multi_workspace, cx);

    set_threads_sidebar_in_agent_panel(true, cx);

    // Set pending activation to this draft
    sidebar.update(cx, |s, cx| {
        s.pending_thread_activation = Some(draft_thread_id);
        s.update_entries(cx);
    });
    cx.run_until_parked();

    let has_draft = sidebar.read_with(cx, |s, _| {
        s.contents.entries.iter().any(|e| match e {
            ListEntry::Thread(t) => t.metadata.thread_id == draft_thread_id,
            _ => false,
        })
    });
    assert!(
        has_draft,
        "Empty draft should not be dropped while it is the pending activation target"
    );
}

#[gpui::test]
async fn test_stock_empty_draft_dropped_during_pending_activation_when_not_in_agent_panel(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let paths = PathList::new(&[PathBuf::from("/my-project")]);
    let draft_thread_id =
        save_draft_metadata_with_main_paths(None, paths.clone(), paths, Utc::now(), cx);
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    set_threads_sidebar_in_agent_panel(false, cx);
    let sidebar = setup_sidebar(&multi_workspace, cx);

    sidebar.update(cx, |s, cx| {
        s.pending_thread_activation = Some(draft_thread_id);
        s.update_entries(cx);
    });
    cx.run_until_parked();

    let has_draft = sidebar.read_with(cx, |s, _| {
        s.contents
            .entries
            .iter()
            .any(|e| matches!(e, ListEntry::Thread(t) if t.metadata.thread_id == draft_thread_id))
    });
    assert!(
        !has_draft,
        "Stock behavior requires empty draft to be dropped during pending activation"
    );
}

#[gpui::test]
async fn test_m2_active_entry_synced_from_agent_panel_on_startup(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let panel = add_agent_panel(&workspace, cx);

    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Terminal", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    set_threads_sidebar_in_agent_panel(true, cx);

    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    let active_terminal = sidebar.read_with(cx, |s, _| match &s.active_entry {
        Some(ActiveEntry::Terminal {
            terminal_id: tid, ..
        }) => Some(*tid),
        _ => None,
    });
    assert_eq!(
        active_terminal,
        Some(terminal_id),
        "Sidebar active_entry should be synchronized from AgentPanel on startup"
    );
}

#[gpui::test]
async fn test_stock_active_entry_not_synced_from_agent_panel_when_not_in_agent_panel(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let panel = add_agent_panel(&workspace, cx);

    let _terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Dev Terminal", true, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();

    set_threads_sidebar_in_agent_panel(false, cx);

    let sidebar = setup_sidebar_closed(&multi_workspace, cx);
    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    let active_terminal = sidebar.read_with(cx, |s, _| match &s.active_entry {
        Some(ActiveEntry::Terminal {
            terminal_id: tid, ..
        }) => Some(*tid),
        _ => None,
    });
    assert_eq!(
        active_terminal, None,
        "Sidebar active_entry should remain None on startup when in_agent_panel is false"
    );
}

#[test]
fn test_terminal_remote_connection_match_distinguishes_ssh_arguments() {
    use remote::SshConnectionOptions;

    let connection = |args: &[&str]| {
        RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "example.com".into(),
            username: Some("developer".into()),
            port: Some(22),
            args: Some(args.iter().map(|arg| (*arg).to_string()).collect()),
            ..Default::default()
        })
    };
    let persisted = connection(&["-F", "work.conf"]);
    let same_endpoint = connection(&["-F", "work.conf"]);
    let different_endpoint = connection(&["-F", "personal.conf"]);

    assert!(same_terminal_remote_connection(
        Some(&persisted),
        Some(&same_endpoint)
    ));
    assert!(!same_terminal_remote_connection(
        Some(&persisted),
        Some(&different_endpoint)
    ));
    let without = connection(&[]);
    let mut restored = without.clone();
    if let RemoteConnectionOptions::Ssh(options) = &mut restored {
        options.args = None;
    }
    assert!(same_terminal_remote_connection(
        Some(&without),
        Some(&restored)
    ));
}

#[gpui::test]
async fn test_project_tab_opens_panel_only_after_closed_target_workspace_loads(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    agent_ui::test_support::init_test(cx);
    cx.update(|cx| {
        cx.observe_new(
            |workspace: &mut Workspace,
             window: Option<&mut Window>,
             cx: &mut gpui::Context<Workspace>| {
                if let Some(window) = window {
                    let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
                    workspace.add_panel(panel, window, cx);
                    workspace.close_panel::<AgentPanel>(window, cx);
                }
            },
        )
        .detach();
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/source-project", serde_json::json!({ "src": {} }))
        .await;
    fs.insert_tree("/closed-target", serde_json::json!({ "src": {} }))
        .await;
    cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

    let source_project = project::Project::test(fs.clone(), ["/source-project".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(source_project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let source_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

    source_workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<AgentPanel>(window, cx);
        workspace.close_panel::<AgentPanel>(window, cx);
    });
    assert!(!source_workspace.read_with(cx, |_, cx| {
        AgentPanel::is_visible(&source_workspace, cx)
    }));

    let target_key = ProjectGroupKey::new(
        None,
        PathList::new(&[std::path::PathBuf::from("/closed-target")]),
    );
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.activate_or_open_workspace_for_group_and_open_agent_panel(&target_key, window, cx);
    });
    cx.run_until_parked();

    let target_workspace = multi_workspace.read_with(cx, |multi_workspace, cx| {
        let workspace = multi_workspace.workspace().clone();
        assert_eq!(workspace.read(cx).project_group_key(cx), target_key);
        workspace
    });
    assert!(target_workspace.read_with(cx, |_, cx| {
        AgentPanel::is_visible(&target_workspace, cx)
    }));
    assert!(
        !source_workspace.read_with(cx, |_, cx| {
            AgentPanel::is_visible(&source_workspace, cx)
        }),
        "opening a closed project tab must not reopen the source project's panel"
    );
}

#[gpui::test]
async fn test_sidebar_close_waits_for_pending_terminal_startup(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project", cx).await;
    let fake = project.update(cx, |project, _| project.enable_fake_shpool(&[]));
    fake.state.lock().probe_delay = Some(Duration::from_secs(1));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    let metadata = TerminalThreadMetadata {
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
        terminal_id,
        title: "Starting terminal".into(),
        custom_title: None,
        created_at: chrono::Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&PathList::new(&[PathBuf::from(
            "/project",
        )])),
        remote_connection: None,
        working_directory: None,
    };
    fake.add_session(terminal_id.session_name());
    cx.update(|_, cx| {
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(metadata.clone(), cx);
        })
    });
    panel.update_in(cx, |panel, window, cx| {
        panel.restore_terminal(
            metadata.clone(),
            false,
            agent_ui::AgentThreadSource::AgentPanel,
            None,
            window,
            cx,
        );
    });
    cx.run_until_parked();
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    close_terminal_from_sidebar(&sidebar, terminal_id, cx);
    cx.run_until_parked();
    assert!(
        fake.kill_history().is_empty(),
        "do not treat a pre-start no-session kill as success"
    );
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_some()
        )
    });
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(fake.kill_history(), vec![terminal_id.session_name()]);
    assert!(!fake.has_session(&terminal_id.session_name()));
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(terminal_id)
                .is_none()
        )
    });
}

#[gpui::test]
async fn test_restored_ssh_group_rehydrates_execution_options_before_terminal_matching(
    cx: &mut TestAppContext,
) {
    let project = init_test_project("/local", cx).await;
    let path = PathList::new(&[PathBuf::from("/saved-remote")]);
    let (group, original_route, changed_route) = cx.update(|cx| {
        let current = recent_projects::RemoteSettings::get_global(cx);
        let configured = recent_projects::RemoteSettings {
            ssh_connections: settings::ExtendingVec(vec![settings::SshConnection {
                host: "fixture-host".into(),
                args: vec!["-i".into(), "/fixture/private-key".into()],
                ..Default::default()
            }]),
            wsl_connections: current.wsl_connections.clone(),
            read_ssh_config: current.read_ssh_config,
        };
        recent_projects::RemoteSettings::override_global(configured, cx);
        let restored = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            host: "fixture-host".into(),
            ..Default::default()
        });
        let metadata = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            host: "fixture-host".into(),
            args: Some(vec!["-i".into(), "/fixture/private-key".into()]),
            ..Default::default()
        });
        assert!(!same_terminal_remote_connection(
            Some(&restored),
            Some(&metadata)
        ));
        let hydrated =
            recent_projects::restore_project_group_connection_options(restored.clone(), cx)
                .expect("restore unique configured route");
        assert!(same_terminal_remote_connection(
            Some(&hydrated),
            Some(&metadata)
        ));

        let current = recent_projects::RemoteSettings::get_global(cx);
        let mut ssh_connections = current.ssh_connections.clone();
        ssh_connections.0[0].args = vec!["-J".into(), "new-proxy".into()];
        let changed = recent_projects::RemoteSettings {
            ssh_connections,
            wsl_connections: current.wsl_connections.clone(),
            read_ssh_config: current.read_ssh_config,
        };
        recent_projects::RemoteSettings::override_global(changed, cx);
        let changed =
            recent_projects::restore_project_group_connection_options(restored.clone(), cx)
                .expect("restore changed configuration");
        assert!(!same_terminal_remote_connection(
            Some(&changed),
            Some(&metadata)
        ));
        (
            ProjectGroupKey::new(Some(restored), path.clone()),
            metadata,
            changed,
        )
    });
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let terminal_id = TerminalId::new();
    multi_workspace.update(cx, |mw, cx| {
        mw.restore_project_groups(
            vec![workspace::SerializedProjectGroupState {
                key: group.clone(),
                expanded: true,
            }],
            cx,
        );
        TerminalThreadMetadataStore::global(cx).update(cx, |store, cx| {
            store.save(
                TerminalThreadMetadata {
                    terminal_id,
                    title: "Saved Terminal".into(),
                    custom_title: None,
                    created_at: Utc::now(),
                    worktree_paths: WorktreePaths::from_folder_paths(&path),
                    remote_connection: Some(original_route.clone()),
                    working_directory: None,
                    shpool_context: None,
                },
                cx,
            );
        });
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    sidebar.read_with(cx, |sidebar, _| {
        let terminal = sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal) if terminal.metadata.terminal_id == terminal_id => {
                    Some(terminal)
                }
                _ => None,
            })
            .expect("the old route's terminal stays reachable under the unique sanitized heading");
        assert!(
            matches!(&terminal.workspace, ThreadEntryWorkspace::Closed { project_group_key, .. }
            if project_group_key == &group)
        );
        assert!(same_terminal_remote_connection(
            terminal.metadata.remote_connection.as_ref(),
            Some(&original_route),
        ));
        assert!(!same_terminal_remote_connection(
            terminal.metadata.remote_connection.as_ref(),
            Some(&changed_route),
        ));
    });
}

#[gpui::test]
fn test_legacy_archive_restore_route_rehydrates_active_profile(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let (legacy, direct, unresolved) = cx.update(|cx| {
        let current = recent_projects::RemoteSettings::get_global(cx);
        let configured = recent_projects::RemoteSettings {
            ssh_connections: settings::ExtendingVec(vec![settings::SshConnection {
                host: "archive-fixture-host".into(),
                args: vec!["-J".into(), "active-proxy".into()],
                port_forwards: Some(vec![remote::SshPortForwardOption {
                    local_host: None,
                    local_port: 9000,
                    remote_host: None,
                    remote_port: 9001,
                }]),
                ..Default::default()
            }]),
            wsl_connections: current.wsl_connections.clone(),
            read_ssh_config: current.read_ssh_config,
        };
        recent_projects::RemoteSettings::override_global(configured, cx);

        let legacy = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            host: "archive-fixture-host".into(),
            ..Default::default()
        });
        let direct = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            host: "archive-fixture-host".into(),
            args: Some(Vec::new()),
            ..Default::default()
        });
        let unresolved = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
            host: "missing-archive-fixture-host".into(),
            ..Default::default()
        });
        (legacy, direct, unresolved)
    });

    cx.update(|cx| {
        let hydrated = restore_archived_worktree_remote_connection(Some(legacy), cx)
            .expect("legacy archive route should use the active SSH profile")
            .expect("legacy route should remain present");
        let RemoteConnectionOptions::Ssh(hydrated) = hydrated else {
            panic!("expected SSH route");
        };
        assert_eq!(
            hydrated.args,
            Some(vec!["-J".into(), "active-proxy".into()])
        );
        assert_eq!(
            hydrated.port_forwards,
            Some(vec![remote::SshPortForwardOption {
                local_host: None,
                local_port: 9000,
                remote_host: None,
                remote_port: 9001,
            }])
        );

        assert_eq!(
            restore_archived_worktree_remote_connection(Some(direct.clone()), cx)
                .expect("direct archive route should be preserved"),
            Some(direct)
        );
        assert!(
            restore_archived_worktree_remote_connection(Some(unresolved), cx).is_err(),
            "an unresolved archive route must still fail"
        );
    });
}

#[gpui::test]
async fn test_unresolved_saved_ssh_terminal_is_visible_and_can_be_forgotten(
    cx: &mut TestAppContext,
) {
    let project = init_test_project("/local", cx).await;
    let path = PathList::new(&[PathBuf::from("/saved-remote")]);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "unconfigured-terminal-route".into(),
        ..Default::default()
    });
    let group = ProjectGroupKey::new(Some(host.clone()), path.clone());
    let metadata = TerminalThreadMetadata {
        terminal_id: TerminalId::new(),
        title: "Legacy SSH terminal".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&path),
        remote_connection: Some(host.clone()),
        working_directory: None,
        shpool_context: None,
    };
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    multi_workspace.update(cx, |mw, cx| {
        assert!(recent_projects::restore_project_group_connection_options(host, cx).is_err());
        mw.restore_project_groups(
            vec![workspace::SerializedProjectGroupState {
                key: group.clone(),
                expanded: true,
            }],
            cx,
        );
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    let saved_workspace = sidebar.read_with(cx, |sidebar, cx| {
        let terminal = sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal)
                    if terminal.metadata.terminal_id == metadata.terminal_id =>
                {
                    Some(terminal)
                }
                _ => None,
            })
            .expect("the saved SSH terminal must remain visible");
        assert!(matches!(&terminal.workspace, ThreadEntryWorkspace::Closed {
            project_group_key, ..
        } if project_group_key == &group));
        assert!(
            !terminal
                .workspace
                .can_access_terminal(&terminal.metadata, cx)
        );
        assert!(
            ActivatableEntry::from_list_entry(&ListEntry::Terminal(terminal.clone()), cx).is_none()
        );
        terminal.workspace.clone()
    });
    let displayed_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let error_notification = NotificationId::unique::<String>();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.activate_terminal_entry(
            metadata.clone(),
            saved_workspace.clone(),
            false,
            window,
            cx,
        );
    });
    assert!(displayed_workspace.update(cx, |workspace, cx| {
        let notified = workspace.has_notification(&error_notification);
        workspace.dismiss_notification(&error_notification, cx);
        notified
    }));
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &saved_workspace, window, cx);
    });
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!displayed_workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&error_notification)
    }));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1
    );
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx).read(cx);
        assert_eq!(store.entry(metadata.terminal_id), Some(&metadata));
        assert!(!store.is_restore_blocked(metadata.terminal_id));
    });

    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.forget_terminal_record(metadata.clone(), window, cx);
    });
    cx.simulate_prompt_answer("Forget");
    cx.run_until_parked();
    cx.update(|_, cx| {
        assert!(
            TerminalThreadMetadataStore::global(cx)
                .read(cx)
                .entry(metadata.terminal_id)
                .is_none()
        );
    });
}

#[gpui::test]
async fn test_closing_unreachable_saved_ssh_terminal_forgets_record_with_locator(
    cx: &mut TestAppContext,
) {
    let project = init_test_project("/local", cx).await;
    let path = PathList::new(&[PathBuf::from("/saved-remote")]);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "unconfigured-locator-route".into(),
        ..Default::default()
    });
    let group = ProjectGroupKey::new(Some(host.clone()), path.clone());
    let metadata = TerminalThreadMetadata {
        terminal_id: TerminalId::new(),
        title: "Legacy SSH terminal with locator".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&path),
        remote_connection: Some(host.clone()),
        working_directory: None,
        shpool_context: Some(project::terminals::ShpoolSessionContext::for_test()),
    };
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    multi_workspace.update(cx, |mw, cx| {
        mw.restore_project_groups(
            vec![workspace::SerializedProjectGroupState {
                key: group.clone(),
                expanded: true,
            }],
            cx,
        );
        TerminalThreadMetadataStore::global(cx)
            .update(cx, |store, cx| store.save(metadata.clone(), cx));
    });
    sidebar.update(cx, |sidebar, cx| sidebar.update_entries(cx));
    let saved_workspace = sidebar.read_with(cx, |sidebar, _| {
        sidebar
            .contents
            .entries
            .iter()
            .find_map(|entry| match entry {
                ListEntry::Terminal(terminal)
                    if terminal.metadata.terminal_id == metadata.terminal_id =>
                {
                    Some(terminal.workspace.clone())
                }
                _ => None,
            })
            .expect("the saved SSH terminal must remain visible")
    });
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &saved_workspace, window, cx);
    });
    cx.simulate_prompt_answer("Forget");
    cx.run_until_parked();
    assert_eq!(multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()), 1);
    cx.update(|_, cx| {
        let store = TerminalThreadMetadataStore::global(cx).read(cx);
        assert!(store.entry(metadata.terminal_id).is_none());
    });
}

#[gpui::test]
async fn test_live_unknown_route_terminal_is_not_forgotten_on_close(cx: &mut TestAppContext) {
    let project = init_test_project_with_agent_panel("/project", cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let terminal_id = panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal_with_persistence("Live", true, false, window, cx)
        })
        .expect("test terminal should be inserted");
    cx.run_until_parked();
    let path = PathList::new(&[PathBuf::from("/saved-remote")]);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "unknown-live-route".into(),
        ..Default::default()
    });
    let metadata = TerminalThreadMetadata {
        terminal_id,
        title: "Live".into(),
        custom_title: None,
        created_at: Utc::now(),
        worktree_paths: WorktreePaths::from_folder_paths(&path),
        remote_connection: Some(host.clone()),
        working_directory: None,
        shpool_context: None,
    };
    let store = cx.update(|_, cx| TerminalThreadMetadataStore::global(cx));
    store.update(cx, |store, cx| store.save(metadata.clone(), cx));
    cx.run_until_parked();
    store.read_with(cx, |store, _| {
        assert_eq!(store.entry(terminal_id), Some(&metadata));
        assert!(store.can_forget_unlocated_terminal(terminal_id));
    });
    panel.read_with(cx, |panel, cx| {
        assert!(panel.has_live_or_pending_terminal(terminal_id, cx));
    });
    let saved_workspace = ThreadEntryWorkspace::Closed {
        folder_paths: path.clone(),
        project_group_key: ProjectGroupKey::new(Some(host), path),
    };
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let error_notification = NotificationId::unique::<String>();
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.close_terminal(&metadata, &saved_workspace, window, cx);
    });
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    assert!(workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&error_notification)
    }));
    store.read_with(cx, |store, _| {
        assert_eq!(store.entry(terminal_id), Some(&metadata))
    });
}

#[gpui::test]
async fn test_opening_unresolved_ssh_group_shows_recovery_message(cx: &mut TestAppContext) {
    let project = init_test_project("/local", cx).await;
    let path = PathList::new(&[PathBuf::from("/saved-remote")]);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "ambiguous-ssh-group".into(),
        ..Default::default()
    });
    let group = ProjectGroupKey::new(Some(host.clone()), path.clone());
    cx.update(|cx| {
        let current = recent_projects::RemoteSettings::get_global(cx);
        let settings = recent_projects::RemoteSettings {
            ssh_connections: settings::ExtendingVec(
                ["first-proxy", "second-proxy"]
                    .map(|proxy| settings::SshConnection {
                        host: "ambiguous-ssh-group".into(),
                        args: vec!["-J".into(), proxy.into()],
                        ..Default::default()
                    })
                    .into(),
            ),
            wsl_connections: current.wsl_connections.clone(),
            read_ssh_config: current.read_ssh_config,
        };
        recent_projects::RemoteSettings::override_global(settings, cx);
        assert_eq!(
            restore_project_group_host(&group, cx).unwrap_err().to_string(),
            "Reopen this project group by selecting its SSH connection in the remote project picker",
        );
    });
    let thread = ThreadMetadata {
        thread_id: ThreadId::new(),
        session_id: Some(acp::SessionId::new("ambiguous-ssh-group".to_owned())),
        agent_id: agent::ZED_AGENT_ID.clone(),
        title: Some("Historical thread".into()),
        title_override: None,
        updated_at: Utc::now(),
        created_at: None,
        interacted_at: None,
        worktree_paths: WorktreePaths::from_folder_paths(&path),
        archived: false,
        remote_connection: Some(host),
    };
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let sidebar = setup_sidebar(&multi_workspace, cx);
    let displayed_workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
    let error_notification = NotificationId::unique::<String>();

    sidebar.update_in(cx, |sidebar, window, cx| {
        let take_error = |cx: &mut App| {
            displayed_workspace.update(cx, |workspace, cx| {
                let notified = workspace.has_notification(&error_notification);
                workspace.dismiss_notification(&error_notification, cx);
                notified
            })
        };
        sidebar.open_workspace_for_group(&group, false, window, cx);
        assert!(take_error(cx));
        sidebar.open_workspace_and_create_entry(&group, NewEntryTarget::Terminal, window, cx);
        assert!(take_error(cx));
        sidebar.open_workspace_and_activate_thread(
            thread.clone(),
            path,
            &group,
            None,
            Vec::new(),
            window,
            cx,
        );
        assert!(take_error(cx));
        assert!(sidebar.pending_thread_activation.is_none());
    });
    let thread_id = thread.thread_id;
    let store = cx.update(|_, cx| ThreadMetadataStore::global(cx));
    store.update(cx, |store, cx| {
        store.save(thread.clone(), cx);
        store.archive(thread_id, None, cx);
    });
    cx.run_until_parked();
    let archived = store.read_with(cx, |store, _| store.entry(thread_id).unwrap().clone());
    assert!(archived.archived);
    sidebar.update_in(cx, |sidebar, window, cx| {
        sidebar.open_thread_from_archive(archived, window, cx);
    });
    cx.run_until_parked();
    assert!(store.read_with(cx, |store, _| store.entry(thread_id).unwrap().archived));
    assert!(sidebar.read_with(cx, |sidebar, _| sidebar.pending_thread_activation.is_none()));
    assert!(displayed_workspace.read_with(cx, |workspace, _| {
        workspace.has_notification(&error_notification)
    }));
    assert_eq!(
        multi_workspace.read_with(cx, |mw, _| mw.workspaces().count()),
        1
    );
}

#[gpui::test]
async fn test_agent_panel_thread_tabs_wrap_while_project_tabs_stay_single_row(
    cx: &mut TestAppContext,
) {
    let project = init_test_project_with_agent_panel("/my-project", cx).await;
    cx.update(|cx| {
        let content = serde_json::json!({
            "agent": {
                "flexible": false,
                "default_width": 300.0,
                "dock": "left",
                "threads_sidebar": {
                    "in_agent_panel": true
                }
            },
            "tabs": {
                "min_width": 136.0,
                "max_width": 180.0
            },
            "tab_bar": {
                "max_tab_rows": 3
            },
            "title_bar_to_status_bar": true
        })
        .to_string();
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(&content, cx).unwrap();
        });
    });

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let (sidebar, panel) = setup_sidebar_with_agent_panel(&multi_workspace, cx);
    let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

    multi_workspace.update(cx, |mw, cx| {
        mw.retain_active_workspace(cx);
        for ix in 1..5 {
            let path = PathList::new(&[PathBuf::from(format!("/other-project-{ix}"))]);
            mw.test_add_project_group(workspace::ProjectGroup {
                key: ProjectGroupKey::new(None, path),
                workspaces: Vec::new(),
                expanded: false,
            });
        }
    });

    workspace.update_in(cx, |workspace, window, cx| {
        workspace.open_panel::<AgentPanel>(window, cx);
    });

    save_n_test_threads(6, &project, cx).await;
    panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Term 1", false, window, cx)
        })
        .expect("first test terminal should be inserted");
    panel
        .update_in(cx, |panel, window, cx| {
            panel.insert_test_terminal("Term 2", true, window, cx)
        })
        .expect("second test terminal should be inserted");

    sidebar.update(cx, |s, cx| s.update_entries(cx));
    cx.run_until_parked();

    let debug_bounds = |cx: &mut VisualTestContext, selector: String| -> Option<Bounds<Pixels>> {
        let s: &'static str = Box::leak(selector.into_boxed_str());
        cx.debug_bounds(s)
    };

    // 1. All 5 project tabs ("projects" row) must stay on a single row despite overflowing 300px.
    let proj0 = cx
        .debug_bounds("TAB-project-tab-0")
        .expect("TAB-project-tab-0 should be rendered");
    for ix in 1..5 {
        let proj_ix = debug_bounds(cx, format!("TAB-project-tab-{ix}"))
            .unwrap_or_else(|| panic!("TAB-project-tab-{ix} should be rendered"));
        assert_eq!(
            proj_ix.origin.y, proj0.origin.y,
            "project tab {ix} must remain on the single projects row"
        );
    }

    // 2. The 6 thread tabs + 2 terminal tabs ("threads + terminals" row) must wrap across 3 rows
    //    below the projects row, with no 4th row created.
    let mut thread_tab_bounds: Vec<Bounds<Pixels>> = Vec::with_capacity(8);
    for ix in 0..6 {
        thread_tab_bounds.push(
            debug_bounds(cx, format!("TAB-thread-tab-{ix}"))
                .unwrap_or_else(|| panic!("TAB-thread-tab-{ix} should be rendered")),
        );
    }
    for ix in 6..8 {
        thread_tab_bounds.push(
            debug_bounds(cx, format!("TAB-terminal-tab-{ix}"))
                .unwrap_or_else(|| panic!("TAB-terminal-tab-{ix} should be rendered")),
        );
    }

    let mut distinct_row_ys: Vec<Pixels> = Vec::new();
    for bounds in &thread_tab_bounds {
        if !distinct_row_ys
            .iter()
            .any(|&y| (y - bounds.origin.y).abs() < px(1.))
        {
            distinct_row_ys.push(bounds.origin.y);
        }
    }
    assert_eq!(
        distinct_row_ys.len(),
        3,
        "threads + terminals tabs must wrap across exactly 3 rows when max_tab_rows = 3, got rows: {distinct_row_ys:?}"
    );
    let (row1_y, row2_y, row3_y) = (distinct_row_ys[0], distinct_row_ys[1], distinct_row_ys[2]);
    assert!(
        proj0.origin.y < row1_y,
        "threads row 1 must be below projects row"
    );
    assert!(
        row1_y < row2_y && row2_y < row3_y,
        "thread tab rows must increase in y top-to-bottom"
    );

    // On macOS with title_bar_to_status_bar = true and left panel, row 1 is inset by threads_inset
    // (cap1 = 1) while rows 2 and 3 span the full 300px panel width (cap2 = 2).
    #[cfg(target_os = "macos")]
    {
        assert_eq!(thread_tab_bounds[0].origin.y, row1_y);
        assert_eq!(thread_tab_bounds[1].origin.y, row2_y);
        assert_eq!(thread_tab_bounds[2].origin.y, row2_y);
        assert!(
            thread_tab_bounds[0].origin.x > thread_tab_bounds[1].origin.x,
            "row 1 must be indented by threads_inset ({:?}) while row 2 starts at full panel left edge ({:?})",
            thread_tab_bounds[0].origin.x,
            thread_tab_bounds[1].origin.x
        );
    }

    // All tabs in row 3 must compress to min_width (136px) and the active last terminal tab must be scrolled into view.
    for (ix, bounds) in thread_tab_bounds.iter().enumerate() {
        if (bounds.origin.y - row3_y).abs() < px(1.) {
            assert!(
                (bounds.size.width - px(136.)).abs() < px(1.5),
                "overflowing row 3 tab {ix} must compress to min_width (136px), got {:?}",
                bounds.size.width
            );
        }
    }
    let last_terminal_bounds = thread_tab_bounds[7];
    assert_eq!(last_terminal_bounds.origin.y, row3_y);
    let row2_first_x = thread_tab_bounds
        .iter()
        .find(|b| (b.origin.y - row2_y).abs() < px(1.))
        .unwrap()
        .origin
        .x;
    assert!(
        last_terminal_bounds.left() >= row2_first_x - px(1.)
            && last_terminal_bounds.right() <= row2_first_x + px(300.) + px(2.),
        "active terminal tab at end of row 3 ({last_terminal_bounds:?}) must be scrolled into panel view"
    );

    let dock = workspace.read_with(cx, |workspace, _| workspace.left_dock().clone());
    dock.update_in(cx, |dock, window, cx| {
        dock.resize_panel_sizes(Some(px(330.)), None, window, cx);
    });
    cx.run_until_parked();
    let tab_row_ys = |cx: &mut VisualTestContext| {
        (0..8)
            .map(|ix| {
                let kind = if ix < 6 { "thread" } else { "terminal" };
                debug_bounds(cx, format!("TAB-{kind}-tab-{ix}"))
                    .unwrap()
                    .origin
                    .y
            })
            .collect::<Vec<_>>()
    };
    let wide_row_ys = tab_row_ys(cx);
    let active_terminal =
        |cx: &mut VisualTestContext| cx.debug_bounds("TAB-terminal-tab-7").unwrap();
    let wide_tab = active_terminal(cx);
    assert_eq!(wide_tab.origin.y, row3_y);
    cx.simulate_event(gpui::ScrollEvent {
        position: wide_tab.center(),
        delta: gpui::ScrollDelta::Pixels(point(px(100.), px(0.))),
        modifiers: Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    cx.run_until_parked();
    let manually_scrolled_tab = active_terminal(cx);
    assert!(manually_scrolled_tab.right() > row2_first_x + px(330.));
    sidebar.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(
        active_terminal(cx),
        manually_scrolled_tab,
        "a redraw at the same width must preserve manual scrolling"
    );

    // Both widths fit the same number of tabs on the earlier rows, so the active index
    // and the last row's start stay the same even though that row is now narrower.
    dock.update_in(cx, |dock, window, cx| {
        dock.resize_panel_sizes(Some(px(315.)), None, window, cx);
    });
    cx.run_until_parked();
    let resized_last_terminal = active_terminal(cx);
    assert_eq!(tab_row_ys(cx), wide_row_ys);
    assert!(
        resized_last_terminal.left() >= row2_first_x - px(1.)
            && resized_last_terminal.right() <= row2_first_x + px(317.),
        "the active terminal tab must be revealed after a width-only resize: {resized_last_terminal:?}"
    );

    // 3. Setting tab_bar.max_tab_rows = 1 returns all thread + terminal tabs to a single row.
    cx.update(|_window, cx| {
        let content = serde_json::json!({
            "agent": {
                "flexible": false,
                "default_width": 300.0,
                "dock": "left",
                "threads_sidebar": {
                    "in_agent_panel": true
                }
            },
            "tabs": {
                "min_width": 136.0,
                "max_width": 180.0
            },
            "tab_bar": {
                "max_tab_rows": 1
            },
            "title_bar_to_status_bar": true
        })
        .to_string();
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(&content, cx).unwrap();
        });
    });
    cx.run_until_parked();

    let single_row_y = cx.debug_bounds("TAB-thread-tab-0").unwrap().origin.y;
    for ix in 1..6 {
        assert_eq!(
            debug_bounds(cx, format!("TAB-thread-tab-{ix}"))
                .unwrap()
                .origin
                .y,
            single_row_y,
            "thread tab {ix} must return to single row when max_tab_rows = 1"
        );
    }
    for ix in 6..8 {
        assert_eq!(
            debug_bounds(cx, format!("TAB-terminal-tab-{ix}"))
                .unwrap()
                .origin
                .y,
            single_row_y,
            "terminal tab {ix} must return to single row when max_tab_rows = 1"
        );
    }
}
