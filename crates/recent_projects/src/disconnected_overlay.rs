use gpui::{
    AsyncWindowContext, ClickEvent, DismissEvent, EntityId, EventEmitter, FocusHandle, Focusable,
    PromptLevel, Render, SharedString, WeakEntity, WindowHandle,
};
use project::project_settings::ProjectSettings;
use remote::RemoteConnectionOptions;
use settings::Settings;
use ui::{ElevationIndex, Modal, ModalFooter, ModalHeader, Section, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, MultiWorkspace, MultiWorkspaceEvent, Workspace};

use crate::remote_connections::reconnect_remote_project;

enum Host {
    CollabGuestProject,
    RemoteServerProject(RemoteConnectionOptions, bool, Option<SharedString>),
}

pub struct DisconnectedOverlay {
    workspace: WeakEntity<Workspace>,
    host: Host,
    focus_handle: FocusHandle,
    finished: bool,
}

impl EventEmitter<DismissEvent> for DisconnectedOverlay {}
impl Focusable for DisconnectedOverlay {
    fn focus_handle(&self, _cx: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}
impl ModalView for DisconnectedOverlay {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(self.finished)
    }
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl DisconnectedOverlay {
    pub fn register(
        workspace: &mut Workspace,
        window: Option<&mut Window>,
        cx: &mut Context<Workspace>,
    ) {
        let Some(window) = window else {
            return;
        };
        cx.subscribe_in(
            workspace.project(),
            window,
            |workspace, _project, event, window, cx| {
                if !matches!(
                    event,
                    project::Event::DisconnectedFromHost
                        | project::Event::DisconnectedFromRemote { .. }
                ) {
                    return;
                }
                let server_not_running = matches!(
                    event,
                    project::Event::DisconnectedFromRemote {
                        server_not_running: true
                    }
                );
                if Self::hibernate_if_background_remote(workspace, server_not_running, window, cx) {
                    return;
                }
                Self::show_for_workspace(workspace, server_not_running, window, cx);
            },
        )
        .detach();
    }

    fn hibernate_if_background_remote(
        workspace: &Workspace,
        server_not_running: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> bool {
        let Some(multi_workspace) = workspace.multi_workspace().and_then(|mw| mw.upgrade()) else {
            return false;
        };
        let workspace_entity = cx.entity();
        let is_background_remote = multi_workspace.read(cx).multi_workspace_enabled(cx)
            && multi_workspace.read(cx).workspace().entity_id() != workspace_entity.entity_id()
            && multi_workspace
                .read(cx)
                .is_workspace_retained(&workspace_entity)
            && !workspace.project_group_key(cx).is_empty()
            && workspace.project().read(cx).is_via_remote_server();
        if !is_background_remote {
            return false;
        }
        let weak_workspace = workspace_entity.downgrade();
        let workspace_id = workspace_entity.entity_id();
        cx.defer_in(window, move |workspace, window, cx| {
            let Some(workspace_entity) = weak_workspace.upgrade() else {
                return;
            };
            if !workspace.project().read(cx).is_disconnected(cx) {
                return;
            }
            if multi_workspace.read(cx).workspace().entity_id() == workspace_id {
                Self::show_for_workspace(workspace, server_not_running, window, cx);
                return;
            }
            // Wait until this workspace borrow ends before calling into MultiWorkspace.
            window.defer(cx, move |window, cx| {
                let is_disconnected = workspace_entity
                    .read(cx)
                    .project()
                    .read(cx)
                    .is_disconnected(cx);
                if !is_disconnected {
                    return;
                }
                if multi_workspace.read(cx).workspace().entity_id() != workspace_id {
                    multi_workspace.update(cx, |mw, cx| {
                        mw.hibernate_disconnected_workspace(&workspace_entity, window, cx);
                    });
                } else {
                    workspace_entity.update(cx, |workspace, cx| {
                        Self::show_for_workspace(workspace, server_not_running, window, cx);
                    });
                }
            });
        });
        true
    }

    fn show_for_workspace(
        workspace: &mut Workspace,
        server_not_running: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace.active_modal::<Self>(cx).is_some() {
            return;
        }

        let handle = cx.entity().downgrade();
        let project = workspace.project();
        let remote_connection_options = project.read(cx).remote_connection_options(cx).cloned();
        let host = if let Some(remote_connection_options) = remote_connection_options {
            let reason = project
                .read(cx)
                .remote_client()
                .and_then(|remote_client| remote_client.read(cx).disconnect_reason());
            Host::RemoteServerProject(remote_connection_options, server_not_running, reason)
        } else {
            Host::CollabGuestProject
        };

        workspace.toggle_modal(window, cx, |_, cx| DisconnectedOverlay {
            finished: false,
            workspace: handle,
            host,
            focus_handle: cx.focus_handle(),
        });
    }

    fn handle_reconnect(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        cx.emit(DismissEvent);

        if let Host::RemoteServerProject(remote_connection_options, server_not_running, _) =
            &self.host
        {
            self.reconnect_to_remote_project(
                remote_connection_options.clone(),
                *server_not_running,
                window,
                cx,
            );
        }
    }

    fn reconnect_to_remote_project(
        &self,
        connection_options: RemoteConnectionOptions,
        server_not_running: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return;
        };

        let Some(window_handle) = window.window_handle().downcast::<MultiWorkspace>() else {
            return;
        };

        let app_state = workspace_entity.read(cx).app_state().clone();
        let paths = workspace_entity
            .read(cx)
            .root_paths(cx)
            .iter()
            .map(|path| path.to_path_buf())
            .collect();
        let workspace_id = workspace_entity.entity_id();
        let workspace = workspace_entity.downgrade();
        drop(workspace_entity);

        cx.spawn_in(window, async move |_, cx| {
            let result = reconnect_remote_project(
                connection_options,
                paths,
                app_state,
                window_handle,
                workspace_id,
                cx,
            )
            .await;

            if let Err(error) = Self::finish_reconnect_attempt(
                result,
                window_handle,
                workspace,
                workspace_id,
                server_not_running,
                cx,
            ) {
                log::error!("Failed to reconnect: {error:#}");
                let prompt = window_handle
                    .update(cx, |multi_workspace, window, cx| {
                        if multi_workspace.workspace().entity_id() == workspace_id {
                            Some(window.prompt(
                                PromptLevel::Critical,
                                "Failed to reconnect",
                                Some(&format!("{error:#}")),
                                &["OK"],
                                cx,
                            ))
                        } else {
                            None
                        }
                    })
                    .log_err()
                    .flatten();
                if let Some(prompt) = prompt {
                    let _ = prompt.await;
                }
            }
        })
        .detach();
    }

    fn finish_reconnect_attempt(
        result: anyhow::Result<WindowHandle<MultiWorkspace>>,
        window_handle: WindowHandle<MultiWorkspace>,
        workspace: WeakEntity<Workspace>,
        workspace_id: EntityId,
        server_not_running: bool,
        cx: &mut AsyncWindowContext,
    ) -> anyhow::Result<()> {
        if Self::is_workspace_displayed(window_handle, workspace_id, cx) {
            Self::show_retry_if_disconnected_in_origin(workspace, server_not_running, cx);
        } else if result.is_err() {
            window_handle
                .update(cx, |multi_workspace, window, cx| {
                    if !multi_workspace
                        .workspaces()
                        .any(|workspace| workspace.entity_id() == workspace_id)
                    {
                        return;
                    }
                    let (ready, done) = futures::channel::oneshot::channel();
                    let mut ready = Some(ready);
                    let subscription = window.subscribe(
                        &cx.entity(),
                        cx,
                        move |multi_workspace, event, window, cx| {
                            match event {
                                MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                                    if multi_workspace.read(cx).workspace().entity_id()
                                        == workspace_id =>
                                {
                                    workspace
                                        .update(cx, |workspace, cx| {
                                            Self::show_retry_if_disconnected(
                                                workspace,
                                                server_not_running,
                                                window,
                                                cx,
                                            );
                                        })
                                        .log_err();
                                }
                                MultiWorkspaceEvent::WorkspaceRemoved(id) if *id == workspace_id => {}
                                _ => return,
                            }
                            if let Some(ready) = ready.take() {
                                let _ = ready.send(());
                            }
                        },
                    );
                    let (closed, window_closed) = futures::channel::oneshot::channel();
                    let mut closed = Some(closed);
                    let origin_window = window.window_handle().window_id();
                    let close_subscription = gpui::App::on_window_closed(cx, move |_, window_id| {
                        if window_id == origin_window && let Some(closed) = closed.take() {
                            let _ = closed.send(());
                        }
                    });
                    cx.spawn(async move |_, _| {
                        let _subscriptions = (subscription, close_subscription);
                        let _ = futures::future::select(done, window_closed).await;
                    })
                    .detach();
                })
                .log_err();
        }
        result.map(|_| ())
    }

    fn is_workspace_displayed(
        window: WindowHandle<MultiWorkspace>,
        workspace_id: EntityId,
        cx: &AsyncWindowContext,
    ) -> bool {
        window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspace().entity_id() == workspace_id
            })
            .unwrap_or(false)
    }

    fn show_retry_if_disconnected_in_origin(
        workspace: WeakEntity<Workspace>,
        server_not_running: bool,
        cx: &mut AsyncWindowContext,
    ) {
        workspace
            .update_in(cx, |workspace, window, cx| {
                Self::show_retry_if_disconnected(workspace, server_not_running, window, cx);
            })
            .log_err();
    }

    fn show_retry_if_disconnected(
        workspace: &mut Workspace,
        server_not_running: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let disconnected = workspace
            .project()
            .read(cx)
            .remote_client()
            .is_some_and(|remote_client| remote_client.read(cx).is_disconnected());
        if disconnected {
            Self::show_for_workspace(workspace, server_not_running, window, cx);
        }
    }

    fn message_for_host(host: &Host, cx: &App) -> String {
        match host {
            Host::CollabGuestProject => {
                "Your connection to the remote project has been lost.".to_string()
            }
            Host::RemoteServerProject(options, server_not_running, reason) => {
                let autosave = if ProjectSettings::get_global(cx)
                    .session
                    .restore_unsaved_buffers
                {
                    "\nUnsaved changes are stored locally."
                } else {
                    ""
                };
                if let Some(reason) = reason {
                    format!(
                        "Your connection to {} has been lost: {reason}.{autosave}",
                        options.display_name(),
                    )
                } else {
                    let reason = if *server_not_running {
                        "process exiting unexpectedly"
                    } else {
                        "not responding"
                    };
                    format!(
                        "Your connection to {} has been lost due to the server {reason}.{autosave}",
                        options.display_name(),
                    )
                }
            }
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        cx.emit(DismissEvent)
    }

    #[cfg(test)]
    pub(crate) fn dismiss_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(&menu::Cancel, window, cx);
    }
}

