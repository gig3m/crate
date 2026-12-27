//! Catalog, search, metadata, listening history and sonic recommendations.
use super::{Album, Client, Envelope, Gain, HubEnvelope, Meta, Track, client::urlencode};
use anyhow::Context as _;
use futures_util::{Stream, StreamExt, stream};
use crate::providers::external;

#[derive(Clone, Debug)]
pub struct SearchHit {
    /// "artist" | "album" | "track"
    pub kind: String,
    pub rating_key: String,
    pub title: String,
    pub subtitle: String,
    /// Album key for a track, artist key for an album.
    pub parent_key: String,
    pub thumb: String,
}

/// Album page details beyond what the library list carries.
#[derive(Clone, Debug, Default)]
pub struct AlbumDetail {
    pub summary: String,
    pub genres: Vec<String>,
    pub styles: Vec<String>,
    pub moods: Vec<String>,
    pub studio: String,
    /// originallyAvailableAt, e.g. 2016-02-19.
    pub released: String,
    pub added_at: i64,
    /// Your rating, 0–10.
    pub rating: Option<f32>,
    /// UltraBlur corner colors: top-left, top-right, bottom-right, bottom-left.
    pub blur: Option<[u32; 4]>,
    /// e.g. "FLAC 24/96", from the first track.
    pub format: String,
    /// Integrated album loudness in LUFS (ReplayGain 2 reference −18 minus album gain).
    pub lufs: Option<f32>,
    /// Track rating key -> (plays, your rating 0–10).
    pub stats: std::collections::HashMap<String, (u64, Option<f32>)>,
}

#[derive(Clone, Debug, Default)]
pub struct TrackDetail {
    pub levels: Vec<f32>,
    pub file: String,
    pub codec: String,
    pub bitrate: Option<u64>,
    pub plays: u64,
    pub last_viewed: i64,
    pub added: i64,
    pub rating: Option<f32>,
    pub moods: Vec<String>,
    /// Integrated loudness (LUFS) and ReplayGain-style track gain (dB).
    pub loudness: Option<f32>,
    pub gain: Option<f32>,
    /// (start ms, line); empty when the track has no timed lyrics.
    pub lyrics: Vec<(u64, String)>,
    pub lyrics_by: String,
}

/// The canvas's card format: bit depth/kHz for hi-res ("24/96", "24/44.1"),
/// DSD by its multiple of 44.1 kHz ("DSD64"), otherwise the codec ("FLAC", "MP3").
pub fn short_format(codec: &str, bit_depth: Option<u64>, rate: Option<u64>) -> String {
    let codec = codec.to_ascii_lowercase();
    let rate = rate.unwrap_or(0);
    if codec.starts_with("dsd") {
        // Only a native DSD bit rate names the multiple unambiguously; reported
        // PCM-equivalent rates differ by convention (/8, /16, /32).
        return if rate >= 2_822_400 && rate.is_multiple_of(44_100) { format!("DSD{}", rate / 44_100) } else { "DSD".into() };
    }
    match bit_depth {
        Some(b) if rate > 0 && (b > 16 || rate > 48_000) => {
            let khz =
                if rate.is_multiple_of(1000) { format!("{}", rate / 1000) } else { format!("{}", (rate as f64 / 100.0).floor() / 10.0) };
            format!("{b}/{khz}")
        }
        _ => codec.to_uppercase(),
    }
}

/// `[mm:ss.xx]text` lines; tags like `[au:...]` are skipped.
pub fn parse_lrc(text: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut stamps = Vec::new();
        while let Some(r) = rest.strip_prefix('[') {
            let Some(end) = r.find(']') else { break };
            let tag = &r[..end];
            if let Some((mm, ss)) = tag.split_once(':')
                && let (Ok(m), Ok(s)) = (mm.parse::<u64>(), ss.parse::<f64>())
            {
                stamps.push(m * 60_000 + (s * 1000.0).round() as u64);
            }
            rest = &r[end + 1..];
        }
        for t in stamps {
            out.push((t, rest.trim().to_string()));
        }
    }
    out.sort_by_key(|l| l.0);
    out
}

#[derive(Clone, Debug)]
pub struct HistoryItem {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_key: String,
    pub rating_key: String,
    pub viewed_at: i64,
    pub thumb: String,
}

#[derive(Clone, Debug, Default)]
pub struct ArtistInfo {
    pub title: String,
    pub summary: String,
    pub thumb: String,
    /// Most-played tracks in this library: (track, album key, album title, plays).
    pub popular: Vec<(Track, String, String, u64)>,
    pub genres: Vec<String>,
    /// Plex's similar-artist names (from metadata, not sonic analysis).
    pub similar: Vec<String>,
    pub blur: Option<[u32; 4]>,
    pub plays: u64,
}

// Only unpaged album listings require completeness. Other Plex responses
// intentionally contain a subset of the available metadata.
#[derive(serde::Deserialize)]
struct ListingEnvelope<T> {
    #[serde(rename = "MediaContainer")]
    listing: Listing<T>,
}

#[derive(serde::Deserialize)]
struct Listing<T> {
    #[serde(rename = "Metadata")]
    metadata: Option<Vec<T>>,
    size: Option<serde_json::Value>,
    #[serde(rename = "totalSize")]
    total: Option<serde_json::Value>,
    offset: Option<serde_json::Value>,
}

fn complete_listing(bytes: &[u8]) -> anyhow::Result<Vec<Meta>> {
    checked_listing(bytes, |m: &Meta| &m.rating_key)
}

fn listing_keys(bytes: &[u8]) -> anyhow::Result<Vec<String>> {
    // A sort or filter only needs the keys. Still require a valid title,
    // borrowing it from the response whenever it contains no JSON escapes.
    #[derive(serde::Deserialize)]
    struct Key<'a> {
        #[serde(rename = "ratingKey")]
        key: String,
        #[serde(rename = "title", borrow)]
        _title: std::borrow::Cow<'a, str>,
    }
    let rows = checked_listing(bytes, |row: &Key| &row.key)?;
    Ok(rows.into_iter().map(|row| row.key).collect())
}

