use super::*;
use symphonia::core::{
    formats::{FormatOptions, TrackType, probe::Hint},
    io::MediaSourceStream,
    meta::{MetadataOptions, StandardTag as Tag},
};

fn read(path: &Path, codec: &str) -> Result<(Track, String, Option<Vec<u8>>, bool)> {
    let mut hint = Hint::new();
    hint.with_extension(codec);
    let stream = MediaSourceStream::new(Box::new(std::fs::File::open(path)?), Default::default());
    let mut reader =
        symphonia::default::get_probe().probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())?;
    let audio = reader.default_track(TrackType::Audio).context("No audio")?;
    let alac = matches!(&audio.codec_params, Some(symphonia::core::codecs::CodecParameters::Audio(params))
        if params.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_ALAC);
    let mut track = Track {
        duration_ms: audio
            .time_base
            .zip(audio.duration)
            .and_then(|(b, d)| b.calc_duration(d))
            .map_or(0, |t| t.as_millis().max(0) as u64),
        ..Default::default()
    };
    let mut year = String::new();
    let mut art = None;
    let mut meta = reader.metadata();
    while let Some(rev) = meta.current() {
        for tag in rev.media.tags.iter().chain(rev.per_track.iter().flat_map(|t| &t.metadata.tags)) {
            match &tag.std {
                Some(Tag::TrackTitle(v)) => track.title = v.to_string(),
                Some(Tag::Album(v)) => track.album_title = v.to_string(),
                Some(Tag::Artist(v)) => track.artist = v.to_string(),
                Some(Tag::AlbumArtist(v)) => track.album_artist = v.to_string(),
                Some(Tag::TrackNumber(v)) => track.track_no = *v as u32,
                Some(Tag::DiscNumber(v)) => track.disc = *v as u32,
                Some(Tag::RecordingDate(v) | Tag::ReleaseDate(v)) => year = v.chars().take(4).collect(),
                Some(Tag::RecordingYear(v) | Tag::ReleaseYear(v)) => year = v.to_string(),
                _ => {}
            }
        }
        if art.is_none() {
            art = rev
                .media
                .visuals
                .iter()
                .find(|v| v.data.len() <= 16 * 1024 * 1024 && (v.data.starts_with(&[255, 216]) || v.data.starts_with(b"\x89PNG")))
                .map(|v| v.data.to_vec());
        }
        if meta.pop().is_none() {
            break;
        }
    }
    let dir = path.parent().context("No album directory")?;
    if track.title.is_empty() {
        track.title = path.file_stem().unwrap_or_default().to_string_lossy().into();
    }
    if track.album_title.is_empty() {
        track.album_title = dir.file_name().unwrap_or_default().to_string_lossy().into();
    }
    if track.artist.is_empty() {
        track.artist = if track.album_artist.is_empty() { "Unknown artist".into() } else { track.album_artist.clone() };
    }
    if track.album_artist.is_empty() {
        track.album_artist = track.artist.clone();
    }
    Ok((track, year, art, alac))
}

pub(super) fn audio_path(path: &Path) -> bool {
    let codec = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    matches!(codec.as_str(), "wav" | "flac" | "mp3" | "m4a" | "m4b" | "mp4" | "ogg" | "oga" | "opus" | "aac")
}

fn track_key(id: &str, path: &Path) -> Option<String> {
    Some(format!("{id}-t{}", hash(path.to_str()?)))
}

// A file event only needs to inspect its own paths. Remember the directories
// that could have moved away and whether all tracks share a single drive.
pub(super) struct FolderIndex {
    pub(super) directories: HashSet<PathBuf>,
    pub(super) tracks: usize,
    root: Option<(u64, u64)>,
    registration: Option<String>,
    uniform: bool,
}

