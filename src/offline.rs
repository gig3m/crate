//! Offline albums: "Keep offline" downloads an album's original files to
//! ~/.local/share/crate/offline (not the disposable track cache); playback
//! uses them when present. index.json lists what's kept.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use sha2::{Digest, Sha256};
use gpui::{AppContext, Context};
use serde::{Deserialize, Serialize};

use crate::{Crate, plex::{Album, Track}};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeptTrack {
    pub rating_key: String,
    pub part_key: String,
    pub title: String,
    /// Enough to play the album with the server unreachable (older index
    /// entries lack these until the album is next loaded from the server).
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub track_no: u32,
    #[serde(default)]
    pub disc: u32,
    /// The file this track had before the server replaced it: still played
    /// offline until the new one is kept, then deleted.
    #[serde(default)]
    pub prev_part: Option<String>,
}

impl KeptTrack {
    fn from_track(t: &Track) -> Self {
        KeptTrack {
            rating_key: t.rating_key.clone(),
            part_key: t.part_key.clone(),
            title: t.title.clone(),
            artist: t.artist.clone(),
            duration_ms: t.duration_ms,
            track_no: t.track_no,
            disc: t.disc,
            prev_part: None,
        }
    }
}

/// A replacement may have been queued using the previous offline copy.
struct Replacement {
    track: String,
    old: String,
    new: String,
}

fn update_queued_parts(tracks: &mut [Track], changes: &[Replacement]) {
    let parts: HashMap<_, _> = changes.iter().map(|r| ((r.track.as_str(), r.old.as_str()), &r.new)).collect();
    for track in tracks {
        if let Some(&new) = parts.get(&(track.rating_key.as_str(), track.part_key.as_str())) {
            track.part_key.clone_from(new);
        }
    }
}

