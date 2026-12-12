//! Load a scoped catalog while startup verifies the server. Only the verified
//! client fetches fresh data. One worker owns the sequence of cache writes.
use super::{Album, cache::write_atomic, cache_dir};
use std::{path::PathBuf, sync::Arc, time::Instant};
use tokio::{sync::mpsc, task::JoinHandle};

type Albums = Arc<Vec<Album>>;
pub(crate) type AlbumResult = (&'static str, anyhow::Result<Albums>);

pub(crate) struct LibraryCache {
    path: PathBuf,
    initial: JoinHandle<Option<Albums>>,
}

impl LibraryCache {
    pub(crate) fn preload(rt: &tokio::runtime::Handle) -> Self {
        let path = cache_dir().join(format!("albums-{}.json", crate::account::plex_scope()));
        Self::read(rt, path)
    }

    pub(super) async fn cached(self) -> Option<Albums> {
        self.initial.await.ok().flatten()
    }

    fn read(rt: &tokio::runtime::Handle, path: PathBuf) -> Self {
        let file = path.clone();
        let initial = rt.spawn_blocking(move || {
            let t = Instant::now();
            let bytes = std::fs::read(file).ok()?;
            let albums = serde_json::from_slice::<Vec<Album>>(&bytes).ok()?;
            eprintln!("[crate] cached library: {} albums in {:?}", albums.len(), t.elapsed());
            Some(Arc::new(albums))
        });
        Self { path, initial }
    }

    pub(super) async fn sync<F, Fut>(
        self,
        tx: mpsc::UnboundedSender<AlbumResult>,
        mut reload: mpsc::UnboundedReceiver<()>,
        mut fetch: F,
    ) where
        F: FnMut() -> Fut,
        Fut: Future<Output = anyhow::Result<Vec<Album>>>,
    {
        let cached = async {
            let albums = self.initial.await.ok().flatten();
            if let Some(snapshot) = &albums {
                let _ = tx.send(("cache", Ok(snapshot.clone())));
            }
            albums
        };
        // Always publish cache before fresh data, even on a fast server.
        let (mut current, mut response) = tokio::join!(cached, fetch());
        let mut persisted = current.is_some();
        loop {
            match response {
                Ok(albums) => {
                    // The UI can compare pointers instead of walking the library
                    // and dropping a duplicate set of strings on the render thread.
                    let unchanged = current.as_deref() == Some(&albums);
                    let snapshot = match current.take() {
                        Some(previous) if unchanged => previous,
                        _ => Arc::new(albums),
                    };
                    // Finish the atomic write before announcing fresh data.
                    // A read-only cache must not block using the server result.
                    if !unchanged || !persisted || !tokio::fs::try_exists(&self.path).await.unwrap_or(false) {
                        let path = self.path.clone();
                        let data = snapshot.clone();
                        persisted = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                            write_atomic(&path, &serde_json::to_vec(&*data)?)?;
                            Ok(())
                        })
                        .await
                        .is_ok_and(|r| r.is_ok());
                    }
                    if tx.send(("plex", Ok(snapshot.clone()))).is_err() {
                        return;
                    }
                    current = Some(snapshot);
                }
                Err(e) => {
                    if tx.send(("plex", Err(e))).is_err() {
                        return;
                    }
                }
            }
            if reload.recv().await.is_none() {
                return;
            }
            while reload.try_recv().is_ok() {}
            response = fetch().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::{runtime::Handle, sync::oneshot, time::timeout};

    fn albums(title: &str) -> Vec<Album> {
        vec![Album {
            added_at: 0,
            rating_key: "1".into(),
            title: title.into(),
            artist_key: "2".into(),
            artist: "Artist".into(),
            year: "2020".into(),
            thumb: String::new(),
        }]
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<AlbumResult>) -> AlbumResult {
        timeout(Duration::from_secs(3), rx.recv()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn cache_arrives_during_stalled_request_and_survives_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        let bytes = serde_json::to_vec(&albums("cached")).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        let (release, wait) = oneshot::channel::<()>();
        let mut wait = Some(wait);
        let worker = tokio::spawn(async move {
            cache
                .sync(tx, requests, || {
                    let delay = wait.take();
                    async move {
                        if let Some(delay) = delay {
                            delay.await?;
                            anyhow::bail!("offline");
                        }
                        Ok(albums("changed"))
                    }
                })
                .await
        });
        let (from, snapshot) = next(&mut rx).await;
        assert_eq!(from, "cache");
        assert_eq!(*snapshot.unwrap(), albums("cached"));
        release.send(()).unwrap();
        assert!(next(&mut rx).await.1.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        reload.send(()).unwrap();
        reload.send(()).unwrap();
        drop(reload);
        let (from, refreshed) = next(&mut rx).await;
        assert_eq!(from, "plex");
        assert_eq!(*refreshed.unwrap(), albums("changed"));
        timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(std::fs::read(path).unwrap(), serde_json::to_vec(&albums("changed")).unwrap());
    }

    #[tokio::test]
    async fn refreshed_cache_is_readable_as_soon_as_the_ui_gets_the_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        std::fs::write(&path, b"[]").unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        let worker = tokio::spawn(cache.sync(tx, requests, || async { Ok(albums("new")) }));
        assert_eq!(next(&mut rx).await.0, "cache");
        let (from, result) = next(&mut rx).await;
        let bytes = std::fs::read(&path).unwrap();
        drop(reload);
        timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
        assert_eq!(from, "plex");
        assert_eq!(serde_json::from_slice::<Vec<Album>>(&bytes).unwrap(), *result.unwrap());
    }

    #[tokio::test]
    async fn fast_identical_reply_reuses_snapshot_without_rewriting_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        // Whitespace makes a redundant compact JSON rewrite observable.
        let bytes = serde_json::to_vec_pretty(&albums("same")).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        drop(reload);
        timeout(Duration::from_secs(3), cache.sync(tx, requests, || async { Ok(albums("same")) })).await.unwrap();
        let (first, a) = next(&mut rx).await;
        let (second, b) = next(&mut rx).await;
        assert_eq!((first, second), ("cache", "plex"));
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn unchanged_reload_restores_evicted_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        let bytes = serde_json::to_vec(&albums("same")).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        // Remove only the fixture after the first refresh has finished.
        let mut request = 0;
        let worker = cache.sync(tx, requests, || {
            request += 1;
            if request == 2 {
                std::fs::remove_file(&path).unwrap();
            }
            async { Ok(albums("same")) }
        });
        reload.send(()).unwrap();
        drop(reload);
        timeout(Duration::from_secs(3), worker).await.unwrap();
        let (_, initial) = next(&mut rx).await;
        let (_, first) = next(&mut rx).await;
        let (_, second) = next(&mut rx).await;
        let snapshot = initial.unwrap();
        assert!(Arc::ptr_eq(&snapshot, &first.unwrap()));
        assert!(Arc::ptr_eq(&snapshot, &second.unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[tokio::test]
    async fn failed_cache_write_still_publishes_and_retries_unchanged_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        // A directory cannot be replaced by a file, even when tests run as root.
        std::fs::create_dir(&path).unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        let worker = tokio::spawn(cache.sync(tx, requests, || async { Ok(albums("fresh")) }));
        let (_, initial) = next(&mut rx).await;
        assert_eq!(*initial.unwrap(), albums("fresh"));
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"[]").unwrap();
        reload.send(()).unwrap();
        drop(reload);
        let (_, second) = next(&mut rx).await;
        assert_eq!(*second.unwrap(), albums("fresh"));
        timeout(Duration::from_secs(3), worker).await.unwrap().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), serde_json::to_vec(&albums("fresh")).unwrap());
    }

    #[tokio::test]
    async fn corrupt_cache_is_replaced_after_a_successful_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("albums.json");
        std::fs::write(&path, b"[").unwrap();
        let cache = LibraryCache::read(&Handle::current(), path.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reload, requests) = mpsc::unbounded_channel();
        drop(reload);
        timeout(Duration::from_secs(3), cache.sync(tx, requests, || async { Ok(albums("fresh")) })).await.unwrap();
        let (from, snapshot) = next(&mut rx).await;
        assert_eq!(from, "plex");
        assert_eq!(*snapshot.unwrap(), albums("fresh"));
        assert_eq!(std::fs::read(path).unwrap(), serde_json::to_vec(&albums("fresh")).unwrap());
    }
}