fn checked_listing<'a, T: serde::Deserialize<'a>>(bytes: &'a [u8], key: fn(&T) -> &str) -> anyhow::Result<Vec<T>> {
    fn count(value: serde_json::Value) -> anyhow::Result<u64> {
        value.as_u64().or_else(|| value.as_str()?.parse().ok()).context("invalid album count or offset")
    }
    let ListingEnvelope { listing } = serde_json::from_slice::<ListingEnvelope<T>>(bytes)?;
    let size = listing.size.map(count).transpose()?;
    let total = listing.total.map(count).transpose()?;
    let offset = listing.offset.map(count).transpose()?.unwrap_or(0);
    anyhow::ensure!(offset == 0, "album list starts at offset {offset}");
    // Plex can omit Metadata for an explicitly empty result.
    anyhow::ensure!(listing.metadata.is_some() || size == Some(0) || total == Some(0), "missing album list");
    let albums = listing.metadata.unwrap_or_default();
    for expected in [size, total].into_iter().flatten() {
        anyhow::ensure!(expected == albums.len() as u64, "expected {expected} albums, got {}", albums.len());
    }
    let mut keys = std::collections::HashSet::with_capacity(albums.len());
    for album in &albums {
        let id = key(album);
        anyhow::ensure!(!id.trim().is_empty() && keys.insert(id), "missing or duplicate album key");
    }
    Ok(albums)
}

fn blur_colors(metadata: &serde_json::Value) -> Option<[u32; 4]> {
    let hex = |k: &str| u32::from_str_radix(metadata["UltraBlurColors"][k].as_str()?, 16).ok();
    Some([hex("topLeft")?, hex("topRight")?, hex("bottomRight")?, hex("bottomLeft")?])
}

impl Client {
    async fn album_listing<T>(
        &self, section: &str, filter: &str, decode: fn(&[u8]) -> anyhow::Result<Vec<T>>,
    ) -> anyhow::Result<Vec<T>> {
        // The whole library in one response: several MB, so a slow remote link gets five minutes.
        let res = self.get_within(&format!("/library/sections/{section}/all?type=9&{filter}"), std::time::Duration::from_secs(300)).await?;
        anyhow::ensure!(res.status() == reqwest::StatusCode::OK, "unexpected album response: {}", res.status());
        decode(&res.bytes().await?).context("decoding album listing")
    }

    pub async fn albums(&self, section: &str) -> anyhow::Result<Vec<Album>> {
        Ok(self.album_listing(section, "sort=addedAt:desc", complete_listing).await?.into_iter().map(Meta::into_album).collect())
    }

    /// Album rating keys matching a library filter, e.g. `decade=1990` or `mood=17889`.
    pub async fn plex_album_keys_where(&self, section: &str, filter: &str) -> anyhow::Result<Vec<String>> {
        self.album_listing(section, filter, listing_keys).await
    }

    pub async fn tracks(&self, album_key: &str) -> anyhow::Result<Vec<Track>> {
        if external(album_key) { return self.library()?.tracks(album_key); }
        let env: Envelope = self.get(&format!("/library/metadata/{album_key}/children")).await?.json().await.context("decoding tracks")?;
        Ok(env.mc.metadata.into_iter().filter_map(Meta::into_track).collect())
    }

    /// Read a selection without serializing every network round trip. The
    /// stream yields one result per input key, in pick order, including failures.
    pub(crate) async fn selected_tracks(&self, keys: Vec<String>) -> Vec<anyhow::Result<Vec<Track>>> {
        stream::iter(keys)
            .map(|key| async move { self.tracks(&key).await })
            .buffered(8)
            .collect()
            .await
    }

