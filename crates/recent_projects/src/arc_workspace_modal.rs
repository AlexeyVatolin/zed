use std::{path::PathBuf, sync::Arc};
use workspace::arc_pull_requests::{RevealPullRequest, Snapshot};

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    App, AppContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Task, WeakEntity, Window,
};
use remote::{RemoteClient, RemoteConnectionOptions};
use settings::{ArcWorkspacesConfig, SshConnection};
use ui::{ContextMenu, DropdownMenu, DropdownStyle, ModalHeader, prelude::*};
use util::ResultExt;
use workspace::{
    DismissDecision, ModalView, MultiWorkspace, OpenMode, OpenOptions, Workspace,
    WorkspaceMatching, arc_workspaces,
};

use crate::open_remote_project;

pub fn open_arc_pr_workspace(
    workspace: &mut Workspace,
    snapshot: Arc<Snapshot>,
    reveal: RevealPullRequest,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().read(cx);
    let remote = if let Some(session) = project.remote_client() {
        let options = session.read(cx).connection_options().clone();
        let Some(server) = arc_workspaces::ssh_connection(&options, cx) else {
            workspace.show_error(
                anyhow::anyhow!("Save this SSH connection before creating an Arc workspace"),
                cx,
            );
            return;
        };
        Some(RemoteArcWorkspace {
            options,
            server,
            session,
        })
    } else {
        None
    };
    let config = match &remote {
        Some(remote) => arc_workspaces::config_for_connection(&remote.options, cx),
        None => arc_workspaces::local_config(cx),
    };
    let Some(config) = config.or_else(|| {
        let path = snapshot.project_path.clone().or_else(|| {
            snapshot
                .files
                .first()?
                .path
                .split_once('/')
                .map(|(root, _)| root.to_owned())
        })?;
        Some(ArcWorkspacesConfig {
            mount_root: "~/arcadia-workspaces".into(),
            types: [("Project".to_owned(), path)].into_iter().collect(),
        })
    }) else {
        workspace.show_error(
            anyhow::anyhow!("Configure arc_workspaces.types to choose a project directory"),
            cx,
        );
        return;
    };
    let weak = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        ArcWorkspaceModal::new(
            weak,
            config,
            remote,
            true,
            Some((snapshot, reveal)),
            window,
            cx,
        )
    });
}

fn matching_type(config: &ArcWorkspacesConfig, paths: &[&str]) -> Option<String> {
    config
        .types
        .iter()
        .filter(|(_, prefix)| {
            !paths.is_empty()
                && paths
                    .iter()
                    .all(|path| std::path::Path::new(path).starts_with(prefix))
        })
        .max_by_key(|(_, prefix)| prefix.len())
        .map(|(name, _)| name.clone())
}

pub fn open_local_arc_workspace_modal(
    source: &Entity<Workspace>,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(config) = arc_workspaces::local_config(cx) else {
        return;
    };
    let source = source.clone();
    let window = window.window_handle();
    cx.defer(move |cx| {
        window
            .update(cx, |_, window, cx| {
                source.update(cx, |source, cx| {
                    show_arc_workspace_modal(source, config, None, create_new_window, window, cx);
                });
            })
            .log_err();
    });
}

pub fn open_arc_workspace_modal(
    source: &Entity<Workspace>,
    options: RemoteConnectionOptions,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let source = source.clone();
    let window = window.window_handle();
    cx.defer(move |cx| {
        window
            .update(cx, |_, window, cx| {
                open_connected_arc_workspace_modal(&source, options, create_new_window, window, cx);
            })
            .log_err();
    });
}

fn open_connected_arc_workspace_modal(
    source: &Entity<Workspace>,
    options: RemoteConnectionOptions,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(server) = arc_workspaces::ssh_connection(&options, cx) else {
        return;
    };
    let Some(config) = server
        .arc_workspaces
        .clone()
        .filter(|config| !config.types.is_empty())
    else {
        return;
    };
    let task = remote_connection::connect_with_modal(source, options.clone(), window, cx);
    let source = source.clone();
    window
        .spawn(cx, async move |cx| {
            let result: Result<()> = async {
                let session = task.await?;
                remote_connection::dismiss_connection_modal(&source, cx);
                let Some(session) = session else {
                    return Ok(());
                };
                source.update_in(cx, |source_workspace, window, cx| {
                    show_arc_workspace_modal(
                        source_workspace,
                        config,
                        Some(RemoteArcWorkspace {
                            options,
                            server,
                            session,
                        }),
                        create_new_window,
                        window,
                        cx,
                    );
                })?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                remote_connection::dismiss_connection_modal(&source, cx);
                source.update(cx, |workspace, cx| workspace.show_error(error, cx));
            }
        })
        .detach();
}