impl FolderIndex {
    pub(super) fn build(entries: &[Entry]) -> Self {
        let root = entries.first().and_then(|e| e.root);
        let registration = entries.first().and_then(|e| e.registration.clone());
        let mut directories = HashSet::new();
        let mut uniform = true;
        let mut last_parent = None;
        for e in entries {
            uniform &= e.root == root && e.registration == registration && e.mount.is_none();
            let Some(parent) = e.path.as_deref().and_then(Path::parent) else { continue };
            if last_parent == Some(parent.as_os_str()) {
                continue;
            }
            last_parent = Some(parent.as_os_str());
            for dir in parent.ancestors() {
                if directories.contains(dir) {
                    break;
                }
                directories.insert(dir.to_owned());
            }
        }
        Self { directories, tracks: entries.len(), root, registration, uniform }
    }
}

struct Scan<'a> {
    items: Vec<Entry>,
    kept: HashSet<&'a str>,
    skipped: HashSet<PathBuf>,
    selection: Option<HashSet<PathBuf>>,
}

pub(super) fn refresh(
    lib: &Library,
    root: &Path,
    id: &str,
    registration: Option<&str>,
    events: Option<watch::Changes>,
) -> Result<(bool, usize)> {
    let mut old = lib.index();
    let mut retried = false;
    let (changed, skipped, selection) = loop {
        let selection = events.as_ref().and_then(|changes| changes.paths(id, &old));
        if selection.as_ref().is_some_and(HashSet::is_empty) {
            return Ok((retried, lib.unavailable.lock().unwrap().get(id).map_or(0, HashSet::len)));
        }
        let Scan { items, kept, skipped, selection } = scan_inner(root, id, &old, registration, selection)?;
        let paths = selection.as_ref().map(|paths| paths.iter().filter_map(|p| track_key(id, p)).collect());
        let scope = MediaScope::Folder { previous: &old, kept, paths };
        if let Some(changed) = lib.write_media(id, items, scope)? {
            break (changed || retried, skipped, selection);
        }
        // Never publish an intermediate index. Retry once against just this
        // source, including the original event paths for moved directories.
        ensure!(!retried, "Music source changed again during scan. Refresh to retry");
        let source = lib.sources.iter().find(|p| p.id() == id).context("Music source changed")?;
        old = Arc::new(lib.read_index(std::slice::from_ref(source))?);
        retried = true;
    };
    // An event for one file can clear its warning, but cannot tell us
    // whether any other file or directory is now readable.
    let mut unavailable = lib.unavailable.lock().unwrap();
    let pending = unavailable.entry(id.to_owned()).or_default();
    if let Some(paths) = selection {
        pending.retain(|p| !paths.contains(p));
        pending.extend(skipped);
    } else {
        *pending = skipped;
    }
    Ok((changed, pending.len()))
}

#[cfg(test)]
pub(super) fn scan(root: &Path, id: &str, previous: &Index, registration: Option<&str>) -> Result<(Vec<Entry>, usize)> {
    let Scan { mut items, kept, skipped, .. } = scan_inner(root, id, previous, registration, None)?;
    items.extend(kept.into_iter().map(|key| previous.entries[key].clone()));
    Ok((items, skipped.len()))
}

