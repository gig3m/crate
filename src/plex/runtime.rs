//! Tokio workers. Track requests stay ordered, independent reads can overlap.
use super::{
    AlbumResult, ArtistInfo, Client, LibraryCache, SearchHit, Track,
    cache::{art_cache_path, write_atomic},
};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::{Semaphore, mpsc, oneshot};

pub enum ArtJob {
    Load(ArtRequest),
    Prioritize(Vec<String>),
}

pub struct ArtRequest {
    pub thumb: String,
    // Dropping the UI receiver cancels obsolete work, including in-flight HTTP.
    pub demand: oneshot::Sender<()>,
    pub attempt: u8,
}

impl ArtRequest {
    pub fn wanted(&self) -> bool {
        !self.demand.is_closed()
    }
}

pub struct TracksRequest {
    pub album_key: String,
    pub reply: oneshot::Sender<anyhow::Result<Vec<Track>>>,
}

pub struct SearchRequest {
    pub query: String,
    pub reply: oneshot::Sender<anyhow::Result<Vec<SearchHit>>>,
}

// Stop polling the HTTP request when the palette moves on or closes.
async fn answer_search(mut reply: oneshot::Sender<anyhow::Result<Vec<SearchHit>>>, search: impl Future<Output = anyhow::Result<Vec<SearchHit>>>) {
    tokio::select! {
        biased;
        _ = reply.closed() => {}
        result = search => { let _ = reply.send(result); }
    }
}

pub struct ArtistRequest {
    pub key: String,
    pub reply: oneshot::Sender<anyhow::Result<ArtistInfo>>,
}

pub struct ArtResult {
    pub request: ArtRequest,
    pub bytes: Option<Vec<u8>>,
}

/// UI endpoints and the corresponding worker endpoints are created together.
pub(crate) struct Channels {
    pub(crate) art_tx: mpsc::UnboundedSender<ArtJob>,
    pub(crate) art_rx: mpsc::UnboundedReceiver<ArtResult>,
    pub(crate) albums_rx: mpsc::UnboundedReceiver<AlbumResult>,
    pub(crate) tracks_tx: mpsc::UnboundedSender<TracksRequest>,
    pub(crate) search_tx: mpsc::UnboundedSender<SearchRequest>,
    pub(crate) artist_tx: mpsc::UnboundedSender<ArtistRequest>,
    pub(crate) library_tx: mpsc::UnboundedSender<()>,
}

struct Workers {
    albums_tx: mpsc::UnboundedSender<AlbumResult>,
    art_rx: mpsc::UnboundedReceiver<ArtJob>,
    art_tx: mpsc::UnboundedSender<ArtResult>,
    tracks_rx: mpsc::UnboundedReceiver<TracksRequest>,
    search_rx: mpsc::UnboundedReceiver<SearchRequest>,
    artist_rx: mpsc::UnboundedReceiver<ArtistRequest>,
    reload_rx: mpsc::UnboundedReceiver<()>,
}

pub(crate) fn start(rt: tokio::runtime::Runtime, client: Client, section: String, library: LibraryCache) -> Channels {
    let (art_tx, requests) = mpsc::unbounded_channel();
    let (results, art_rx) = mpsc::unbounded_channel();
    let (albums_tx, albums_rx) = mpsc::unbounded_channel();
    let (tracks_tx, tracks_rx) = mpsc::unbounded_channel();
    let (search_tx, search_rx) = mpsc::unbounded_channel();
    let (artist_tx, artist_rx) = mpsc::unbounded_channel();
    let (library_tx, reload_rx) = mpsc::unbounded_channel();
    let workers = Workers { albums_tx, art_rx: requests, art_tx: results, tracks_rx, search_rx, artist_rx, reload_rx };
    std::thread::Builder::new().name("tokio".into()).spawn(move || rt.block_on(run(client, section, workers, library))).unwrap();
    Channels { art_tx, art_rx, albums_rx, tracks_tx, search_tx, artist_tx, library_tx }
}

