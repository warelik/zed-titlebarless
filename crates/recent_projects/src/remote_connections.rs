use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use askpass::EncryptedPassword;
use editor::Editor;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{App, AppContext, AsyncApp, Entity, EntityId, PromptLevel, WindowHandle};

use project::{ProjectHost, trusted_worktrees};
use remote::{
    ConnectionState, DockerConnectionOptions, Interactive, RemoteClient, RemoteConnection,
    RemoteConnectionOptions, SshConnectionOptions,
};
pub use settings::SshConnection;
use settings::{DevContainerConnection, ExtendingVec, RegisterSetting, Settings, WslConnection};
use util::paths::{PathStyle, PathWithPosition, url_path_to_path};
use workspace::{AppState, MultiWorkspace, OpenOptions, Workspace, find_existing_workspace};

pub use remote_connection::{
    RemoteClientDelegate, RemoteConnectionModal, RemoteConnectionPrompt, SshConnectionHeader,
    connect,
};

#[derive(RegisterSetting)]
pub struct RemoteSettings {
    pub ssh_connections: ExtendingVec<SshConnection>,
    pub wsl_connections: ExtendingVec<WslConnection>,
    /// Whether to read ~/.ssh/config for ssh connection sources.
    pub read_ssh_config: bool,
}

impl RemoteSettings {
    pub fn ssh_connections(&self) -> impl Iterator<Item = SshConnection> + use<> {
        self.ssh_connections.clone().0.into_iter()
    }

    pub fn wsl_connections(&self) -> impl Iterator<Item = WslConnection> + use<> {
        self.wsl_connections.clone().0.into_iter()
    }

    fn unique_ssh_profile(&self, options: &SshConnectionOptions) -> Option<&SshConnection> {
        let host = options.host.to_string();
        let mut profiles = self.ssh_connections.0.iter().filter(|conn| {
            conn.host == host
                && conn.username == options.username
                && conn.port == options.port
                && options
                    .nickname
                    .as_ref()
                    .is_none_or(|nickname| conn.nickname.as_ref() == Some(nickname))
        });
        profiles.next().filter(|_| profiles.next().is_none())
    }

    fn fill_ssh_connection_options(options: &mut SshConnectionOptions, profile: &SshConnection) {
        if options.nickname.is_none() {
            options.nickname.clone_from(&profile.nickname);
        }
        options.upload_binary_over_ssh = profile.upload_binary_over_ssh.unwrap_or_default();
        options.connection_timeout = options.connection_timeout.or(profile.connection_timeout);
        if options.args.is_none() && options.port_forwards.is_none() {
            options.args = Some(profile.args.clone());
            options.port_forwards.clone_from(&profile.port_forwards);
        }
    }

    pub fn fill_connection_options_from_settings(&self, options: &mut SshConnectionOptions) {
        if let Some(profile) = self.unique_ssh_profile(options) {
            Self::fill_ssh_connection_options(options, profile);
        }
    }

    fn first_matching_ssh_profile(&self, options: &SshConnectionOptions) -> Option<&SshConnection> {
        let host = options.host.to_string();
        self.ssh_connections.0.iter().find(|profile| {
            profile.host == host
                && profile.username == options.username
                && profile.port == options.port
        })
    }

    pub fn fill_persisted_workspace_ssh_options(
        &self,
        options: &mut SshConnectionOptions,
    ) -> Result<()> {
        options.ensure_route_available()?;
        if options.args.is_some() || options.port_forwards.is_some() {
            return Ok(());
        }

        let profile = if let Some(nickname) = &options.nickname {
            Some(self.unique_ssh_profile(options).with_context(|| {
                format!(
                    "The saved SSH profile \"{nickname}\" is missing or ambiguous. Select its connection in the remote project picker."
                )
            })?)
        } else {
            // Older records without a nickname used the first matching profile.
            self.first_matching_ssh_profile(options)
        };
        if let Some(profile) = profile {
            Self::fill_ssh_connection_options(options, profile);
        }
        Ok(())
    }

    fn restore_project_group_ssh_options(&self, options: &mut SshConnectionOptions) -> Result<()> {
        if options.args.is_some() || options.port_forwards.is_some() {
            return Ok(());
        }

        let profile = self.unique_ssh_profile(options).context(
            "Reopen this project group by selecting its SSH connection in the remote project picker",
        )?;
        Self::fill_ssh_connection_options(options, profile);
        Ok(())
    }

    pub fn connection_options_for(
        &self,
        host: String,
        port: Option<u16>,
        username: Option<String>,
    ) -> SshConnectionOptions {
        let mut options = SshConnectionOptions {
            host: host.into(),
            port,
            username,
            ..Default::default()
        };
        if let Some(profile) = self.first_matching_ssh_profile(&options) {
            Self::fill_ssh_connection_options(&mut options, profile);
        } else {
            // Persist this direct route explicitly so reopening it cannot pick up a new profile.
            options.args = Some(Vec::new());
        }
        options
    }
}

pub fn restore_project_group_connection_options(
    mut options: RemoteConnectionOptions,
    cx: &App,
) -> Result<RemoteConnectionOptions> {
    if let RemoteConnectionOptions::Ssh(ssh) = &mut options {
        ssh.ensure_route_available()?;
        // A saved empty argument list identifies a direct route; omitted arguments do not.
        if ssh.args.is_none() && ssh.port_forwards.is_none() {
            RemoteSettings::try_get(cx)
                .context("SSH connection settings are unavailable")?
                .restore_project_group_ssh_options(ssh)?;
        }
    }
    Ok(options)
}

#[derive(Clone, PartialEq)]
pub enum Connection {
    Ssh(SshConnection),
    Wsl(WslConnection),
    DevContainer(DevContainerConnection),
}

impl From<Connection> for RemoteConnectionOptions {
    fn from(val: Connection) -> Self {
        match val {
            Connection::Ssh(conn) => RemoteConnectionOptions::Ssh(conn.into()),
            Connection::Wsl(conn) => RemoteConnectionOptions::Wsl(conn.into()),
            Connection::DevContainer(conn) => {
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: conn.name,
                    remote_user: conn.remote_user,
                    container_id: conn.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: conn.use_podman,
                    remote_env: conn.remote_env,
                })
            }
        }
    }
}

impl From<SshConnection> for Connection {
    fn from(val: SshConnection) -> Self {
        Connection::Ssh(val)
    }
}

impl From<WslConnection> for Connection {
    fn from(val: WslConnection) -> Self {
        Connection::Wsl(val)
    }
}