    pub async fn plex_search(&self, query: &str, section: &str) -> anyhow::Result<Vec<SearchHit>> {
        let q = urlencode(query);
        let env: HubEnvelope =
            self.get(&format!("/hubs/search?query={q}&sectionId={section}&limit=8")).await?.json().await.context("decoding search")?;
        let mut out = Vec::new();
        // Order: artists, albums, tracks. Plex mixes in other libraries; keep music only.
        for want in ["artist", "album", "track"] {
            for h in env.mc.hubs.iter().filter(|h| h.kind == want) {
                for m in &h.metadata {
                    let in_section = m.section.as_ref().map(|v| v.to_string().trim_matches('"') == section).unwrap_or(true);
                    if !in_section {
                        continue;
                    }
                    let subtitle = match want {
                        "artist" => "Artist".to_string(),
                        "album" => format!("Album · {}", m.parent_title),
                        _ => format!("{} · {}", m.grandparent_title, m.parent_title),
                    };
                    out.push(SearchHit {
                        kind: want.into(),
                        rating_key: m.rating_key.clone(),
                        title: m.title.clone(),
                        subtitle,
                        parent_key: m.parent_rating_key.clone(),
                        thumb: m.thumb.clone().unwrap_or_default(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Edition facts for album pages: (album key, track count, card format).
    /// Track counts come only with per-album metadata (not the library list).
    pub async fn edition_info(&self, keys: Vec<String>) -> anyhow::Result<Vec<(String, u32, String)>> {
        if keys.iter().any(|k| external(k)) {
            let index = self.sources.as_ref().map(|lib| lib.index());
            let mut out = Vec::with_capacity(keys.len());
            for key in keys {
                let (count, format) = if external(&key) {
                    index.as_ref().map(|i| i.edition_info(&key)).unwrap_or_default()
                } else {
                    let tracks = self.tracks(&key).await.unwrap_or_default();
                    (tracks.len() as u32, self.album_format_short(&key).await.unwrap_or_default())
                };
                out.push((key, count, format));
            }
            return Ok(out);
        }
        let metadata = async {
            self.get(&format!("/library/metadata/{}", keys.join(","))).await?.json::<serde_json::Value>().await.context("editions")
        };
        let (v, formats) = tokio::try_join!(metadata, self.album_formats(keys.clone()))?;
        let counts: std::collections::HashMap<String, u32> = v["MediaContainer"]["Metadata"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["ratingKey"].as_str()?.to_string(), m["leafCount"].as_u64().unwrap_or(0) as u32)))
            .collect();
        let formats: std::collections::HashMap<_, _> = formats.into_iter().collect();
        Ok(keys
            .into_iter()
            .map(|k| (k.clone(), counts.get(&k).copied().unwrap_or(0), formats.get(&k).cloned().unwrap_or_default()))
            .collect())
    }

    /// Card formats for these albums, as (album key, format), fetched
    /// concurrently after Home is up. Albums that don't answer within 10 s
    /// (or fail) are left out.
    pub async fn album_formats(&self, keys: Vec<String>) -> anyhow::Result<Vec<(String, String)>> {
        let mut set = tokio::task::JoinSet::new();
        for key in keys {
            let c = self.clone();
            set.spawn(async move {
                let f = c.album_format_short(&key).await;
                (key, f)
            });
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut out = Vec::new();
        while let Ok(Some(joined)) = tokio::time::timeout_at(deadline, set.join_next()).await {
            if let Ok((key, Ok(f))) = joined {
                out.push((key, f));
            }
        }
        set.abort_all();
        if std::env::var_os("CRATE_TRACE").is_some() {
            eprintln!("recent formats: {out:?}");
        }
        Ok(out)
    }

    // Bound the number of in-flight reads per operation. Yield batches in
    // input order, including failed batches, even when replies race.
    fn metadata_batches<'a, T: serde::de::DeserializeOwned + 'a>(
        &'a self, keys: &'a [String],
    ) -> impl Stream<Item = (&'a [String], anyhow::Result<T>)> {
        let requests = keys.chunks(50).map(move |chunk| async move {
            let read = async {
                let response = self.get(&format!("/library/metadata/{}", chunk.join(","))).await?;
                anyhow::Ok(response.json::<T>().await?)
            };
            (chunk, read.await)
        });
        stream::iter(requests).buffered(4)
    }

    /// Loudness analysis for these tracks, from batched metadata requests.
    /// Tracks Plex hasn't analyzed come back as `Gain::default()`.
    pub async fn track_gains(&self, keys: Vec<String>) -> anyhow::Result<Vec<(String, Gain)>> {
        let keys: Vec<_> = keys.into_iter().filter(|k| !external(k)).collect();
        let num = |v: &serde_json::Value| {
            v.as_str().and_then(|x| x.parse::<f32>().ok()).or(v.as_f64().map(|f| f as f32)).filter(|f| f.is_finite())
        };
        let mut out = Vec::with_capacity(keys.len());
        let mut batches = self.metadata_batches::<serde_json::Value>(&keys);
        while let Some((chunk, result)) = batches.next().await {
            // A failed batch loses only its own tracks (they play at unity).
            let v = match result {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[crate] loudness batch: {e:#}");
                    continue;
                }
            };
            let mut answered = std::collections::HashSet::with_capacity(chunk.len());
            for m in v["MediaContainer"]["Metadata"].as_array().into_iter().flatten() {
                let Some(key) = m["ratingKey"].as_str() else { continue };
                answered.insert(key);
                let streams = m["Media"][0]["Part"][0]["Stream"].as_array().map(Vec::as_slice).unwrap_or_default();
                let g = streams.iter().find(|s| s["streamType"].as_i64() == Some(2)).map(|a| Gain {
                    // Plex's per-track `gain` repeats the album's; derive the track's from its loudness.
                    track_db: num(&a["loudness"]).map(|l| -18.0 - l),
                    track_peak: num(&a["peak"]),
                    album_db: num(&a["albumGain"]),
                    album_peak: num(&a["albumPeak"]),
                });
                out.push((key.to_string(), g.unwrap_or_default()));
            }
            // Keys Plex didn't return (deleted, unknown) count as known-unanalyzed,
            // so they aren't refetched on every start.
            out.extend(chunk.iter().filter(|k| !answered.contains(k.as_str())).map(|k| (k.clone(), Gain::default())));
        }
        Ok(out)
    }

    /// An album's format, read from its first track's audio stream.
    pub async fn album_format_short(&self, album_key: &str) -> anyhow::Result<String> {
        if external(album_key) { return Ok(self.library()?.index().format(album_key)); }
        let env: serde_json::Value = self
            .get(&format!("/library/metadata/{album_key}/children?X-Plex-Container-Start=0&X-Plex-Container-Size=1"))
            .await?
            .json()
            .await
            .context("tracks")?;
        let first = env["MediaContainer"]["Metadata"][0]["ratingKey"].as_str().context("no tracks")?.to_string();
        let v: serde_json::Value = self.get(&format!("/library/metadata/{first}")).await?.json().await.context("track")?;
        let streams = v["MediaContainer"]["Metadata"][0]["Media"][0]["Part"][0]["Stream"].as_array().map(Vec::as_slice).unwrap_or_default();
        let st = streams.iter().find(|s| s["streamType"].as_i64() == Some(2)).context("no audio stream")?;
        Ok(short_format(st["codec"].as_str().unwrap_or_default(), st["bitDepth"].as_u64(), st["samplingRate"].as_u64()))
    }

    /// `n` random tracks matching a filter (`genre=..`, `mood=..`, `album.decade=..`).
    pub async fn random_tracks(&self, section: &str, filter: &str, n: usize) -> anyhow::Result<Vec<Track>> {
        let res = self.first_page(&format!("/library/sections/{section}/all?type=10&{filter}&sort=random"), n).send().await?;
        anyhow::ensure!(res.status().is_success(), "random tracks -> {}", res.status());
        let env: Envelope = res.json().await.context("random tracks")?;
        Ok(env.mc.metadata.into_iter().filter_map(Meta::into_track).collect())
    }

    /// Progress (percent) of the server's sonic analysis, if it's running.
    pub async fn sonic_progress(&self) -> anyhow::Result<Option<u32>> {
        let v: serde_json::Value = self.get("/activities").await?.json().await.context("activities")?;
        Ok(v["MediaContainer"]["Activity"]
            .as_array()
            .and_then(|a| a.iter().find(|x| x["type"].as_str() == Some("media.generate.music.analysis")))
            .and_then(|x| x["progress"].as_u64())
            .map(|p| p as u32))
    }

    /// Recent plays from every client: (title, artist, album title, album key,
    /// track key, viewed at, album cover).
    /// Ratings (0–10, None unrated) of these tracks, for lists whose
    /// listing doesn't carry them (history), 50 keys per request. A chunk
    /// that fails is skipped (and logged); keys a reply leaves out (gone
    /// from the library) count as unrated.
    pub async fn ratings(&self, keys: Vec<String>) -> anyhow::Result<Vec<(String, Option<f32>)>> {
        let (extras, keys): (Vec<_>, Vec<_>) = keys.into_iter().partition(|k| external(k));
        let mut out = Vec::new();
        for key in extras {
            let rating = self.library()?.rating(&key)?;
            out.push((key, rating));
        }
        let mut last_err = None;
        let mut batches = self.metadata_batches::<Envelope>(&keys);
        while let Some((chunk, result)) = batches.next().await {
            match result {
                Ok(env) => {
                    let got: Vec<(String, Option<f32>)> = env.mc.metadata.into_iter().map(|m| (m.rating_key, m.user_rating)).collect();
                    out.extend(chunk.iter().filter(|k| !got.iter().any(|(g, _)| g == *k)).map(|k| (k.clone(), None)));
                    out.extend(got);
                }
                Err(e) => {
                    eprintln!("[crate] ratings for {} tracks: {e:#}", chunk.len());
                    last_err = Some(e);
                }
            }
        }
        match last_err {
            Some(e) if out.is_empty() => Err(e.context("ratings")),
            _ => Ok(out),
        }
    }

    pub async fn plex_history(&self, section: &str, n: usize) -> anyhow::Result<Vec<HistoryItem>> {
        let res = self.first_page(&format!("/status/sessions/history/all?librarySectionID={section}&sort=viewedAt:desc"), n).send().await?;
        anyhow::ensure!(res.status().is_success(), "history -> {}", res.status());
        let v: serde_json::Value = res.json().await.context("history")?;
        Ok(v["MediaContainer"]["Metadata"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|m| HistoryItem {
                        title: m["title"].as_str().unwrap_or_default().into(),
                        artist: m["grandparentTitle"].as_str().unwrap_or_default().into(),
                        album: m["parentTitle"].as_str().unwrap_or_default().into(),
                        album_key: m["parentKey"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default().into(),
                        rating_key: m["ratingKey"].as_str().unwrap_or_default().into(),
                        viewed_at: m["viewedAt"].as_i64().unwrap_or(0),
                        thumb: m["parentThumb"].as_str().unwrap_or_default().into(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The library's most played tracks with their play counts.
    pub async fn plex_top_tracks(&self, section: &str, n: usize) -> anyhow::Result<Vec<(Track, u64)>> {
        let res = self.first_page(&format!("/library/sections/{section}/all?type=10&sort=viewCount:desc"), n).send().await?;
        anyhow::ensure!(res.status().is_success(), "top tracks -> {}", res.status());
        let env: Envelope = res.json().await.context("top tracks")?;
        Ok(env
            .mc
            .metadata
            .into_iter()
            .filter_map(|m| {
                let plays = m.view_count.unwrap_or(0);
                Some((m.into_track()?, plays))
            })
            .filter(|(_, p)| *p > 0)
            .collect())
    }

    /// An artist's albums by kind, from the library's Format (EP, Single) and
    /// Subformat (Live) tags: (singles & EPs, live) as album keys.
    pub async fn artist_album_kinds(
        &self,
        section: &str,
        artist_key: &str,
    ) -> anyhow::Result<(std::collections::HashSet<String>, std::collections::HashSet<String>)> {
        if external(artist_key) { return Ok(Default::default()); }
        let fp = format!("/library/sections/{section}/format?type=9");
        let sp = format!("/library/sections/{section}/subformat?type=9");
        let (formats, subformats) = tokio::join!(self.directory(&fp), self.directory(&sp));
        let pick = |dir: &[(String, String)], names: &[&str]| -> Vec<String> {
            dir.iter().filter(|(_, t)| names.contains(&t.as_str())).map(|(k, _)| k.clone()).collect()
        };
        // Errors propagate: a failed lookup must not be cached as "no EPs".
        let small = pick(&formats?, &["EP", "Single"]);
        let live = pick(&subformats?, &["Live"]);
        let keys = |filter: String| async move {
            if filter.is_empty() {
                return Ok::<_, anyhow::Error>(std::collections::HashSet::new());
            }
            // These tags belong to a Plex artist. No local sort or listening
            // history is needed to classify its albums.
            Ok(self.plex_album_keys_where(section, &format!("artist.id={artist_key}&{filter}")).await?.into_iter().collect())
        };
        let small_f = if small.is_empty() { String::new() } else { format!("format={}", small.join(",")) };
        let live_f = if live.is_empty() { String::new() } else { format!("subformat={}", live.join(",")) };
        let (a, b) = tokio::join!(keys(small_f), keys(live_f));
        Ok((a?, b?))
    }

    /// Sonically nearest items to a track, album or artist (needs the
    /// server's sonic analysis). Distances run 0 (same) upward.
    async fn nearest_meta(&self, key: &str, limit: usize) -> anyhow::Result<Vec<Meta>> {
        let env: Envelope =
            self.get(&format!("/library/metadata/{key}/nearest?limit={limit}&maxDistance=0.3")).await?.json().await.context("nearest")?;
        Ok(env.mc.metadata)
    }

    pub async fn nearest_tracks(&self, key: &str, limit: usize) -> anyhow::Result<Vec<Track>> {
        if external(key) { return Ok(Vec::new()); }
        Ok(self.nearest_meta(key, limit).await?.into_iter().filter_map(Meta::into_track).collect())
    }

    pub async fn nearest_albums(&self, key: &str, limit: usize) -> anyhow::Result<Vec<Album>> {
        if external(key) { return Ok(Vec::new()); }
        Ok(self.nearest_meta(key, limit).await?.into_iter().map(Meta::into_album).collect())
    }

    /// (artist key, name, photo)
    pub async fn nearest_artists(&self, key: &str, limit: usize) -> anyhow::Result<Vec<(String, String, String)>> {
        if external(key) { return Ok(Vec::new()); }
        Ok(self.nearest_meta(key, limit).await?.into_iter().map(|m| (m.rating_key, m.title, m.thumb.unwrap_or_default())).collect())
    }

    /// Sonic Adventure: a path of tracks from `start` to `end`, step by sonic step.
    pub async fn sonic_path(&self, section: &str, start: &str, end: &str) -> anyhow::Result<Vec<Track>> {
        anyhow::ensure!(!external(start) && !external(end), "Sonic paths need two Plex tracks");
        let env: Envelope = self
            .get(&format!("/library/sections/{section}/computePath?startID={start}&endID={end}"))
            .await?
            .json()
            .await
            .context("sonic path")?;
        Ok(env.mc.metadata.into_iter().filter_map(Meta::into_track).collect())
    }

    /// Another sonic path between the same tracks. Plex's computePath is
    /// deterministic, so this detours through a waypoint: a track sonically
    /// near the middle of `current` that isn't on it, joining start→waypoint
    /// and waypoint→end. Errs if no waypoint gives a path.
    pub async fn sonic_path_reroll(&self, section: &str, start: &str, end: &str, current: Vec<String>) -> anyhow::Result<Vec<Track>> {
        anyhow::ensure!(current.len() >= 3, "path too short to reroll");
        let mid = current[current.len() / 2].clone();
        let mut near: Vec<Track> = self.nearest_tracks(&mid, 40).await?.into_iter().filter(|t| !current.contains(&t.rating_key)).collect();
        anyhow::ensure!(!near.is_empty(), "nothing near the path to detour through");
        crate::shuffle(&mut near);
        let mut last_err = None;
        for w in near.iter().take(3) {
            let (a, b) = tokio::join!(self.sonic_path(section, start, &w.rating_key), self.sonic_path(section, &w.rating_key, end));
            let (a, b) = match (a, b) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(e), _) | (_, Err(e)) => {
                    last_err = Some(e);
                    continue;
                }
            };
            if a.is_empty() || b.is_empty() {
                continue;
            }
            let mut seen = std::collections::HashSet::new();
            let path: Vec<Track> = a.into_iter().chain(b).filter(|t| seen.insert(t.rating_key.clone())).collect();
            if path.first().is_some_and(|t| t.rating_key == start) && path.last().is_some_and(|t| t.rating_key == end) {
                return Ok(path);
            }
        }
        match last_err {
            Some(e) => Err(e.context("no other path found")),
            None => anyhow::bail!("no other path found"),
        }
    }

    /// The player only needs the album header, not its tracks or audio format.
    pub(crate) async fn album_colors(&self, key: &str) -> anyhow::Result<Option<[u32; 4]>> {
        let meta: serde_json::Value = self.get(&format!("/library/metadata/{key}")).await?.json().await?;
        Ok(blur_colors(&meta["MediaContainer"]["Metadata"][0]))
    }

    pub async fn album_detail(&self, key: &str) -> anyhow::Result<AlbumDetail> {
        if external(key) { return self.library()?.album_detail(key); }
        let (mp, kp) = (format!("/library/metadata/{key}"), format!("/library/metadata/{key}/children"));
        let (meta, kids) = tokio::join!(self.get(&mp), self.get(&kp));
        let meta: serde_json::Value = meta?.json().await.context("album")?;
        let kids: serde_json::Value = kids?.json().await.context("album tracks")?;
        let m = &meta["MediaContainer"]["Metadata"][0];
        let tags = |k: &str| -> Vec<String> {
            m[k].as_array().map(|a| a.iter().filter_map(|t| t["tag"].as_str().map(String::from)).collect()).unwrap_or_default()
        };
        let blur = blur_colors(m);
        let tracks = kids["MediaContainer"]["Metadata"].as_array().map(Vec::as_slice).unwrap_or_default();
        let stats = tracks
            .iter()
            .filter_map(|t| {
                Some((
                    t["ratingKey"].as_str()?.to_string(),
                    (t["viewCount"].as_u64().unwrap_or(0), super::rating_value(&t["userRating"])),
                ))
            })
            .collect();
        let mut d = AlbumDetail {
            summary: m["summary"].as_str().unwrap_or_default().replace("\\&", "&"),
            genres: tags("Genre"),
            styles: tags("Style"),
            moods: tags("Mood"),
            studio: m["studio"].as_str().unwrap_or_default().to_string(),
            released: m["originallyAvailableAt"].as_str().unwrap_or_default().to_string(),
            added_at: m["addedAt"].as_i64().unwrap_or(0),
            rating: super::rating_value(&m["userRating"]),
            blur,
            stats,
            ..Default::default()
        };
        // Format and loudness from the first track's audio stream.
        if let Some(first) = tracks.first().and_then(|t| t["ratingKey"].as_str()) {
            let v: serde_json::Value = self.get(&format!("/library/metadata/{first}")).await?.json().await.context("track")?;
            let streams = v["MediaContainer"]["Metadata"][0]["Media"][0]["Part"][0]["Stream"].as_array().map(Vec::as_slice).unwrap_or_default();
            if let Some(st) = streams.iter().find(|s| s["streamType"].as_i64() == Some(2)) {
                let codec = st["codec"].as_str().unwrap_or_default().to_uppercase();
                let rate = st["samplingRate"].as_u64().unwrap_or(0);
                let khz = if rate % 1000 == 0 { format!("{}", rate / 1000) } else { format!("{:.1}", rate as f64 / 1000.0) };
                d.format = match st["bitDepth"].as_u64() {
                    Some(b) => format!("{codec} {b}/{khz}"),
                    None => format!("{codec} {khz} kHz"),
                };
                d.lufs = st["albumGain"].as_str().and_then(|g| g.parse::<f32>().ok()).map(|g| -18.0 - g);
            }
        }
        Ok(d)
    }

    /// Everything Now Playing shows about one track: loudness envelope
    /// (0..1 over `points`), file, plays, loudness and timed lyrics.
    pub async fn track_detail(&self, rating_key: &str, points: usize) -> anyhow::Result<TrackDetail> {
        if external(rating_key) { return self.library()?.track_detail(rating_key); }
        let v: serde_json::Value = self.get(&format!("/library/metadata/{rating_key}")).await?.json().await.context("track")?;
        let m = &v["MediaContainer"]["Metadata"][0];
        let media = &m["Media"][0];
        let part = &media["Part"][0];
        let streams = part["Stream"].as_array().map(Vec::as_slice).unwrap_or_default();
        let audio = streams.iter().find(|s| s["streamType"].as_i64() == Some(2));
        let num = |s: &serde_json::Value, k: &str| s[k].as_str().and_then(|x| x.parse::<f32>().ok()).or(s[k].as_f64().map(|f| f as f32));
        let mut d = TrackDetail {
            file: part["file"].as_str().unwrap_or_default().to_string(),
            codec: media["audioCodec"].as_str().unwrap_or_default().to_uppercase(),
            bitrate: media["bitrate"].as_u64(),
            plays: m["viewCount"].as_u64().unwrap_or(0),
            last_viewed: m["lastViewedAt"].as_i64().unwrap_or(0),
            added: m["addedAt"].as_i64().unwrap_or(0),
            rating: super::rating_value(&m["userRating"]),
            moods: m["Mood"].as_array().map(|a| a.iter().filter_map(|t| t["tag"].as_str().map(String::from)).collect()).unwrap_or_default(),
            loudness: audio.and_then(|a| num(a, "loudness")),
            gain: audio.and_then(|a| num(a, "gain")),
            ..Default::default()
        };
        // Fetch both extras concurrently. Wait for both and keep either
        // result even if the other request fails.
        let levels = async {
            let id = audio?.get("id")?.as_i64()?;
            let res = self.get(&format!("/library/streams/{id}/levels?subsample={points}")).await.ok()?;
            let l = res.json::<serde_json::Value>().await.ok()?;
            let db: Vec<_> = l["MediaContainer"]["Level"].as_array()?.iter().filter_map(|x| x["v"].as_f64()).collect();
            let max = db.iter().copied().reduce(f64::max)?;
            // Show the top 24 dB of the track's own range.
            let floor = max - 24.0;
            Some(db.into_iter().map(|x| (((x - floor) / (max - floor)).clamp(0.0, 1.0)) as f32).collect())
        };
        let lyric = streams.iter().find(|s| s["streamType"].as_i64() == Some(4));
        let lyrics = async {
            let key = lyric?.get("key")?.as_str()?;
            let res = self.request(reqwest::Method::GET, key).send().await.ok()?;
            if !res.status().is_success() {
                return None;
            }
            Some(parse_lrc(&res.text().await.ok()?))
        };
        let (levels, lyrics) = tokio::join!(levels, lyrics);
        d.levels = levels.unwrap_or_default();
        if let Some(lines) = lyrics {
            d.lyrics = lines;
            d.lyrics_by = lyric.and_then(|s| s["provider"].as_str()).unwrap_or_default().to_string();
        }
        Ok(d)
    }

    /// Every track by the artist (up to 3000), album by album.
    pub async fn artist_tracks(&self, section: &str, key: &str) -> anyhow::Result<Vec<Track>> {
        if external(key) { return self.library()?.tracks(key); }
        let env: Envelope = self
            .get(&format!("/library/sections/{section}/all?type=10&artist.id={key}&sort=album.year,album.titleSort,index&X-Plex-Container-Start=0&X-Plex-Container-Size=3000"))
            .await?
            .json()
            .await
            .context("artist tracks")?;
        Ok(env.mc.metadata.into_iter().filter_map(Meta::into_track).collect())
    }

    pub async fn artist(&self, key: &str, section: &str) -> anyhow::Result<ArtistInfo> {
        if external(key) { return self.library()?.index().artist(key); }
        let metadata = async {
            let meta: serde_json::Value = self.get(&format!("/library/metadata/{key}")).await?.json().await.context("artist")?;
            anyhow::ensure!(meta["MediaContainer"]["Metadata"][0].is_object(), "no such artist");
            Ok(meta)
        };
        let tracks = async {
            let path = format!(
                "/library/sections/{section}/all?type=10&artist.id={key}&sort=viewCount:desc&X-Plex-Container-Start=0&X-Plex-Container-Size=10"
            );
            self.get(&path).await?.json::<Envelope>().await.context("artist tracks")
        };
        let (meta, top) = tokio::try_join!(metadata, tracks)?;
        let m = &meta["MediaContainer"]["Metadata"][0];
        let tags = |k: &str| -> Vec<String> {
            m[k].as_array().map(|a| a.iter().filter_map(|t| t["tag"].as_str().map(String::from)).collect()).unwrap_or_default()
        };
        let popular = top
            .mc
            .metadata
            .into_iter()
            .filter_map(|t| {
                let plays = t.view_count.unwrap_or(0);
                let (key, title) = (t.parent_rating_key.clone(), t.parent_title.clone());
                Some((t.into_track()?, key, title, plays))
            })
            .collect();
        Ok(ArtistInfo {
            title: m["title"].as_str().unwrap_or_default().to_string(),
            summary: m["summary"].as_str().unwrap_or_default().replace("\\&", "&"),
            thumb: m["thumb"].as_str().unwrap_or_default().to_string(),
            popular,
            genres: tags("Genre"),
            similar: tags("Similar"),
            blur: blur_colors(m),
            plays: m["viewCount"].as_u64().unwrap_or(0),
        })
    }

    /// Albums by other artists where this artist is credited on a track (the
    /// track artist, or "feat. <name>" in the title). Plex has no hub for
    /// this, so it comes from search, which matches track titles only (so in
    /// practice: "(feat. <name>)" credits). Best effort, up to 50 matches.
    pub async fn appears_on(&self, key: &str, name: &str, section: &str) -> anyhow::Result<Vec<String>> {
        if external(key) { return Ok(Vec::new()); }
        if name.trim().is_empty() {
            return Ok(Vec::new());
        }
        let v: serde_json::Value = self
            .get(&format!("/hubs/search?query={}&sectionId={section}&limit=50", urlencode(name)))
            .await?
            .json()
            .await
            .context("appears on")?;
        let lname = name.to_lowercase();
        let mut out: Vec<String> = Vec::new();
        for hub in v["MediaContainer"]["Hub"].as_array().into_iter().flatten().filter(|h| h["type"] == "track") {
            for t in hub["Metadata"].as_array().into_iter().flatten() {
                if t["grandparentRatingKey"].as_str() == Some(key) {
                    continue;
                }
                let credited = t["originalTitle"].as_str().is_some_and(|o| credit_has(&o.to_lowercase(), &lname))
                    || t["title"].as_str().is_some_and(|s| title_credits(s, &lname));
                if credited
                    && let Some(album) = t["parentRatingKey"].as_str()
                    && !out.iter().any(|a| a == album)
                {
                    out.push(album.to_string());
                }
            }
        }
        Ok(out)
    }

    /// Mix builder: each artist's most-played tracks, interleaved
    /// (this artist, then each similar one in turn). Fetched together; a
    /// similar artist that fails is skipped, the main one failing is an error.
    pub async fn artist_mix(&self, section: &str, keys: Vec<String>, per: usize) -> anyhow::Result<Vec<Track>> {
        if keys.iter().any(|k| external(k)) {
            let mut result = vec![];
            for key in keys {
                let mut tracks = self.artist_tracks(section, &key).await?;
                crate::shuffle(&mut tracks);
                result.extend(tracks.into_iter().take(per));
            }
            crate::shuffle(&mut result);
            return Ok(result);
        }
        let mut set = tokio::task::JoinSet::new();
        for (i, k) in keys.iter().enumerate() {
            let (c, k, section) = (self.clone(), k.clone(), section.to_string());
            set.spawn(async move {
                let r: anyhow::Result<Vec<Track>> = async {
                    let env: Envelope = c
                        .get(&format!("/library/sections/{section}/all?type=10&artist.id={k}&sort=viewCount:desc&X-Plex-Container-Start=0&X-Plex-Container-Size={per}"))
                        .await?
                        .json()
                        .await
                        .context("artist mix")?;
                    Ok(env.mc.metadata.into_iter().filter_map(Meta::into_track).take(per).collect())
                }
                .await;
                (i, r)
            });
        }
        let mut lists: Vec<Vec<Track>> = vec![Vec::new(); keys.len()];
        while let Some(joined) = set.join_next().await {
            let (i, r) = joined.map_err(|e| anyhow::anyhow!("artist mix: {e}"))?;
            match r {
                Ok(l) => lists[i] = l,
                Err(e) if i == 0 => return Err(e),
                Err(_) => {}
            }
        }
        let mut out = Vec::new();
        for i in 0..per {
            for l in &lists {
                if let Some(t) = l.get(i) {
                    out.push(t.clone());
                }
            }
        }
        Ok(out)
    }
}

/// `name` (lowercase) appears in `credit` (lowercase) as a whole credited
/// name: preceded by the start or a credit separator and followed by the end
/// or one. Works for names that contain separators themselves ("earth, wind
/// & fire", "ac/dc"), and checks every occurrence ("drakeo & drake").
fn credit_has(credit: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    const BEFORE: [&str; 13] = [", ", "& ", " and ", " x ", "/", "/ ", "; ", "(", "[", "feat. ", "feat ", "ft. ", "featuring "];
    const AFTER: [&str; 13] = [",", " & ", " and ", " x ", "/", " /", ";", ")", "]", " feat", " ft.", " with ", " - "];
    credit.match_indices(name).any(|(i, _)| {
        let (pre, post) = (&credit[..i], &credit[i + name.len()..]);
        let pre_ok = pre.trim_end().is_empty() || BEFORE.iter().any(|b| pre.ends_with(b)) || pre.ends_with("with ");
        let post_ok = post.trim().is_empty() || AFTER.iter().any(|a| post.starts_with(a));
        pre_ok && post_ok
    })
}

/// A title credits `name` (lowercase) as a guest: "(feat. Name)", "[ft. Name]",
/// "- feat. Name", the name anywhere in that credit list; a bare "with" only
/// inside brackets ("(with Name)"), since "Stay with Me" isn't a credit.
fn title_credits(title: &str, name: &str) -> bool {
    let t = title.to_lowercase();
    let mut starts = Vec::new();
    for f in ["feat. ", "feat ", "ft. ", "featuring "] {
        for (i, _) in t.match_indices(f) {
            // A word boundary before the marker ("defeat " isn't one).
            if i == 0 || t[..i].ends_with([' ', '(', '[', '-']) {
                starts.push(i + f.len());
            }
        }
    }
    for f in ["(with ", "[with "] {
        starts.extend(t.match_indices(f).map(|(i, _)| i + f.len()));
    }
    starts.into_iter().any(|start| {
        // The credit runs to a closing bracket or a " - " suffix.
        let tail = &t[start..];
        let end = [tail.find([')', ']']), tail.find(" - ")].into_iter().flatten().min().unwrap_or(tail.len());
        credit_has(&tail[..end], name)
    })
}

#[cfg(test)]
mod credit_tests {
    use super::{credit_has, title_credits};

    #[test]
    fn credits() {
        assert!(credit_has("jay-z & kanye west feat. frank ocean", "kanye west"));
        assert!(credit_has("earth, wind & fire", "earth, wind & fire"));
        assert!(credit_has("ac/dc", "ac/dc"));
        assert!(!credit_has("blair", "air"));
        assert!(!credit_has("drake bell", "drake"));
        assert!(credit_has("artist a / jon batiste", "jon batiste"));
        assert!(credit_has("jon batiste / artist b", "jon batiste"));
        assert!(credit_has("cory wong feat jon batiste", "jon batiste"));
        assert!(title_credits("Home (feat. Jon Batiste)", "jon batiste"));
        assert!(title_credits("Song (feat. A, B & Jon Batiste)", "jon batiste"));
        assert!(title_credits("September (feat. Earth, Wind & Fire)", "earth, wind & fire"));
        assert!(title_credits("Song (feat. Tyler, The Creator)", "tyler, the creator"));
        assert!(title_credits("Song (feat. Drakeo & Drake)", "drake"));
        assert!(title_credits("Song - feat. Common - Remastered", "common"));
        assert!(!title_credits("Track (feat. Drakeo the Ruler)", "drake"));
        assert!(!title_credits("Stay with Me", "me"));
        assert!(!title_credits("To Sir with Love", "love"));
        assert!(!title_credits("Defeat Me", "me"));
        assert!(title_credits("Glory (with Common)", "common"));
    }
}

#[cfg(test)]
mod format_tests {
    use super::short_format;

    #[test]
    fn card_formats() {
        assert_eq!(short_format("flac", Some(16), Some(44_100)), "FLAC");
        assert_eq!(short_format("flac", Some(24), Some(96_000)), "24/96");
        assert_eq!(short_format("flac", Some(24), Some(48_000)), "24/48");
        assert_eq!(short_format("alac", Some(24), Some(44_100)), "24/44.1");
        assert_eq!(short_format("mp3", None, Some(44_100)), "MP3");
        assert_eq!(short_format("dsd_lsbf_planar", Some(1), Some(2_822_400)), "DSD64");
        assert_eq!(short_format("dsd_msbf", None, Some(5_644_800)), "DSD128");
        // PCM-equivalent DSD rates are ambiguous across conventions.
        assert_eq!(short_format("dsd_msbf", None, Some(176_400)), "DSD");
        assert_eq!(short_format("dsd_lsbf", Some(1), Some(352_800)), "DSD");
        assert_eq!(short_format("flac", Some(24), None), "FLAC");
        assert_eq!(short_format("flac", Some(24), Some(22_050)), "24/22");
    }
}

#[cfg(test)]
mod listing_tests {
    use super::*;

    #[test]
    fn ambient_colors_require_four_valid_corners_in_display_order() {
        let mut header = serde_json::json!({"UltraBlurColors": {
            "topLeft":"000001", "topRight":"000002", "bottomLeft":"000003", "bottomRight":"00Ff00"
        }});
        assert_eq!(blur_colors(&header), Some([1, 2, 0xff00, 3]));
        header["UltraBlurColors"]["topRight"] = "invalid".into();
        assert_eq!(blur_colors(&header), None);
        assert_eq!(blur_colors(&serde_json::json!({})), None);
    }

    // Hold each group until every request has arrived, then reply in reverse.
    // Serial requests will time out rather than accidentally passing on a fast host.
    async fn reply_in_groups(
        listener: tokio::net::TcpListener,
        sizes: &[usize],
        reply: impl Fn(&str) -> (u16, &'static str),
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for &count in sizes {
            let mut replies = Vec::new();
            for _ in 0..count {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
                }
                let (code, body) = reply(head.split_whitespace().nth(1).unwrap());
                replies.push((reader.into_inner(), code, body));
            }
            for (mut stream, code, body) in replies.into_iter().rev() {
                let response = format!("HTTP/1.1 {code} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn string_ratings_agree_across_listings_and_refreshed_details() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(format!("http://{}", listener.local_addr().unwrap()), String::new());
        let server = reply_in_groups(listener, &[1, 2, 1, 1], |path| match path {
            "/library/metadata/1" => (200, r#"{"MediaContainer":{"Metadata":[{"userRating":"6"}]}}"#),
            "/library/metadata/1/children" => (200, r#"{"MediaContainer":{"Metadata":[
                {"ratingKey":"2","title":"Song","userRating":"8","Media":[{"Part":[{"key":"a"}]}]}
            ]}}"#),
            "/library/metadata/2" => (200, r#"{"MediaContainer":{"Metadata":[{"userRating":"8"}]}}"#),
            _ => panic!("unexpected request {path}"),
        });
        let requests = async {
            let tracks = client.tracks("1").await.unwrap();
            assert!(tracks[0].from_plex_listing);
            assert_eq!(tracks[0].rating, Some(8.0));
            let album = client.album_detail("1").await.unwrap();
            assert_eq!(album.stats["2"].1, tracks[0].rating);
            assert_eq!(album.rating, Some(6.0));
            assert_eq!(client.track_detail("2", 3).await.unwrap().rating, tracks[0].rating);
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, requests) }).await.unwrap();
    }

    #[tokio::test]
    async fn metadata_batches_overlap_and_keep_failures_separate_from_missing_tracks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(format!("http://{}", listener.local_addr().unwrap()), String::new());
        let server = reply_in_groups(listener, &[4, 1, 4, 1, 1], |path| {
            let ids = path.strip_prefix("/library/metadata/").unwrap();
            let first = ids.split(',').next().unwrap();
            assert_eq!(ids.split(',').count(), if first == "200" || first == "999" { 1 } else { 50 });
            match first {
                "0" => (200, r#"{"MediaContainer":{"Metadata":[{"ratingKey":"0","title":"A","userRating":"8",
                    "Media":[{"Part":[{"key":"a","Stream":[{"streamType":2,"loudness":"-13","peak":0.9}]}]}]}]}}"#),
                "50" | "999" => (503, ""),
                "100" => (200, r#"{"MediaContainer":{"Metadata":[]}}"#),
                "150" => (200, "malformed"),
                "200" => (200, r#"{"MediaContainer":{"Metadata":[{"ratingKey":"200","title":"Z","userRating":4}]}}"#),
                _ => panic!("unexpected request {path}"),
            }
        });
        let requests = async {
            let keys = || (0..201).map(|i| i.to_string()).collect();
            let gains = client.track_gains(keys()).await.unwrap();
            assert_eq!(gains.len(), 101);
            assert_eq!(gains[0].1.track_db, Some(-5.0));
            assert_eq!(gains[0].1.track_peak, Some(0.9));
            assert_eq!(gains[50], ("100".into(), Gain::default()));
            assert_eq!(gains[100], ("200".into(), Gain::default()));
            let ratings = client.ratings(keys()).await.unwrap();
            assert_eq!(ratings.len(), 101);
            assert_eq!(ratings[49], ("0".into(), Some(8.0)));
            assert_eq!(ratings[50], ("100".into(), None));
            assert_eq!(ratings[100], ("200".into(), Some(4.0)));
            assert!(client.ratings(vec!["999".into()]).await.is_err());
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, requests) }).await.unwrap();
    }

    #[tokio::test]
    async fn edition_counts_and_formats_overlap_and_keep_the_requested_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(format!("http://{}", listener.local_addr().unwrap()), String::new());
        let server = reply_in_groups(listener, &[3, 1], |path| match path {
            "/library/metadata/2,1" => (200, r#"{"MediaContainer":{"Metadata":[{"ratingKey":"1","leafCount":7},{"ratingKey":"2","leafCount":9}]}}"#),
            p if p.starts_with("/library/metadata/2/children?") => (503, ""),
            p if p.starts_with("/library/metadata/1/children?") => (200, r#"{"MediaContainer":{"Metadata":[{"ratingKey":"8"}]}}"#),
            "/library/metadata/8" => (200, r#"{"MediaContainer":{"Metadata":[{"Media":[{"Part":[{"Stream":[{"streamType":2,"codec":"flac"}]}]}]}]}}"#),
            _ => panic!("unexpected request {path}"),
        });
        let requests = async {
            let facts = client.edition_info(vec!["2".into(), "1".into()]).await.unwrap();
            assert_eq!(facts, [("2".into(), 9, String::new()), ("1".into(), 7, "FLAC".into())]);
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, requests) }).await.unwrap();
    }

    #[tokio::test]
    async fn artist_requests_overlap_and_lyrics_survive_a_failed_waveform() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(format!("http://{}", listener.local_addr().unwrap()), String::new());
        let server = reply_in_groups(listener, &[2, 1, 2], |path| match path {
            "/library/metadata/1" => (200, r#"{"MediaContainer":{"Metadata":[{"title":"Band"}]}}"#),
            p if p.starts_with("/library/sections/3/all?type=10&artist.id=1&") => (200, r#"{"MediaContainer":{"Metadata":[]}}"#),
            "/library/metadata/2" => (200, r#"{"MediaContainer":{"Metadata":[{"Media":[{"Part":[{"Stream":[
                {"streamType":2,"id":5},{"streamType":4,"key":"/lyrics","provider":"Test"}
            ]}]}]}]}}"#),
            "/library/streams/5/levels?subsample=3" => (503, ""),
            "/lyrics" => (200, "[00:01.00]Example"),
            _ => panic!("unexpected request {path}"),
        });
        let requests = async {
            assert_eq!(client.artist("1", "3").await.unwrap().title, "Band");
            let detail = client.track_detail("2", 3).await.unwrap();
            assert!(detail.levels.is_empty());
            assert_eq!(detail.lyrics, [(1000, "Example".into())]);
            assert_eq!(detail.lyrics_by, "Test");
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(server, requests) }).await.unwrap();
    }

    #[test]
    fn incomplete_catalog_is_not_a_new_library() {
        for body in [
            r#"{}"#,
            r#"{"size":1}"#,
            r#"{"size":"invalid","Metadata":[]}"#,
            r#"{"size":0,"totalSize":1}"#,
            r#"{"size":2,"Metadata":[{"ratingKey":"1","title":"A"}]}"#,
            r#"{"totalSize":2,"size":1,"Metadata":[{"ratingKey":"1","title":"A"}]}"#,
            r#"{"offset":1,"Metadata":[{"ratingKey":"1","title":"A"}]}"#,
            r#"{"Metadata":[{"title":"missing key"}]}"#,
            r#"{"Metadata":[{"ratingKey":" ","title":"blank key"}]}"#,
            r#"{"Metadata":[{"ratingKey":"1"}]}"#,
            r#"{"Metadata":[{"ratingKey":"1","title":123}]}"#,
            r#"{"Metadata":[{"ratingKey":"1","title":"A"},{"ratingKey":"1","title":"B"}]}"#,
        ] {
            let bytes = format!(r#"{{"MediaContainer":{body}}}"#);
            assert!(complete_listing(bytes.as_bytes()).is_err(), "accepted {body}");
            assert!(listing_keys(bytes.as_bytes()).is_err(), "accepted order {body}");
        }
    }

    #[test]
    fn explicit_empty_and_complete_catalogs_are_valid() {
        for body in [r#"{"size":0}"#, r#"{"Metadata":[]}"#, r#"{"totalSize":"0"}"#] {
            let bytes = format!(r#"{{"MediaContainer":{body}}}"#);
            assert!(complete_listing(bytes.as_bytes()).unwrap().is_empty());
            assert!(listing_keys(bytes.as_bytes()).unwrap().is_empty());
        }
        let bytes = br#"{"MediaContainer":{"size":"1","totalSize":1,"offset":0,"Metadata":[{"ratingKey":"1","title":"New"}]}}"#;
        assert_eq!(complete_listing(bytes).unwrap()[0].title, "New");
        let bytes = br#"{"MediaContainer":{"Metadata":[{"ratingKey":"2","title":"A \"quote\""},{"ratingKey":"1","title":"B"}]}}"#;
        assert_eq!(listing_keys(bytes).unwrap(), ["2", "1"]);
    }
}
