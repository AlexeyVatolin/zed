mod view;

use std::sync::Arc;

use gpui::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Task, WeakEntity, Window, actions,
};
use project::Project;
use ui::{Tooltip, prelude::*};
use util::ResultExt;
use workspace::{
    Workspace,
    arc_pull_requests::{ArcRepository, PullRequest, RevealPullRequest, Snapshot},
    dock::{DockPosition, Panel, PanelEvent},
};

use view::PullRequestView;

actions!(arc_pull_requests, [ToggleFocus]);

type OpenWorkspace =
    fn(&mut Workspace, Arc<Snapshot>, RevealPullRequest, &mut Window, &mut Context<Workspace>);

pub fn register(
    workspace: &mut Workspace,
    open_workspace: OpenWorkspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    if !ArcRepository::supported(project.read(cx), cx) {
        return;
    }
    let handle = cx.entity();
    let panel = cx.new(|cx: &mut Context<PullRequestPanel>| {
        cx.subscribe(&handle, |panel, workspace, event, cx| {
            if let workspace::Event::ActiveItemChanged = event
                && let Some(view) = workspace.read(cx).active_item_as::<PullRequestView>(cx)
            {
                panel.selected = Some(view.read(cx).snapshot.clone());
                cx.notify();
            }
        })
        .detach();
        PullRequestPanel {
            workspace: handle.downgrade(),
            project,
            open_workspace,
            focus: cx.focus_handle(),
            incoming: true,
            limit: PAGE_SIZE,
            requests: Vec::new(),
            selected: None,
            loading: None,
            opening: None,
            error: None,
        }
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
        workspace.toggle_panel_focus::<PullRequestPanel>(window, cx);
    });
}

const PAGE_SIZE: usize = 30;

struct PullRequestPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    open_workspace: OpenWorkspace,
    focus: FocusHandle,
    incoming: bool,
    limit: usize,
    requests: Vec<PullRequest>,
    selected: Option<Arc<Snapshot>>,
    loading: Option<Task<()>>,
    opening: Option<(u64, Task<()>)>,
    error: Option<String>,
}

impl PullRequestPanel {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        let repo = ArcRepository::new(self.project.read(cx), cx);
        let incoming = self.incoming;
        let limit = self.limit;
        let task = cx.background_spawn(async move { repo?.list(incoming, limit).await });
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |panel, cx| {
                panel.loading = None;
                match result {
                    Ok(requests) => panel.requests = requests,
                    Err(error) => panel.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn select(&mut self, request: PullRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let repo = ArcRepository::new(self.project.read(cx), cx);
        let id = request.id;
        let task = cx.background_spawn(async move { repo?.snapshot(&request).await });
        self.opening = Some((
            id,
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                this.update_in(cx, |panel, window, cx| {
                    panel.opening = None;
                    match result {
                        Ok(snapshot) => {
                            panel.selected = Some(Arc::new(snapshot));
                            panel.show_file(None, window, cx);
                        }
                        Err(error) => panel.error = Some(format!("{error:#}")),
                    }
                    cx.notify();
                })
                .log_err();
            }),
        ));
        cx.notify();
    }

    fn show_file(&self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = self.selected.clone() else {
            return;
        };
        let open = self.open_workspace;
        let workspace = self.workspace.clone();
        // Activating a tab may synchronously update the dock and its panels.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    PullRequestView::open(workspace, snapshot, index, open, window, cx);
                })
                .log_err();
        });
    }

    fn render_request(&self, request: &PullRequest, cx: &mut Context<Self>) -> gpui::Div {
        let request = request.clone();
        let id = request.id;
        let snapshot = self.selected.as_ref().filter(|s| s.request.id == id);
        let opening = self
            .opening
            .as_ref()
            .is_some_and(|(current, _)| *current == id);
        let status = if opening {
            "Loading…"
        } else if snapshot.is_some_and(|s| s.request.from_id != request.from_id) {
            "New revision available"
        } else {
            &request.status
        };
        v_flex()
            .w_full()
            .flex_shrink_0()
            .child(
                v_flex()
                    .id(("arc-pr", id as usize))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(snapshot.is_some(), |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .child(Label::new(request.summary.clone()))
                    .child(
                        Label::new(format!("#{id}  ·  {}  ·  {status}", request.author))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(move |panel, _, window, cx| {
                        panel.select(request.clone(), window, cx)
                    })),
            )
            .when_some(snapshot, |row, snapshot| {
                row.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .justify_between()
                        .child(
                            Label::new(format!("{} files", snapshot.files.len()))
                                .size(LabelSize::Small),
                        )
                        .child(
                            Button::new(("arc-pr-workspace", id as usize), "New Arc Workspace…")
                                .on_click(cx.listener(|panel, _, window, cx| {
                                    if let Some(snapshot) = panel.selected.clone() {
                                        panel
                                            .workspace
                                            .update(cx, |workspace, cx| {
                                                (panel.open_workspace)(
                                                    workspace,
                                                    snapshot,
                                                    reveal_in_workspace,
                                                    window,
                                                    cx,
                                                )
                                            })
                                            .log_err();
                                    }
                                })),
                        ),
                )
                .children(snapshot.files.iter().enumerate().map(|(index, file)| {
                    let (mark, color) = match file.status.as_str() {
                        "new file" => ("A", Color::Success),
                        "deleted" => ("D", Color::Error),
                        "renamed" => ("R", Color::Accent),
                        "copied" => ("C", Color::Accent),
                        _ => ("M", Color::Warning),
                    };
                    let (directory, name) = file.path.rsplit_once('/').unwrap_or(("", &file.path));
                    let path = file.path.clone();
                    h_flex()
                        .id(("arc-pr-file", index))
                        .pl_3()
                        .pr_1()
                        .gap_2()
                        .py_0p5()
                        .cursor_pointer()
                        .hover(|row| row.bg(cx.theme().colors().element_hover))
                        .child(Label::new(mark).color(color).size(LabelSize::Small))
                        .child(Label::new(name.to_owned()).single_line())
                        .child(
                            Label::new(directory.to_owned())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                        .tooltip(Tooltip::text(path))
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            panel.show_file(Some(index), window, cx)
                        }))
                }))
            })
    }
}

