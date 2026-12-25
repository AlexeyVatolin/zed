use anyhow::{Context as _, Result};
use editor::{
    DiffStyleControls, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer,
    SelectionEffects, SplittableEditor, scroll::Autoscroll,
};
use git::repository::RepoPath;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Subscription, Task, WeakEntity, Window,
};
use language::Capability;
use multi_buffer::PathKey;
use project::git_store::CommitFile;
use settings::Settings;
use std::{
    any::TypeId,
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};
use ui::prelude::*;
use util::ResultExt;
use workspace::{
    Item, ItemHandle as _, Workspace,
    arc_pull_requests::{ArcRepository, Snapshot},
    item::ItemEvent,
    searchable::SearchableItemHandle,
};

use super::{OpenWorkspace, reveal_in_workspace};
use crate::commit_view::CommitView;

pub(super) struct PullRequestView {
    workspace: WeakEntity<Workspace>,
    open_workspace: OpenWorkspace,
    pub(super) snapshot: Arc<Snapshot>,
    editor: Entity<SplittableEditor>,
    multibuffer: Entity<MultiBuffer>,
    queue: VecDeque<usize>,
    processed: usize,
    pending: Option<usize>,
    errors: BTreeMap<usize, String>,
    _events: Subscription,
    _load: Task<()>,
}

impl PullRequestView {
    pub(super) fn open(
        workspace: &mut Workspace,
        snapshot: Arc<Snapshot>,
        index: Option<usize>,
        open_workspace: OpenWorkspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace.items_of_type::<Self>(cx).find(|view| {
            let other = &view.read(cx).snapshot;
            other.request.id == snapshot.request.id
                && other.merge == snapshot.merge
                && other.base == snapshot.base
                && other.head == snapshot.head
        });
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            if let Some(index) = index {
                existing.update(cx, |view, cx| view.navigate_to(index, window, cx));
            }
            return;
        }
        let project = workspace.project().clone();
        let repository = match ArcRepository::new(project.read(cx), cx) {
            Ok(repo) => repo,
            Err(error) => {
                workspace.show_error(error, cx);
                return;
            }
        };
        let languages = project.read(cx).languages().clone();
        let handle = cx.entity();
        let view = cx.new(|cx: &mut Context<Self>| {
            let multibuffer = cx.new(|cx| {
                let mut buffer = MultiBuffer::new(Capability::ReadOnly);
                buffer.set_all_diff_hunks_expanded(cx);
                buffer
            });
            let editor = cx.new(|cx| {
                let editor = SplittableEditor::new(
                    EditorSettings::get_global(cx).diff_view_style,
                    multibuffer.clone(),
                    project,
                    handle.clone(),
                    window,
                    cx,
                );
                editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
                editor.rhs_editor().update(cx, |editor, cx| {
                    editor.set_read_only(true);
                    editor.set_should_serialize(false, cx);
                    editor.set_show_breakpoints(false, cx);
                    editor.set_show_bookmarks(false, cx);
                });
                editor
            });
            let events = cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone())
            });
            let load = cx.spawn_in(window, {
                let editor = editor.clone();
                let snapshot = snapshot.clone();
                async move |this, cx| {
                    const BATCH_SIZE: usize = 16;
                    let mut ready = BTreeMap::new();
                    while let Ok(Some((index, batch))) = this.update(cx, |view, _| {
                        let index = *view.queue.front()?;
                        let batch = if ready.contains_key(&index) {
                            view.queue.pop_front();
                            Vec::new()
                        } else if ready.is_empty() {
                            view.queue.iter().take(BATCH_SIZE).copied().collect()
                        } else {
                            // A click moved an uncached file ahead of the current batch.
                            vec![index]
                        };
                        Some((index, batch))
                    }) {
                        if !batch.is_empty() {
                            let loaded = cx
                                .background_spawn({
                                    let snapshot = snapshot.clone();
                                    let repository = repository.clone();
                                    async move { repository.read_batch(&snapshot, &batch).await }
                                })
                                .await;
                            ready.extend(loaded);
                            continue;
                        }
                        let result: Result<()> = async {
                            let contents = ready.remove(&index).context("Missing Arc file")??;
                            let file = CommitFile {
                                path: RepoPath::new(&snapshot.files[index].path)?,
                                old_text: contents.before,
                                new_text: contents.after,
                                is_binary: contents.binary,
                            };
                            CommitView::append_snapshot_file(
                                &editor,
                                file,
                                repository.worktree_id,
                                &snapshot.merge,
                                &languages,
                                index as u64,
                                false,
                                cx,
                            )
                            .await?;
                            Ok(())
                        }
                        .await;
                        if this
                            .update_in(cx, |view, window, cx| {
                                view.processed += 1;
                                if let Err(error) = result {
                                    view.errors.insert(
                                        index,
                                        format!("{}: {error:#}", snapshot.files[index].path),
                                    );
                                }
                                if view.pending == Some(index) {
                                    view.navigate_to(index, window, cx);
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
            let mut view = Self {
                workspace: handle.downgrade(),
                open_workspace,
                queue: (0..snapshot.files.len()).collect(),
                snapshot,
                editor,
                multibuffer,
                processed: 0,
                pending: None,
                errors: BTreeMap::new(),
                _events: events,
                _load: load,
            };
            if let Some(index) = index {
                view.navigate_to(index, window, cx);
            }
            view
        });
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    }

    fn navigate_to(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.snapshot.files.get(index) else {
            return;
        };
        self.pending = Some(index);
        if let Some(position) = self.queue.iter().position(|i| *i == index) {
            self.queue.remove(position);
            self.queue.push_front(index);
        } else if let Ok(path) = RepoPath::new(&file.path) {
            let key = PathKey::with_sort_prefix(index as u64, path.as_ref().clone());
            if let Some(anchor) = self.multibuffer.read(cx).location_for_path(&key, cx) {
                self.pending = None;
                self.editor
                    .read(cx)
                    .rhs_editor()
                    .clone()
                    .update(cx, |editor, cx| {
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::focused()),
                            window,
                            cx,
                            |selections| selections.select_ranges([anchor..anchor]),
                        );
                    });
            }
        }
        cx.notify();
    }
}

impl EventEmitter<EditorEvent> for PullRequestView {}
impl Focusable for PullRequestView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for PullRequestView {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PullRequest))
    }
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("Arc PR #{}", self.snapshot.request.id).into()
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.snapshot.request.summary.clone().into())
    }
    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }
    fn act_as_type<'a>(
        &'a self,
        id: TypeId,
        handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if id == TypeId::of::<Self>() {
            Some(handle.clone().into())
        } else {
            self.editor.act_as_type(id, cx)
        }
    }
    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }
    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }
    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }
}

