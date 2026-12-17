use notify_debouncer_mini::notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{DebounceEventResult, Debouncer, new_debouncer};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Settles bursts of filesystem events (e.g. an editor's
/// write-temp-then-rename save pattern) into a single notification.
const DEBOUNCE: Duration = Duration::from_millis(200);

pub struct ProjectConfigChanged;

/// Watches `path` until the returned receiver is dropped. A `None` path
/// (no workspace folder to anchor it to) never reports anything.
pub fn spawn(path: Option<PathBuf>) -> UnboundedReceiver<ProjectConfigChanged> {
    let (changed_tx, changed_rx) = unbounded_channel();
    tokio::spawn(run(path, changed_tx));
    changed_rx
}

async fn run(path: Option<PathBuf>, changed: UnboundedSender<ProjectConfigChanged>) {
    let Some(path) = path else {
        // Keep the channel open so the receiver doesn't see the watcher
        // as gone; there's just nothing to watch.
        changed.closed().await;
        return;
    };

    let (fs_tx, mut fs_events) = unbounded_channel::<DebounceEventResult>();
    let mut debouncer = match new_debouncer(DEBOUNCE, move |result| {
        // Runs on a thread owned by `notify`, not the tokio runtime; just
        // forward the result and let this task do the async work below.
        let _ = fs_tx.send(result);
    }) {
        Ok(debouncer) => debouncer,
        Err(err) => {
            log::warn!(
                "Failed to start the project config file watcher; changes made to it outside \
                 of this server's own commands won't be picked up automatically: {err}"
            );
            // Keep the channel open so the receiver doesn't see the
            // watcher as gone; there's just nothing to report.
            changed.closed().await;
            return;
        }
    };

    let mut watched_dir: Option<PathBuf> = None;
    let dir = nearest_existing_ancestor(&path).await;
    rearm(&mut debouncer, &mut watched_dir, dir).await;

    loop {
        tokio::select! {
            _ = changed.closed() => break,
            event = fs_events.recv() => {
                match event {
                    Some(Ok(_events)) => {
                        let _ = changed.send(ProjectConfigChanged);

                        let dir = nearest_existing_ancestor(&path).await;
                        rearm(&mut debouncer, &mut watched_dir, dir).await;
                    }
                    Some(Err(err)) => {
                        log::warn!("Project config file watcher error: {err}");
                    }
                    // Only reachable if `debouncer` (which owns the
                    // sending half) were dropped, which this loop never
                    // does.
                    None => break,
                }
            }
        }
    }
}

async fn rearm(
    debouncer: &mut Debouncer<RecommendedWatcher>,
    watched_dir: &mut Option<PathBuf>,
    target_dir: PathBuf,
) {
    if watched_dir.as_ref() == Some(&target_dir) {
        return;
    }

    if let Some(previous) = watched_dir.take()
        && let Err(err) = debouncer.watcher().unwatch(&previous)
    {
        log::debug!(
            "Failed to unwatch {} for project config changes: {err}",
            previous.display()
        );
    }

    match debouncer
        .watcher()
        .watch(&target_dir, RecursiveMode::NonRecursive)
    {
        Ok(()) => {
            log::debug!(
                "Watching {} for project config changes",
                target_dir.display()
            );
            *watched_dir = Some(target_dir);
        }
        Err(err) => {
            log::warn!(
                "Failed to watch {} for project config changes: {err}",
                target_dir.display()
            );
        }
    }
}

/// `notify` can't watch a path that doesn't exist yet, so this walks up
/// to the nearest existing ancestor and watches that non-recursively
/// instead -- also `notify`'s recommended way to survive the file being
/// replaced (e.g. write-temp-then-rename) or removed. Once a closer
/// ancestor appears, the watcher observes *that* creation event, which
/// re-triggers this via `run`'s main loop and re-arms against the now
/// more specific directory.
async fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut candidate = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.to_path_buf());
    loop {
        if matches!(tokio::fs::metadata(&candidate).await, Ok(metadata) if metadata.is_dir()) {
            return candidate;
        }
        match candidate.parent() {
            Some(parent) if parent != candidate => candidate = parent.to_path_buf(),
            _ => return candidate,
        }
    }
}