impl Settings for RemoteSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let remote = &content.remote;
        Self {
            ssh_connections: remote.ssh_connections.clone().unwrap_or_default().into(),
            wsl_connections: remote.wsl_connections.clone().unwrap_or_default().into(),
            read_ssh_config: remote.read_ssh_config.unwrap(),
        }
    }
}

pub async fn open_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    open_remote_project_inner(connection_options, paths, app_state, open_options, None, cx).await
}

pub(crate) async fn reconnect_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    window: WindowHandle<MultiWorkspace>,
    origin: EntityId,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    open_remote_project_inner(
        connection_options,
        paths,
        app_state,
        OpenOptions {
            requesting_window: Some(window),
            ..Default::default()
        },
        Some(origin),
        cx,
    )
    .await
}

fn check_reconnect_origin(multi_workspace: &MultiWorkspace, origin: Option<EntityId>) -> Result<()> {
    anyhow::ensure!(
        origin.is_none_or(|origin| multi_workspace.workspace().entity_id() == origin),
        "reconnect workspace is no longer active",
    );
    Ok(())
}

async fn open_remote_project_inner(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: OpenOptions,
    reconnect_origin: Option<EntityId>,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    let created_new_window = open_options.requesting_window.is_none();

    let existing = find_existing_workspace(
        &paths,
        &open_options,
        &ProjectHost::Remote(&connection_options),
        cx,
    )
    .filter(|existing| reconnect_origin.is_none_or(|id| existing.workspace.entity_id() == id));

    if let Some(existing) = existing {
        let existing_window = existing.window;
        let existing_workspace = existing.workspace;

        let reconnecting_client = cx.update(|cx| {
            existing_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .filter(|client| {
                    client.read(cx).connection_state() == ConnectionState::Reconnecting
                })
        });
        if let Some(reconnecting_client) = reconnecting_client {
            existing_window.update(cx, |multi_workspace, window, cx| {
                check_reconnect_origin(multi_workspace, reconnect_origin)?;
                window.activate_window();
                multi_workspace.activate(existing_workspace.clone(), None, window, cx);
                Ok::<_, anyhow::Error>(())
            })??;
            wait_while_reconnecting(&reconnecting_client, cx).await;
        }

        let remote_connection = cx.update(|cx| {
            existing_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .and_then(|client| client.read(cx).remote_connection())
        });

        if let Some(remote_connection) = remote_connection {
            let (resolved_paths, paths_with_positions) =
                determine_paths_with_positions(&remote_connection, paths).await;

            let open_results = existing_window
                .update(cx, |multi_workspace, window, cx| {
                    check_reconnect_origin(multi_workspace, reconnect_origin)?;
                    window.activate_window();
                    multi_workspace.activate(existing_workspace.clone(), None, window, cx);
                    Ok::<_, anyhow::Error>(existing_workspace.update(cx, |workspace, cx| {
                        workspace.open_paths(
                            resolved_paths,
                            OpenOptions {
                                visible: Some(existing.visible),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    }))
                })??
                .await;

            _ = existing_window.update(cx, |multi_workspace, _, cx| {
                if check_reconnect_origin(multi_workspace, reconnect_origin).is_err() {
                    return;
                }
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    for item in open_results.iter().flatten() {
                        if let Err(e) = item {
                            workspace.show_error(format!("{e}"), cx);
                        }
                    }
                });
            });

            let items = open_results
                .into_iter()
                .map(|r| r.and_then(|r| r.ok()))
                .collect::<Vec<_>>();
            navigate_to_positions(&existing_window, items, &paths_with_positions, cx);

            return Ok(existing_window);
        }
        // If the remote connection is dead (e.g. server not running after failed reconnect),
        // fall through to establish a fresh connection instead of showing an error.
        log::info!(
            "existing remote workspace found but connection is dead, starting fresh connection"
        );
    }

    let (window, initial_workspace) = if let Some(window) = open_options.requesting_window {
        let workspace = window.read_with(cx, |multi_workspace, _| {
            check_reconnect_origin(multi_workspace, reconnect_origin)?;
            Ok::<_, anyhow::Error>(multi_workspace.workspace().clone())
        })??;
        (window, workspace)
    } else {
        let workspace_position = cx
            .update(|cx| {
                workspace::remote_workspace_position_from_db(connection_options.clone(), &paths, cx)
            })
            .await
            .context("fetching remote workspace position from db")?;

        let mut options =
            cx.update(|cx| (app_state.build_window_options)(workspace_position.display, cx));
        options.window_bounds = workspace_position.window_bounds;

        let centered_layout = workspace_position.centered_layout;
        let app_state_for_window = app_state.clone();
        let window = cx
            .open_window(options, move |window, cx| {
                let project = project::Project::local(
                    app_state_for_window.client.clone(),
                    app_state_for_window.managed_resources.clone(),
                    app_state_for_window.user_store.clone(),
                    app_state_for_window.languages.clone(),
                    app_state_for_window.fs.clone(),
                    None,
                    project::LocalProjectFlags {
                        init_worktree_trust: false,
                        ..Default::default()
                    },
                    cx,
                );
                let workspace = cx.new(|cx| {
                    let mut workspace =
                        Workspace::new(None, project, app_state_for_window.clone(), window, cx);
                    workspace.centered_layout = centered_layout;
                    workspace
                });
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            })
            .await?;
        let workspace = window.update(cx, |multi_workspace, _, _cx| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    };

    loop {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let delegate = window.update(cx, {
            let paths = paths.clone();
            let connection_options = connection_options.clone();
            let initial_workspace = initial_workspace.clone();
            move |multi_workspace: &mut MultiWorkspace, window, cx| {
                check_reconnect_origin(multi_workspace, reconnect_origin)?;
                window.activate_window();
                Ok::<_, anyhow::Error>(initial_workspace.update(cx, |workspace, cx| {
                    workspace.hide_modal(window, cx);
                    workspace.toggle_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&connection_options, paths, window, cx)
                    });

                    let ui = workspace
                        .active_modal::<RemoteConnectionModal>(cx)?
                        .read(cx)
                        .prompt
                        .clone();

                    ui.update(cx, |ui, _cx| {
                        ui.set_cancellation_tx(cancel_tx);
                    });

                    let delegate = RemoteClientDelegate::new(
                        window.window_handle(),
                        ui.downgrade(),
                        if let RemoteConnectionOptions::Ssh(options) = &connection_options {
                            options
                                .password
                                .as_deref()
                                .and_then(|pw| EncryptedPassword::try_from(pw).ok())
                        } else {
                            None
                        },
                    );
                    Some(Arc::new(delegate.with_reconnect_origin(reconnect_origin)))
                }))
            }
        })??;

        let Some(delegate) = delegate else { break };

        let (switch_cancel_tx, switch_cancel_rx) = oneshot::channel();
        let _switch_subscription = if let Some(origin) = reconnect_origin {
            Some(window.update(cx, |multi_workspace, window, cx| {
                check_reconnect_origin(multi_workspace, reconnect_origin)?;
                let mut switch_cancel_tx = Some(switch_cancel_tx);
                Ok::<_, anyhow::Error>(window.subscribe(
                    &cx.entity(),
                    cx,
                    move |multi_workspace, event, _, cx| {
                        if matches!(
                            event,
                            workspace::MultiWorkspaceEvent::ActiveWorkspaceChanged { .. }
                                | workspace::MultiWorkspaceEvent::WorkspaceRemoved(_)
                        )
                            && multi_workspace.read(cx).workspace().entity_id() != origin
                            && let Some(tx) = switch_cancel_tx.take()
                        {
                            let _ = tx.send(());
                        }
                    },
                ))
            })??)
        } else {
            None
        };
        let switched_workspace = async {
            if reconnect_origin.is_some() {
                let _ = switch_cancel_rx.await;
            } else {
                futures::future::pending::<()>().await;
            }
        };
        let connection = remote::connect(connection_options.clone(), delegate.clone(), cx);
        let connection = select! {
            _ = switched_workspace.fuse() => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });
                anyhow::bail!("reconnect workspace is no longer active");
            },
            _ = cancel_rx => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });

                break;
            },
            result = connection.fuse() => result,
        };
        let remote_connection = match connection {
            Ok(connection) => connection,
            Err(e) => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |multi_workspace, window, cx| {
                        if check_reconnect_origin(multi_workspace, reconnect_origin).is_err() {
                            return None;
                        }
                        Some(window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        ))
                    })?;
                let Some(response) = response else { return Err(e) };

                if response.await == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                if reconnect_origin.is_some() {
                    window.read_with(cx, |multi_workspace, _| {
                        check_reconnect_origin(multi_workspace, reconnect_origin)
                    })??;
                }
                return Ok(window);
            }
        };

        let (paths, paths_with_positions) =
            determine_paths_with_positions(&remote_connection, paths.clone()).await;

        let opened = cx
            .update(|cx| {
                workspace::open_remote_project_with_new_connection(
                    window,
                    remote_connection,
                    cancel_rx,
                    delegate.clone(),
                    app_state.clone(),
                    paths.clone(),
                    reconnect_origin,
                    cx,
                )
            })
            .await;

        initial_workspace.update(cx, |workspace, cx| {
            if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                ui.update(cx, |modal, cx| modal.finished(cx))
            }
        });

        match opened {
            Err(e) => {
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |multi_workspace, window, cx| {
                        if check_reconnect_origin(multi_workspace, reconnect_origin).is_err() {
                            return None;
                        }
                        Some(window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        ))
                    })?;
                let Some(response) = response else { return Err(e) };
                if response.await == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                initial_workspace.update(cx, |workspace, cx| {
                    trusted_worktrees::track_worktree_trust(
                        workspace.project().read(cx).worktree_store(),
                        None,
                        None,
                        None,
                        cx,
                    );
                });
            }

            Ok((Some(_), items)) => {
                navigate_to_positions(&window, items, &paths_with_positions, cx);
                return Ok(window);
            }
            Ok((None, _)) => {}
        }

        break;
    }

    if reconnect_origin.is_some() {
        window.read_with(cx, |multi_workspace, _| {
            check_reconnect_origin(multi_workspace, reconnect_origin)
        })??;
    }
    Ok(window)
}

