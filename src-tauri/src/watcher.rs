use notify_debouncer_mini::{new_debouncer_opt, Config, DebouncedEventKind, Debouncer};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// Which files are watched, and how many of them share each parent directory.
///
/// Pure bookkeeping, kept apart from `notify` so the reference-count rules are
/// unit-testable: a directory starts being watched when its first file is
/// added and stops when its last file is removed (#97).
#[derive(Default)]
pub struct WatchSet {
    files: HashSet<PathBuf>,
    dirs: HashMap<PathBuf, usize>,
}

impl WatchSet {
    /// Add a file. Returns the parent directory if it must now start being
    /// watched (this is its first file). Adding a file twice is a no-op.
    pub fn add(&mut self, file: PathBuf) -> Option<PathBuf> {
        let dir = file.parent()?.to_path_buf();
        if !self.files.insert(file) {
            return None;
        }
        let count = self.dirs.entry(dir.clone()).or_insert(0);
        *count += 1;
        (*count == 1).then_some(dir)
    }

    /// Remove a file. Returns the parent directory if it can now stop being
    /// watched (this was its last file). Removing an unknown file is a no-op.
    pub fn remove(&mut self, file: &Path) -> Option<PathBuf> {
        if !self.files.remove(file) {
            return None;
        }
        let dir = file.parent()?.to_path_buf();
        match self.dirs.get_mut(&dir) {
            Some(count) if *count > 1 => {
                *count -= 1;
                None
            }
            Some(_) => {
                self.dirs.remove(&dir);
                Some(dir)
            }
            None => None,
        }
    }

