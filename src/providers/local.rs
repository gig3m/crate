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

pub(super) fn scan(root: &Path, id: &str, old: &Index) -> Result<(Vec<Entry>, usize)> {
    ensure!(root.canonicalize()? == root && root.is_dir(), "Music folder unavailable");
    use std::os::unix::fs::MetadataExt;
    let root_id = || -> Result<_> {
        let meta = root.metadata()?;
        Ok((meta.dev(), meta.ino()))
    };
    let identity = root_id()?;
    let mut items = vec![];
    let mut unreadable = vec![];
    // A drive mounted under the music folder may disappear independently.
    // Keep its rows until its mount point is on a distinct device again.
    let mounts: HashSet<_> =
        old.entries.values().filter(|e| e.track.rating_key.starts_with(id)).filter_map(|e| e.mount.as_ref()).collect();
    for path in mounts {
        let mounted =
            path.metadata().ok().zip(path.parent().and_then(|p| p.metadata().ok())).is_some_and(|(m, p)| m.dev() != p.dev());
        if !mounted {
            unreadable.push(path.clone());
        }
    }
    let mut mount_cache = HashMap::new();
    for item in walkdir::WalkDir::new(root).sort_by_file_name() {
        let item = match item {
            Ok(item) => item,
            Err(e) if e.depth() > 0 && e.path().is_some() => {
                unreadable.push(e.path().unwrap().to_path_buf());
                eprintln!("[crate] keeping previous entries under unreadable path: {e}");
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if !item.file_type().is_file() {
            continue;
        }
        let path = item.into_path();
        if unreadable.iter().any(|prefix| path.starts_with(prefix)) {
            continue;
        }
        let codec = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        if !matches!(codec.as_str(), "wav" | "flac" | "mp3" | "m4a" | "m4b" | "mp4" | "ogg" | "oga" | "opus" | "aac") {
            continue;
        }
        let Some(name) = path.to_str() else { continue };
        let key = format!("{id}-t{}", hash(name));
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
        if let Some(e) = old.entries.get(&key).filter(|e| e.stamp == stamp) {
            let mut saved = e.clone();
            saved.mount = mount;
            items.push(saved);
            continue;
        }
        let (mut t, year, _, alac) = match read(&path, &codec) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[crate] skipping {} ({e})", path.display());
                if let Some(e) = old.entries.get(&key) {
                    items.push(e.clone())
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
            mount,
            album_favorite: None,
        });
    }
    ensure!(identity == root_id()?, "Music drive changed during scan");
    let mut seen: HashSet<_> = items.iter().map(|e| e.track.rating_key.clone()).collect();
    let overlap = seen.iter().any(|k| old.entries.contains_key(k));
    for e in old.entries.values().filter(|e| e.track.rating_key.starts_with(id)) {
        if e.root != Some(identity) && !overlap {
            anyhow::bail!("Music drive is not mounted")
        }
        if e.path.as_ref().is_some_and(|p| unreadable.iter().any(|prefix| p.starts_with(prefix)))
            && seen.insert(e.track.rating_key.clone())
        {
            items.push(e.clone());
        }
    }
    for e in &mut items {
        e.root = Some(identity);
    }
    Ok((items, unreadable.len()))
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