async fn run(client: Client, section: String, workers: Workers, library: LibraryCache) {
    let Workers { albums_tx, mut art_rx, art_tx, mut tracks_rx, mut search_rx, mut artist_rx, reload_rx } = workers;
    {
        let client = client.clone();
        let section = section.clone();
        tokio::spawn(async move {
            // Each request on its own task: a slow one doesn't hold up the rest.
            while let Some(req) = artist_rx.recv().await {
                let (client, section) = (client.clone(), section.clone());
                tokio::spawn(async move {
                    let _ = req.reply.send(client.artist(&req.key, &section).await);
                });
            }
        });
    }
    {
        let client = client.clone();
        let section = section.clone();
        tokio::spawn(async move {
            while let Some(req) = search_rx.recv().await {
                let (client, section) = (client.clone(), section.clone());
                tokio::spawn(async move {
                    answer_search(req.reply, client.search(&req.query, &section)).await;
                });
            }
        });
    }
    {
        let client = client.clone();
        tokio::spawn(async move {
            // Track lists stay in order: Add to queue / Play next on two
            // albums must land in the order they were asked for.
            while let Some(req) = tracks_rx.recv().await {
                let _ = req.reply.send(client.tracks(&req.album_key).await);
            }
        });
    }
    // A library request can take minutes. Even cached cover requests must
    // be served while that request is in flight.
    {
        let client = client.clone();
        tokio::spawn(async move {
            if let Some(lib) = client.sources.clone() {
                if lib.plex && let Some(snapshot) = library.cached().await
                    && let Err(e) = lib.seed_plex(&snapshot) {
                    eprintln!("[crate] Plex catalog import failed ({e})");
                }
                lib.sync(client, section, albums_tx, reload_rx).await;
                return;
            }
            let mut first = true;
            library.sync(albums_tx, reload_rx, || {
                let initial = std::mem::take(&mut first);
                let (client, section) = (&client, &section);
                async move {
                    let t = std::time::Instant::now();
                    let mut albums = client.albums(section).await?;
                    // Test hook: simulate a new album arriving after startup.
                    if initial && let Ok(key) = std::env::var("CRATE_DROP_ALBUM") {
                        albums.retain(|a| a.rating_key != key);
                    }
                    eprintln!("[crate] fetched {} albums in {:?}", albums.len(), t.elapsed());
                    Ok(albums)
                }
            }).await;
        });
    }

    let limit = Arc::new(Semaphore::new(8));
    let mut waiting = VecDeque::new();
    loop {
        // Pick the next job only once a slot is free, so a skip can
        // reprioritize even a cover already queued by the library.
        let permit = limit.clone().acquire_owned().await.unwrap();
        let Some(mut req) = next_art(&mut art_rx, &mut waiting).await else { break };
        let client = client.clone();
        let tx = art_tx.clone();
        tokio::spawn(async move {
            let path = art_cache_path(&req.thumb);
            let Some(bytes) = load_art(&mut req.demand, &req.thumb, &path, client.art(&req.thumb)).await else { return };
            if let Err(e) = &bytes {
                eprintln!("[crate] art {}: {e:#}", req.thumb);
            }
            let _ = tx.send(ArtResult { request: req, bytes: bytes.ok() });
            drop(permit);
        });
    }
}

async fn next_art(rx: &mut mpsc::UnboundedReceiver<ArtJob>, waiting: &mut VecDeque<ArtRequest>) -> Option<ArtRequest> {
    loop {
        let first = if waiting.is_empty() { Some(rx.recv().await?) } else { None };
        let mut priority = None;
        for job in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            match job {
                ArtJob::Load(req) => waiting.push_back(req),
                ArtJob::Prioritize(thumbs) => priority = Some(thumbs),
            }
        }
        if let Some(thumbs) = priority {
            waiting.retain(ArtRequest::wanted);
            for thumb in thumbs.into_iter().rev() {
                if let Some(idx) = waiting.iter().position(|r| r.thumb == thumb)
                    && let Some(request) = waiting.remove(idx)
                {
                    waiting.push_front(request);
                }
            }
        }
        while let Some(req) = waiting.pop_front() {
            if req.wanted() {
                return Some(req);
            }
        }
    }
}

// Reads and downloads run in parallel. Serialize the short publication step:
// a canceled request and its replacement may share the same temporary path.
async fn load_art(
    demand: &mut oneshot::Sender<()>,
    thumb: &str,
    path: &std::path::Path,
    fetch: impl Future<Output = anyhow::Result<Vec<u8>>>,
) -> Option<anyhow::Result<Vec<u8>>> {
    static WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    // Both fs::read and local cover extraction run blocking jobs. Dropping
    // their futures would release our slot while the disk work continues.
    let cached = tokio::fs::read(path).await;
    if demand.is_closed() {
        return None;
    }
    if let Ok(bytes) = cached && !bytes.is_empty() {
        return Some(Ok(bytes));
    }

    let result = tokio::select! {
        biased;
        _ = demand.closed(), if !crate::providers::local_key(thumb) => return None,
        result = fetch => result,
    };
    if let Ok(bytes) = &result {
        let _guard = WRITE.lock().await;
        if demand.is_closed() {
            return None;
        }
        let _ = write_atomic(path, bytes);
    }
    Some(result)
}

