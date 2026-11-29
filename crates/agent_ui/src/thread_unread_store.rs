use collections::HashSet;
use db::sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection};
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;

use crate::{TerminalId, ThreadId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnreadThread {
    Agent(ThreadId),
    Terminal(TerminalId),
    ManuallyMarkedTerminal(TerminalId),
}

struct GlobalThreadUnreadStore(Entity<ThreadUnreadStore>);
impl Global for GlobalThreadUnreadStore {}

pub struct ThreadUnreadStore {
    unread: HashSet<UnreadThread>,
    pending_writes: async_channel::Sender<(UnreadThread, bool)>,
    writer: Shared<Task<()>>,
}

impl ThreadUnreadStore {
    pub(crate) fn init_global(cx: &mut App) {
        if !cx.has_global::<GlobalThreadUnreadStore>() {
            let db = ThreadUnreadDb::global(cx);
            let store = cx.new(|cx| Self::new(db, cx));
            cx.set_global(GlobalThreadUnreadStore(store));
        }
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalThreadUnreadStore>().0.clone()
    }

    fn new(db: ThreadUnreadDb, cx: &mut Context<Self>) -> Self {
        let unread = db.list().log_err().unwrap_or_default();
        let (pending_writes, writes) = async_channel::unbounded();
        let writer = cx
            .background_spawn(async move {
                while let Ok((thread, unread)) = writes.recv().await {
                    db.set(thread, unread).await.log_err();
                }
            })
            .shared();
        cx.on_app_quit(|store, _| {
            store.pending_writes.close();
            store.writer.clone()
        })
        .detach();
        Self {
            unread,
            pending_writes,
            writer,
        }
    }

    pub fn contains(&self, thread: UnreadThread) -> bool {
        self.unread.contains(&thread)
    }

    pub fn agent_threads(&self) -> impl Iterator<Item = ThreadId> + '_ {
        self.unread.iter().filter_map(|entry| match entry {
            UnreadThread::Agent(thread_id) => Some(*thread_id),
            _ => None,
        })
    }

    pub fn set(&mut self, thread: UnreadThread, unread: bool, cx: &mut Context<Self>) -> bool {
        let changed = if unread {
            self.unread.insert(thread)
        } else {
            self.unread.remove(&thread)
        };
        if changed {
            self.pending_writes.try_send((thread, unread)).log_err();
            cx.notify();
        }
        changed
    }
}

struct ThreadUnreadDb(ThreadSafeConnection);

impl Domain for ThreadUnreadDb {
    const NAME: &str = stringify!(ThreadUnreadDb);
    const MIGRATIONS: &[&str] = &["CREATE TABLE unread_threads (thread TEXT PRIMARY KEY) STRICT"];
}

db::static_connection!(ThreadUnreadDb, []);

impl ThreadUnreadDb {
    fn list(&self) -> anyhow::Result<HashSet<UnreadThread>> {
        Ok(
            self.select::<String>("SELECT thread FROM unread_threads")?()?
                .iter()
                .filter_map(|entry| serde_json::from_str(entry).log_err())
                .collect(),
        )
    }

    async fn set(&self, thread: UnreadThread, unread: bool) -> anyhow::Result<()> {
        let key = serde_json::to_string(&thread)?;
        self.write(move |connection| {
            let sql = if unread {
                "INSERT OR IGNORE INTO unread_threads (thread) VALUES (?)"
            } else {
                "DELETE FROM unread_threads WHERE thread = ?"
            };
            connection.exec_bound::<&str>(sql)?(&key)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use db::sqlez::thread_safe_connection::locking_queue;

    #[gpui::test]
    async fn test_unread_threads_survive_reopening_database(cx: &mut gpui::TestAppContext) {
        let directory = tempfile::tempdir().expect("create test database directory");
        let path = directory.path().join("db.sqlite");
        let path = path.to_str().expect("test database path is UTF-8");
        let open_database = || {
            ThreadSafeConnection::builder::<ThreadUnreadDb>(path, true)
                .with_write_queue_constructor(locking_queue())
                .build()
        };

        let db = open_database().await.expect("open unread database");
        let store = cx.new(|cx| ThreadUnreadStore::new(ThreadUnreadDb(db), cx));
        let agent = UnreadThread::Agent(ThreadId::new());
        let terminal_id = TerminalId::new();
        let automatic = UnreadThread::Terminal(terminal_id);
        let manual = UnreadThread::ManuallyMarkedTerminal(terminal_id);

        let pending = store.update(cx, |store, cx| {
            store.set(agent, true, cx);
            store.set(manual, true, cx);
            store.set(automatic, true, cx);
            store.set(automatic, false, cx);
            store.pending_writes.close();
            store.writer.clone()
        });
        pending.await;
        drop(store);

        let db = open_database().await.expect("reopen unread database");
        let store = cx.new(|cx| ThreadUnreadStore::new(ThreadUnreadDb(db), cx));
        store.read_with(cx, |store, _| {
            assert!(store.contains(agent));
            assert!(store.contains(manual));
            assert!(!store.contains(automatic));
        });
    }
}
