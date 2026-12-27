use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, DebouncedEventKind, Debouncer, new_debouncer,
};
use std::path::Path;
#[cfg(feature = "egui-backend")]
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

/// A watch on one file, for as long as this value is kept.
///
/// The watcher has to outlive the call that created it, and dropping it stops
/// the watch — so the caller holds it. That is what lets the web backend replace
/// the watch when a link opens another document instead of accumulating one OS
/// watch per document visited.
pub struct Watch {
    changes: Receiver<()>,
    /// Held for its `Drop` alone: releasing it is what stops the watch.
    _debouncer: Option<Debouncer<notify::RecommendedWatcher>>,
}

impl Watch {
    /// The channel each change is signalled on.
    pub fn changes(&self) -> &Receiver<()> {
        &self.changes
    }

    /// A watch that never signals.
    ///
    /// Used when a linked document could be read but the directory cannot be
    /// watched: the page is still shown, and a failed watch must not look like
    /// a change on every frame.
    #[cfg(any(feature = "egui-backend", feature = "tui-backend"))]
    pub fn idle() -> Self {
        let (_tx, changes) = mpsc::channel();
        Self {
            changes,
            _debouncer: None,
        }
    }

    /// A watch that never signals, for tests that need the field but no file.
    #[cfg(all(test, feature = "tui-backend"))]
    pub fn detached() -> (std::sync::mpsc::Sender<()>, Self) {
        let (tx, changes) = mpsc::channel();
        (
            tx,
            Self {
                changes,
                _debouncer: None,
            },
        )
    }
}

/// A watch on a directory, reporting the path of each file that changed.
///
/// The paths are the ones the operating system gave, canonical: the directory
/// is canonicalised when the watch starts, so a file that changed is reported
/// under the same name as the one that was listed.
#[cfg(feature = "egui-backend")]
pub struct DirWatch {
    changes: Receiver<PathBuf>,
    /// Held for its `Drop` alone: releasing it is what stops the watch.
    _debouncer: Option<Debouncer<notify::RecommendedWatcher>>,
}

#[cfg(feature = "egui-backend")]
impl DirWatch {
    /// The path of each change, in the order they happened.
    pub fn changes(&self) -> &Receiver<PathBuf> {
        &self.changes
    }
}

/// Start watching a directory for changes with 300ms debounce.
///
/// Only the Markdown files are reported: a directory of documents is what is
/// watched, and the other files in it are none of the reader's business.
///
/// The returned [`DirWatch`] reports the path of each change on its channel
/// and holds the watcher alive; drop it to stop watching.
#[cfg(feature = "egui-backend")]
pub fn watch_dir(path: &Path) -> Result<DirWatch, Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::channel();
    let dir = path.canonicalize()?;
    let watched = dir.clone();

    let mut debouncer = new_debouncer(
        Duration::from_millis(300),
        move |res: DebounceEventResult| {
            if let Ok(DebouncedEventBatch::Events(events)) = res {
                for event in &events {
                    if event.kind == DebouncedEventKind::Any
                        && event.path.starts_with(&watched)
                        && is_markdown_file(&event.path)
                    {
                        let _ = tx.send(event.path.clone());
                    }
                }
            }
        },
    )?;

    debouncer
        .watcher()
        .watch(&dir, notify::RecursiveMode::NonRecursive)?;

    Ok(DirWatch {
        changes: rx,
        _debouncer: Some(debouncer),
    })
}

/// Whether `path` is a Markdown file.
#[cfg(feature = "egui-backend")]
fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// Start watching a file for changes with 300ms debounce.
///
/// The returned [`Watch`] signals every change on its channel and holds the
/// watcher alive; drop it to stop watching.
#[cfg(any(feature = "egui-backend", feature = "tui-backend", test))]
pub fn watch_file(path: &Path) -> Result<Watch, Box<dyn std::error::Error>> {
    watch_file_and_wake(path, || {})
}