fn reveal_in_workspace(
    workspace: &mut Workspace,
    snapshot: Arc<Snapshot>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(panel) = workspace.panel::<PullRequestPanel>(cx) {
        let open = panel.update(cx, |panel, cx| {
            panel.selected = Some(snapshot.clone());
            cx.notify();
            panel.open_workspace
        });
        workspace.open_panel::<PullRequestPanel>(window, cx);
        PullRequestView::open(workspace, snapshot, None, open, window, cx);
    }
}

impl Render for PullRequestPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pinned = self
            .selected
            .as_ref()
            .filter(|s| !self.requests.iter().any(|r| r.id == s.request.id));
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("ArcPullRequests")
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .children(
                        [(true, "Incoming"), (false, "Outgoing")].map(|(incoming, label)| {
                            Button::new(label, label)
                                .toggle_state(self.incoming == incoming)
                                .on_click(cx.listener(move |panel, _, _, cx| {
                                    if panel.incoming != incoming {
                                        panel.incoming = incoming;
                                        panel.limit = PAGE_SIZE;
                                        panel.requests.clear();
                                        panel.opening = None;
                                        panel.selected = None;
                                        panel.refresh(cx);
                                    }
                                }))
                        }),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("refresh-arc-pr", IconName::RotateCw)
                            .tooltip(Tooltip::text("Refresh pull requests"))
                            .disabled(self.loading.is_some())
                            .on_click(cx.listener(|panel, _, _, cx| panel.refresh(cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("arc-pr-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_1()
                    .gap_1()
                    .when(self.loading.is_some(), |list| {
                        list.child(Label::new("Loading pull requests…").color(Color::Muted))
                    })
                    .when_some(self.error.clone(), |list, error| {
                        list.child(Label::new(error).color(Color::Error))
                    })
                    .when_some(pinned, |list, snapshot| {
                        list.child(
                            Label::new("Open in editor")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(self.render_request(&snapshot.request, cx))
                        .child(ui::Divider::horizontal())
                    })
                    .when(
                        self.requests.is_empty()
                            && self.loading.is_none()
                            && self.error.is_none()
                            && pinned.is_none(),
                        |list| list.child(Label::new("No open pull requests").color(Color::Muted)),
                    )
                    .children(
                        self.requests
                            .iter()
                            .map(|request| self.render_request(request, cx)),
                    )
                    .when(self.requests.len() >= self.limit, |list| {
                        list.child(
                            Button::new("more-arc-pr", "Load More")
                                .disabled(self.loading.is_some())
                                .on_click(cx.listener(|panel, _, _, cx| {
                                    panel.limit += PAGE_SIZE;
                                    panel.refresh(cx);
                                })),
                        )
                    }),
            )
    }
}

impl EventEmitter<PanelEvent> for PullRequestPanel {}
impl Focusable for PullRequestPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Panel for PullRequestPanel {
    fn persistent_name() -> &'static str {
        "ArcPullRequestPanel"
    }
    fn panel_key() -> &'static str {
        "ArcPullRequestPanel"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Right
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Right
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(320.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::PullRequest)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Arc Pull Requests")
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }
    fn activation_priority(&self) -> u32 {
        4
    }
    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if active && self.loading.is_none() {
            self.refresh(cx);
        }
    }
}