#[cfg(test)]
mod art_tests {
    use super::*;

    #[tokio::test]
    async fn playback_promotes_already_queued_covers_ahead_of_browsing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut waiting = VecDeque::new();
        let mut owners = Vec::new();
        for i in 0..100 {
            let (demand, owner) = oneshot::channel();
            owners.push(owner);
            tx.send(ArtJob::Load(ArtRequest { thumb: i.to_string(), demand, attempt: 1 })).unwrap();
        }
        assert_eq!(next_art(&mut rx, &mut waiting).await.unwrap().thumb, "0");
        tx.send(ArtJob::Prioritize(vec!["30".into()])).unwrap();
        tx.send(ArtJob::Prioritize(vec!["99".into(), "80".into()])).unwrap();
        for expected in ["99", "80", "1"] {
            assert_eq!(next_art(&mut rx, &mut waiting).await.unwrap().thumb, expected);
        }
        drop(owners);
        drop(tx);
        assert!(next_art(&mut rx, &mut waiting).await.is_none());
    }

    #[tokio::test]
    async fn local_extraction_holds_its_slot_until_the_blocking_job_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.jpg");
        let (mut demand, owner) = oneshot::channel();
        let (started, ready) = oneshot::channel();
        let (finish, wait) = oneshot::channel();
        let fetch = async {
            tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.blocking_recv().unwrap();
                Ok(b"local".to_vec())
            }).await.unwrap()
        };
        let load = load_art(&mut demand, "src-local", &path, fetch);
        tokio::pin!(load);
        tokio::select! {
            _ = ready => {}
            _ = &mut load => panic!("extraction returned before starting"),
        }
        drop(owner);
        // Poll cancellation before allowing the disk read to complete.
        tokio::select! {
            biased;
            _ = &mut load => panic!("released the slot while extraction was running"),
            _ = std::future::ready(()) => {}
        }
        finish.send(()).unwrap();
        assert!(load.await.is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn skip_racing_a_completed_response_never_publishes_the_stale_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.jpg");
        let (mut demand, owner) = oneshot::channel();
        let result = load_art(&mut demand, "/remote", &path, async {
            drop(owner);
            Ok(b"stale".to_vec())
        }).await;
        assert!(result.is_none());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn skipped_download_releases_its_slot_and_cannot_overwrite_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jpg");
        let (mut old, owner) = oneshot::channel();
        let (started, ready) = oneshot::channel();
        let (finish, wait) = oneshot::channel();
        let old_path = path.clone();
        let job = tokio::spawn(async move {
            load_art(&mut old, "/remote", &old_path, async {
                started.send(()).unwrap();
                wait.await.unwrap();
                Ok(b"stale".to_vec())
            }).await
        });
        ready.await.unwrap();
        drop(owner);
        let (mut current, _owner) = oneshot::channel();
        let bytes = load_art(&mut current, "/remote", &path, async { Ok(b"current".to_vec()) }).await.unwrap().unwrap();
        assert_eq!(bytes, b"current");
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), job).await.unwrap().unwrap().is_none());
        assert!(finish.send(()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"current");
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[tokio::test]
    async fn abandoned_search_drops_pending_work() {
        let (reply, rx) = oneshot::channel();
        let (started, ready) = oneshot::channel();
        let (guard, dropped) = oneshot::channel::<()>();
        let job = tokio::spawn(answer_search(reply, async move {
            let _guard = guard;
            started.send(()).unwrap();
            std::future::pending().await
        }));
        ready.await.unwrap();
        drop(rx);
        tokio::time::timeout(std::time::Duration::from_secs(1), job).await.unwrap().unwrap();
        assert!(dropped.await.is_err());
    }

    #[tokio::test]
    async fn closed_palette_never_starts_queued_search() {
        let (reply, rx) = oneshot::channel();
        drop(rx);
        answer_search(reply, async { panic!("obsolete query ran") }).await;
        let (reply, rx) = oneshot::channel();
        answer_search(reply, async { Ok(Vec::new()) }).await;
        assert!(rx.await.unwrap().unwrap().is_empty());
    }
}
