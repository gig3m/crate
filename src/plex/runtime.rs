//! Tokio workers. Track requests stay ordered, independent reads can overlap.
use super::{
    AlbumResult, ArtistInfo, Client, LibraryCache, SearchHit, Track,
    cache::{art_cache_path, write_atomic},
};
use std::sync::Arc;
use tokio::sync::{Semaphore, mpsc, oneshot};

pub struct ArtRequest {
    pub thumb: String,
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
    pub thumb: String,
    pub bytes: Option<Vec<u8>>,
}

/// UI endpoints and the corresponding worker endpoints are created together.
pub(crate) struct Channels {
    pub(crate) art_tx: mpsc::UnboundedSender<ArtRequest>,
    pub(crate) art_rx: mpsc::UnboundedReceiver<ArtResult>,
    pub(crate) albums_rx: mpsc::UnboundedReceiver<AlbumResult>,
    pub(crate) tracks_tx: mpsc::UnboundedSender<TracksRequest>,
    pub(crate) search_tx: mpsc::UnboundedSender<SearchRequest>,
    pub(crate) artist_tx: mpsc::UnboundedSender<ArtistRequest>,
    pub(crate) library_tx: mpsc::UnboundedSender<()>,
}

struct Workers {
    albums_tx: mpsc::UnboundedSender<AlbumResult>,
    art_rx: mpsc::UnboundedReceiver<ArtRequest>,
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
    while let Some(req) = art_rx.recv().await {
        let client = client.clone();
        let tx = art_tx.clone();
        let permit = limit.clone().acquire_owned().await.unwrap();
        tokio::spawn(async move {
            let path = art_cache_path(&req.thumb);
            let bytes = match tokio::fs::read(&path).await {
                Ok(b) if !b.is_empty() => Ok(b),
                _ => {
                    let r = client.art(&req.thumb).await;
                    if let Ok(b) = &r {
                        let _ = write_atomic(&path, b);
                    }
                    r
                }
            };
            if let Err(e) = &bytes {
                eprintln!("[crate] art {}: {e:#}", req.thumb);
            }
            let _ = tx.send(ArtResult { thumb: req.thumb, bytes: bytes.ok() });
            drop(permit);
        });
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