    /// The stored path for `file`, if it is watched. The stored value is what
    /// the frontend handed us, so emitting it back round-trips exactly.
    pub fn watched(&self, file: &Path) -> Option<&PathBuf> {
        self.files.get(file)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn clear(&mut self) {
        self.files.clear();
        self.dirs.clear();
    }
}

/// `native` watches each parent directory once no matter how many open tabs
/// live in it. Watching the directory rather than the file survives atomic
/// saves (write temp + rename), which is how most editors save.
///
/// `poll` takes the files `needs_polling` says the OS will not report on. It
/// watches each file itself, by content: polling a path survives atomic saves
/// anyway, and only the open files are read on each tick.
#[derive(Default)]
struct Debouncers {
    native: Option<Debouncer<notify::RecommendedWatcher>>,
    poll: Option<Debouncer<notify::PollWatcher>>,
}

/// The debouncers are created on first use and dropped when the last watched
/// file goes.
pub struct WatcherState {
    debouncers: Mutex<Debouncers>,
    set: Arc<Mutex<WatchSet>>,
}

impl Default for WatcherState {
    fn default() -> Self {
        Self {
            debouncers: Mutex::new(Debouncers::default()),
            set: Arc::new(Mutex::new(WatchSet::default())),
        }
    }
}

/// Windows serves WSL files over a share (`\\wsl.localhost\<distro>`, formerly
/// `\\wsl$`) that accepts a change-notification request and then never
/// delivers one, so live reload was silently dead for every file opened from
/// WSL. Those are polled instead.
#[cfg(windows)]
fn needs_polling(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::UNC(server, _) | Prefix::VerbatimUNC(server, _) => {
                server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$")
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(not(windows))]
fn needs_polling(_path: &Path) -> bool {
    false
}

/// Content is compared because the poll watcher's modified-time check is in
/// whole seconds: a second write inside the same second would be missed.
fn poll_config() -> notify::Config {
    notify::Config::default()
        .with_poll_interval(Duration::from_secs(1))
        .with_compare_contents(true)
}

fn make_debouncer<T: notify::Watcher>(
    app: &AppHandle,
    set: Arc<Mutex<WatchSet>>,
    notify_config: notify::Config,
) -> Result<Debouncer<T>, String> {
    let app_handle = app.clone();
    new_debouncer_opt(
        Config::default()
            .with_timeout(Duration::from_millis(500))
            .with_notify_config(notify_config),
        move |res: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| match res {
            Ok(events) => {
                for event in events {
                    if event.kind != DebouncedEventKind::Any {
                        continue;
                    }
                    // Only files an open tab asked for; everything else in the
                    // directory is noise.
                    let hit = set
                        .lock()
                        .ok()
                        .and_then(|s| s.watched(&event.path).cloned());
                    if let Some(path) = hit {
                        let _ = app_handle.emit(
                            "file-changed",
                            serde_json::json!({ "path": path.to_string_lossy() }),
                        );
                    }
                }
            }
            Err(e) => eprintln!("Watch error: {:?}", e),
        },
    )
    .map_err(|e| format!("Failed to create watcher: {}", e))
}

/// Start delivering `file-changed` events for `path`. Safe to call for a file
/// that is already watched.
#[tauri::command]
pub fn watch_file(app: AppHandle, path: String) -> Result<(), String> {
    let state = app.state::<WatcherState>();
    let mut debouncers = state.debouncers.lock().map_err(|e| e.to_string())?;
    let file = PathBuf::from(&path);
    let (already_watched, new_dir) = {
        let mut set = state.set.lock().map_err(|e| e.to_string())?;
        (set.watched(&file).is_some(), set.add(file.clone()))
    };
    let result = if needs_polling(&file) {
        if already_watched {
            Ok(())
        } else {
            if debouncers.poll.is_none() {
                debouncers.poll = Some(make_debouncer(&app, Arc::clone(&state.set), poll_config())?);
            }
            debouncers
                .poll
                .as_mut()
                .expect("debouncer was just created")
                .watcher()
                .watch(&file, notify::RecursiveMode::NonRecursive)
                .map_err(|e| format!("Failed to watch file: {}", e))
        }
    } else if let Some(dir) = new_dir {
        if debouncers.native.is_none() {
            debouncers.native = Some(make_debouncer(
                &app,
                Arc::clone(&state.set),
                notify::Config::default(),
            )?);
        }
        debouncers
            .native
            .as_mut()
            .expect("debouncer was just created")
            .watcher()
            .watch(&dir, notify::RecursiveMode::NonRecursive)
            .map_err(|e| format!("Failed to watch directory: {}", e))
    } else {
        Ok(())
    };
    if result.is_err() {
        // Roll the bookkeeping back so a retry starts clean.
        if let Ok(mut set) = state.set.lock() {
            set.remove(&file);
        }
    }
    result
}

/// Stop delivering events for `path`; the directory watch goes when its last
/// file does, and the debouncers (a thread plus OS handles each) go with the
/// last file.
#[tauri::command]
pub fn unwatch_file(app: AppHandle, path: String) -> Result<(), String> {
    let state = app.state::<WatcherState>();
    let mut debouncers = state.debouncers.lock().map_err(|e| e.to_string())?;
    let file = Path::new(&path);
    let (gone_dir, empty) = {
        let mut set = state.set.lock().map_err(|e| e.to_string())?;
        let gone = set.remove(file);
        (gone, set.is_empty())
    };
    if needs_polling(file) {
        if let Some(d) = debouncers.poll.as_mut() {
            let _ = d.watcher().unwatch(file);
        }
    } else if let (Some(dir), Some(d)) = (gone_dir, debouncers.native.as_mut()) {
        let _ = d.watcher().unwatch(&dir);
    }
    if empty {
        *debouncers = Debouncers::default();
    }
    Ok(())
}

/// Drop every watch. Used at shutdown of the frontend listener.
#[tauri::command]
pub fn stop_watching(app: AppHandle) -> Result<(), String> {
    let state = app.state::<WatcherState>();
    let mut debouncers = state.debouncers.lock().map_err(|e| e.to_string())?;
    state.set.lock().map_err(|e| e.to_string())?.clear();
    *debouncers = Debouncers::default();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::WatchSet;
    use std::path::{Path, PathBuf};

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn first_file_in_a_directory_starts_the_watch_and_the_last_stops_it() {
        let mut set = WatchSet::default();
        assert_eq!(set.add(p("/docs/a.md")), Some(p("/docs")));
        assert_eq!(set.add(p("/docs/b.md")), None, "second file in the same dir reuses the watch");
        assert_eq!(set.remove(Path::new("/docs/a.md")), None, "one file still needs the dir");
        assert_eq!(set.remove(Path::new("/docs/b.md")), Some(p("/docs")));
        assert!(set.is_empty());
    }

    #[test]
    fn directories_are_counted_independently() {
        let mut set = WatchSet::default();
        assert_eq!(set.add(p("/docs/a.md")), Some(p("/docs")));
        assert_eq!(set.add(p("/notes/n.md")), Some(p("/notes")));
        assert_eq!(set.remove(Path::new("/docs/a.md")), Some(p("/docs")));
        assert!(!set.is_empty());
        assert!(set.watched(Path::new("/notes/n.md")).is_some());
    }

    #[test]
    fn adding_twice_and_removing_the_unknown_are_no_ops() {
        let mut set = WatchSet::default();
        assert_eq!(set.add(p("/docs/a.md")), Some(p("/docs")));
        assert_eq!(set.add(p("/docs/a.md")), None);
        // Still exactly one reference: removing it releases the directory.
        assert_eq!(set.remove(Path::new("/docs/a.md")), Some(p("/docs")));
        assert_eq!(set.remove(Path::new("/docs/never.md")), None);
        assert_eq!(set.remove(Path::new("/docs/a.md")), None);
    }

    #[cfg(windows)]
    #[test]
    fn only_wsl_shares_are_polled() {
        use super::needs_polling;
        for wsl in [
            r"\\wsl.localhost\Ubuntu-24.04\home\u\notes\a.md",
            r"\\WSL.LOCALHOST\Ubuntu\home\u\a.md",
            r"\\wsl$\Ubuntu\home\u\a.md",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\u\a.md",
        ] {
            assert!(needs_polling(Path::new(wsl)), "{wsl} should be polled");
        }
        for native in [
            r"C:\Users\u\notes\a.md",
            r"\\?\C:\Users\u\notes\a.md",
            r"\\fileserver\share\notes\a.md",
            r"\\wsl.localhost.example\share\a.md",
        ] {
            assert!(!needs_polling(Path::new(native)), "{native} should use OS notifications");
        }
    }

    #[test]
    fn only_watched_files_match_and_the_stored_path_is_returned() {
        let mut set = WatchSet::default();
        set.add(p("/docs/a.md"));
        assert_eq!(set.watched(Path::new("/docs/a.md")), Some(&p("/docs/a.md")));
        assert_eq!(set.watched(Path::new("/docs/other.md")), None, "a sibling's change is noise");
        set.clear();
        assert!(set.is_empty());
        assert_eq!(set.watched(Path::new("/docs/a.md")), None);
    }
}