impl KeptAlbum {
    /// The album's tracks from the index, for playing without the server.
    pub fn to_tracks(&self) -> Vec<Track> {
        self.tracks
            .iter()
            .map(|k| Track {
                rating_key: k.rating_key.clone(),
                title: k.title.clone(),
                artist: if k.artist.is_empty() { self.artist.clone() } else { k.artist.clone() },
                album_artist: self.artist.clone(),
                duration_ms: k.duration_ms,
                part_key: k.part_key.clone(),
                album_key: self.key.clone(),
                album_title: self.title.clone(),
                thumb: self.thumb.clone(),
                track_no: k.track_no,
                disc: k.disc,
                playlist_item: 0,
                rating: None,
                from_plex_listing: false,
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeptAlbum {
    pub key: String,
    pub title: String,
    pub artist: String,
    pub thumb: String,
    pub tracks: Vec<KeptTrack>,
    /// Every track is on disk.
    pub complete: bool,
    /// Bytes on disk, updated when a download run ends (not stat'd per frame).
    #[serde(default)]
    pub bytes: u64,
    /// Why the last download stopped, until it's retried.
    #[serde(default)]
    pub failed: Option<String>,
}

impl KeptAlbum {
    pub(crate) fn can_check(&self) -> bool {
        // Only the download worker can retire an older replacement part.
        !self.tracks.is_empty() && (self.complete || self.tracks.iter().all(|t| t.prev_part.is_none()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Index {
    pub albums: Vec<KeptAlbum>,
    #[serde(default)]
    receipts: HashMap<String, Receipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Receipt {
    bytes: u64,
    sha256: String,
    #[serde(default)]
    damaged: bool,
}

impl Receipt {
    fn merge_alias(&mut self, other: Self) {
        // A read error on a legacy URL can mark the whole file damaged,
        // but it must never erase another URL's trusted size and hash.
        let damaged = self.damaged || other.damaged;
        if self.sha256.is_empty() || (other.damaged && !self.damaged && !other.sha256.is_empty()) {
            *self = other;
        }
        self.damaged = damaged;
    }
}

// Playback and Retry only stat the file. Full reads belong to Check files.
fn usable(path: &std::path::Path, expected: Option<&Receipt>) -> bool {
    usable_bytes(path, expected).is_some()
}

fn usable_bytes(path: &std::path::Path, expected: Option<&Receipt>) -> Option<u64> {
    let m = path.metadata().ok()?;
    (m.is_file() && m.len() > 0 && expected.is_none_or(|r| !r.damaged && r.bytes == m.len())).then_some(m.len())
}

fn present(receipts: &HashMap<String, Receipt>, key: &str) -> bool {
    file_for(key).is_some_and(|p| usable(&p, receipts.get(key)))
}

impl Index {
    pub fn get(&self, key: &str) -> Option<&KeptAlbum> {
        self.albums.iter().find(|a| a.key == key)
    }
}

/// The album downloading now.
pub struct Job {
    pub key: String,
    pub done_tracks: usize,
    pub total_tracks: usize,
    pub bytes: Arc<AtomicU64>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Offline {
    pub index: Index,
    pub(crate) checking: bool,
    revision: u64,
    save_failed: bool,
    pub job: Option<Job>,
    // Preserve download order while letting visible rows check membership directly.
    pub queue: indexmap::IndexSet<String>,
    pub(crate) total_bytes: u64,
    has_checkable: bool,
    /// Only filenames currently shared by multiple URLs.
    aliases: HashMap<String, Vec<String>>,
    /// Items already claimed by the decoder cannot be replaced by a
    /// queue refresh. Revoke their copy too if Check files finds damage.
    issued: RefCell<HashMap<String, Arc<AtomicBool>>>,
    /// Part keys of kept tracks on this server: the only ones played locally.
    pub kept_parts: std::collections::HashSet<String>,
}

impl Offline {
    pub fn new() -> Self {
        Self::from_index(load())
    }

    fn from_index(index: Index) -> Self {
        let queue = index.albums.iter().filter(|a| !a.complete && a.failed.is_none()).map(|a| a.key.clone()).collect();
        let mut o = Offline { index, queue, ..Default::default() };
        o.reindex();
        o
    }

    /// Stage a selection before rebuilding and saving the index once.
    /// Another request may have kept an album while its tracks were loading.
    fn enqueue_albums(&mut self, input: impl IntoIterator<Item = (Album, Vec<Track>)>) -> usize {
        let existing: std::collections::HashSet<_> = self.index.albums.iter().map(|a| a.key.as_str()).collect();
        let mut added = Vec::new();
        for (album, tracks) in input {
            if existing.contains(album.rating_key.as_str()) {
                continue;
            }
            let tracks: Vec<_> = tracks.iter().filter(|t| file_for(&t.part_key).is_some()).map(KeptTrack::from_track).collect();
            if tracks.is_empty() || !self.queue.insert(album.rating_key.clone()) {
                continue;
            }
            added.push(KeptAlbum {
                key: album.rating_key,
                title: album.title,
                artist: album.artist,
                thumb: album.thumb,
                tracks,
                complete: false,
                bytes: 0,
                failed: None,
            });
        }
        let count = added.len();
        self.index.albums.extend(added);
        count
    }

    pub(crate) fn can_scan(&self) -> bool {
        self.job.is_none() && self.has_checkable
    }

    fn apply_checks(&mut self, revision: u64, checks: Vec<(usize, FileCheck)>) -> Option<(bool, usize)> {
        // An album can be removed, replaced or retried while the disk is being read.
        if revision != self.revision {
            return None;
        }
        let mut changed = false;
        let mut damaged = 0;
        for (i, check) in checks {
            let album = &mut self.index.albums[i];
            changed |= check.apply(album, &mut self.index.receipts);
            for track in &album.tracks {
                let Some(receipt) = self.index.receipts.get(&track.part_key) else { continue };
                if !receipt.damaged && self.aliases.is_empty() {
                    continue;
                }
                let Some(name) = filename(&track.part_key) else { continue };
                if receipt.damaged && let Some(flag) = self.issued.get_mut().remove(&name) {
                    flag.store(true, Ordering::Release);
                }
                if let Some(parts) = self.aliases.get(&name) {
                    let receipt = receipt.clone();
                    for part in parts {
                        self.index.receipts.insert(part.clone(), receipt.clone());
                    }
                }
            }
            // Offline downloads may be waiting for Plex. Preserve that intent
            // across restarts unless the drive now has a good copy.
            if album.complete {
                self.queue.shift_remove(&album.key);
            } else if self.queue.contains(&album.key) {
                album.failed = None;
            }
            damaged += usize::from(!album.complete);
        }
        Some((changed, damaged))
    }

    fn reindex(&mut self) {
        self.reindex_in(&dir());
    }

    fn reindex_in(&mut self, root: &std::path::Path) {
        self.total_bytes = self.index.albums.iter().map(|a| a.bytes).sum();
        self.has_checkable = self.index.albums.iter().any(KeptAlbum::can_check);
        self.kept_parts = self.index.albums.iter().flat_map(|a| a.tracks.iter().flat_map(|t| std::iter::once(t.part_key.clone()).chain(t.prev_part.clone()))).collect();
        // A changed URL can still name the same file. In particular, an
        // unreadable or damaged file must not become usable as a legacy
        // download just because the previous URL left the index.
        let mut retired: HashMap<String, (String, Receipt)> = HashMap::new();
        for (part, receipt) in self.index.receipts.extract_if(|key, _| !self.kept_parts.contains(key)) {
            let Some(name) = filename(&part) else { continue };
            if let Some((_, known)) = retired.get_mut(&name) {
                known.merge_alias(receipt);
            } else {
                retired.insert(name, (part, receipt));
            }
        }
        // Keep one integrity decision per physical file. Remember only
        // collisions so downloads and checks can update all affected URLs.
        self.aliases.clear();
        let mut first: HashMap<String, &String> = HashMap::new();
        for key in &self.kept_parts {
            let Some(name) = filename(key) else { continue };
            if let Some(&other) = first.get(&name) {
                self.aliases.entry(name).or_insert_with(|| vec![other.clone()]).push(key.clone());
            } else {
                first.insert(name, key);
            }
        }
        for (name, key) in first {
            let previous = retired.remove(&name).map(|(_, receipt)| receipt);
            let parts = match self.aliases.get(&name) {
                Some(parts) => parts.as_slice(),
                None if previous.is_some() => std::slice::from_ref(key),
                None => continue,
            };
            let current = parts.iter().filter_map(|part| self.index.receipts.get(part)).cloned()
                .reduce(|mut known, other| { known.merge_alias(other); known });
            // A live checksum may reflect a more recent repair. Fall back
            // to a retired URL only when no live URL has a checksum.
            let receipt = match (current, previous) {
                (Some(mut live), Some(old)) if live.sha256.is_empty() => {
                    live.merge_alias(old);
                    live
                }
                (Some(known), _) | (None, Some(known)) => known,
                (None, None) => continue,
            };
            for part in parts {
                self.index.receipts.insert(part.clone(), receipt.clone());
            }
        }
        self.issued.get_mut().retain(|_, flag| Arc::strong_count(flag) > 1);
        // The index is saved before unlinking. Keep the receipt across
        // failed saves, deferred deletion and restarts until the file
        // is known to be gone. This never makes the part playable.
        for (name, (part, receipt)) in retired {
            if !matches!(root.join(name).try_exists(), Ok(false)) {
                self.index.receipts.insert(part, receipt);
            }
        }
    }

    fn exclude_kept_files(&self, names: &mut HashSet<String>) {
        for part in &self.kept_parts {
            if let Some(name) = filename(part) {
                names.remove(&name);
            }
            if names.is_empty() {
                break;
            }
        }
    }

    fn record_download(&mut self, key: &str, receipt: Receipt) {
        if let Some(parts) = filename(key).and_then(|name| self.aliases.get(&name)) {
            for part in parts {
                self.index.receipts.insert(part.clone(), receipt.clone());
            }
        } else {
            self.index.receipts.insert(key.to_owned(), receipt);
        }
    }

    /// The local copy of a kept track, if it's on disk.
    pub fn local(&self, part_key: &str) -> Option<crate_audio::audio::LocalCopy> {
        if !self.kept_parts.contains(part_key) {
            return None;
        }
        self.local_in(part_key, &dir())
    }

    fn local_in(&self, part_key: &str, root: &std::path::Path) -> Option<crate_audio::audio::LocalCopy> {
        let name = filename(part_key)?;
        let path = root.join(&name);
        let bytes = usable_bytes(&path, self.index.receipts.get(part_key))?;
        let revoked = self.issued.borrow_mut().entry(name).or_default().clone();
        Some(crate_audio::audio::LocalCopy::Kept { path, bytes, revoked })
    }
}

/// Offline files belong to one server: part ids are only unique per server.
static SCOPE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Set once at startup from the account (server machine id, else its URL).
pub fn set_scope(server_id: &str, url: &str) {
    // FNV-1a: a fixed algorithm, so the folder name never changes with the toolchain.
    let url_key = format!("url-{:016x}", url.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3)));
    let id: String = server_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let key = if id.is_empty() { url_key.clone() } else { id };
    let _ = SCOPE.set(key.clone());
    // Albums kept before the server id was known move to the id's folder.
    if key != url_key {
        let root = dir().parent().map(|p| p.to_path_buf());
        if let Some(root) = root {
            let (old, new) = (root.join(&url_key), root.join(&key));
            if old.is_dir() {
                if new.exists() {
                    eprintln!("[crate] offline: both {} and {} exist; leaving {} alone", old.display(), new.display(), old.display());
                } else if let Err(e) = std::fs::rename(&old, &new) {
                    eprintln!("[crate] offline: couldn't move {} to {}: {e}", old.display(), new.display());
                }
            }
        }
    }
}

pub fn dir() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share"));
    base.join("crate/offline").join(SCOPE.get().map(String::as_str).unwrap_or("default"))
}

pub fn file_for(part_key: &str) -> Option<PathBuf> {
    filename(part_key).map(|name| dir().join(name))
}

/// Different Plex URLs can refer to the same numeric part and extension.
fn filename(part_key: &str) -> Option<String> {
    if crate::providers::jelly(part_key) {
        if part_key.len() < 140 && part_key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.')) {
            return Some(format!("part-{part_key}"));
        }
        return None;
    }
    let mut seg = part_key.split('/');
    let (_, lib, parts, id) = (seg.next(), seg.next(), seg.next(), seg.next());
    if lib != Some("library") || parts != Some("parts") {
        return None;
    }
    let id = id.filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))?;
    let ext = part_key.rsplit('.').next().filter(|e| (1..=5).contains(&e.len()) && e.bytes().all(|b| b.is_ascii_alphanumeric())).unwrap_or("bin");
    Some(format!("part-{id}.{ext}"))
}

/// Set when the index couldn't be read this session: saving would overwrite it.
static READ_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A corrupt index is set aside (not overwritten) so its files stay findable.
pub fn load() -> Index {
    let p = dir().join("index.json");
    // Only a missing file means "nothing kept"; anything unreadable is set aside.
    let raw = match std::fs::read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Index::default(),
        // A read error isn't proof the file is bad: leave it, and don't save over it.
        Err(e) => {
            eprintln!("[crate] offline index can't be read ({e}); not saving over it this session");
            READ_FAILED.store(true, Ordering::Relaxed);
            return Index::default();
        }
    };
    match serde_json::from_slice(&raw) {
        Ok(i) => i,
        Err(e) => {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let aside = p.with_extension(format!("json.corrupt-{stamp}"));
            eprintln!("[crate] offline index unreadable ({e}); moved to {}", aside.display());
            let _ = std::fs::rename(&p, aside);
            Index::default()
        }
    }
}

fn save(idx: &Index) -> std::io::Result<()> {
    if READ_FAILED.load(Ordering::Relaxed) {
        return Err(std::io::Error::other("the offline index couldn't be read at startup; not overwriting it"));
    }
    let d = dir();
    std::fs::create_dir_all(&d)?;
    let tmp = d.join("index.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(idx).unwrap_or_default())?;
    std::fs::rename(&tmp, d.join("index.json"))
}

struct FileCheck(Vec<std::io::Result<Option<Receipt>>>);

fn read_receipt(path: PathBuf) -> std::io::Result<Option<Receipt>> {
    if !path.metadata()?.is_file() {
        return Ok(None);
    }
    let mut hash = Sha256::new();
    let bytes = std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
    Ok((bytes > 0).then(|| Receipt { bytes, sha256: format!("{:x}", hash.finalize()), damaged: false }))
}

fn check_files(files: impl Iterator<Item = Option<PathBuf>>) -> FileCheck {
    FileCheck(files.map(|path| match path.map_or(Ok(None), read_receipt) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        result => result,
    }).collect())
}

impl FileCheck {
    fn apply(self, album: &mut KeptAlbum, receipts: &mut HashMap<String, Receipt>) -> bool {
        let mut changed = false;
        let mut complete = !album.tracks.is_empty() && self.0.len() == album.tracks.len();
        let mut bytes = 0;
        for (track, actual) in album.tracks.iter().zip(self.0) {
            let actual = match actual {
                Ok(Some(actual)) => actual,
                Ok(None) => {
                    complete = false;
                    continue;
                }
                Err(e) => {
                    // An unreadable file may still pass stat. Preserve a known
                    // hash for rechecks and block playback even for legacy files.
                    eprintln!("[crate] offline file read failed: {e}");
                    let expected = receipts.entry(track.part_key.clone()).or_insert_with(|| Receipt {
                        bytes: 0, sha256: String::new(), damaged: false,
                    });
                    changed |= !expected.damaged;
                    expected.damaged = true;
                    complete = false;
                    continue;
                }
            };
            bytes += actual.bytes;
            if let Some(expected) = receipts.get_mut(&track.part_key).filter(|r| !r.sha256.is_empty()) {
                let damaged = expected.bytes != actual.bytes || expected.sha256 != actual.sha256;
                changed |= expected.damaged != damaged;
                expected.damaged = damaged;
                complete &= !damaged;
            } else {
                // Legacy files have no trusted digest until their first scan.
                receipts.insert(track.part_key.clone(), actual);
                changed = true;
            }
        }
        let failure = (!complete).then(|| "Missing or damaged files".to_string());
        changed |= album.bytes != bytes || album.complete != complete || album.failed != failure;
        album.bytes = bytes;
        album.failed = failure;
        album.complete = complete;
        changed
    }
}

pub fn album_bytes(a: &KeptAlbum) -> u64 {
    a.tracks.iter().filter_map(|t| file_for(&t.part_key)).filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum()
}

pub fn fmt_bytes(b: u64) -> String {
    match b {
        0..1_000_000 => format!("{} KB", b / 1000),
        1_000_000..1_000_000_000 => format!("{:.0} MB", b as f64 / 1e6),
        _ => format!("{:.1} GB", b as f64 / 1e9),
    }
}

impl Crate {
    fn save_offline(&mut self) -> bool {
        self.offline.revision += 1;
        self.offline.reindex();
        if let Err(e) = save(&self.offline.index) {
            self.offline.save_failed = true;
            self.status = format!("Couldn't save the offline list: {e}").into();
            return false;
        }
        self.offline.save_failed = false;
        true
    }

    fn save_replacements(&mut self, changes: Vec<Replacement>, cx: &mut Context<Self>) {
        if !changes.is_empty() && let Some(now) = &mut self.playback.now {
            update_queued_parts(&mut now.tracks, &changes);
        }
        self.save_offline_sources(changes.into_iter().map(|r| r.old), cx);
    }

    fn save_offline_sources(&mut self, retired: impl IntoIterator<Item = String>, cx: &mut Context<Self>) {
        let saved = self.save_offline();
        let synced = self.sync_upcoming();
        if saved {
            let mut names: HashSet<_> = retired.into_iter().filter_map(|part| filename(&part)).collect();
            if !names.is_empty() {
                self.offline.exclude_kept_files(&mut names);
            }
            self.retire_files(names, synced, cx);
        }
    }

    fn retire_files(&mut self, mut names: HashSet<String>, synced: bool, cx: &mut Context<Self>) {
        if names.is_empty() {
            return;
        }
        // A decoder can advance through every handover attempt, or have
        // claimed a file without opening it yet. Never wait on the UI thread.
        if !synced || self.playback.engine.as_ref().is_some_and(|e| e.opening_file()) {
            let revision = self.offline.revision;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                this.update(cx, |this, cx| {
                    // A later failed save leaves the previous disk index
                    // authoritative. Never delete against unsaved changes.
                    if this.offline.save_failed {
                        return;
                    }
                    let changed = revision != this.offline.revision;
                    if changed {
                        this.offline.exclude_kept_files(&mut names);
                    }
                    let ready = (synced && !changed) || this.sync_upcoming();
                    this.retire_files(names, ready, cx);
                }).ok();
            }).detach();
            return;
        }
        let root = dir();
        for name in names {
            let path = root.join(name);
            let _ = std::fs::remove_file(crate::plex::partial_path(&path));
            let _ = std::fs::remove_file(path);
        }
    }

    /// A restored file can clear a failure. Downloads require Retry, including
    /// after a restart, so a missing disk cannot trigger a mass download.
    pub(crate) fn check_offline(&mut self, cx: &mut Context<Self>) {
        if self.offline.checking || !self.offline.can_scan() {
            return;
        }
        let revision = self.offline.revision;
        let albums: Vec<_> = self.offline.index.albums.iter().enumerate()
            .filter(|(_, a)| a.can_check())
            .map(|(i, a)| (i, a.tracks.iter().map(|t| t.part_key.clone()).collect::<Vec<_>>()))
            .collect();
        self.offline.checking = true;
        cx.notify();
        let task = cx.background_spawn(async move {
            // If the offline drive disappears, do not save a list of
            // failures into the directory underneath its mount point.
            let index = dir().join("index.json");
            std::fs::metadata(&index)?;
            let checks = albums.into_iter().map(|(i, parts)| {
                let files = parts.iter().map(|part| file_for(part));
                (i, check_files(files))
            }).collect::<Vec<_>>();
            std::fs::metadata(index)?;
            Ok::<_, std::io::Error>(checks)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.offline.checking = false;
                cx.notify();
                let checks = match result {
                    Ok(checks) => checks,
                    Err(e) => {
                        this.say(format!("Couldn’t check offline files ({e})"));
                        return;
                    }
                };
                let Some((changed, damaged)) = this.offline.apply_checks(revision, checks) else {
                    this.say("Offline albums changed. Check files again.");
                    return;
                };
                match damaged {
                    n if n > 0 && !this.offline.queue.is_empty() =>
                        this.say("Some files need repair. Queued downloads resume on connection. Choose Retry for other damaged albums."),
                    0 => this.say("Offline file check passed"),
                    1 => this.say("1 album needs repair. Choose Retry to replace missing or damaged files."),
                    n => this.say(format!("{n} albums need repair. Choose Retry to replace missing or damaged files.")),
                }
                if changed {
                    this.save_offline();
                    this.sync_upcoming();
                }
            }).ok();
        }).detach();
    }

    /// Keep an album offline (or, if kept, stop keeping it).
    pub(crate) fn toggle_offline(&mut self, album: Album, tracks: Vec<Track>, cx: &mut Context<Self>) {
        if self.offline.index.get(&album.rating_key).is_some() {
            self.remove_offline(&album.rating_key, cx);
        } else {
            self.keep_offline(album, tracks, cx);
        }
    }

    /// Retry a failed album.
    pub(crate) fn retry_offline(&mut self, key: &str, cx: &mut Context<Self>) {
        let busy = self.offline.queue.contains(key) || self.offline.job.as_ref().is_some_and(|j| j.key == key);
        if busy {
            return;
        }
        if let Some(a) = self.offline.index.albums.iter_mut().find(|a| a.key == key) {
            a.failed = None;
            self.offline.queue.insert(key.to_string());
            self.save_offline();
            self.pump_offline(cx);
            cx.notify();
        }
    }

    pub(crate) fn keep_offline(&mut self, album: Album, tracks: Vec<Track>, cx: &mut Context<Self>) {
        if self.offline.index.get(&album.rating_key).is_some() {
            return;
        }
        let title = album.title.clone();
        if self.keep_albums_offline([(album, tracks)], cx) == Some(0) {
            self.status = format!("{title} has no files Crate can keep offline").into();
            cx.notify();
        }
    }

    /// A save error already set the status. Keep it visible instead of
    /// replacing it with the selection's success message.
    pub(crate) fn keep_albums_offline(&mut self, input: impl IntoIterator<Item = (Album, Vec<Track>)>, cx: &mut Context<Self>) -> Option<usize> {
        let added = self.offline.enqueue_albums(input);
        if added == 0 {
            return Some(0);
        }
        let saved = self.save_offline();
        self.pump_offline(cx);
        cx.notify();
        saved.then_some(added)
    }

    /// A kept album's tracks that are on disk, for playing without the
    /// server (None when nothing is).
    pub(crate) fn offline_tracks(&self, album_key: &str) -> Option<Vec<Track>> {
        let kept = self.offline.index.get(album_key)?;
        // A track whose replacement isn't kept yet plays its previous file.
        let on_disk: Vec<Track> = kept
            .to_tracks()
            .into_iter()
            .zip(&kept.tracks)
            .filter_map(|(mut t, k)| {
                if self.offline.local(&t.part_key).is_none() {
                    t.part_key = k.prev_part.clone().filter(|p| self.offline.local(p).is_some())?;
                }
                Some(t)
            })
            .collect();
        (!on_disk.is_empty()).then_some(on_disk)
    }

    /// Fill in kept tracks' details from a fresh server listing (albums kept
    /// before the index carried them). A track whose file changed on the
    /// server (new part) is fetched again.
    pub(crate) fn refresh_kept_details(&mut self, album_key: &str, tracks: &[Track], cx: &mut Context<Self>) {
        let Some(a) = self.offline.index.albums.iter_mut().find(|a| a.key == album_key) else { return };
        let mut changed = false;
        let mut refetch = false;
        let mut orphans = Vec::new();
        for k in &mut a.tracks {
            if let Some(t) = tracks.iter().find(|t| t.rating_key == k.rating_key) {
                if t.part_key != k.part_key && file_for(&t.part_key).is_some() {
                    let old = std::mem::replace(&mut k.part_key, t.part_key.clone());
                    let reverted = k.prev_part.as_deref() == Some(t.part_key.as_str());
                    if reverted {
                        // Back to the original file. Discard the unfinished replacement.
                        k.prev_part = None;
                    } else {
                        refetch = true;
                    }
                    if !reverted && k.prev_part.is_none() && present(&self.offline.index.receipts, &old) {
                        // Keep the old file playable until the new one lands.
                        k.prev_part = Some(old);
                    } else {
                        orphans.push(Replacement { track: k.rating_key.clone(), old, new: t.part_key.clone() });
                    }
                    k.title = t.title.clone();
                    changed = true;
                }
                let fresh = KeptTrack::from_track(t);
                if (fresh.artist.as_str(), fresh.duration_ms, fresh.track_no, fresh.disc) != (k.artist.as_str(), k.duration_ms, k.track_no, k.disc) {
                    k.artist = fresh.artist;
                    k.duration_ms = fresh.duration_ms;
                    k.track_no = fresh.track_no;
                    k.disc = fresh.disc;
                    changed = true;
                }
            }
        }
        if refetch {
            a.complete = false;
            a.failed = None;
            self.offline.queue.insert(a.key.clone());
        }
        let retired_parts = !orphans.is_empty();
        if retired_parts {
            // The album's download may be writing one of these: stop it
            // first, and queue the album again for anything still missing.
            if let Some(j) = self.offline.job.as_ref().filter(|j| j.key == album_key) {
                j.cancel.store(true, Ordering::Relaxed);
                self.offline.queue.insert(album_key.to_string());
            }
        }
        // Back on files that are all kept: complete again.
        if retired_parts && !refetch && let Some(a) = self.offline.index.albums.iter_mut().find(|a| a.key == album_key) {
            a.complete = !a.tracks.is_empty() && a.tracks.iter().all(|t| present(&self.offline.index.receipts, &t.part_key));
            if a.complete {
                a.failed = None;
            }
        }
        if retired_parts {
            self.save_replacements(orphans, cx);
        } else if changed {
            self.save_offline();
        }
        if refetch {
            self.pump_offline(cx);
        }
    }

    /// Fill in details for kept albums whose index entries predate them
    /// (once, when the library has loaded from the server).
    /// Quietly, off the ordered track-list queue (so it never delays a
    /// click), and failures just leave the entry for next time.
    pub(crate) fn backfill_kept(&mut self, cx: &mut Context<Self>) {
        let stale: Vec<String> = self.offline.index.albums.iter().filter(|a| a.tracks.iter().any(|t| t.duration_ms == 0)).map(|a| a.key.clone()).collect();
        for key in stale {
            let k = key.clone();
            let rx = crate::plex_call(move |c| async move { c.tracks(&k).await });
            cx.spawn(async move |this, cx| {
                if let Ok(Ok(tracks)) = rx.await {
                    this.update(cx, |this, cx| this.refresh_kept_details(&key, &tracks, cx)).ok();
                }
            })
            .detach();
        }
    }

    pub(crate) fn remove_offline(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(j) = self.offline.job.as_ref().filter(|j| j.key == key) {
            j.cancel.store(true, Ordering::Relaxed);
        }
        self.offline.queue.shift_remove(key);
        if let Some(pos) = self.offline.index.albums.iter().position(|a| a.key == key) {
            let a = self.offline.index.albums.remove(pos);
            self.save_offline_sources(a.tracks.into_iter().flat_map(|t| std::iter::once(t.part_key).chain(t.prev_part)), cx);
        }
        cx.notify();
    }

    /// Start the next queued album if nothing is downloading. Also resumes
    /// albums left incomplete by a previous run (called at startup).
    pub(crate) fn pump_offline(&mut self, cx: &mut Context<Self>) {
        if self.offline.job.is_some() {
            return;
        }
        let Some(pos) = self.offline.queue.iter().position(|k| self.plex.can_download(k)) else { return };
        let key = self.offline.queue.shift_remove_index(pos).unwrap();
        let Some(album) = self.offline.index.get(&key).cloned() else { return self.pump_offline(cx) };
        let job = Job {
            key: key.clone(),
            done_tracks: 0,
            total_tracks: album.tracks.len(),
            bytes: Arc::new(AtomicU64::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let (bytes, cancel) = (job.bytes.clone(), job.cancel.clone());
        // Reconnection can start a queued job while a disk scan is in flight.
        self.offline.revision += 1;
        self.offline.job = Some(job);
        cx.spawn(async move |this, cx| {
            let mut failed = None;
            for (i, t) in album.tracks.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let Some(dest) = file_for(&t.part_key) else { continue };
                let Ok(ready) = this.update(cx, |this, _| usable(&dest, this.offline.index.receipts.get(&t.part_key))) else { return };
                if !ready {
                    let (pk, b, c, d) = (t.part_key.clone(), bytes.clone(), cancel.clone(), dest.clone());
                    let mut rx = crate::plex_call(move |cl| async move { cl.download(&pk, &d, b, c).await });
                    // Refresh the progress display while the file comes in (GPUI
                    // timer: this task doesn't run on tokio).
                    let res = loop {
                        match rx.try_recv() {
                            Ok(r) => break Ok(r),
                            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                                cx.background_executor().timer(Duration::from_millis(250)).await;
                                if this.update(cx, |_, cx| cx.notify()).is_err() {
                                    return;
                                }
                            }
                            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => break Err(()),
                        }
                    };
                    match res {
                        Ok(Ok((bytes, sha256))) => {
                            if this.update(cx, |this, _| {
                                this.offline.record_download(&t.part_key, Receipt { bytes, sha256, damaged: false });
                            }).is_err() {
                                return;
                            }
                        }
                        Ok(Err(e)) => {
                            eprintln!("[crate] offline: {}: {e:#}", t.title);
                            failed = Some(format!("{}: {e:#}", t.title));
                            break;
                        }
                        Err(()) => {
                            eprintln!("[crate] offline: download task ended without a result");
                            failed = Some(format!("{}: download ended unexpectedly", t.title));
                            break;
                        }
                    }
                }
                if this
                    .update(cx, |this, cx| {
                        if let Some(j) = this.offline.job.as_mut() {
                            j.done_tracks = i + 1;
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                let cancelled = cancel.load(Ordering::Relaxed);
                this.offline.job = None;
                let failed = failed.filter(|_| !cancelled);
                let mut done_with = Vec::new();
                if let Some(a) = this.offline.index.albums.iter_mut().find(|a| a.key == key) {
                    a.complete = !a.tracks.is_empty() && a.tracks.iter().all(|t| present(&this.offline.index.receipts, &t.part_key));
                    // Replaced files are no longer needed once their new
                    // ones are kept.
                    for t in a.tracks.iter_mut() {
                        if let Some(prev) = t.prev_part.clone()
                            && present(&this.offline.index.receipts, &t.part_key)
                        {
                            t.prev_part = None;
                            if prev != t.part_key {
                                done_with.push(Replacement { track: t.rating_key.clone(), old: prev, new: t.part_key.clone() });
                            }
                        }
                    }
                    a.failed = if a.complete { None } else { failed.clone() };
                }
                if let Some(a) = this.offline.index.albums.iter_mut().find(|a| a.key == key) {
                    a.bytes = album_bytes(a);
                }
                this.save_replacements(done_with, cx);
                if let Some(e) = failed {
                    this.status = format!("Offline download stopped: {e}").into();
                }
                this.pump_offline(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept() -> Index {
        serde_json::from_str(r#"{"albums":[{"key":"a","title":"Album","artist":"Artist","thumb":"","complete":true,
            "bytes":9,"tracks":[{"rating_key":"r","part_key":"/library/parts/1/a.flac","title":"Song"}]}]}"#).unwrap()
    }

    #[test]
    fn selection_queues_each_new_downloadable_album_once_in_pick_order() {
        let mut state = Offline::from_index(kept());
        let row = |key: &str, part: &str| {
            let album = Album {
                rating_key: key.into(), title: key.into(), artist: "Band".into(), artist_key: "1".into(),
                year: String::new(), thumb: String::new(), added_at: 0,
            };
            (album, vec![Track { part_key: part.into(), ..Default::default() }])
        };
        let n = state.enqueue_albums([
            row("a", "/library/parts/1/a.flac"),
            row("c", "/library/parts/2/c.flac"),
            row("bad", ""),
            row("b", "/library/parts/3/b.flac"),
            row("c", "/library/parts/2/c.flac"),
        ]);
        assert_eq!(n, 2);
        state.reindex();
        assert_eq!(state.queue.iter().map(String::as_str).collect::<Vec<_>>(), ["c", "b"]);
        assert_eq!(state.index.albums.iter().map(|a| a.key.as_str()).collect::<Vec<_>>(), ["a", "c", "b"]);
        assert_eq!(state.kept_parts.len(), 3);
        assert!(state.index.albums[0].complete);
    }

    #[test]
    fn a_leftover_download_is_not_treated_as_unchecked_after_removal() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = kept();
        let old = index.albums[0].tracks[0].part_key.clone();
        let path = dir.path().join(filename(&old).unwrap());
        std::fs::write(&path, b"corrupted").unwrap();
        assert!(usable(&path, None));
        index.receipts.insert(old.clone(), Receipt { bytes: 9, sha256: "original".into(), damaged: true });
        let mut offline = Offline::from_index(index);
        let mut album = offline.index.albums.pop().unwrap();
        // Saving can fail or deletion can wait for the decoder. In both
        // cases a retry may see the same bytes under a different URL.
        offline.reindex_in(dir.path());
        assert!(offline.kept_parts.is_empty());
        let saved = serde_json::to_vec(&offline.index).unwrap();
        for reload in [false, true] {
            if reload {
                offline.index = serde_json::from_slice(&saved).unwrap();
                offline.reindex_in(dir.path());
            }
            let part = if reload { "/library/parts/1/new.flac" } else { &old };
            album.tracks[0].part_key = part.to_owned();
            offline.index.albums.push(album.clone());
            offline.reindex_in(dir.path());
            assert!(!usable(&path, offline.index.receipts.get(part)));
            offline.index.albums.clear();
        }
        std::fs::remove_file(path).unwrap();
        offline.reindex_in(dir.path());
        assert!(offline.index.receipts.is_empty());
    }

    #[test]
    fn a_new_alias_cannot_bypass_a_kept_files_damage_record() {
        let mut index = kept();
        let part = index.albums[0].tracks[0].part_key.clone();
        let mut other = index.albums[0].clone();
        other.key = "compilation".into();
        let alias = "/library/parts/1/200/new.flac".to_owned();
        assert_eq!(filename(&part), filename(&alias));
        other.tracks[0].part_key = alias.clone();
        index.albums.push(other);
        index.receipts.insert(part, Receipt { bytes: 9, sha256: "original".into(), damaged: true });
        let offline = Offline::from_index(index);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"corrupted").unwrap();
        assert!(usable(file.path(), None));
        assert!(!usable(file.path(), offline.index.receipts.get(&alias)));
    }

    #[test]
    fn check_revokes_claimed_copies_and_repair_reaches_unchecked_aliases() {
        use crate_audio::audio::LocalCopy;
        let dir = tempfile::tempdir().unwrap();
        let mut index = kept();
        let key = index.albums[0].tracks[0].part_key.clone();
        let path = dir.path().join(filename(&key).unwrap());
        std::fs::write(&path, b"original!").unwrap();
        let original = read_receipt(path.clone()).unwrap().unwrap();
        let alias = "/library/parts/1/200/new.flac".to_owned();
        let mut other = index.albums[0].clone();
        other.key = "compilation".into();
        other.complete = false;
        other.tracks[0].part_key = alias.clone();
        other.tracks[0].prev_part = Some("/library/parts/2/old.flac".into());
        assert!(!other.can_check());
        index.albums.push(other);
        index.receipts.insert(key.clone(), original.clone());
        index.receipts.insert(alias.clone(), original.clone());
        let mut offline = Offline::from_index(index);
        let LocalCopy::Kept { revoked, .. } = offline.local_in(&alias, dir.path()).unwrap() else { unreachable!() };
        std::fs::write(&path, b"modified!").unwrap();
        let scan = || check_files(std::iter::once(Some(path.clone())));
        assert_eq!(offline.apply_checks(1, vec![(0, scan())]), None);
        assert!(!revoked.load(Ordering::Acquire));
        assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 1)));
        assert!(revoked.load(Ordering::Acquire));
        for part in [&key, &alias] {
            assert!(offline.local_in(part, dir.path()).is_none());
        }
        std::fs::write(&path, b"original!").unwrap();
        offline.record_download(&key, original);
        offline.reindex_in(dir.path());
        for part in [&key, &alias] {
            let LocalCopy::Kept { revoked: fresh, .. } = offline.local_in(part, dir.path()).unwrap() else { unreachable!() };
            assert!(!fresh.load(Ordering::Acquire));
        }
        assert!(revoked.load(Ordering::Acquire));
    }

    #[test]
    fn unreadable_alias_never_erases_a_known_checksum() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let scan = || check_files(std::iter::once(Some(file.path().to_owned())));
        std::fs::write(file.path(), b"original!").unwrap();
        let expected = read_receipt(file.path().to_owned()).unwrap().unwrap();
        let mut index = kept();
        let key = index.albums[0].tracks[0].part_key.clone();
        let alias = "/library/parts/1/200/read-error.flac".to_owned();
        let mut other = index.albums[0].clone();
        other.key = "compilation".into();
        other.tracks[0].part_key = alias.clone();
        index.albums.push(other);
        index.receipts.insert(key, expected.clone());
        index.receipts.insert(alias, Receipt { bytes: 0, sha256: String::new(), damaged: true });
        // Both URLs live, only the unreadable URL left, or both URLs replaced.
        for old_urls in [2, 1, 0] {
            let mut saved = index.clone();
            if old_urls < 2 {
                saved.albums.remove(0);
            }
            if old_urls == 0 {
                saved.albums[0].tracks[0].part_key = "/library/parts/1/replacement.flac".into();
            }
            let mut offline = Offline::from_index(saved);
            assert!(offline.index.receipts.values().all(|r| r.damaged));
            std::fs::write(file.path(), b"modified!").unwrap();
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 1)));
            let disk = serde_json::to_vec(&offline.index).unwrap();
            offline = Offline::from_index(serde_json::from_slice(&disk).unwrap());
            assert!(offline.index.receipts.values().all(|r| r.damaged && r.sha256 == expected.sha256));
            std::fs::write(file.path(), b"original!").unwrap();
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 0)));
        }
    }

    #[test]
    fn removing_a_damaged_alias_keeps_the_other_albums_repaired_receipt() {
        let mut offline = Offline::from_index(kept());
        let repaired = offline.index.albums[0].tracks[0].part_key.clone();
        let old = "/library/parts/1/200/old.flac".to_string();
        offline.index.receipts.insert(old, Receipt { bytes: 9, sha256: "old".into(), damaged: true });
        offline.index.receipts.insert(repaired.clone(), Receipt { bytes: 9, sha256: "repaired".into(), damaged: false });
        offline.reindex();
        let receipt = &offline.index.receipts[&repaired];
        assert!(!receipt.damaged);
        assert_eq!(receipt.sha256, "repaired");
    }

    #[test]
    fn changing_the_url_of_a_damaged_file_preserves_its_receipt() {
        let mut offline = Offline::from_index(kept());
        let track = &mut offline.index.albums[0].tracks[0];
        let replacement = "/library/parts/1/200/new.flac".to_string();
        let old = std::mem::replace(&mut track.part_key, replacement.clone());
        offline.index.receipts.insert(old.clone(), Receipt { bytes: 9, sha256: "original".into(), damaged: true });
        offline.reindex();
        assert!(!offline.index.receipts.contains_key(&old));
        let receipt = &offline.index.receipts[&replacement];
        assert!(receipt.damaged);
        assert_eq!(receipt.sha256, "original");
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"corrupted").unwrap();
        assert!(usable(file.path(), None));
        assert!(!usable(file.path(), Some(receipt)));
    }

    #[test]
    fn queued_replacements_match_both_the_track_and_the_previous_part() {
        let song = kept().albums[0].to_tracks().pop().unwrap();
        let mut tracks = vec![song; 4];
        tracks[1].rating_key = "other".into();
        tracks[2].part_key = "newer".into();
        let old = tracks[0].part_key.clone();
        let replacement = Replacement { track: "r".into(), old: old.clone(), new: "new".into() };
        update_queued_parts(&mut tracks, &[replacement]);
        assert_eq!(tracks.iter().map(|t| t.part_key.as_str()).collect::<Vec<_>>(), ["new", old.as_str(), "newer", "new"]);
    }

    #[test]
    fn reindex_protects_shared_current_and_previous_files_until_the_last_reference_is_gone() {
        let mut index = kept();
        let part = index.albums[0].tracks[0].part_key.clone();
        let mut other = index.albums[0].clone();
        other.key = "compilation".into();
        index.albums.push(other);
        let mut offline = Offline::from_index(index);
        let deletable = |offline: &Offline| {
            let mut names = HashSet::from([filename("/library/parts/1/200/new.flac").unwrap(), "part-2.flac".into()]);
            offline.exclude_kept_files(&mut names);
            names
        };
        offline.index.albums.remove(0);
        offline.reindex();
        assert_eq!(deletable(&offline), HashSet::from(["part-2.flac".into()]));
        assert!(offline.kept_parts.contains(&part));
        let track = &mut offline.index.albums[0].tracks[0];
        track.prev_part = Some(std::mem::replace(&mut track.part_key, "/library/parts/2/b.flac".into()));
        offline.reindex();
        assert!(offline.kept_parts.contains(&part));
        assert!(deletable(&offline).is_empty());
        offline.index.albums[0].tracks[0].prev_part = None;
        offline.reindex();
        assert_eq!(deletable(&offline), HashSet::from(["part-1.flac".into()]));
    }

    #[test]
    fn offline_summary_follows_the_index_and_queue_order_survives_retries() {
        let mut index = kept();
        let mut a = index.albums.pop().unwrap();
        a.complete = false;
        a.bytes = 37;
        for key in ["a", "b", "c"] {
            a.key = key.into();
            index.albums.push(a.clone());
        }
        let mut offline = Offline::from_index(index);
        assert_eq!(offline.total_bytes, 111);
        assert!(offline.can_scan());
        assert!(!offline.queue.insert("b".into()));
        assert_eq!(offline.queue.shift_remove_index(1).as_deref(), Some("b"));
        assert_eq!(offline.queue.iter().map(String::as_str).collect::<Vec<_>>(), ["a", "c"]);
        offline.index.albums.clear();
        offline.reindex();
        assert_eq!(offline.total_bytes, 0);
        assert!(!offline.can_scan());
    }

    #[test]
    fn missing_and_empty_files_require_manual_retry_even_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, []).unwrap();
        for path in [Some(empty), Some(dir.path().join("missing")), Some(dir.path().to_owned()), None] {
            let check = check_files(std::iter::once(path));
            let mut offline = Offline::from_index(kept());
            assert_eq!(offline.apply_checks(0, vec![(0, check)]), Some((true, 1)));
            let saved = serde_json::to_vec(&offline.index).unwrap();
            let restored = Offline::from_index(serde_json::from_slice(&saved).unwrap());
            let a = &restored.index.albums[0];
            assert!(!a.complete && a.failed.is_some());
            assert_eq!(a.bytes, 0);
            assert!(restored.queue.is_empty());
        }
    }

    #[test]
    fn rechecking_restored_files_recovers_without_downloading() {
        let mut offline = Offline::from_index(kept());
        let missing = FileCheck(vec![Ok(None)]);
        assert_eq!(offline.apply_checks(0, vec![(0, missing)]), Some((true, 1)));
        assert!(offline.index.albums[0].can_check());
        let restored = FileCheck(vec![Ok(Some(Receipt { bytes: 9, sha256: "test".into(), damaged: false }))]);
        assert_eq!(offline.apply_checks(0, vec![(0, restored)]), Some((true, 0)));
        let a = &mut offline.index.albums[0];
        assert!(a.complete && a.failed.is_none());
        assert!(offline.queue.is_empty());
        a.complete = false;
        a.tracks[0].prev_part = Some("still in use".into());
        assert!(!a.can_check());
    }

    #[test]
    fn checks_detect_truncation_and_same_length_damage_without_rebaselining() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let scan = || check_files(std::iter::once(Some(file.path().to_owned())));
        let mut offline = Offline::from_index(kept());
        let key = offline.index.albums[0].tracks[0].part_key.clone();
        std::fs::write(file.path(), b"original!").unwrap();
        assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 0)));
        for bad in [b"original".as_slice(), b"modified!"] {
            std::fs::write(file.path(), bad).unwrap();
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 1)));
            let saved = serde_json::to_vec(&offline.index).unwrap();
            offline = Offline::from_index(serde_json::from_slice(&saved).unwrap());
            assert!(!usable(file.path(), offline.index.receipts.get(&key)));
            assert!(offline.queue.is_empty());
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((false, 1)));
            std::fs::write(file.path(), b"original!").unwrap();
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 0)));
            assert!(usable(file.path(), offline.index.receipts.get(&key)));
        }
    }

    #[test]
    fn read_error_blocks_playback_and_retry_skips_only_healthy_files() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"original!").unwrap();
        let mut offline = Offline::from_index(kept());
        let mut other = offline.index.albums[0].clone();
        other.key = "b".into();
        other.tracks[0].part_key = "/library/parts/2/b.flac".into();
        offline.index.albums.push(other);
        let key = offline.index.albums[0].tracks[0].part_key.clone();
        let scan = || check_files(std::iter::once(Some(file.path().to_owned())));
        for _ in 0..2 {
            let failed = FileCheck(vec![Err(std::io::Error::from_raw_os_error(5))]); // EIO
            assert_eq!(offline.apply_checks(0, vec![(0, failed), (1, scan())]), Some((true, 1)));
            assert!(!usable(file.path(), offline.index.receipts.get(&key)));
            assert!(offline.index.albums[0].failed.is_some());
            assert!(offline.index.albums[1].complete);
            assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 0)));
            assert!(usable(file.path(), offline.index.receipts.get(&key)));
        }
    }

    #[test]
    fn queued_download_can_be_checked_offline_and_recovered() {
        let mut index = kept();
        index.albums[0].complete = false;
        let mut offline = Offline::from_index(index);
        assert!(offline.can_scan());
        assert_eq!(offline.queue.len(), 1);
        offline.apply_checks(0, vec![(0, FileCheck(vec![Ok(None)]))]).unwrap();
        let mut offline = Offline::from_index(offline.index);
        assert_eq!(offline.queue.len(), 1);
        let restored = FileCheck(vec![Ok(Some(Receipt { bytes: 9, sha256: "test".into(), damaged: false }))]);
        assert_eq!(offline.apply_checks(0, vec![(0, restored)]), Some((true, 0)));
        assert!(offline.queue.is_empty());
    }

    #[test]
    fn check_counts_bytes_and_ignores_stale_results() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"music").unwrap();
        let scan = || check_files(std::iter::once(Some(file.path().to_owned())));
        let mut offline = Offline::from_index(kept());
        assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((true, 0)));
        assert_eq!(offline.index.albums[0].bytes, 5);
        assert_eq!(offline.apply_checks(0, vec![(0, scan())]), Some((false, 0)));
        offline.index.albums.clear();
        offline.revision += 1;
        assert_eq!(offline.apply_checks(0, vec![(0, scan())]), None);
    }
}