impl Render for DisconnectedOverlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_reconnect = matches!(self.host, Host::RemoteServerProject(..));
        let message = Self::message_for_host(&self.host, cx);

        div()
            .track_focus(&self.focus_handle(cx))
            .elevation_3(cx)
            .on_action(cx.listener(Self::cancel))
            .occlude()
            .w(rems(24.))
            .max_h(rems(40.))
            .child(
                Modal::new("disconnected", None)
                    .header(
                        ModalHeader::new()
                            .show_dismiss_button(true)
                            .child(Headline::new("Disconnected").size(HeadlineSize::Small)),
                    )
                    .section(Section::new().child(Label::new(message)))
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("close-window", "Close Window")
                                        .style(ButtonStyle::Filled)
                                        .layer(ElevationIndex::ModalSurface)
                                        .on_click(cx.listener(move |_, _, window, _| {
                                            window.remove_window();
                                        })),
                                )
                                .when(can_reconnect, |el| {
                                    el.child(
                                        Button::new("reconnect", "Reconnect")
                                            .style(ButtonStyle::Filled)
                                            .layer(ElevationIndex::ModalSurface)
                                            .start_icon(Icon::new(IconName::ArrowCircle))
                                            .on_click(cx.listener(Self::handle_reconnect)),
                                    )
                                }),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Entity, TestAppContext, VisualTestContext};
    use project::Project;
    use remote::RemoteClient;
    use rpc::proto;
    use std::sync::Arc;
    use workspace::AppState;

    #[gpui::test]
    fn test_overlay_message_includes_retained_disconnect_reason(cx: &mut TestAppContext) {
        cx.update(|cx| {
            AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
        });
        let reason = "authentication failed: Permission denied (publickey,password)".to_string();
        let host = Host::RemoteServerProject(
            RemoteConnectionOptions::Ssh(remote::SshConnectionOptions::default()),
            false,
            Some(reason.clone().into()),
        );

        let message = cx.update(|cx| DisconnectedOverlay::message_for_host(&host, cx));
        assert!(message.contains(&reason));
    }

    async fn disconnected_remote_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        WindowHandle<MultiWorkspace>,
        Entity<Workspace>,
        Entity<RemoteClient>,
        Arc<AppState>,
    ) {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            app_state
        });
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (options, server_session, connection_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        server_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        drop(connection_guard);
        let remote_client = RemoteClient::connect_mock(options, cx).await;
        let project = cx.update(|cx| {
            Project::remote(
                remote_client.clone(),
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });

        let window = cx.add_window({
            let app_state = app_state.clone();
            move |window, cx| {
                let workspace = cx
                    .new(|cx| Workspace::new(None, project.clone(), app_state.clone(), window, cx));
                MultiWorkspace::new(workspace, window, cx)
            }
        });
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .expect("workspace should be present");
        remote_client.update(cx, |remote_client, cx| {
            remote_client.force_server_not_running(cx);
        });
        cx.run_until_parked();
        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                if let Some(overlay) = workspace.read(cx).active_modal::<DisconnectedOverlay>(cx) {
                    overlay.update(cx, |overlay, cx| {
                        overlay.finished = true;
                        cx.emit(DismissEvent);
                    });
                }
            })
            .expect("test window should remain open");
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_none()
        }));

        (window, workspace, remote_client, app_state)
    }

    #[gpui::test]
    async fn test_unchanged_window_completion_reshows_overlay_for_disconnected_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (window, workspace, remote_client, _) =
            disconnected_remote_workspace(cx, server_cx).await;
        assert!(
            remote_client.read_with(cx, |remote_client, _| { remote_client.is_disconnected() })
        );
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        project.update(cx, |project, cx| {
            project.disconnected_from_remote(false, cx);
        });
        cx.run_until_parked();
        let event_overlay = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx)
            })
            .expect("project disconnect event should show the overlay");
        let event_message = event_overlay.read_with(cx, |overlay, cx| {
            DisconnectedOverlay::message_for_host(&overlay.host, cx)
        });
        assert!(event_message.contains("remote server process exited unexpectedly"));
        assert!(!event_message.contains("not responding"));
        event_overlay.update(cx, |overlay, cx| {
            overlay.finished = true;
            cx.emit(DismissEvent);
        });
        cx.run_until_parked();

        let workspace_id = workspace.entity_id();
        let visual_cx = &mut VisualTestContext::from_window(window.into(), cx);
        let mut async_cx = visual_cx.update(|window, cx| window.to_async(cx));

        DisconnectedOverlay::finish_reconnect_attempt(
            Ok(window),
            window,
            workspace.downgrade(),
            workspace_id,
            true,
            &mut async_cx,
        )
        .expect("unchanged-window completion should succeed");
        visual_cx.run_until_parked();

        let overlay = workspace
            .read_with(visual_cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx)
            })
            .expect("cancelled reconnect should re-show the overlay");
        let message = overlay.read_with(visual_cx, |overlay, cx| {
            DisconnectedOverlay::message_for_host(&overlay.host, cx)
        });
        assert!(message.contains("remote server process exited unexpectedly"));

        overlay.update(visual_cx, |overlay, cx| {
            overlay.finished = true;
            cx.emit(DismissEvent);
        });
        visual_cx.run_until_parked();
        let mut async_cx = visual_cx.update(|window, cx| window.to_async(cx));
        assert!(
            DisconnectedOverlay::finish_reconnect_attempt(
                Err(anyhow::anyhow!("reconnect failed")),
                window,
                workspace.downgrade(),
                workspace_id,
                true,
                &mut async_cx,
            )
            .is_err()
        );
        visual_cx.run_until_parked();
        assert!(
            workspace
                .read_with(visual_cx, |workspace, cx| {
                    workspace.active_modal::<DisconnectedOverlay>(cx)
                })
                .is_some(),
            "failed reconnect should re-show the overlay on the displayed workspace"
        );
        assert!(remote_client.read_with(visual_cx, |remote_client, _| {
            remote_client.is_disconnected()
        }));
        let overlay = workspace
            .read_with(visual_cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx)
            })
            .expect("failed reconnect should leave the overlay available");
        let message = overlay.read_with(visual_cx, |overlay, cx| {
            DisconnectedOverlay::message_for_host(&overlay.host, cx)
        });
        assert!(message.contains("remote server process exited unexpectedly"));
    }

    #[gpui::test]
    async fn test_reconnect_completion_skips_replaced_and_switched_workspaces(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (window, old_workspace, remote_client, app_state) =
            disconnected_remote_workspace(cx, server_cx).await;
        assert!(
            remote_client.read_with(cx, |remote_client, _| { remote_client.is_disconnected() })
        );
        let old_workspace_id = old_workspace.entity_id();
        let (replacement_options, replacement_session, replacement_connection_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let replacement_ping_handler = server_cx.new(|_| ());
        replacement_session.add_request_handler::<proto::Ping, _, _, _>(
            replacement_ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        drop(replacement_connection_guard);
        let replacement_remote_client = RemoteClient::connect_mock(replacement_options, cx).await;
        let replacement_project = cx.update(|cx| {
            Project::remote(
                replacement_remote_client.clone(),
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        let switched_project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let visual_cx = &mut VisualTestContext::from_window(window.into(), cx);
        let replacement_workspace = window
            .update(visual_cx, |multi_workspace, window, cx| {
                let workspace = cx.new(|cx| {
                    Workspace::new(
                        None,
                        replacement_project.clone(),
                        app_state.clone(),
                        window,
                        cx,
                    )
                });
                multi_workspace.activate(workspace.clone(), None, window, cx);
                workspace
            })
            .expect("replacement workspace should activate");
        let focused_before_success = visual_cx.update(|window, cx| window.focused(cx));
        let mut async_cx = visual_cx.update(|window, cx| window.to_async(cx));

        DisconnectedOverlay::finish_reconnect_attempt(
            Ok(window),
            window,
            old_workspace.downgrade(),
            old_workspace_id,
            true,
            &mut async_cx,
        )
        .expect("successful reconnect should complete");
        visual_cx.run_until_parked();

        assert!(remote_client.read_with(visual_cx, |remote_client, _| {
            remote_client.is_disconnected()
        }));
        assert!(
            !replacement_remote_client.read_with(visual_cx, |remote_client, _| {
                remote_client.is_disconnected()
            })
        );
        assert_eq!(
            window
                .read_with(visual_cx, |multi_workspace, _| {
                    multi_workspace.workspace().entity_id()
                })
                .expect("window should remain open"),
            replacement_workspace.entity_id()
        );
        assert!(old_workspace.read_with(visual_cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_none()
        }));
        assert!(replacement_workspace.read_with(visual_cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_none()
        }));
        assert_eq!(
            visual_cx.update(|window, cx| window.focused(cx)),
            focused_before_success,
            "a successful workspace replacement must not steal focus"
        );

        let switched_workspace = window
            .update(visual_cx, |multi_workspace, window, cx| {
                let workspace = cx.new(|cx| {
                    Workspace::new(
                        None,
                        switched_project.clone(),
                        app_state.clone(),
                        window,
                        cx,
                    )
                });
                multi_workspace.activate(workspace.clone(), None, window, cx);
                workspace
            })
            .expect("switched workspace should activate");
        let focused_after_switch = visual_cx.update(|window, cx| window.focused(cx));
        let mut async_cx = visual_cx.update(|window, cx| window.to_async(cx));

        assert!(
            DisconnectedOverlay::finish_reconnect_attempt(
                Err(anyhow::anyhow!("reconnect failed")),
                window,
                old_workspace.downgrade(),
                old_workspace_id,
                true,
                &mut async_cx,
            )
            .is_err()
        );
        visual_cx.run_until_parked();

        assert_eq!(
            window
                .read_with(visual_cx, |multi_workspace, _| {
                    multi_workspace.workspace().entity_id()
                })
                .expect("window should remain open"),
            switched_workspace.entity_id()
        );
        assert!(old_workspace.read_with(visual_cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_none()
        }));
        assert!(switched_workspace.read_with(visual_cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_none()
        }));
        assert_eq!(
            visual_cx.update(|window, cx| window.focused(cx)),
            focused_after_switch,
            "failed reconnect must not steal focus from the selected workspace"
        );

        window
            .update(visual_cx, |multi_workspace, window, cx| {
                assert!(multi_workspace.is_workspace_retained(&old_workspace));
                multi_workspace.activate(old_workspace.clone(), None, window, cx);
            })
            .expect("the retained disconnected workspace should still be activatable");
        visual_cx.run_until_parked();
        let overlay = old_workspace
            .read_with(visual_cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx)
            })
            .expect("returning to the disconnected workspace should restore its retry overlay");
        assert!(overlay.read_with(visual_cx, |overlay, _| {
            matches!(&overlay.host, Host::RemoteServerProject(_, true, _))
        }));
    }

    #[gpui::test]
    async fn test_background_disconnected_remote_workspace_hibernates_to_closed_without_duplicate_modals(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (window, bg_workspace, bg_remote_client, app_state) =
            disconnected_remote_workspace(cx, server_cx).await;
        let bg_key = bg_workspace.read_with(cx, |ws, cx| ws.project_group_key(cx));
        assert!(!bg_key.is_empty());

        let fg_project = Project::test(fs::FakeFs::new(cx.executor()), ["/fg".as_ref()], cx).await;
        let visual_cx = &mut VisualTestContext::from_window(window.into(), cx);
        let fg_workspace = window
            .update(visual_cx, |mw, window, cx| {
                mw.retain_active_workspace(cx);
                let fg_workspace = cx.new(|cx| {
                    Workspace::new(None, fg_project.clone(), app_state.clone(), window, cx)
                });
                mw.activate(fg_workspace.clone(), None, window, cx);
                fg_workspace
            })
            .expect("foreground workspace should activate");
        bg_workspace.update_in(visual_cx, |ws, window, cx| {
            if let Some(modal) = ws.active_modal::<DisconnectedOverlay>(cx) {
                modal.update(cx, |modal, cx| modal.dismiss_for_test(window, cx));
            }
        });
        visual_cx.run_until_parked();

        // Trigger another disconnect event while bg_workspace is in the background.
        bg_workspace.update(visual_cx, |ws, cx| {
            ws.project().update(cx, |project, cx| {
                project.disconnected_from_remote(false, cx);
            });
        });
        visual_cx.run_until_parked();

        assert!(bg_remote_client.read_with(visual_cx, |c, _| c.is_disconnected()));
        window
            .read_with(visual_cx, |mw, _| {
                assert_eq!(mw.workspace(), &fg_workspace);
                assert!(
                    !mw.is_workspace_retained(&bg_workspace),
                    "background disconnected remote workspace must be hibernated out of held"
                );
                assert!(
                    mw.project_group_keys().contains(&bg_key),
                    "hibernating must preserve ProjectGroupKey so session tabs remain visible"
                );
            })
            .expect("window should remain open");
        assert!(
            fg_workspace.read_with(visual_cx, |ws, cx| {
                ws.active_modal::<DisconnectedOverlay>(cx).is_none()
            }),
            "hibernating a background remote workspace must not disturb the active workspace"
        );
    }
}
