//! Bounded, read-only RPC work. Disk reads never hold the live-run lock or
//! occupy stdin, so approvals and interrupts remain available during replay.

use std::path::PathBuf;
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

use serde_json::{Value, json};

use super::{Command, Journal};

pub(super) struct Query {
    command: Command,
    current: Option<String>,
    cwd: PathBuf,
    model: Option<String>,
}

pub(super) fn is_query(command: &Command) -> bool {
    matches!(
        command,
        Command::GetSession { .. }
            | Command::GetMessages { .. }
            | Command::GetEvents { .. }
            | Command::GetAttachment { .. }
            | Command::GetTree { .. }
            | Command::GetLastAssistantText { .. }
            | Command::ListSessions { .. }
            | Command::ListModels { .. }
    )
}

fn identity(command: &Command) -> (Option<&str>, &'static str) {
    match command {
        Command::GetSession { id, .. } => (id.as_deref(), "get_session"),
        Command::GetMessages { id, .. } => (id.as_deref(), "get_messages"),
        Command::GetEvents { id, .. } => (id.as_deref(), "get_events"),
        Command::GetAttachment { id, .. } => (id.as_deref(), "get_attachment"),
        Command::GetTree { id } => (id.as_deref(), "get_tree"),
        Command::GetLastAssistantText { id } => (id.as_deref(), "get_last_assistant_text"),
        Command::ListSessions { id, .. } => (id.as_deref(), "list_sessions"),
        Command::ListModels { id } => (id.as_deref(), "list_models"),
        _ => unreachable!("query dispatcher only accepts read-only queries"),
    }
}

pub(super) enum Work {
    Query(Query),
    Barrier(std::sync::mpsc::Sender<()>),
}

pub(super) fn spawn() -> SyncSender<Work> {
    let (tx, rx) = sync_channel::<Work>(16);
    std::thread::spawn(move || {
        while let Ok(work) = rx.recv() {
            let query = match work {
                Work::Query(query) => query,
                Work::Barrier(done) => {
                    let _ = done.send(());
                    continue;
                }
            };
            let (id, name) = identity(&query.command);
            match execute(&query) {
                Ok(data) => super::respond(id, name, data),
                Err(error) => super::respond_err(id, name, &error),
            }
        }
    });
    tx
}

pub(super) fn flush(tx: &SyncSender<Work>) -> Result<(), String> {
    let (done, completed) = std::sync::mpsc::channel();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut barrier = Work::Barrier(done);
    loop {
        match tx.try_send(barrier) {
            Ok(()) => break,
            Err(TrySendError::Disconnected(_)) => {
                return Err("read-only query worker exited".to_string());
            }
            Err(TrySendError::Full(work)) => {
                if std::time::Instant::now() >= deadline {
                    return Err("RPC query drain deadline exceeded".to_string());
                }
                barrier = work;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    completed
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .map_err(|error| format!("RPC query drain failed: {error}"))
}

pub(super) fn submit(tx: &SyncSender<Work>, command: Command, state: &Value) {
    let query = Query {
        command,
        current: state["thread"].as_str().map(str::to_string),
        cwd: PathBuf::from(state["cwd"].as_str().expect("session snapshot has a cwd")),
        model: state["model"].as_str().map(str::to_string),
    };
    if let Err(error) = tx.try_send(Work::Query(query)) {
        let (query, code, message) = match error {
            TrySendError::Full(Work::Query(query)) => (
                query,
                "busy",
                "read-only query queue is full; retry after an earlier query completes",
            ),
            TrySendError::Disconnected(Work::Query(query)) => (
                query,
                "operation_failed",
                "read-only query worker is unavailable",
            ),
            _ => unreachable!("only a query was submitted"),
        };
        let (id, name) = identity(&query.command);
        super::respond_err_code(id, name, code, message);
    }
}

fn execute(query: &Query) -> Result<Value, String> {
    if let Command::ListModels { .. } = query.command {
        return super::list_models(&query.model);
    }
    if let Command::ListSessions {
        limit,
        ascending,
        ref cwd,
        ref search,
        ..
    } = query.command
    {
        return super::list_sessions(limit, ascending, cwd.as_deref(), search.as_deref());
    }
    let store = crate::core::threads::Store::open()?;
    let current = query.current.as_deref();
    let cwd = &query.cwd;
    match &query.command {
        Command::GetSession { thread, .. } => {
            super::get_session_data(&store, cwd, current, thread.as_deref())
        }
        Command::GetMessages {
            thread,
            limit,
            before,
            ..
        } => super::get_messages_data(
            &store,
            cwd,
            current,
            thread.as_deref(),
            *limit,
            before.as_deref(),
        ),
        Command::GetEvents {
            thread,
            after,
            limit,
            ..
        } => {
            let target = super::target_thread(&store, cwd, current, thread.as_deref())?;
            match target {
                Some(thread) => super::get_events_data(&Journal::open()?, &thread, *after, *limit),
                None => Ok(json!({"thread": null, "events": [], "next": after, "has_more": false})),
            }
        }
        Command::GetAttachment {
            thread,
            message,
            index,
            ..
        } => super::get_attachment_data(&store, cwd, current, thread.as_deref(), message, *index),
        Command::GetTree { .. } => super::tree_json(current.ok_or("no session yet")?),
        Command::GetLastAssistantText { .. } => {
            let text = match current {
                Some(thread) => store
                    .read_thread_snapshot(thread)?
                    .iter()
                    .rev()
                    .find(|turn| !turn.response.is_empty())
                    .map(|turn| turn.response.clone()),
                None => None,
            };
            Ok(json!({"text": text}))
        }
        _ => unreachable!("query dispatcher only accepts read-only queries"),
    }
}