/// [`watch_file`], calling `wake` after each signal.
pub fn watch_file_and_wake(
    path: &Path,
    wake: impl Fn() + Send + 'static,
) -> Result<Watch, Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::channel();
    let path = path.canonicalize()?;
    let watch_path = path.clone();

    let mut debouncer = new_debouncer(
        Duration::from_millis(300),
        move |res: DebounceEventResult| {
            match res {
                Ok(DebouncedEventBatch::Events(events)) => {
                    for event in &events {
                        if event.kind == DebouncedEventKind::Any && event.path == path {
                            let _ = tx.send(());
                            wake();
                            return;
                        }
                    }
                }
                // The watcher lost events. Re-read the document: a reload that
                // finds nothing changed is cheaper than missing an edit.
                Ok(DebouncedEventBatch::Rescan) => {
                    let _ = tx.send(());
                    wake();
                }
                Ok(_) => {}
                Err(_) => {}
            }
        },
    )?;

    let parent = watch_path.parent().unwrap_or(&watch_path);
    debouncer
        .watcher()
        .watch(parent, notify::RecursiveMode::NonRecursive)?;

    Ok(Watch {
        changes: rx,
        _debouncer: Some(debouncer),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    /// How long to give the OS to notice. The debounce is 300 ms; the rest is
    /// slack for a loaded machine, and each wait returns as soon as the signal
    /// arrives rather than sitting this out.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// Swallow whatever is already queued, so the next assertion is about the
    /// change it makes and not an earlier one. Bounded: a directory that keeps
    /// producing events must not park the test here for ever.
    fn drain(rx: &Receiver<()>) {
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until && rx.recv_timeout(Duration::from_millis(400)).is_ok() {}
    }

    #[test]
    fn an_edit_to_the_watched_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "# one\n").unwrap();

        let watch = watch_file(&file).expect("the file exists, so watching it must work");
        let rx = watch.changes();
        drain(rx);

        std::fs::write(&file, "# two\n").unwrap();
        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Ok(()),
            "editing the watched file should have produced a signal"
        );
    }

    #[test]
    fn watching_survives_an_atomic_replacement() {
        // What editors actually do: write a temporary next to the file, then
        // rename it over the top. The inode changes, so watching the file
        // itself would miss it — which is why the parent directory is watched.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "# one\n").unwrap();

        let watch = watch_file(&file).unwrap();
        let rx = watch.changes();
        drain(rx);

        let tmp = dir.path().join("doc.md.new");
        let mut handle = std::fs::File::create(&tmp).unwrap();
        handle.write_all(b"# replaced\n").unwrap();
        handle.sync_all().unwrap();
        drop(handle);
        std::fs::rename(&tmp, &file).unwrap();

        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Ok(()),
            "replacing the file through a rename should have produced a signal"
        );

        // And the interesting part: reloading has to keep working afterwards,
        // on the file that now sits behind a different inode.
        drain(rx);
        std::fs::write(&file, "# edited after the rename\n").unwrap();
        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Ok(()),
            "the watch should have survived the replacement"
        );
    }

    #[test]
    fn a_neighbour_in_the_same_directory_is_ignored() {
        // The parent directory is watched, so every file in it produces events;
        // only the one being viewed should wake the backend.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.md");
        std::fs::write(&file, "# one\n").unwrap();

        let watch = watch_file(&file).unwrap();
        let rx = watch.changes();

        // The file was written before the watch started, and macOS reports
        // that write late -- sometimes after the drain, which is what made
        // this test fail now and then. Writing it again and waiting for
        // that event empties the queue of anything older: the watcher
        // delivers in order, so once this one is through, the only thing
        // that can wake the viewer is a neighbour.
        std::fs::write(&file, "# one\n").unwrap();
        rx.recv_timeout(PATIENCE)
            .expect("the write to the watched file must be reported");
        drain(rx);

        std::fs::write(dir.path().join("other.md"), "# unrelated\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "unrelated\n").unwrap();

        // Specifically a timeout: `is_err()` would also accept `Disconnected`,
        // which is what a dead watcher looks like — and a dead watcher ignores
        // everything, including the file we care about.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Timeout),
            "a change to a neighbouring file should not have woken the viewer"
        );

        // So prove it is still listening.
        std::fs::write(&file, "# two\n").unwrap();
        assert_eq!(
            rx.recv_timeout(PATIENCE),
            Ok(()),
            "the watcher must still be alive after ignoring the neighbours"
        );
    }

    #[test]
    fn a_watch_can_be_replaced_by_another() {
        // What the web backend does when a link opens another document: it
        // starts a watch on the new file and drops the old one. Holding the
        // watcher is what makes that a replacement rather than one more OS
        // watch left running for every document visited.
        let dir = tempfile::tempdir().unwrap();
        let first_file = dir.path().join("first.md");
        let second_file = dir.path().join("second.md");
        std::fs::write(&first_file, "# one\n").unwrap();
        std::fs::write(&second_file, "# one\n").unwrap();

        let first = watch_file(&first_file).unwrap();
        drain(first.changes());

        let second = watch_file(&second_file).unwrap();
        drop(first);
        drain(second.changes());

        std::fs::write(&second_file, "# two\n").unwrap();
        assert_eq!(
            second.changes().recv_timeout(PATIENCE),
            Ok(()),
            "dropping the previous watch must not have disturbed the new one"
        );
    }

    #[test]
    fn watching_a_missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            watch_file(&dir.path().join("no-such-file.md")).is_err(),
            "there is nothing to canonicalise, so this cannot succeed quietly"
        );
    }
}