pub fn navigate_to_positions(
    window: &WindowHandle<MultiWorkspace>,
    items: impl IntoIterator<Item = Option<Box<dyn workspace::item::ItemHandle>>>,
    positions: &[PathWithPosition],
    cx: &mut AsyncApp,
) {
    for (item, path) in items.into_iter().zip(positions) {
        let Some(item) = item else {
            continue;
        };
        let Some(row) = path.row else {
            continue;
        };
        if let Some(active_editor) = item.downcast::<Editor>() {
            window
                .update(cx, |_, window, cx| {
                    active_editor.update(cx, |editor, cx| {
                        let row = row.saturating_sub(1);
                        let col = path.column.unwrap_or(0).saturating_sub(1);
                        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                            return;
                        };
                        let buffer_snapshot = buffer.read(cx).snapshot();
                        let point = buffer_snapshot.point_from_external_input(row, col);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                })
                .ok();
        }
    }
}

pub(crate) async fn determine_paths_with_positions(
    remote_connection: &Arc<dyn RemoteConnection>,
    mut paths: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathWithPosition>) {
    let mut paths_with_positions = Vec::<PathWithPosition>::new();
    url_paths_to_paths(&mut paths, remote_connection.path_style());
    for path in &mut paths {
        if let Some(path_str) = path.to_str() {
            let path_with_position = PathWithPosition::parse_str(&path_str);
            if path_with_position.row.is_some() {
                if !path_exists(&remote_connection, &path).await {
                    *path = path_with_position.path.clone();
                    paths_with_positions.push(path_with_position);
                    continue;
                }
            }
        }
        paths_with_positions.push(PathWithPosition::from_path(path.clone()))
    }
    (paths, paths_with_positions)
}

/// `ssh://` URL paths are converted here rather than when the URL is parsed, because the remote's
/// path style is only known once connected.
fn url_paths_to_paths(paths: &mut [PathBuf], path_style: PathStyle) {
    for path in paths {
        if let Some(url_path) = path.to_str() {
            *path = PathBuf::from(url_path_to_path(url_path, path_style));
        }
    }
}

async fn path_exists(connection: &Arc<dyn RemoteConnection>, path: &Path) -> bool {
    let Ok(command) = connection.build_command(
        Some("test".to_string()),
        &["-e".to_owned(), path.to_string_lossy().to_string()],
        &Default::default(),
        None,
        None,
        Interactive::No,
    ) else {
        return false;
    };
    let Ok(mut child) = util::command::new_command(command.program)
        .args(command.args)
        .envs(command.env)
        .spawn()
    else {
        return false;
    };
    child.status().await.is_ok_and(|status| status.success())
}

async fn wait_while_reconnecting(remote_client: &Entity<RemoteClient>, cx: &mut AsyncApp) {
    let (reconnect_ended_tx, reconnect_ended_rx) = oneshot::channel();
    let mut reconnect_ended_tx = Some(reconnect_ended_tx);
    let Some(_subscription) = cx.update(|cx| {
        (remote_client.read(cx).connection_state() == ConnectionState::Reconnecting).then(|| {
            cx.observe(remote_client, move |remote_client, cx| {
                if remote_client.read(cx).connection_state() != ConnectionState::Reconnecting
                    && let Some(reconnect_ended_tx) = reconnect_ended_tx.take()
                {
                    reconnect_ended_tx.send(()).ok();
                }
            })
        })
    })
    else {
        return;
    };
    reconnect_ended_rx.await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{AppContext, Entity, Focusable, TestAppContext};
    use http_client::BlockedHttpClient;
    use project::Project;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use rpc::proto;
    use serde_json::json;
    use util::path;
    use workspace::find_existing_workspace;

    #[test]
    fn test_restore_ssh_connection_timeout_from_matching_settings() {
        let settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![SshConnection {
                host: "example.com".into(),
                username: Some("dev".into()),
                port: Some(2222),
                connection_timeout: Some(30),
                ..Default::default()
            }]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let record = json!({
            "host": {"Hostname": "example.com"},
            "username": "dev",
            "port": 2222,
            "upload_binary_over_ssh": false
        });
        let mut legacy: SshConnectionOptions = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(legacy.connection_timeout, None);
        settings.fill_connection_options_from_settings(&mut legacy);
        assert_eq!(legacy.connection_timeout, Some(30));

        let mut explicit = record.clone();
        explicit["connection_timeout"] = json!(60);
        let mut explicit: SshConnectionOptions = serde_json::from_value(explicit).unwrap();
        settings.fill_connection_options_from_settings(&mut explicit);
        assert_eq!(explicit.connection_timeout, Some(60));

        let mut unmatched = record;
        unmatched["port"] = json!(2223);
        let mut unmatched: SshConnectionOptions = serde_json::from_value(unmatched).unwrap();
        let original = unmatched.clone();
        settings.fill_connection_options_from_settings(&mut unmatched);
        assert_eq!(unmatched, original);
    }

    #[test]
    fn test_restore_project_group_ssh_route_requires_unique_profile() {
        let ssh = SshConnectionOptions {
            host: "example.com".into(),
            username: Some("dev".into()),
            port: Some(2222),
            ..Default::default()
        };
        let profile = |nickname: &str, config: &str| SshConnection {
            host: "example.com".into(),
            username: Some("dev".into()),
            port: Some(2222),
            nickname: Some(nickname.into()),
            args: vec!["-F".into(), config.into()],
            connection_timeout: Some(30),
            ..Default::default()
        };
        let mut settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![
                profile("personal", "personal.conf"),
                profile("work", "work.conf"),
            ]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let mut ambiguous = ssh.clone();
        assert!(
            settings
                .restore_project_group_ssh_options(&mut ambiguous)
                .is_err()
        );
        assert_eq!(ambiguous, ssh);

        let mut missing = SshConnectionOptions {
            nickname: Some("missing".into()),
            ..ssh.clone()
        };
        assert!(
            settings
                .restore_project_group_ssh_options(&mut missing)
                .is_err()
        );

        let mut named = SshConnectionOptions {
            nickname: Some("work".into()),
            connection_timeout: Some(60),
            ..ssh.clone()
        };
        settings.restore_project_group_ssh_options(&mut named).unwrap();
        assert_eq!(named.args, Some(vec!["-F".into(), "work.conf".into()]));
        assert_eq!(named.connection_timeout, Some(60));

        settings
            .ssh_connections
            .0
            .push(profile("work", "other-work.conf"));
        let mut duplicate_nickname = SshConnectionOptions {
            nickname: Some("work".into()),
            ..ssh.clone()
        };
        assert!(
            settings
                .restore_project_group_ssh_options(&mut duplicate_nickname)
                .is_err()
        );

        let mut direct = SshConnectionOptions {
            args: Some(Vec::new()),
            ..ssh.clone()
        };
        settings
            .restore_project_group_ssh_options(&mut direct)
            .unwrap();
        assert_eq!(direct.args, Some(Vec::new()));

        let mut explicit = SshConnectionOptions {
            nickname: Some("personal".into()),
            args: Some(vec!["-F".into(), "terminal.conf".into()]),
            ..ssh
        };
        let saved_args = explicit.args.clone();
        settings.fill_connection_options_from_settings(&mut explicit);
        assert_eq!(explicit.args, saved_args);
    }

    #[test]
    fn test_fresh_ssh_open_marks_direct_route_after_settings_resolution() {
        let settings = RemoteSettings {
            ssh_connections: ExtendingVec::default(),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let mut direct = settings.connection_options_for("example.com".into(), None, None);
        assert_eq!(direct.args, Some(Vec::new()));
        let saved_direct = direct.clone();

        let settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![SshConnection {
                host: "example.com".into(),
                nickname: Some("work".into()),
                args: vec!["-F".into(), "work.conf".into()],
                upload_binary_over_ssh: Some(true),
                connection_timeout: Some(30),
                ..Default::default()
            }]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let configured = settings.connection_options_for("example.com".into(), None, None);
        assert_eq!(configured.args, Some(vec!["-F".into(), "work.conf".into()]));
        settings
            .fill_persisted_workspace_ssh_options(&mut direct)
            .unwrap();
        assert_eq!(direct, saved_direct);
    }

    #[test]
    fn test_persisted_workspace_ssh_opts_keep_legacy_first_matching_profile() {
        let profile = |nickname: &str| SshConnection {
            host: "example.com".into(),
            nickname: Some(nickname.into()),
            args: vec!["-F".into(), format!("{nickname}.conf")],
            ..Default::default()
        };
        let mut settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![profile("first"), profile("second")]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let persisted = SshConnectionOptions {
            host: "example.com".into(),
            ..Default::default()
        };
        let mut restored = persisted.clone();
        settings
            .fill_persisted_workspace_ssh_options(&mut restored)
            .unwrap();
        assert_eq!(restored.args, Some(vec!["-F".into(), "first.conf".into()]));

        settings.ssh_connections.0.clear();
        let mut restored = persisted;
        settings
            .fill_persisted_workspace_ssh_options(&mut restored)
            .unwrap();
        assert_eq!(restored.args, None);
    }

    #[test]
    fn test_persisted_workspace_ssh_route_requires_unique_named_profile() {
        let profile = |nickname: &str, identity: &str| SshConnection {
            host: "example.com".into(),
            nickname: Some(nickname.into()),
            args: vec!["-i".into(), identity.into()],
            ..Default::default()
        };
        let settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![
                profile("personal", "personal-key"),
                profile("work", "work-key"),
                profile("work", "other-work-key"),
            ]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        for nickname in ["missing", "work"] {
            let saved = SshConnectionOptions {
                host: "example.com".into(),
                nickname: Some(nickname.into()),
                ..Default::default()
            };
            let mut restored = saved.clone();
            let error = settings
                .fill_persisted_workspace_ssh_options(&mut restored)
                .unwrap_err();
            assert!(error.to_string().contains(nickname));
            assert_eq!(restored, saved);

            let explicit_args = SshConnectionOptions {
                args: Some(Vec::new()),
                ..saved.clone()
            };
            let explicit_forward = SshConnectionOptions {
                port_forwards: Some(vec![remote::SshPortForwardOption {
                    local_host: None,
                    local_port: 8000,
                    remote_host: None,
                    remote_port: 8080,
                }]),
                ..saved
            };
            for explicit in [explicit_args, explicit_forward] {
                let mut restored = explicit.clone();
                settings
                    .fill_persisted_workspace_ssh_options(&mut restored)
                    .unwrap();
                assert_eq!(restored, explicit);
            }
        }

        let mut named = SshConnectionOptions {
            host: "example.com".into(),
            nickname: Some("personal".into()),
            ..Default::default()
        };
        settings
            .fill_persisted_workspace_ssh_options(&mut named)
            .unwrap();
        assert_eq!(named.args, Some(vec!["-i".into(), "personal-key".into()]));
    }

    #[test]
    fn test_persisted_custom_ssh_route_does_not_adopt_first_profile() {
        let settings = RemoteSettings {
            ssh_connections: ExtendingVec(vec![SshConnection {
                host: "example.com".into(),
                nickname: Some("work".into()),
                args: vec!["-F".into(), "work.conf".into()],
                ..Default::default()
            }]),
            wsl_connections: ExtendingVec::default(),
            read_ssh_config: false,
        };
        let mut saved = SshConnectionOptions {
            host: "example.com".into(),
            unresolved_custom_route: true,
            ..Default::default()
        };

        let error = settings
            .fill_persisted_workspace_ssh_options(&mut saved)
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("custom arguments or port forwards")
        );
        assert!(saved.args.is_none());
        assert!(saved.unresolved_custom_route);
    }

    // Each remote path style is set explicitly, so the client and remote styles differ on every
    // platform the tests run on.
    #[gpui::test]
    async fn test_determine_paths_with_positions_converts_url_paths_for_remote_path_style(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        init_test(cx);
        // As parsed from `ssh://host/C:/`, `ssh://host/C:/project/src/lib.rs` and `ssh://host/a:12`.
        let url_paths = ["/C:/", "/C:/project/src/lib.rs", "/a:12"];
        for (path_style, expected_paths) in [
            (PathStyle::Windows, ["C:/", "C:/project/src/lib.rs", "/a"]),
            (PathStyle::Unix, ["/C:/", "/C:/project/src/lib.rs", "/a"]),
        ] {
            let (opts, _server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
            cx.update(|cx| remote::MockConnection::set_path_style(&opts, path_style, cx));
            drop(connect_guard);
            let connection =
                remote::connect(opts, Arc::new(remote::MockDelegate), &mut cx.to_async())
                    .await
                    .unwrap();

            let (paths, paths_with_positions) = determine_paths_with_positions(
                &connection,
                url_paths.iter().map(PathBuf::from).collect(),
            )
            .await;

            let expected_paths = expected_paths.map(PathBuf::from).to_vec();
            assert_eq!(paths, expected_paths, "{path_style:?}");
            assert_eq!(
                paths_with_positions
                    .iter()
                    .map(|path| (path.path.clone(), path.row))
                    .collect::<Vec<_>>(),
                expected_paths
                    .into_iter()
                    .zip([None, None, Some(12)])
                    .collect::<Vec<_>>(),
                "{path_style:?}"
            );
        }
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_matches_saved_connection_with_other_options(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let host = || SshConnectionOptions {
            host: "example.com".to_string().into(),
            ..Default::default()
        };
        // A saved connection keeps its timeout; options built from a URL leave it unset.
        let saved = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            connection_timeout: Some(30),
            ..host()
        });
        cx.update(|cx| remote::MockConnection::report_connection_options(&opts, saved, cx));
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        let found = find_existing_workspace(
            &[PathBuf::from("/C:/project/src/lib.rs")],
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&RemoteConnectionOptions::Ssh(host())),
            &mut async_cx,
        );

        assert_eq!(found.map(|target| target.window), Some(window));
    }

    // A retained workspace on a Windows host matches the requested host, which now answers with a
    // Unix path style, as when an SSH alias is repointed. Its style must not leak into the paths
    // sent over the fresh connection. It stays connected because the mock disconnect looks the
    // connection up by its reported options; no lookup here depends on connection state.
    #[gpui::test]
    async fn test_url_path_reaches_fresh_connection_unconverted(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let requested_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&opts, PathStyle::Unix, cx);
            remote::MockConnection::intercept_messages(
                &opts,
                cx,
                {
                    let requested_paths = requested_paths.clone();
                    move |envelope| {
                        if let Some(proto::envelope::Payload::AddWorktree(request)) =
                            envelope.payload.as_mut()
                        {
                            // Record the path, then open one the fake server has.
                            let path = path!("/project/src/lib.rs").to_string();
                            let requested = std::mem::replace(&mut request.path, path);
                            requested_paths.lock().unwrap().push(requested);
                        }
                    }
                },
                |_| {},
            );
        });

        let (stale_opts, stale_session, stale_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        stale_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&stale_opts, PathStyle::Windows, cx);
            remote::MockConnection::report_connection_options(&stale_opts, opts.clone(), cx);
        });
        drop(stale_guard);
        let stale_client = RemoteClient::connect_mock(stale_opts, cx).await;
        let stale_project = cx.update(|cx| {
            Project::remote(
                stale_client.clone(),
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        cx.add_window(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(None, stale_project.clone(), app_state.clone(), window, cx)
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        cx.executor().run_until_parked();
        assert_eq!(
            stale_project.read_with(cx, |project, cx| project.path_style(cx)),
            PathStyle::Windows
        );

        // As parsed from `ssh://host/C:/project/src/lib.rs`, opened with `--new`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            *requested_paths.lock().unwrap(),
            vec!["/C:/project/src/lib.rs".to_string()]
        );
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_reuses_open_remote_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let mut async_cx = cx.to_async();

        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        // As parsed from `ssh://host/C:/project/src/lib.rs`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "a drive-letter URL path into the open project should reuse its window"
        );
        let opened = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .map(|project_path| project_path.path.as_unix_str().to_owned())
            })
            .unwrap();
        assert_eq!(opened.as_deref(), Some("src/lib.rs"));
    }

    #[gpui::test]
    async fn test_open_remote_project_with_mock_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let open_options = workspace::OpenOptions::default();

        let mut async_cx = cx.to_async();
        let result = open_remote_project(opts, paths, app_state, open_options, &mut async_cx).await;

        executor.run_until_parked();

        assert!(result.is_ok(), "open_remote_project should succeed");

        let windows = cx.update(|cx| cx.windows().len());
        assert_eq!(windows, 1, "Should have opened a window");

        let multi_workspace_handle =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        multi_workspace_handle
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let project = workspace.project().read(cx);
                    assert!(project.is_remote(), "Project should be a remote project");
                });
            })
            .unwrap();
    }

    async fn init_remote_server(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (RemoteConnectionOptions, Entity<HeadlessProject>) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        (opts, headless)
    }

    #[gpui::test]
    async fn test_find_existing_workspace_does_not_reuse_workspace_from_another_remote(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        let (opts, _headless) = init_remote_server(cx, server_cx).await;

        // First open: create a new window for the remote project.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("first open_remote_project should succeed");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "First open should create exactly one window"
        );

        let first_window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let first_workspace = first_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (other_opts, other_server_session, other_connect_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        other_server_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        drop(other_connect_guard);
        let other_remote_client = RemoteClient::connect_mock(other_opts.clone(), cx).await;
        let other_project = cx.update(|cx| {
            Project::remote(
                other_remote_client,
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        first_window
            .update(cx, |multi_workspace, window, cx| {
                let other_workspace =
                    cx.new(|cx| Workspace::new(None, other_project, app_state.clone(), window, cx));
                multi_workspace.add(other_workspace, window, cx);
            })
            .unwrap();

        let search_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        let found = find_existing_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&other_opts),
            &mut async_cx,
        );

        assert!(
            found.is_none(),
            "a matching path on another remote must not satisfy the request"
        );

        // Verify find_existing_workspace discovers the remote workspace.
        let found = find_existing_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&opts),
            &mut async_cx,
        );

        assert!(
            found.is_some(),
            "find_existing_workspace should locate the existing remote workspace"
        );
        let found = found.unwrap();
        assert_eq!(
            found.window, first_window,
            "find_existing_workspace should return the same window"
        );
        assert_eq!(
            found.workspace, first_workspace,
            "find_existing_workspace should return the workspace for the requested remote"
        );

        // Second open with the same connection options should reuse the window.
        let second_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        open_remote_project(
            opts.clone(),
            second_paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("second open_remote_project should succeed via reuse");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Second open should reuse the existing window, not create a new one"
        );

        let still_first_window =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        assert_eq!(
            still_first_window, first_window,
            "The window handle should be the same after reuse"
        );
    }

    #[gpui::test]
    async fn test_local_file_reuses_local_workspace_when_remote_workspace_is_active(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "src": { "lib.rs": "" } }))
            .await;
        let local_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .project()
                        .read(cx)
                        .is_via_remote_server()
                );
                window.activate_window();
                multi_workspace
                    .workspaces()
                    .find(|workspace| workspace.read(cx).project().read(cx).is_local())
                    .cloned()
                    .expect("remote connection setup should retain the initial local workspace")
            })
            .unwrap();

        let result = cx
            .update(|cx| {
                workspace::open_paths(
                    &[PathBuf::from(path!("/project/src/lib.rs"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(result.window, window);
        assert_eq!(result.workspace, local_workspace);
        assert_eq!(cx.windows().len(), 1);
        assert!(matches!(result.opened_items.as_slice(), [Some(Ok(_))]));
    }

    #[gpui::test]
    async fn test_reopen_existing_remote_root_treats_root_as_directory(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        let remote_home = paths::home_dir();
        let canonical_project_path = remote_home.join("remote-reopen-root-project");
        remote_fs
            .insert_tree(
                &canonical_project_path,
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![canonical_project_path.clone()],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open_remote_project should succeed");

        executor.run_until_parked();

        let open_results = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![canonical_project_path.clone()],
                        workspace::OpenOptions {
                            visible: Some(workspace::OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert_eq!(open_results.len(), 1, "should return one open result");
        assert!(
            open_results[0].is_none(),
            "reopening a remote root directory should not try to open it as a file"
        );
    }

    #[gpui::test]
    async fn test_reconnect_when_server_not_running(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client: http_client.clone(),
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages: languages.clone(),
                    extension_host_proxy: proxy.clone(),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        // Open the remote project normally.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");

        executor.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        // Force the remote client into ServerNotRunning state (simulates the
        // scenario where the remote server died and reconnection failed).
        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let client = workspace
                        .project()
                        .read(cx)
                        .remote_client()
                        .expect("should have remote client");
                    client.update(cx, |client, cx| {
                        client.force_server_not_running(cx);
                    });
                });
            })
            .unwrap();

        executor.run_until_parked();

        // Register a new mock server under the same options so the reconnect
        // path can establish a fresh connection.
        let (server_session_2, connect_guard_2) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);

        let _headless_2 = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session_2.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session_2,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard_2);

        // Simulate clicking "Reconnect": calls open_remote_project with
        // replace_window pointing to the existing window.
        let result = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut async_cx,
        )
        .await;

        executor.run_until_parked();

        assert!(
            result.is_ok(),
            "reconnect should succeed but got: {:?}",
            result.err()
        );

        // Should still be a single window with a working remote project.
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    assert!(
                        workspace.project().read(cx).is_remote(),
                        "project should be remote after reconnect"
                    );
                });
            })
            .unwrap();
    }

    fn dismiss_disconnect_overlay(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        use crate::disconnected_overlay::DisconnectedOverlay;

        cx.run_until_parked();
        window
            .update(cx, |multi_workspace, window, cx| {
                let overlay = multi_workspace
                    .active_modal::<DisconnectedOverlay>(cx)
                    .expect("forced disconnect should display its overlay");
                overlay.update(cx, |overlay, cx| overlay.dismiss_for_test(window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |multi_workspace, cx| {
                assert!(multi_workspace.active_modal::<DisconnectedOverlay>(cx).is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_reconnect_unnamed_custom_ssh_route_preserves_workspace_state(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            HeadlessProject::init(cx);
        });

        let remote_fs = FakeFs::new(server_cx.executor());
        let root = PathBuf::from(path!("/project"));
        remote_fs
            .insert_tree(
                &root,
                json!({
                    "src": { "main.rs": "fn main() {}" },
                    "README.md": "# Test project",
                }),
            )
            .await;
        let start_server =
            |session: AnyProtoClient, fs: Arc<FakeFs>, server_cx: &mut TestAppContext| {
            let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
            server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session: session.clone(),
                        fs,
                        http_client: Arc::new(BlockedHttpClient),
                        managed_resources: HeadlessProject::create_managed_resources(session, cx),
                        languages,
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            })
        };
        let custom_ssh = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "custom.example.com".into(),
            args: Some(vec!["-J".into(), "bastion".into()]),
            ..Default::default()
        });
        let (opts, session, guard) = RemoteClient::fake_server(cx, server_cx);
        cx.update(|cx| {
            remote::MockConnection::report_connection_options(&opts, custom_ssh.clone(), cx);
        });
        let _initial_server = start_server(session, remote_fs.clone(), server_cx);
        drop(guard);

        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            vec![root.clone()],
            app_state.clone(),
            OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        // Keep only the remote workspace, but pin it for the reconnect itself.
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = None;
            });
        });
        let (origin, origin_db_id, open_tasks) = window
            .update(cx, |multi_workspace, window, cx| {
                assert_eq!(multi_workspace.workspaces().count(), 1);
                assert!(multi_workspace.multi_workspace_enabled(cx));
                multi_workspace.retain_active_workspace(cx);
                let origin = multi_workspace.workspace().clone();
                origin.update(cx, |workspace, cx| {
                    let first = workspace.active_pane().clone();
                    let second = workspace.split_pane(
                        first.clone(),
                        workspace::SplitDirection::Right,
                        window,
                        cx,
                    );
                    workspace.toggle_centered_layout(&workspace::ToggleCenteredLayout, window, cx);
                    workspace.toggle_dock(workspace::dock::DockPosition::Left, window, cx);
                    let open_tasks = [("src/main.rs", first), ("README.md", second)].map(
                        |(path, pane)| {
                            let path = workspace
                                .project()
                                .read(cx)
                                .find_project_path(root.join(path), cx)
                                .unwrap();
                            workspace.open_path(path, Some(pane.downgrade()), false, window, cx)
                        },
                    );
                    (origin.entity_id(), workspace.database_id().unwrap(), open_tasks)
                })
            })
            .unwrap();
        for task in open_tasks {
            task.await.unwrap();
        }
        window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let item = workspace.panes()[1]
                        .read(cx)
                        .active_item()
                        .expect("README.md editor should be open")
                        .downcast::<editor::Editor>()
                        .expect("README.md should restore as an editor");
                    item.update(cx, |editor, cx| {
                        editor.set_text("# Dirty unsaved draft", window, cx);
                    });
                });
            })
            .unwrap();
        cx.run_until_parked();
        // Leave the layout changes inside the workspace serialization throttle.
        window_remote_client(window, cx).update(cx, |client, cx| client.force_server_not_running(cx));
        let partial_fs = FakeFs::new(server_cx.executor());
        partial_fs
            .insert_tree(&root, json!({ "src": { "main.rs": "fn main() {}" }, "README.md": {} }))
            .await;
        let (session, guard) = RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        cx.update(|cx| {
            remote::MockConnection::report_connection_options(&opts, custom_ssh.clone(), cx);
        });
        let _partial_server = start_server(session, partial_fs, server_cx);
        drop(guard);
        let delegate = Arc::new(remote::MockDelegate);
        let partial_connection = remote::connect(opts.clone(), delegate.clone(), &mut async_cx)
            .await
            .unwrap();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let result = cx
            .update(|cx| {
                workspace::open_remote_project_with_new_connection(
                    window,
                    partial_connection,
                    cancel_rx,
                    delegate,
                    app_state.clone(),
                    vec![root.clone()],
                    Some(origin),
                    cx,
                )
            })
            .await;
        let error = result.err().expect("unreadable saved README must abort the reconnect");
        assert!(format!("{error:#}").contains("Could not deserialize pane"));
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(multi_workspace.workspaces().count(), 1);
                assert_eq!(multi_workspace.workspace().entity_id(), origin);
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(workspace.panes().len(), 2);
                let editor = workspace.panes()[1].read(cx).active_item().unwrap().downcast::<Editor>().unwrap();
                assert_eq!(editor.read(cx).text(cx), "# Dirty unsaved draft");
            })
            .unwrap();

        let replacement_fs = FakeFs::new(server_cx.executor());
        replacement_fs
            .insert_tree(
                &root,
                json!({
                    "src": { "main.rs": "fn main() {}" },
                    "README.md": "# Test project",
                    "RECONNECTED.md": "from replacement",
                }),
            )
            .await;
        let (session, guard) = RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        cx.update(|cx| {
            remote::MockConnection::report_connection_options(&opts, custom_ssh.clone(), cx);
        });
        let _replacement_server = start_server(session, replacement_fs, server_cx);
        drop(guard);
        dismiss_disconnect_overlay(window, cx);
        let reconnected = reconnect_remote_project(
            opts,
            vec![root.clone()],
            app_state.clone(),
            window,
            origin,
            &mut async_cx,
        )
        .await
        .unwrap();
        assert_eq!(reconnected, window);
        cx.run_until_parked();
        window
            .read_with(cx, |multi_workspace, cx| {
                assert_eq!(multi_workspace.workspaces().count(), 1);
                let workspace = multi_workspace.workspace();
                assert_ne!(workspace.entity_id(), origin);
                let workspace = workspace.read(cx);
                assert!(workspace.project().read(cx).is_remote());
                assert_eq!(workspace.database_id(), Some(origin_db_id));
                assert_eq!(workspace.panes().len(), 2);
                let dirty_editor = workspace.panes()[1]
                    .read(cx)
                    .active_item()
                    .unwrap()
                    .downcast::<editor::Editor>()
                    .unwrap();
                assert_eq!(dirty_editor.read(cx).text(cx), "# Dirty unsaved draft");
                assert!(workspace.centered_layout);
                assert!(workspace.left_dock().read(cx).is_open());
            })
            .unwrap();
        let marker = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let path = workspace
                        .project()
                        .read(cx)
                        .find_project_path(root.join("RECONNECTED.md"), cx)
                        .unwrap();
                    workspace.open_path(path, None, false, window, cx)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<editor::Editor>()
            .unwrap();
        assert_eq!(marker.read_with(cx, |editor, cx| editor.text(cx)), "from replacement");

        let (opts, session, guard) = RemoteClient::fake_server(cx, server_cx);
        cx.update(|cx| remote::MockConnection::report_connection_options(&opts, custom_ssh, cx));
        let _independent_server = start_server(session, remote_fs, server_cx);
        drop(guard);
        let independent = open_remote_project(
            opts,
            vec![root],
            app_state,
            OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut async_cx,
        )
        .await
        .unwrap();
        assert_ne!(independent, window);
        independent
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_ne!(workspace.database_id().unwrap(), origin_db_id);
                assert_eq!(workspace.panes().len(), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_reconnect_delayed_askpass_switch_preserves_selected_workspace_focus(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _server) =
            open_connected_remote_project(cx, server_cx).await;
        let selected_project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (origin, selected) = window
            .update(cx, |multi_workspace, window, cx| {
                let origin = multi_workspace.workspace().clone();
                multi_workspace.retain_active_workspace(cx);
                let selected = multi_workspace.test_add_workspace(selected_project, window, cx);
                multi_workspace.retain_active_workspace(cx);
                multi_workspace.activate(origin.clone(), None, window, cx);
                (origin, selected)
            })
            .unwrap();
        window_remote_client(window, cx).update(cx, |client, cx| client.force_server_not_running(cx));
        dismiss_disconnect_overlay(window, cx);
        let (_pending_server, guard) = RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let origin_id = origin.entity_id();
        let mut reconnect = cx.update(|cx| {
            let opts = opts.clone();
            cx.spawn(async move |cx| {
                reconnect_remote_project(opts, paths, app_state, window, origin_id, cx).await
            })
        });
        cx.run_until_parked();
        let prompt = window
            .update(cx, |multi_workspace, window, cx| {
                let modal = origin.read(cx).active_modal::<RemoteConnectionModal>(cx).unwrap();
                let prompt = modal.read(cx).prompt.clone();
                multi_workspace.activate(selected.clone(), None, window, cx);
                prompt
            })
            .unwrap();
        cx.run_until_parked();
        let selected_focus = window
            .update(cx, |multi_workspace, window, cx| {
                assert_eq!(multi_workspace.workspace(), &selected);
                assert!(selected.read(cx).active_pane().read(cx).focus_handle(cx).contains_focused(window, cx));
                window.focused(cx)
            })
            .unwrap();
        assert!(selected_focus.is_some());
        let error = (&mut reconnect)
            .now_or_never()
            .expect("switch should cancel while the replacement server is still blocked")
            .expect_err("reconnect should report that its origin was switched away");
        assert_eq!(error.to_string(), "reconnect workspace is no longer active");
        drop(guard);

        let reconnect_delegate = RemoteClientDelegate::new(window.into(), prompt.downgrade(), None)
            .with_reconnect_origin(Some(origin_id));
        let (tx, rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        remote::RemoteClientDelegate::ask_password(
            &reconnect_delegate,
            "Password:".into(),
            tx,
            cancel_rx,
            &mut cx.to_async(),
        );
        assert!(matches!(rx.await, Ok(Err(askpass::AskPassCancelReason::CancelledByUser))));
        assert_eq!(window.update(cx, |_, window, cx| window.focused(cx)).unwrap(), selected_focus);

        let (prompt, modal_focus) = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(origin.clone(), None, window, cx);
                origin.update(cx, |workspace, cx| {
                    workspace.hide_modal(window, cx);
                    workspace.toggle_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&opts, Vec::new(), window, cx)
                    });
                    let modal = workspace.active_modal::<RemoteConnectionModal>(cx).unwrap();
                    let modal = modal.read(cx);
                    (modal.prompt.clone(), modal.focus_handle(cx))
                })
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(selected, None, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let ordinary = RemoteClientDelegate::new(window.into(), prompt.downgrade(), None);
        let (tx, mut rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        remote::RemoteClientDelegate::ask_password(
            &ordinary,
            "Password:".into(),
            tx,
            cancel_rx,
            &mut cx.to_async(),
        );
        assert!(rx.try_recv().unwrap().is_none());
        window
            .update(cx, |multi_workspace, window, cx| {
                assert_eq!(window.focused(cx), selected_focus);
                multi_workspace.activate(origin, None, window, cx);
                assert_eq!(window.focused(cx), Some(modal_focus));
            })
            .unwrap();
        drop(cancel_tx);
        assert!(matches!(rx.await, Ok(Err(askpass::AskPassCancelReason::CancelledByUser))));
    }

    #[gpui::test]
    async fn test_open_waits_for_reconnecting_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let client = window_remote_client(window, cx);
        client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Reconnecting
        );

        let opened_window = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_eq!(opened_window, window);
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn test_new_connection_stops_reconnecting_client_of_same_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let old_client = window_remote_client(window, cx);
        old_client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));

        let new_window = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_ne!(new_window, window);
        assert_eq!(
            old_client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Disconnected
        );
        assert_eq!(
            window_remote_client(new_window, cx)
                .read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn test_project_observes_remote_client_notifications(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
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

        cx.run_until_parked();
        let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_notifications = notifications.clone();
        cx.update(|cx| {
            cx.observe(&project, move |_, _cx| {
                observed_notifications.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
            .detach();
        });

        remote_client.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        assert!(
            notifications.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "project observers should be notified when the remote client changes"
        );
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    async fn open_connected_remote_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        RemoteConnectionOptions,
        Vec<PathBuf>,
        Arc<AppState>,
        WindowHandle<MultiWorkspace>,
        Entity<HeadlessProject>,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({ "src": { "main.rs": "fn main() {}" } }),
            )
            .await;
        server_cx.update(HeadlessProject::init);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs,
                    http_client: Arc::new(BlockedHttpClient),
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        (opts, paths, app_state, window, headless)
    }

    fn window_remote_client(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Entity<RemoteClient> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_client()
                    .unwrap()
            })
            .unwrap()
    }
}
