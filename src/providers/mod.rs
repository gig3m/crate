//! Source IDs are opaque to the UI. Plex keeps its original numeric IDs.
//! Paths and credentials never travel in persisted queue entries.
mod jellyfin;
pub(crate) mod lists;
mod local;
mod routing;
use crate::plex::{Album, Client, Playlist, Track};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

fn hash(v: &str) -> String {
    format!("{:x}", Sha256::digest(v.as_bytes()))[..32].into()
}
pub fn external(key: &str) -> bool {
    key.starts_with("src-")
}
pub fn local_key(key: &str) -> bool {
    key.starts_with("src-l")
}
pub fn jelly(key: &str) -> bool {
    key.starts_with("src-j")
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Provider {
    Local { folder: PathBuf },
    Jellyfin(jellyfin::Server),
}
impl Provider {
    pub fn id(&self) -> String {
        match self {
            Self::Local { folder } => format!("src-l{}", hash(&folder.to_string_lossy())),
            Self::Jellyfin(s) => format!("src-j{}", hash(&format!("{}:{}", s.server, s.user))),
        }
    }
    pub fn name(&self) -> String {
        match self {
            Self::Local { folder } => folder.display().to_string(),
            Self::Jellyfin(s) => format!("Jellyfin · {}", s.base),
        }
    }
}
#[derive(Default, Serialize, Deserialize)]
pub struct Config {
    pub sources: Vec<Provider>,
}

impl Config {
    fn path() -> PathBuf {
        crate::account::path().with_file_name("sources.toml")
    }
    pub fn load() -> Result<Self> {
        match std::fs::read_to_string(Self::path()) {
            Ok(text) => toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid sources.toml")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self) -> Result<()> {
        use std::io::Write;
        let path = Self::path();
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let mut f = tempfile::NamedTempFile::new_in(dir)?;
        f.write_all(toml::to_string(self)?.as_bytes())?;
        f.as_file().sync_all()?;
        f.persist(path)?;
        Ok(())
    }
    pub fn add(source: Provider) -> Result<()> {
        let _guard = crate::account::lock()?;
        let mut cfg = Self::load()?;
        if let Provider::Local { folder } = &source {
            for p in &cfg.sources {
                if let Provider::Local { folder: old } = p {
                    ensure!(
                        folder == old || (!folder.starts_with(old) && !old.starts_with(folder)),
                        "That folder overlaps another music source"
                    );
                }
            }
        }
        cfg.sources.retain(|p| p.id() != source.id());
        cfg.sources.push(source);
        cfg.save()
    }
    pub fn remove(id: &str) -> Result<()> {
        let _guard = crate::account::lock()?;
        let mut cfg = Self::load()?;
        let index = cfg.sources.iter().position(|s| s.id() == id).context("Music source changed")?;
        cfg.sources.remove(index);
        cfg.save()
    }
    pub fn folder(path: &str) -> Result<Provider> {
        ensure!(Path::new(path).is_absolute(), "Enter an absolute folder path");
        let folder = std::fs::canonicalize(path)?;
        ensure!(folder.is_dir() && folder.to_str().is_some(), "Choose a music folder");
        std::fs::read_dir(&folder)?;
        Ok(Provider::Local { folder })
    }
    pub async fn login(url: String, name: String, password: String) -> Result<Provider> {
        Ok(Provider::Jellyfin(jellyfin::Server::login(url, name, password).await?))
    }
    pub fn namespace(&self) -> String {
        let mut ids = self.sources.iter().filter(|p| matches!(p, Provider::Jellyfin(_))).map(Provider::id).collect::<Vec<_>>();
        if ids.is_empty() {
            return String::new();
        }
        ids.sort();
        hash(&ids.join(","))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    track: Track,
    artist_key: String,
    year: String,
    path: Option<PathBuf>,
    stamp: u128,
    #[serde(default)]
    added_at: i64,
    root: Option<(u64, u64)>,
    mount: Option<PathBuf>,
    album_favorite: Option<bool>,
    codec: String,
}
#[derive(Default)]
pub struct Index {
    pub albums: Vec<Album>,
    entries: HashMap<String, Entry>,
    by_album: HashMap<String, Vec<String>>,
    by_artist: HashMap<String, Vec<String>>,
    search: Vec<(String, String)>,
    pub duplicates: HashSet<String>,
    lossless: HashMap<String, Vec<String>>,
}
impl Index {
    fn fingerprint(t: &Track) -> String {
        format!("{}\0{}\0{}", t.artist.trim(), t.album_title.trim(), t.title.trim()).to_lowercase()
    }
    fn preferred(&self, t: &Track) -> Option<&Entry> {
        if t.duration_ms == 0 || local_key(&t.rating_key) {
            return None;
        }
        let ids = self.lossless.get(&Self::fingerprint(t))?;
        let mut choices = ids.iter().map(|id| &self.entries[id]).filter(|e| {
            let other = &e.track;
            other.duration_ms > 0
                && other.duration_ms.abs_diff(t.duration_ms) <= 1000
                && (other.disc == 0 || t.disc == 0 || other.disc == t.disc)
                && (other.track_no == 0 || t.track_no == 0 || other.track_no == t.track_no)
        });
        let first = choices.next()?;
        choices.next().is_none().then_some(first)
    }
    fn build(mut entries: Vec<Entry>) -> Self {
        let mut data = Self::default();
        entries.sort_by(|a, b| {
            let k = |t: &Track| (t.disc, t.track_no);
            a.track.album_key.cmp(&b.track.album_key).then(k(&a.track).cmp(&k(&b.track))).then(a.track.title.cmp(&b.track.title))
        });
        let mut seen = HashSet::new();
        for e in entries {
            let t = &e.track;
            if !seen.insert(t.rating_key.clone()) {
                continue;
            }
            let tracks = data.by_album.entry(t.album_key.clone()).or_default();
            if tracks.is_empty() {
                data.albums.push(Album {
                    rating_key: t.album_key.clone(),
                    added_at: e.added_at,
                    artist_key: e.artist_key.clone(),
                    artist: t.album_artist.clone(),
                    title: t.album_title.clone(),
                    year: e.year.clone(),
                    thumb: t.thumb.clone(),
                });
            }
            if let Some(a) = data.albums.last_mut() {
                a.added_at = a.added_at.max(e.added_at);
            }
            tracks.push(t.rating_key.clone());
            data.by_artist.entry(e.artist_key.clone()).or_default().push(t.rating_key.clone());
            if e.path.is_some() && matches!(e.codec.as_str(), "flac" | "wav" | "alac") {
                data.lossless.entry(Self::fingerprint(t)).or_default().push(t.rating_key.clone());
            }
            data.search.push((crate::search::local::fold(&t.title), t.rating_key.clone()));
            data.entries.insert(t.rating_key.clone(), e);
        }
        // Only collapse a complete one-to-one recording match. Keep the
        // alternate album accessible through its source, playlist or pin.
        for a in &data.albums {
            if !jelly(&a.rating_key) {
                continue;
            }
            let ids = &data.by_album[&a.rating_key];
            let matches = ids.iter().filter_map(|id| data.preferred(&data.entries[id].track)).collect::<Vec<_>>();
            if let Some(first) = matches.first()
                && matches.len() == ids.len()
                && matches.iter().all(|e| e.path.as_ref().is_some_and(|p| p.is_file()))
                && first.year == a.year
                && data.by_album[&first.track.album_key].iter().eq(matches.iter().map(|e| &e.track.rating_key))
            {
                data.duplicates.insert(a.rating_key.clone());
            }
        }
        data.albums.sort_by(|a, b| b.added_at.cmp(&a.added_at).then(a.artist.cmp(&b.artist)).then(a.title.cmp(&b.title)));
        data
    }
    pub fn tracks(&self, key: &str) -> Result<Vec<Track>> {
        let ids = self.by_album.get(key).or_else(|| self.by_artist.get(key)).context("Source or album unavailable")?;
        Ok(ids.iter().map(|id| self.entries[id].track.clone()).collect())
    }
}
pub struct Library {
    pub sources: Vec<Provider>,
    db: Mutex<Connection>,
    data: RwLock<Arc<Index>>,
    pub plex: bool,
    pub status: RwLock<Vec<String>>,
    plex_home_cache: Mutex<Option<crate::plex::Home>>,
    // Sync runs one listing at a time per server. Track writes that happen
    // after it starts so an older page cannot undo them.
    rated_since_scan: Mutex<HashSet<String>>,
    list_cache: Mutex<HashMap<String, Vec<Playlist>>>,
    sessions: Mutex<HashSet<String>>,
}
impl Library {
    pub fn artist_thumb(&self, key: &str) -> Option<String> {
        let index = self.index();
        let first = index.by_artist.get(key)?.first()?;
        Some(index.entries[first].track.thumb.clone())
    }
    pub fn preferred(&self, track: &Track) -> Option<PathBuf> {
        self.index().preferred(track)?.path.clone().filter(|p| p.is_file())
    }
    pub fn open(cfg: Config, plex: bool) -> Result<Arc<Self>> {
        let dir = crate::account::path().parent().unwrap().join("libraries").join(crate::account::scope());
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("catalog.sqlite3");
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
        Self::new(cfg, plex, Connection::open(path)?)
    }
    fn new(cfg: Config, plex: bool, db: Connection) -> Result<Arc<Self>> {
        db.execute_batch("PRAGMA foreign_keys=ON;
        CREATE TABLE IF NOT EXISTS media(source TEXT NOT NULL,id TEXT PRIMARY KEY,entry BLOB NOT NULL);
        CREATE INDEX IF NOT EXISTS source_idx ON media(source);
        CREATE TABLE IF NOT EXISTS albums(source TEXT PRIMARY KEY,listing BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS rating(id TEXT PRIMARY KEY,value REAL);
        CREATE TABLE IF NOT EXISTS history(id TEXT,played INTEGER);
        CREATE TABLE IF NOT EXISTS lists(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS members(id INTEGER PRIMARY KEY AUTOINCREMENT,list INTEGER REFERENCES lists ON DELETE CASCADE,pos INTEGER,track TEXT);")?;
        let lib = Arc::new(Self {
            sources: cfg.sources,
            db: Mutex::new(db),
            data: Default::default(),
            plex,
            status: Default::default(),
            plex_home_cache: Default::default(),
            rated_since_scan: Default::default(),
            list_cache: Default::default(),
            sessions: Default::default(),
        });
        lib.reload()?;
        Ok(lib)
    }
    pub fn index(&self) -> Arc<Index> {
        self.data.read().unwrap().clone()
    }
    fn reload(&self) -> Result<()> {
        let mut entries = Vec::<Entry>::new();
        let db = self.db.lock().unwrap();
        for source in &self.sources {
            let mut stmt = db.prepare("SELECT entry FROM media WHERE source=?")?;
            let rows = stmt.query_map([source.id()], |r| r.get::<_, Vec<u8>>(0))?;
            for row in rows {
                entries.push(serde_json::from_slice(&row?)?)
            }
        }
        drop(db);
        *self.data.write().unwrap() = Arc::new(Index::build(entries));
        Ok(())
    }
    fn replace(&self, source: &str, entries: Vec<Entry>) -> Result<()> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM media WHERE source=?", [source])?;
        {
            let mut insert = tx.prepare("INSERT INTO media VALUES(?,?,?)")?;
            // Jellyfin stores only a favorite flag. Preserve the exact local
            // star count until the flag changes on another client.
            let mut rating=tx.prepare("INSERT INTO rating(id,value) VALUES(?,?) ON CONFLICT(id) DO UPDATE SET value=excluded.value WHERE (rating.value IS NULL) != (excluded.value IS NULL)")?;
            let edited = self.rated_since_scan.lock().unwrap();
            let mut albums = HashSet::new();
            for e in entries {
                if jelly(source) {
                    if !edited.contains(&e.track.rating_key) {
                        rating.execute(params![e.track.rating_key, e.track.rating])?;
                    }
                    if let Some(favorite) = e.album_favorite
                        && !edited.contains(&e.track.album_key)
                        && albums.insert(e.track.album_key.clone())
                    {
                        rating.execute(params![e.track.album_key, favorite.then_some(10)])?;
                    }
                }
                ensure!(e.track.rating_key.starts_with(source), "Wrong provider");
                insert.execute(params![source, e.track.rating_key, serde_json::to_vec(&e)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn seed_plex(&self, albums: &[Album]) -> Result<()> {
        self.db.lock().unwrap().execute("INSERT OR IGNORE INTO albums VALUES('plex',?)", [serde_json::to_vec(albums)?])?;
        Ok(())
    }
    pub fn snapshot(&self) -> Result<Vec<Album>> {
        use rusqlite::OptionalExtension;
        let mut all = self.index().albums.clone();
        if self.plex {
            let data = self
                .db
                .lock()
                .unwrap()
                .query_row("SELECT listing FROM albums WHERE source='plex'", [], |r| r.get::<_, Vec<u8>>(0))
                .optional()?;
            if let Some(data) = data {
                all.extend(serde_json::from_slice::<Vec<Album>>(&data)?);
            }
        }
        all.sort_by_key(|a| std::cmp::Reverse(a.added_at));
        Ok(all)
    }
    pub async fn sync(
        self: &Arc<Self>,
        client: Client,
        section: String,
        tx: tokio::sync::mpsc::UnboundedSender<crate::plex::AlbumResult>,
        mut reload: tokio::sync::mpsc::UnboundedReceiver<()>,
    ) {
        if let Ok(old) = self.snapshot()
            && !old.is_empty()
        {
            let _ = tx.send(("cache", Ok(Arc::new(old))));
        }
        let mut only: Option<HashSet<String>> = None;
        let mut errors = HashMap::new();
        loop {
            let limited = only.take();
            if limited.is_none() {
                errors.clear();
            }
            let mut owners = HashMap::new();
            let mut jobs = tokio::task::JoinSet::new();
            if self.plex && limited.is_none() {
                let (lib, client, section) = (self.clone(), client.clone(), section.clone());
                let task = jobs.spawn(async move {
                    let albums = client.albums(&section).await.context("Plex")?;
                    lib.db
                        .lock()
                        .unwrap()
                        .execute("INSERT OR REPLACE INTO albums VALUES ('plex',?)", [serde_json::to_vec(&albums)?])?;
                    Ok::<_, anyhow::Error>(())
                });
                owners.insert(task.id(), "plex".to_string());
            }
            for provider in self.sources.clone() {
                let owner = provider.id();
                let verified = limited.is_some();
                if limited.as_ref().is_some_and(|ids| !ids.contains(&owner)) {
                    continue;
                }
                let lib = self.clone();
                let task = jobs.spawn(async move {
                    let id = provider.id();
                    lib.rated_since_scan.lock().unwrap().retain(|k| !k.starts_with(&id));
                    let (entries, skipped) = match &provider {
                        Provider::Local { folder } => {
                            let (folder, id, old) = (folder.clone(), id.clone(), lib.index());
                            tokio::task::spawn_blocking(move || local::scan(&folder, &id, &old)).await?
                        }
                        Provider::Jellyfin(s) if verified => s.listing(&id).await.map(|v| (v, 0)),
                        Provider::Jellyfin(s) => s.scan(&id).await.map(|v| (v, 0)),
                    }
                    .with_context(|| provider.name())?;
                    tokio::task::spawn_blocking(move || lib.replace(&id, entries)).await??;
                    ensure!(skipped == 0, "{} · skipped {skipped} unavailable paths", provider.name());
                    Ok(())
                });
                owners.insert(task.id(), owner);
            }
            while let Some(done) = jobs.join_next_with_id().await {
                let (task, result) = match done {
                    Ok(r) => r,
                    Err(e) => (e.id(), Err(e.into())),
                };
                let owner = owners.remove(&task).unwrap();
                errors.remove(&owner);
                if let Err(e) = result {
                    errors.insert(owner, format!("{e:#}"));
                }
                *self.status.write().unwrap() = errors.values().cloned().collect();
                let lib = self.clone();
                let res = tokio::task::spawn_blocking(move || {
                    lib.reload()?;
                    lib.snapshot()
                })
                .await
                .unwrap_or_else(|e| Err(e.into()));
                let from = if jobs.is_empty() { "plex" } else { "source" };
                if tx.send((from, res.map(Arc::new))).is_err() {
                    return;
                }
            }
            // A failed identity probe can recover without a restart. Never
            // automatically repeat a rejected authenticated request.
            loop {
                if !self.sources.iter().any(|p| matches!(p,Provider::Jellyfin(s) if s.offline())) {
                    if reload.recv().await.is_none() {
                        return;
                    }
                    break;
                }
                tokio::select! {
                    request=reload.recv()=>{if request.is_none(){return;} break;},
                    _=tokio::time::sleep(std::time::Duration::from_secs(60))=>{
                        let mut ready=HashSet::new();
                        for p in &self.sources {
                            if let Provider::Jellyfin(s)=p && s.offline() && s.verify().await.is_ok(){ready.insert(p.id());}
                        }
                        if !ready.is_empty(){only=Some(ready);break;}
                    }
                }
            }
        }
    }
    fn server(&self, key: &str) -> Result<&jellyfin::Server> {
        self.sources
            .iter()
            .find_map(|p| match p {
                Provider::Jellyfin(s) if key.starts_with(&format!("{}-", p.id())) => Some(s),
                _ => None,
            })
            .context("Jellyfin source unavailable")
    }
}

#[cfg(test)]
mod tests;