impl Render for PullRequestView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let request = &self.snapshot.request;
        let message = self
            .pending
            .and_then(|index| self.errors.get(&index))
            .or_else(|| self.errors.values().next());
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .child(Label::new(request.summary.clone()))
                    .child(
                        Label::new(format!(
                            "{} → {}  ·  {} files  ·  {}",
                            request.author,
                            request.to_branch,
                            self.snapshot.files.len(),
                            if self.snapshot.files.is_empty() {
                                "No file changes".to_owned()
                            } else if self.processed == self.snapshot.files.len() {
                                "Read only".to_owned()
                            } else {
                                format!(
                                    "Loading… {} remaining",
                                    self.snapshot.files.len() - self.processed
                                )
                            }
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("arc-pr-open", "New Arc Workspace…")
                                    .style(ButtonStyle::Filled)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.workspace
                                            .update(cx, |workspace, cx| {
                                                (view.open_workspace)(
                                                    workspace,
                                                    view.snapshot.clone(),
                                                    reveal_in_workspace,
                                                    window,
                                                    cx,
                                                )
                                            })
                                            .log_err();
                                    })),
                            )
                            .child(
                                Button::new("arc-pr-browser", "Arcanum").on_click(cx.listener(
                                    |view, _, _, cx| {
                                        cx.open_url(&format!(
                                            "https://a.yandex-team.ru/review/{}",
                                            view.snapshot.request.id
                                        ));
                                    },
                                )),
                            )
                            .child(div().flex_1())
                            .child(DiffStyleControls::new(self.editor.clone())),
                    )
                    .when_some(message, |header, message| {
                        header.child(
                            Label::new(format!("{} unavailable: {message}", self.errors.len()))
                                .color(Color::Error)
                                .size(LabelSize::Small),
                        )
                    }),
            )
            .child(div().flex_1().min_h_0().child(self.editor.clone()))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use std::path::Path;
    use workspace::{MultiWorkspace, arc_pull_requests::PullRequest};

    #[gpui::test]
    async fn read_only_snapshot_reuses_tab_and_navigates_without_git(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let snapshot = || Snapshot {
            request: PullRequest {
                id: 42,
                summary: "Update files".into(),
                author: "author".into(),
                status: "open".into(),
                to_branch: "trunk".into(),
                from_id: Some("a".repeat(40)),
            },
            head: "a".repeat(40),
            base: "b".repeat(40),
            merge: "c".repeat(40),
            files: vec![],
            project_path: None,
        };
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let open: OpenWorkspace = |_, _, _, _, _| unreachable!();
            super::super::register(workspace, open, window, cx);
            for _ in 0..2 {
                PullRequestView::open(workspace, Arc::new(snapshot()), None, open, window, cx);
            }
            assert_eq!(workspace.items_of_type::<PullRequestView>(cx).count(), 1);
            workspace
                .active_item_as::<PullRequestView>(cx)
                .expect("active PR")
        });
        cx.run_until_parked();
        let (editor, languages, id) = view.read_with(cx, |view, cx| {
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let repo = ArcRepository::new(project.read(cx), cx).expect("local project");
            (
                view.editor.clone(),
                project.read(cx).languages().clone(),
                repo.worktree_id,
            )
        });
        let mut async_cx = cx.update(|window, cx| window.to_async(cx));
        let mut snapshot = snapshot();
        for (index, name) in ["a.txt", "b.txt"].into_iter().enumerate() {
            snapshot.files.push(
                serde_json::from_value(
                    serde_json::json!({"type":"file","status":"modified","path":name}),
                )
                .expect("file"),
            );
            let file = CommitFile {
                path: RepoPath::new(name).expect("path"),
                old_text: Some("old\n".into()),
                new_text: Some("new\n".into()),
                is_binary: false,
            };
            CommitView::append_snapshot_file(
                &editor,
                file,
                id,
                &snapshot.merge,
                &languages,
                index as u64,
                false,
                &mut async_cx,
            )
            .await
            .expect("load diff");
        }
        view.update_in(cx, |view, window, cx| {
            view.snapshot = Arc::new(snapshot);
            for (index, name) in [(1, "b.txt"), (0, "a.txt")] {
                view.navigate_to(index, window, cx);
                assert!(view.pending.is_none());
                let rhs = view.editor.read(cx).rhs_editor().read(cx);
                let position = rhs.selections.newest_anchor().head();
                let key = PathKey::with_sort_prefix(
                    index as u64,
                    RepoPath::new(name).expect("path").as_ref().clone(),
                );
                let target = view
                    .multibuffer
                    .read(cx)
                    .location_for_path(&key, cx)
                    .expect("file loaded");
                assert_eq!(position.buffer_id(), target.buffer_id());
            }
        });
    }
}