fn show_arc_workspace_modal(
    source: &mut Workspace,
    config: ArcWorkspacesConfig,
    remote: Option<RemoteArcWorkspace>,
    create_new_window: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let weak = cx.entity().downgrade();
    source.toggle_modal(window, cx, |window, cx| {
        ArcWorkspaceModal::new(weak, config, remote, create_new_window, None, window, cx)
    });
}

pub fn delete_arc_workspace(
    source: &Entity<Workspace>,
    options: RemoteConnectionOptions,
    workspace: settings::ArcWorkspace,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<bool>> {
    let guard = match arc_workspaces::begin_deletion(&options, &workspace, cx) {
        Ok(guard) => guard,
        Err(error) => return Task::ready(Err(error)),
    };
    let prompt = arc_workspaces::confirm_deletion(&options, &workspace, window, cx);
    let source = source.clone();
    let window_handle = window.window_handle();
    let fs = source.read(cx).app_state().fs.clone();
    cx.spawn(async move |cx| {
        let _guard = guard;
        if prompt.await? != 1 {
            return Ok(false);
        }
        let connect = window_handle.update(cx, |_, window, cx| {
            remote_connection::connect_with_modal(&source, options.clone(), window, cx)
        })?;
        let result: Result<bool> = async {
            let Some(session) = connect.await? else {
                return Ok(false);
            };
            let connection = session
                .read_with(cx, |session, _| session.remote_connection())
                .context("Remote connection is unavailable")?;
            arc_workspaces::delete_workspace(&connection, &workspace).await?;
            arc_workspaces::finish_deletion(options, workspace, fs, cx).await?;
            Ok(true)
        }
        .await;
        window_handle
            .update(cx, |_, _, cx| {
                source.update(cx, |workspace, cx| {
                    if let Some(modal) =
                        workspace.active_modal::<remote_connection::RemoteConnectionModal>(cx)
                    {
                        modal.update(cx, |modal, cx| modal.finished(cx));
                    }
                });
            })
            .log_err();
        result
    })
}

#[derive(Clone)]
struct RemoteArcWorkspace {
    options: RemoteConnectionOptions,
    server: SshConnection,
    session: Entity<RemoteClient>,
}

struct ArcWorkspaceModal {
    source: WeakEntity<Workspace>,
    config: ArcWorkspacesConfig,
    remote: Option<RemoteArcWorkspace>,
    pull_request: Option<(Arc<Snapshot>, RevealPullRequest)>,
    name_editor: Entity<Editor>,
    workspace_type: String,
    create_new_window: bool,
    creating: bool,
    error: Option<String>,
}

impl ArcWorkspaceModal {
    fn new(
        source: WeakEntity<Workspace>,
        config: ArcWorkspacesConfig,
        remote: Option<RemoteArcWorkspace>,
        create_new_window: bool,
        pull_request: Option<(Arc<Snapshot>, RevealPullRequest)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_editor = cx.new(|cx| Editor::single_line(window, cx));
        name_editor.update(cx, |editor, cx| {
            editor.set_placeholder_text("Workspace name", window, cx);
            if let Some((snapshot, _)) = &pull_request {
                editor.set_text(format!("pr-{}", snapshot.request.id), window, cx);
            }
            editor.focus_handle(cx).focus(window, cx);
        });
        let workspace_type = pull_request
            .as_ref()
            .and_then(|(snapshot, _)| {
                let paths = snapshot
                    .files
                    .iter()
                    .map(|file| file.path.as_str())
                    .collect::<Vec<_>>();
                matching_type(&config, &paths)
                    .or_else(|| matching_type(&config, &[snapshot.project_path.as_deref()?]))
            })
            .or_else(|| config.types.keys().next().cloned())
            .unwrap_or_default();
        Self {
            source,
            config,
            remote,
            name_editor,
            pull_request,
            workspace_type,
            create_new_window,
            creating: false,
            error: None,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.creating {
            cx.emit(DismissEvent);
        }
    }

    fn submit(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating {
            return;
        }
        let name = self.name_editor.read(cx).text(cx).trim().to_owned();
        if let Err(error) = arc_workspaces::validate_name(&name) {
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        let connection = match &self.remote {
            Some(remote) => {
                let Some(connection) = remote.session.read(cx).remote_connection() else {
                    self.error = Some("Remote connection is unavailable".into());
                    cx.notify();
                    return;
                };
                Some(connection)
            }
            None => None,
        };
        let Some(source) = self.source.upgrade() else {
            return;
        };
        let pull_request = self.pull_request.clone();
        let config = self.config.clone();
        let remote = self.remote.clone();
        let workspace_type = self.workspace_type.clone();
        let app_state = source.read(cx).app_state().clone();
        let window_handle = window.window_handle().downcast::<MultiWorkspace>();
        let create_new_window = self.create_new_window;
        let requesting_window = if create_new_window {
            None
        } else {
            window_handle
        };
        self.creating = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result: Result<()> = async {
                let arc_workspace = arc_workspaces::create_workspace(
                    connection.as_deref(),
                    &config,
                    name,
                    workspace_type,
                    pull_request
                        .as_ref()
                        .map(|(snapshot, _)| snapshot.head.as_str()),
                )
                .await?;
                if let Some(remote) = &remote {
                    let saved = cx.update(|cx| {
                        arc_workspaces::save_workspace(
                            remote.server.clone(),
                            arc_workspace.clone(),
                            app_state.fs.clone(),
                            cx,
                        )
                    });
                    saved.await??;
                }
                this.update(cx, |modal, cx| {
                    modal.creating = false;
                    cx.notify();
                })?;
                if let Some(window) = window_handle {
                    window.update(cx, |_, window, cx| {
                        source.update(cx, |source, cx| source.hide_modal(window, cx))
                    })?;
                }
                let path = PathBuf::from(arc_workspace.project_path);
                let opened = if let Some(remote) = remote {
                    Some(
                        open_remote_project(
                            remote.options,
                            vec![path],
                            app_state,
                            OpenOptions {
                                requesting_window,
                                ..Default::default()
                            },
                            cx,
                        )
                        .await?,
                    )
                } else if let Some(requesting_window) = requesting_window {
                    requesting_window
                        .update(cx, |multi_workspace, window, cx| {
                            multi_workspace.open_project(vec![path], OpenMode::Activate, window, cx)
                        })?
                        .await?;
                    None
                } else {
                    Some(
                        cx.update(|cx| {
                            workspace::open_paths(
                                &[path],
                                app_state,
                                OpenOptions {
                                    open_mode: OpenMode::NewWindow,
                                    workspace_matching: WorkspaceMatching::None,
                                    ..Default::default()
                                },
                                cx,
                            )
                        })
                        .await?
                        .window,
                    )
                };
                if let (Some(opened), Some((snapshot, reveal))) = (opened, pull_request) {
                    opened.update(cx, |multi, window, cx| {
                        multi
                            .workspace()
                            .update(cx, |workspace, cx| reveal(workspace, snapshot, window, cx));
                    })?;
                }
                Ok(())
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |modal, cx| {
                    modal.creating = false;
                    modal.error = Some(format!("{error:#}"));
                    cx.notify();
                })
                .log_err();
                source.update(cx, |source, cx| source.show_error(error, cx));
            }
        })
        .detach();
    }
}

