//! Notifications are hints. Full scans still reconcile the library on startup,
//! manual refresh and periodic refresh, including on filesystems without inotify.
use super::*;
use notify::{
    Config as WatchConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind},
};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Changes {
    full: bool,
    paths: HashSet<PathBuf>,
}

impl Changes {
    fn record(&mut self, result: notify::Result<Event>) -> bool {
        if self.full {
            return false;
        }
        if let Ok(event) = result
            && !event.need_rescan()
            && !event.paths.is_empty()
        {
            let rename = matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
            match event.kind {
                EventKind::Access(AccessKind::Close(AccessMode::Write)) => {}
                EventKind::Access(_) => return false,
                EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => self.full = true,
                _ => {}
            }
            if !self.full {
                let mut relevant = false;
                for path in event.paths {
                    // A rename may be a whole directory. Resolve that on the
                    // scanning thread, never on the inotify callback thread.
                    if !rename && !local::audio_path(&path) {
                        continue;
                    }
                    relevant = true;
                    self.paths.insert(path);
                    if self.paths.len() > 512 {
                        self.full = true;
                        break;
                    }
                }
                if !self.full {
                    return relevant;
                }
            }
        }
        self.full = true;
        self.paths.clear();
        true
    }

    pub(super) fn paths(self, id: &str, old: &Index) -> Option<HashSet<PathBuf>> {
        if self.full || self.paths.iter().any(|p| p.is_dir()) {
            return None;
        }
        // Moved-away directories no longer exist. Check for old descendants.
        if old
            .entries
            .values()
            .filter(|e| e.track.rating_key.starts_with(id))
            .any(|e| e.path.as_ref().is_some_and(|p| p.ancestors().skip(1).any(|a| self.paths.contains(a))))
        {
            return None;
        }
        Some(self.paths.into_iter().filter(|p| local::audio_path(p)).collect())
    }
}

#[derive(Default)]
struct Pending {
    changes: Mutex<HashMap<String, Changes>>,
    wake: Notify,
}

#[derive(Default, Clone)]
pub(super) struct Watches {
    pending: Arc<Pending>,
    watchers: Arc<Mutex<HashMap<String, RecommendedWatcher>>>,
}

impl Watches {
    // Rebuild before full scans. Even a root with the same inode may
    // have lost its watches when a volume was unmounted and reattached.
    pub(super) fn register(&self, sources: &[Provider]) {
        for source in sources {
            let Provider::Local { folder, .. } = source else { continue };
            let id = source.id();
            self.watchers.lock().unwrap().remove(&id);
            if !folder.canonicalize().is_ok_and(|p| p == *folder && p.is_dir()) {
                continue;
            }
            let pending = self.pending.clone();
            let key = id.clone();
            let handler = move |event: notify::Result<Event>| {
                // Do not enqueue the scanner's own read-only opens and closes.
                if let Ok(event) = &event
                    && !event.need_rescan()
                    && matches!(event.kind, EventKind::Access(_))
                    && !matches!(event.kind, EventKind::Access(AccessKind::Close(AccessMode::Write)))
                {
                    return;
                }
                let mut changes = pending.changes.lock().unwrap();
                let batch = changes.entry(key.clone()).or_default();
                if batch.record(event) {
                    pending.wake.notify_one();
                } else if !batch.full && batch.paths.is_empty() {
                    changes.remove(&key);
                }
            };
            let result =
                RecommendedWatcher::new(handler, WatchConfig::default().with_follow_symlinks(false)).and_then(|mut watcher| {
                    // A single EACCES stops a recursive inotify registration.
                    // Register readable directories independently so siblings
                    // stay live. Directory changes trigger a new walk.
                    for entry in walkdir::WalkDir::new(folder).follow_root_links(false).into_iter().flatten() {
                        if !entry.file_type().is_dir() {
                            continue;
                        }
                        if let Err(error) = watcher.watch(entry.path(), RecursiveMode::NonRecursive) {
                            if entry.depth() == 0 {
                                return Err(error);
                            }
                            if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) {
                                eprintln!(
                                    "[crate] watch limit reached for {}, using scheduled refresh for remaining folders",
                                    folder.display()
                                );
                                break;
                            }
                            eprintln!("[crate] cannot watch {} ({error})", entry.path().display());
                        }
                    }
                    Ok(watcher)
                });
            match result {
                Ok(watcher) => {
                    self.watchers.lock().unwrap().insert(id, watcher);
                }
                Err(e) => eprintln!("[crate] cannot watch {} ({e}), using scheduled refresh", folder.display()),
            }
        }
    }

    // Keep the batch in shared state until it is taken. Cancelling this
    // future for a manual refresh must not drop events received mid-scan.
    pub(super) async fn batch(&self) -> HashMap<String, Changes> {
        loop {
            if self.pending.changes.lock().unwrap().is_empty() {
                self.pending.wake.notified().await;
            }
            let limit = tokio::time::sleep(Duration::from_secs(2));
            tokio::pin!(limit);
            loop {
                tokio::select! {
                    _=&mut limit=>break,
                    _=tokio::time::sleep(Duration::from_millis(400))=>break,
                    _=self.pending.wake.notified()=>{}
                }
            }
            let changes = std::mem::take(&mut *self.pending.changes.lock().unwrap());
            if !changes.is_empty() {
                return changes;
            }
        }
    }
}

type ScanUpdate = (String, String, Result<(bool, usize)>);

impl Library {
    pub(super) fn scan_batch(
        &self,
        batch: HashMap<String, Changes>,
        retry: &HashSet<String>,
        watches: &Watches,
    ) -> Vec<ScanUpdate> {
        let mut updates = vec![];
        for (id, events) in batch {
            let Some(source) = self.sources.iter().find(|p| p.id() == id) else { continue };
            let Provider::Local { folder, registration } = source else { continue };
            if events.full || events.paths.iter().any(|p| p.is_dir()) {
                watches.register(std::slice::from_ref(source));
            }
            let events = (!retry.contains(&id)).then_some(events);
            let result = local::refresh(self, folder, &id, registration.as_deref(), events);
            updates.push((id, folder.display().to_string(), result));
        }
        updates
    }
}

#[cfg(test)]
impl Changes {
    pub(super) fn file(path: PathBuf) -> Self {
        let mut result = Self::default();
        result.record(Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(path)));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn overflow_forces_a_bounded_full_scan_and_access_events_are_ignored() {
        let mut batch = Changes::default();
        assert!(
            !batch.record(Ok(Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read))).add_path("listen.wav".into())))
        );
        assert!(!batch.record(Ok(Event::new(EventKind::Create(CreateKind::File)).add_path("catalog.sqlite3".into()))));
        for i in 0..600 {
            batch.record(Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(format!("{i}.flac").into())));
        }
        assert!(batch.full && batch.paths.is_empty());
        let mut overflow = Changes::default();
        assert!(overflow.record(Ok(Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan))));
        assert!(overflow.full);
    }
}