fn scan_inner<'a>(
    root: &Path,
    id: &str,
    previous: &'a Index,
    registration: Option<&str>,
    selection: Option<HashSet<PathBuf>>,
) -> Result<Scan<'a>> {
    ensure!(root.canonicalize()? == root && root.is_dir(), "Music folder unavailable");
    use std::os::unix::fs::MetadataExt;
    let root_id = || -> Result<_> {
        let meta = root.metadata()?;
        Ok((meta.dev(), meta.ino()))
    };
    let identity = root_id()?;
    // Partial scans cannot vouch for a replacement drive or clear a mount warning.
    let folder = previous.folders.get(id);
    let same_drive = folder.is_some_and(|folder| {
        folder.tracks == 0 || (folder.uniform && folder.root == Some(identity) && folder.registration.as_deref() == registration)
    });
    let selection = selection.filter(|_| same_drive);
    // A new registration requests a clean scan even if the path is the
    // same. Do not discard a previous catalog for an empty mount point.
    let reset = !same_drive
        && previous.entries.values().any(|e| e.track.rating_key.starts_with(id) && e.registration.as_deref() != registration);
    let empty = Index::default();
    let old = if reset { &empty } else { previous };
    let selected = |p: &Path| selection.as_ref().is_none_or(|paths| paths.contains(p));
    let ancestors = selection.as_ref().map(|paths| paths.iter().flat_map(|p| p.ancestors()).collect::<HashSet<_>>());
    let mut items = vec![];
    let mut kept = HashSet::with_capacity(if selection.is_none() && !reset { folder.map_or(0, |f| f.tracks) } else { 0 });
    let mut kept_root = false;
    let mut unreadable = vec![];
    let mut damaged = HashMap::new();
    // A drive mounted under the music folder may disappear independently.
    // Keep its rows until its mount point is on a distinct device again.
    let mounted = |path: &Path| {
        path.metadata().ok().zip(path.parent().and_then(|p| p.metadata().ok())).is_some_and(|(m, p)| m.dev() != p.dev())
    };
    if !same_drive {
        let mounts: HashSet<_> =
            old.entries.values().filter(|e| e.track.rating_key.starts_with(id)).filter_map(|e| e.mount.as_ref()).collect();
        for path in mounts {
            if !mounted(path) {
                unreadable.push(path.clone());
            }
        }
    }
    let mut mount_cache = HashMap::new();
    // WalkDir sorts children before filter_entry can skip a sibling directory.
    // There is no ordering to preserve for a single-file notification.
    let walk = walkdir::WalkDir::new(root);
    let walk = if selection.as_ref().is_some_and(|paths| paths.len() == 1) { walk } else { walk.sort_by_file_name() };
    for item in walk.into_iter().filter_entry(|item| ancestors.as_ref().is_none_or(|paths| paths.contains(item.path()))) {
        let item = match item {
            Ok(item) => item,
            Err(e) if e.depth() > 0 && e.path().is_some() => {
                unreadable.push(e.path().unwrap().to_path_buf());
                eprintln!("[crate] keeping previous entries under unreadable path: {e}");
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !item.file_type().is_file() || !selected(item.path()) || !audio_path(item.path()) {
            continue;
        }
        let path = item.into_path();
        if unreadable.iter().any(|prefix| path.starts_with(prefix)) {
            continue;
        }
        let Some(key) = track_key(id, &path) else {
            continue;
        };
        let m = match path.metadata() {
            Ok(m) => m,
            Err(e) => {
                eprintln!("[crate] skipping {} ({e})", path.display());
                unreadable.push(path);
                continue;
            }
        };
        let mount = if m.dev() == identity.0 {
            None
        } else {
            let parent = path.parent().unwrap();
            Some(
                mount_cache
                    .entry(parent.to_owned())
                    .or_insert_with(|| {
                        let mut point = parent;
                        while let Some(next) = point.parent() {
                            if next == root || !next.metadata().is_ok_and(|meta| meta.dev() == m.dev()) {
                                break;
                            }
                            point = next;
                        }
                        point.to_owned()
                    })
                    .clone(),
            )
        };
        let stamp =
            m.modified()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() ^ ((m.len() as u128) << 64);
        if selection.is_none()
            && !reset
            && let Some(e) = previous.entries.get(&key).filter(|e| e.stamp == stamp)
        {
            if e.root == Some(identity) && e.mount == mount {
                ensure!(kept.insert(e.track.rating_key.as_str()), "Duplicate track in source");
                kept_root |= mount.is_none();
                continue;
            }
            let mut saved = e.clone();
            saved.mount = mount;
            items.push(saved);
            continue;
        }
        let codec = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        let (mut t, year, _, alac) = match read(&path, &codec) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[crate] skipping {} ({e})", path.display());
                // Files with a media extension can be sidecars or video.
                // Warn only when a known track has become unreadable.
                if previous.entries.contains_key(&key) {
                    damaged.insert(key, mount);
                }
                continue;
            }
        };
        let artist_key = format!("{id}-r{}", hash(&t.album_artist.to_lowercase()));
        t.album_key =
            format!("{id}-a{}", hash(&format!("{}\0{}\0{}", path.parent().unwrap().display(), artist_key, t.album_title)));
        t.rating_key = key.clone();
        t.part_key = format!("{key}.{codec}");
        t.thumb = format!("{key}-{stamp}");
        let codec = if alac { "alac".to_string() } else { codec };
        let added_at =
            m.created().or_else(|_| m.modified())?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
        items.push(Entry {
            track: t,
            artist_key,
            path: Some(path),
            year,
            stamp,
            codec,
            added_at,
            root: Some(identity),
            registration: registration.map(str::to_owned),
            mount,
            album_favorite: None,
        });
    }
    ensure!(identity == root_id()?, "Music drive changed during scan");
    ensure!(!reset || !items.is_empty(), "No readable music found in the replacement folder. Keeping the previous catalog");
    if same_drive && damaged.is_empty() && unreadable.is_empty() {
        return Ok(Scan { items, kept, selection, skipped: HashSet::new() });
    }
    let mut seen: HashSet<_> = items.iter().map(|e| e.track.rating_key.clone()).collect();
    // A nested volume can mount even when its parent drive is missing.
    // Only a track on the root filesystem can vouch for other root tracks.
    let overlap = !kept.is_empty() || seen.iter().any(|k| old.entries.contains_key(k));
    let root_overlap = kept_root || root_tracks_overlap(&items, old);
    for e in previous.entries.values().filter(|e| e.track.rating_key.starts_with(id)) {
        if !reset && e.root != Some(identity) && (!overlap || (e.mount.is_none() && !root_overlap)) {
            anyhow::bail!("Music drive unavailable or changed. Re-add this folder in Music sources to accept a new layout")
        }
        if (damaged.is_empty() && unreadable.is_empty()) || e.path.as_ref().is_some_and(|p| !selected(p)) {
            continue;
        }
        if (damaged.contains_key(&e.track.rating_key)
            || e.path.as_ref().is_some_and(|p| unreadable.iter().any(|prefix| p.starts_with(prefix))))
            && !kept.contains(e.track.rating_key.as_str())
            && seen.insert(e.track.rating_key.clone())
        {
            let mut saved = e.clone();
            if let Some(current) = damaged.get(&e.track.rating_key) {
                saved.mount = current.clone();
            } else if reset {
                saved.mount = saved.mount.filter(|path| mounted(path));
            }
            if reset {
                saved.registration = registration.map(str::to_owned);
            }
            items.push(saved);
        }
    }
    for e in &mut items {
        e.root = Some(identity);
    }
    unreadable.extend(damaged.keys().filter_map(|key| previous.entries.get(key)?.path.clone()));
    Ok(Scan { items, kept, selection, skipped: unreadable.into_iter().collect() })
}

pub(super) fn root_tracks_overlap(items: &[Entry], old: &Index) -> bool {
    items.iter().any(|e| {
        e.mount.is_none() && old.entries.get(&e.track.rating_key).is_some_and(|previous| previous.mount.is_none())
    })
}

pub(super) fn cover(entry: &Entry) -> Result<Vec<u8>> {
    let path = entry.path.as_ref().context("Missing file")?;
    let dir = path.parent().unwrap();
    for name in ["cover.jpg", "folder.jpg", "Cover.jpg", "Folder.jpg", "cover.png", "folder.png", "front.jpg"] {
        let p = dir.join(name);
        if p.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() <= 16 * 1024 * 1024) {
            return Ok(std::fs::read(p)?);
        }
    }
    read(path, path.extension().and_then(|e| e.to_str()).unwrap_or(&entry.codec))?.2.context("No cover")
}
