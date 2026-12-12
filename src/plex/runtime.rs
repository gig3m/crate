//! Tokio workers. Track requests stay ordered, independent reads can overlap.
use super::{
    Album, ArtistInfo, Client, SearchHit, Track,
    cache::{art_cache_path, write_atomic},
    cache_dir,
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

type AlbumResult = (&'static str, anyhow::Result<Vec<Album>>);

struct Workers {
    albums_tx: mpsc::UnboundedSender<AlbumResult>,
    art_rx: mpsc::UnboundedReceiver<ArtRequest>,
    art_tx: mpsc::UnboundedSender<ArtResult>,
    tracks_rx: mpsc::UnboundedReceiver<TracksRequest>,
    search_rx: mpsc::UnboundedReceiver<SearchRequest>,
    artist_rx: mpsc::UnboundedReceiver<ArtistRequest>,
    reload_rx: mpsc::UnboundedReceiver<()>,
}

pub(crate) fn start(rt: tokio::runtime::Runtime, client: Client, section: String) -> Channels {
    let (art_tx, requests) = mpsc::unbounded_channel();
    let (results, art_rx) = mpsc::unbounded_channel();
    let (albums_tx, albums_rx) = mpsc::unbounded_channel();
    let (tracks_tx, tracks_rx) = mpsc::unbounded_channel();
    let (search_tx, search_rx) = mpsc::unbounded_channel();
    let (artist_tx, artist_rx) = mpsc::unbounded_channel();
    let (library_tx, reload_rx) = mpsc::unbounded_channel();
    let workers = Workers { albums_tx, art_rx: requests, art_tx: results, tracks_rx, search_rx, artist_rx, reload_rx };
    std::thread::Builder::new().name("tokio".into()).spawn(move || rt.block_on(run(client, section, workers))).unwrap();
    Channels { art_tx, art_rx, albums_rx, tracks_tx, search_tx, artist_tx, library_tx }
}

async fn run(client: Client, section: String, workers: Workers) {
    let Workers { albums_tx, mut art_rx, art_tx, mut tracks_rx, mut search_rx, mut artist_rx, mut reload_rx } = workers;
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
                    let _ = req.reply.send(client.search(&req.query, &section).await);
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
    // Cache first: paint from disk, then refresh from the server.
    let lib_cache = cache_dir().join(format!("albums-{}.json", crate::account::scope()));
    let t = std::time::Instant::now();
    if let Ok(bytes) = std::fs::read(&lib_cache)
        && let Ok(cached) = serde_json::from_slice::<Vec<Album>>(&bytes)
    {
        eprintln!("[crate] cached library: {} albums in {:?}", cached.len(), t.elapsed());
        let _ = albums_tx.send(("cache", Ok(cached)));
    }
    let t = std::time::Instant::now();
    let mut albums = client.albums(&section).await;
    // Test hook: leave this album out of the first fetch, as if it was
    // added to the server after launch.
    if let (Ok(a), Ok(k)) = (&mut albums, std::env::var("CRATE_DROP_ALBUM")) {
        a.retain(|a| a.rating_key != k);
    }
    if let Ok(a) = &albums {
        eprintln!("[crate] fetched {} albums in {:?}", a.len(), t.elapsed());
        if let Ok(json) = serde_json::to_vec(a) {
            let _ = write_atomic(&lib_cache, &json);
        }
    }
    let _ = albums_tx.send(("plex", albums));
    {
        // Albums added on the server since launch: the app asks for the
        // library again (Home or search showed an album it lacks).
        let (client, section, albums_tx) = (client.clone(), section.clone(), albums_tx.clone());
        tokio::spawn(async move {
            while reload_rx.recv().await.is_some() {
                // Requests that piled up meanwhile are answered by this fetch.
                while reload_rx.try_recv().is_ok() {}
                let albums = client.albums(&section).await;
                if let Ok(a) = &albums
                    && let Ok(json) = serde_json::to_vec(a)
                {
                    let _ = write_atomic(&lib_cache, &json);
                }
                if albums_tx.send(("plex", albums)).is_err() {
                    break;
                }
            }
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