impl ModalView for ArcWorkspaceModal {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        DismissDecision::Dismiss(!self.creating)
    }
}
impl EventEmitter<DismissEvent> for ArcWorkspaceModal {}
impl Focusable for ArcWorkspaceModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name_editor.focus_handle(cx)
    }
}
impl Render for ArcWorkspaceModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        let types = self.config.types.clone();
        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            for (name, path) in types {
                let this = this.clone();
                menu = menu.entry(format!("{name} — {path}"), None, move |_, cx| {
                    this.update(cx, |modal, cx| {
                        if !modal.creating {
                            modal.workspace_type = name.clone();
                            modal.error = None;
                            cx.notify();
                        }
                    })
                    .log_err();
                });
            }
            menu
        });
        let relative_path = self
            .config
            .types
            .get(&self.workspace_type)
            .cloned()
            .unwrap_or_default();
        v_flex()
            .elevation_3(cx)
            .w(rems(34.))
            .key_context("ArcWorkspaceModal")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::submit))
            .child(ModalHeader::new().child(Label::new("Create Arc Workspace")))
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .child(
                        Label::new(self.remote.as_ref().map_or_else(
                            || "Local Machine".into(),
                            |remote| remote.options.display_name(),
                        ))
                        .color(Color::Muted),
                    )
                    .when_some(self.pull_request.as_ref(), |view, (snapshot, _)| {
                        view.child(
                            Label::new(format!("PR #{} · {}", snapshot.request.id, snapshot.head))
                                .size(LabelSize::Small),
                        )
                    })
                    .child(Label::new("Name"))
                    .child(
                        div()
                            .p_2()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .rounded_md()
                            .child(self.name_editor.clone()),
                    )
                    .child(Label::new("Type"))
                    .child(
                        DropdownMenu::new("arc-workspace-type", self.workspace_type.clone(), menu)
                            .style(DropdownStyle::Outlined),
                    )
                    .child(
                        Label::new(format!(
                            "{}/<name>/{}",
                            self.config.mount_root.trim_end_matches('/'),
                            relative_path
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .when_some(self.error.clone(), |view, error| {
                        view.child(Label::new(error).color(Color::Error))
                    })
                    .when(self.creating, |view| {
                        view.child(
                            Label::new("Mounting Arcadia and opening the project…")
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .p_3()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-arc-workspace", "Cancel")
                            .disabled(self.creating)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel(&menu::Cancel, window, cx)
                            })),
                    )
                    .child(
                        Button::new("create-arc-workspace", "Create and Open")
                            .style(ButtonStyle::Filled)
                            .disabled(self.creating)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(&menu::Confirm, window, cx)
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[test]
    fn pr_workspace_chooses_most_specific_common_directory() {
        let config = ArcWorkspacesConfig {
            mount_root: "~/work".into(),
            types: [
                ("root".into(), "src".into()),
                ("app".into(), "src/app".into()),
            ]
            .into_iter()
            .collect(),
        };
        assert_eq!(
            matching_type(&config, &["src/app/a", "src/app/b"]).as_deref(),
            Some("app")
        );
        assert_eq!(
            matching_type(&config, &["src/app/a", "src/apple/b"]).as_deref(),
            Some("root")
        );
        assert!(matching_type(&config, &[]).is_none());
        assert!(matching_type(&config, &["other/a"]).is_none());
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn opens_arc_workspace_modal_with_local_types(cx: &mut TestAppContext) {
        let app_state = cx.update(workspace::AppState::test);
        cx.update(|cx| {
            settings::update_settings_file_with_completion(
                app_state.fs.clone(),
                cx,
                |settings, _| {
                    settings.workspace.arc_workspaces = Some(ArcWorkspacesConfig {
                        mount_root: "~/local-arc-workspaces".into(),
                        types: [("Project".into(), "path/to/project".into())]
                            .into_iter()
                            .collect(),
                    });
                },
            )
        })
        .await
        .expect("settings completion")
        .expect("save local Arc configuration");
        cx.run_until_parked();

        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (source, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        cx.update(|window, cx| open_local_arc_workspace_modal(&source, false, window, cx));
        cx.run_until_parked();

        source.read_with(cx, |source, cx| {
            let modal = source
                .active_modal::<ArcWorkspaceModal>(cx)
                .expect("local Arc workspace modal");
            let modal = modal.read(cx);
            assert!(modal.remote.is_none());
            assert_eq!(modal.config.mount_root, "~/local-arc-workspaces");
            assert_eq!(modal.workspace_type, "Project");
        });
    }

    #[gpui::test]
    async fn cancelling_deletion_preserves_the_remote_project(cx: &mut TestAppContext) {
        let app_state = cx.update(workspace::AppState::test);
        let metadata = settings::ArcWorkspace {
            name: "sample".into(),
            workspace_type: "custom".into(),
            mount_path: "/home/remote/arcadia-worktrees/sample".into(),
            project_path: "/home/remote/arcadia-worktrees/sample/custom/project".into(),
        };
        let server = SshConnection {
            host: "arc-host".into(),
            ..Default::default()
        };
        let options = RemoteConnectionOptions::Ssh(server.clone().into());
        cx.update(|cx| {
            arc_workspaces::save_workspace(server, metadata.clone(), app_state.fs.clone(), cx)
        })
        .await
        .expect("settings completion")
        .expect("save workspace");
        cx.run_until_parked();
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (source, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let task = cx.update(|window, cx| {
            delete_arc_workspace(&source, options.clone(), metadata.clone(), window, cx)
        });
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
        assert!(!task.await.expect("cancel deletion"));
        cx.update(|_, cx| {
            assert_eq!(
                arc_workspaces::managed_workspace(
                    &options,
                    std::path::Path::new(&metadata.project_path),
                    cx
                ),
                Some(metadata.clone())
            );
            assert!(arc_workspaces::begin_deletion(&options, &metadata, cx).is_ok());
        });
    }
}
