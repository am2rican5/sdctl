//! Every ChatGPT account or workspace has its own database with its own task numbers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::platform::{self, App};

pub const FILE_NAME: &str = "primary.sqlite3";
const TASK_LIMIT: u32 = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub state: String,
    pub reason: Option<String>,
    pub title: String,
    pub request: String,
    pub created: f64,
    pub changed: Option<f64>,
}

impl Task {
    pub fn cut_short(&self) -> Option<&str> {
        self.reason.as_deref().filter(|reason| *reason != "success")
    }
}

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub session: i64,
    /// The process with a connected session. It can be gone: quitting leaves this behind.
    pub connected: Option<i32>,
    pub pending_submissions: i64,
    pub tasks: Vec<Task>,
    activity: f64,
}

impl Snapshot {
    pub fn unfinished(&self) -> Option<&Task> {
        let find = |wanted: fn(&str) -> bool| self.tasks.iter().find(|task| wanted(&task.state));
        find(|state| state == "active").or_else(|| find(|state| state != "done"))
    }

    pub fn has_title(&self, text: &str) -> bool {
        self.tasks.iter().any(|task| task.title == text)
    }
}

pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn in_use(app: &App) -> Result<Option<Self>> {
        Ok(platform::open_store(app)?.map(|path| Self { path }))
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        read(&self.path).with_context(|| format!("cannot read {}", self.path.display()))
    }
}

pub fn latest(root: &Path) -> Result<Option<Snapshot>> {
    let accounts = match std::fs::read_dir(root) {
        Ok(accounts) => accounts,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot list {}", root.display())),
    };
    let mut latest: Option<Snapshot> = None;
    for account in accounts {
        let path = account?.path().join(FILE_NAME);
        if !path.is_file() {
            continue;
        }
        let snapshot = Store { path }.snapshot()?;
        if latest
            .as_ref()
            .is_none_or(|latest| snapshot.activity > latest.activity)
        {
            latest = Some(snapshot);
        }
    }
    Ok(latest)
}

fn read(path: &Path) -> Result<Snapshot> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(1))?;
    let db = db.transaction()?;

    let (session, connected, activity) = db.query_row(
        "SELECT number, CASE WHEN id IS NOT NULL AND confirmed = 1 THEN writer_pid END, activity
         FROM history_session WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let pending_submissions = db.query_row(
        "SELECT count(*) FROM pending WHERE kind = 'submission'",
        [],
        |row| row.get(0),
    )?;

    // Skydive renames `tasks` while a session is active; this view follows the rename.
    let has_view: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'view' AND name = 'retained_tasks')",
        [],
        |row| row.get(0),
    )?;
    let table = if has_view { "retained_tasks" } else { "tasks" };
    let mut query = db.prepare(&format!(
        "SELECT record FROM {table} ORDER BY id DESC LIMIT ?1"
    ))?;
    let mut rows = query.query([TASK_LIMIT])?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next()? {
        tasks.push(
            serde_json::from_slice(row.get_ref(0)?.as_bytes()?)
                .context("unexpected task record")?,
        );
    }
    Ok(Snapshot {
        session,
        connected,
        pending_submissions,
        tasks,
        activity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = "
        CREATE TABLE history_session (
            singleton INTEGER PRIMARY KEY, number INTEGER, id TEXT, confirmed INTEGER, activity REAL, writer_pid INTEGER);
        CREATE TABLE pending (sequence INTEGER PRIMARY KEY, id TEXT, kind TEXT, payload BLOB, accepted INTEGER);
        CREATE TABLE tasks (id INTEGER PRIMARY KEY, record BLOB NOT NULL);";

    fn account(root: &Path, name: &str, activity: f64) -> Connection {
        let directory = root.join(name);
        std::fs::create_dir(&directory).unwrap();
        let db = Connection::open(directory.join(FILE_NAME)).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute(
            "INSERT INTO history_session VALUES (1, 7, 'live', 1, ?1, 42)",
            [activity],
        )
        .unwrap();
        db
    }

    fn add_task(db: &Connection, id: i64, state: &str) {
        let record = format!(
            r#"{{"id":{id},"state":"{state}","title":"","request":"task {id}","created":1.5,"hidden":true}}"#
        );
        db.execute("INSERT INTO tasks VALUES (?1, ?2)", (id, record.as_bytes()))
            .unwrap();
    }

    #[test]
    fn reads_tasks_while_an_active_session_has_renamed_the_table() {
        let root = tempfile::tempdir().unwrap();
        let db = account(root.path(), "a", 1.0);
        add_task(&db, 1, "done");
        add_task(&db, 2, "active");
        add_task(&db, 3, "done");
        db.execute_batch(
            "CREATE VIEW retained_tasks AS SELECT * FROM tasks;
             ALTER TABLE tasks RENAME TO reclaiming_tasks;
             INSERT INTO pending VALUES (1, 'x', 'submission', '', 0), (2, 'y', 'intent', '', 0);",
        )
        .unwrap();

        let snapshot = latest(root.path()).unwrap().unwrap();

        assert_eq!(snapshot.connected, Some(42));
        assert_eq!(snapshot.pending_submissions, 1);
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert_eq!(snapshot.unfinished().unwrap().id, 2);
    }

    #[test]
    fn picks_the_most_recently_active_account_and_accepts_stores_without_the_view() {
        let root = tempfile::tempdir().unwrap();
        add_task(&account(root.path(), "a", 5.0), 1, "done");
        add_task(&account(root.path(), "b", 9.0), 2, "done");
        add_task(&account(root.path(), "c", 7.0), 3, "done");

        let snapshot = latest(root.path()).unwrap().unwrap();

        assert_eq!(snapshot.tasks[0].id, 2);
        assert_eq!(snapshot.unfinished(), None);
    }

    #[test]
    fn missing_store_is_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(latest(&root.path().join("none")).unwrap(), None);
    }
}
