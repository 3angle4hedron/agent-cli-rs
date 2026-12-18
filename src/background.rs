//! Background subagent tasks (`Task` with `run_in_background: true`).
//!
//! A background task runs the normal subagent loop on its own thread and
//! records its final output plus any progress notes in a shared registry.
//! `TaskList` lists the registry and `TaskOutput` reads one task's output
//! (optionally waiting for it to finish). The registry is cheap to clone and
//! shared through [`crate::tools::ToolState`].

use crate::tools::ToolOutcome;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// State of a background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// Still running.
    Running,
    /// Finished without a tool error.
    Completed,
    /// Finished with an error (or the subagent failed).
    Failed,
}

impl TaskStatus {
    /// Lower-case name used in tool output.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
        }
    }
}

/// A point-in-time view of one background task.
#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    /// Task id (`task-1`, ...).
    pub id: String,
    /// Short label from the Task description.
    pub label: String,
    /// Current state.
    pub status: TaskStatus,
    /// Milliseconds since the task started.
    pub elapsed_ms: u64,
    /// Final output, empty while running.
    pub output: String,
    /// Progress notes collected while running.
    pub progress: String,
}

#[derive(Debug)]
struct Entry {
    id: String,
    label: String,
    status: TaskStatus,
    started: Instant,
    elapsed_ms: u64,
    output: String,
    progress: Arc<Mutex<String>>,
}

/// Shared registry of background tasks.
#[derive(Debug, Clone, Default)]
pub struct BackgroundTasks {
    entries: Arc<Mutex<Vec<Entry>>>,
    next: Arc<AtomicU64>,
}

impl BackgroundTasks {
    /// Fresh empty registry.
    pub fn new() -> BackgroundTasks {
        BackgroundTasks::default()
    }

    /// Start `run` on a background thread. `run` gets a buffer where it may
    /// append progress text. Returns the task id.
    pub fn start<F>(&self, label: impl Into<String>, run: F) -> String
    where
        F: FnOnce(Arc<Mutex<String>>) -> ToolOutcome + Send + 'static,
    {
        let id = format!("task-{}", self.next.fetch_add(1, Ordering::SeqCst) + 1);
        let progress = Arc::new(Mutex::new(String::new()));
        let entry = Entry {
            id: id.clone(),
            label: label.into(),
            status: TaskStatus::Running,
            started: Instant::now(),
            elapsed_ms: 0,
            output: String::new(),
            progress: Arc::clone(&progress),
        };
        if let Ok(mut list) = self.entries.lock() {
            list.push(entry);
        }
        let entries = Arc::clone(&self.entries);
        let thread_id = id.clone();
        std::thread::spawn(move || {
            let outcome = run(progress);
            if let Ok(mut list) = entries.lock() {
                if let Some(entry) = list.iter_mut().find(|e| e.id == thread_id) {
                    entry.status = if outcome.is_error {
                        TaskStatus::Failed
                    } else {
                        TaskStatus::Completed
                    };
                    entry.output = outcome.content;
                    entry.elapsed_ms = entry.started.elapsed().as_millis() as u64;
                }
            }
        });
        id
    }

    fn snapshot(entry: &Entry) -> TaskSnapshot {
        let elapsed_ms = if entry.status == TaskStatus::Running {
            entry.started.elapsed().as_millis() as u64
        } else {
            entry.elapsed_ms
        };
        let progress = entry.progress.lock().map(|p| p.clone()).unwrap_or_default();
        TaskSnapshot {
            id: entry.id.clone(),
            label: entry.label.clone(),
            status: entry.status,
            elapsed_ms,
            output: entry.output.clone(),
            progress,
        }
    }

    /// All tasks in start order.
    pub fn list(&self) -> Vec<TaskSnapshot> {
        match self.entries.lock() {
            Ok(list) => list.iter().map(BackgroundTasks::snapshot).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Current state of one task.
    pub fn get(&self, id: &str) -> Option<TaskSnapshot> {
        let list = self.entries.lock().ok()?;
        let entry = list.iter().find(|e| e.id == id)?;
        // Fill in the finish time lazily the first time a finished task is read.
        Some(BackgroundTasks::snapshot(entry))
    }

    /// Read one task, waiting up to `timeout_ms` for it to finish.
    pub fn wait(&self, id: &str, timeout_ms: u64) -> Option<TaskSnapshot> {
        let started = Instant::now();
        loop {
            let snapshot = self.get(id)?;
            if snapshot.status != TaskStatus::Running {
                return Some(snapshot);
            }
            if started.elapsed().as_millis() as u64 >= timeout_ms {
                return Some(snapshot);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Number of tasks (running or finished).
    pub fn len(&self) -> usize {
        self.entries.lock().map(|list| list.len()).unwrap_or(0)
    }

    /// True when no task has been started.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tasks_run_in_background_and_report_output() {
        let tasks = BackgroundTasks::new();
        let id = tasks.start("sleepy", |progress| {
            if let Ok(mut buffer) = progress.lock() {
                buffer.push_str("working\n");
            }
            std::thread::sleep(Duration::from_millis(80));
            ToolOutcome::ok("finished the job")
        });
        assert_eq!(id, "task-1");
        let running = tasks.get(&id).unwrap();
        assert_eq!(running.status, TaskStatus::Running);
        let mut saw_progress = false;
        for _ in 0..200 {
            if tasks.get(&id).map(|s| s.progress.contains("working")).unwrap_or(false) {
                saw_progress = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(saw_progress, "progress note should appear while running");

        let done = tasks.wait(&id, 2_000).unwrap();
        assert_eq!(done.status, TaskStatus::Completed);
        assert_eq!(done.output, "finished the job");
        assert_eq!(done.progress, "working\n");

        let second = tasks.start("fails", |_| ToolOutcome::err("nope"));
        let failed = tasks.wait(&second, 2_000).unwrap();
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.output, "nope");

        let listed = tasks.list();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "task-1");
        assert_eq!(listed[1].label, "fails");
        assert!(tasks.wait("task-404", 10).is_none());
    }
}
