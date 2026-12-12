//! Home hubs, featured mixes and station playback.
use super::{Album, Client, Envelope, HubEnvelope, Meta, Playlist, Track, client::urlencode};
use anyhow::Context as _;

#[derive(Clone, Debug)]
pub struct HubItem {
    pub rating_key: String,
    pub title: String,
    pub subtitle: String,
    pub thumb: String,
    /// Plex key (a station's play URL, an album's children); used once stations play.
    #[allow(dead_code)]
    pub key: String,
    /// Short format for Recently Added cards ("24/96", "FLAC", "DSD64"); empty when unknown.
    pub format: String,
}

#[derive(Clone, Debug)]
pub struct HubRow {
    #[allow(dead_code)]
    pub id: String,
    pub title: String,
    /// "album" | "artist" | "station"
    pub kind: String,
    pub items: Vec<HubItem>,
}

/// Everything the shell and Home need at startup.
#[derive(Clone, Debug, Default)]
pub struct Home {
    pub retry: Option<String>,
    pub rows: Vec<HubRow>,
    pub playlists: Vec<Playlist>,
    pub server: String,
    /// Most recently played album and when (unix seconds).
    pub last_played: Option<(Album, i64)>,
    /// (filter value, label): moods albums carry (the album filters), moods
    /// tracks carry (radio), and a random six of the latter for Home (Plex
    /// gives no counts to rank by).
    pub moods: Vec<(String, String)>,
    pub radio_moods: Vec<(String, String)>,
    pub featured_moods: Vec<(String, String)>,
    /// The library section's own name (e.g. "Music").
    pub section_title: String,
    pub decades: Vec<(String, String)>,
    pub genres: Vec<(String, String)>,
    /// Mood mixes for "Mixes for you": (title, description, track filter,
    /// (thumb, album key) covers of albums with those moods).
    pub mixes: Vec<MoodMix>,
}

/// (title, description, track filter, (thumb, album key) covers).
pub type MoodMix = (String, String, String, Vec<(String, String)>);
impl Client {
    async fn last_played(&self, section: &str) -> anyhow::Result<Option<(Album, i64)>> {
        let env: Envelope = self
            .get(&format!("/library/sections/{section}/all?type=9&sort=lastViewedAt:desc&X-Plex-Container-Start=0&X-Plex-Container-Size=1"))
            .await?
            .json()
            .await
            .context("last played")?;
        Ok(env.mc.metadata.into_iter().next().and_then(|m| {
            let at = m.last_viewed_at?;
            Some((m.into_album(), at))
        }))
    }

    /// The music section's home hubs (recently played/added, stations, ...).
    pub async fn home_hubs(&self, section: &str) -> anyhow::Result<Vec<HubRow>> {
        let env: HubEnvelope =
            self.get(&format!("/hubs/sections/{section}?count=12&includeStations=1")).await?.json().await.context("decoding hubs")?;
        Ok(env
            .mc
            .hubs
            .into_iter()
            .filter(|h| matches!(h.kind.as_str(), "album" | "artist" | "station") && !h.metadata.is_empty())
            .map(|h| HubRow {
                id: h.id,
                title: h.title,
                kind: h.kind.clone(),
                items: h
                    .metadata
                    .into_iter()
                    .map(|m| HubItem {
                        subtitle: if h.kind == "album" { m.parent_title.clone() } else { String::new() },
                        rating_key: m.rating_key,
                        title: m.title,
                        thumb: m.thumb.unwrap_or_default(),
                        key: m.key,
                        format: String::new(),
                    })
                    .collect(),
            })
            .collect())
    }

    /// Four random covers of albums matching each mood mix's filter, in order
    /// (empty for a filter no album matches). Fetched after Home shows.
    pub async fn mix_covers(&self, section: &str, filters: Vec<String>) -> anyhow::Result<Vec<Vec<(String, String)>>> {
        let mut set = tokio::task::JoinSet::new();
        for (i, q) in filters.iter().enumerate() {
            let (c, q, section) = (self.clone(), q.clone(), section.to_string());
            set.spawn(async move {
                let r = c.first_page(&format!("/library/sections/{section}/all?type=9&{q}&sort=random"), 4).send().await;
                let covers: Vec<(String, String)> = match r {
                    Ok(r) => r
                        .json::<serde_json::Value>()
                        .await
                        .ok()
                        .and_then(|v| v["MediaContainer"]["Metadata"].as_array().cloned())
                        .unwrap_or_default()
                        .iter()
                        .take(4)
                        .filter_map(|m| Some((m["thumb"].as_str()?.to_string(), m["ratingKey"].as_str()?.to_string())))
                        .collect(),
                    Err(_) => Vec::new(),
                };
                (i, covers)
            });
        }
        let mut out = vec![Vec::new(); filters.len()];
        while let Some(joined) = set.join_next().await {
            if let Ok((i, covers)) = joined {
                out[i] = covers;
            }
        }
        Ok(out)
    }

    /// Start a station (or any library URI) as a Plex play queue. Creates a
    /// temporary queue on the server; it doesn't touch play counts.
    /// Returns (queue id, first window of tracks).
    pub async fn play_queue(&self, key: &str) -> anyhow::Result<(u64, Vec<Track>)> {
        let root: serde_json::Value = self.get("/").await?.json().await.context("server")?;
        let mid = root["MediaContainer"]["machineIdentifier"].as_str().unwrap_or_default();
        let uri = urlencode(&format!("server://{mid}/com.plexapp.plugins.library{key}"));
        let res = self
            .json_request(reqwest::Method::POST, &format!("/playQueues?type=audio&uri={uri}&repeat=0&own=1&includeChapters=0"))
            .send()
            .await?;
        anyhow::ensure!(res.status().is_success(), "playQueues -> {}", res.status());
        let env: Envelope = res.json().await.context("play queue")?;
        Ok((env.mc.id.unwrap_or(0), env.mc.metadata.into_iter().filter_map(Meta::into_track).collect()))
    }

    pub async fn plex_home(&self, section: &str) -> anyhow::Result<Home> {
        let (mood_path, decade_path, genre_path) = (
            format!("/library/sections/{section}/mood?type=9"),
            format!("/library/sections/{section}/decade"),
            format!("/library/sections/{section}/genre"),
        );
        let section_path = format!("/library/sections/{section}");
        // Moods on tracks (radio, mixes) differ from moods on albums (the
        // album filters): each list holds only moods something carries.
        let track_mood_path = format!("/library/sections/{section}/mood?type=10");
        let (rows, playlists, server, last, moods, decades, genres, section_meta, track_moods) = tokio::join!(
            self.home_hubs(section),
            self.plex_playlists(),
            self.server_name(),
            self.last_played(section),
            self.directory(&mood_path),
            self.directory(&decade_path),
            self.directory(&genre_path),
            self.get(&section_path),
            self.directory(&track_mood_path),
        );
        let track_moods = track_moods.unwrap_or_default();
        let section_title = match section_meta {
            Ok(r) => r.json::<serde_json::Value>().await.ok().and_then(|v| v["MediaContainer"]["title1"].as_str().map(String::from)),
            Err(_) => None,
        }
        .unwrap_or_else(|| "Library".into());
        let moods = moods.unwrap_or_default();
        // Mood mixes (canvas "Mixes for you"): each one any of a few library
        // moods, as random-track radio; only those the library has.
        const MIXES: &[(&str, &str, &[&str])] = &[
            ("Late Night Mix", "", &["Nocturnal", "Laid-Back/Mellow", "Soothing", "Calm/Peaceful"]),
            ("Sunday Morning", "", &["Devotional", "Hymn-like", "Reverent", "Spiritual"]),
            ("High Energy", "", &["Energetic", "Kinetic", "Driving", "Rousing"]),
        ];
        let mixes: Vec<MoodMix> = MIXES
            .iter()
            .filter_map(|(title, desc, names)| {
                let found: Vec<&(String, String)> = names.iter().filter_map(|n| track_moods.iter().find(|(_, t)| t == n)).collect();
                let ids: Vec<&str> = found.iter().map(|(k, _)| k.as_str()).collect();
                // Described by the moods it actually draws on, not a promise.
                let _ = desc;
                let desc = found.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(" · ");
                (!ids.is_empty()).then(|| (title.to_string(), desc, format!("mood={}", ids.join(",")), Vec::new()))
            })
            .collect();
        let moods: Vec<(String, String)> = moods.iter().map(|(k, t)| (format!("mood={k}"), t.clone())).collect();
        let radio_moods: Vec<(String, String)> = track_moods.iter().map(|(k, t)| (format!("mood={k}"), t.clone())).collect();
        let mut featured_moods = radio_moods.clone();
        crate::shuffle(&mut featured_moods);
        featured_moods.truncate(6);
        featured_moods.sort_by(|a, b| a.1.cmp(&b.1));
        let mut decades: Vec<(String, String)> = decades
            .unwrap_or_default()
            .into_iter()
            .filter(|(k, _)| k.parse::<u32>().is_ok())
            // Full names ("1990s"): with every decade shown, "00s" could be either century.
            .map(|(k, t)| (format!("decade={k}"), t))
            .collect();
        decades.sort();
        Ok(Home {
            retry: None,
            rows: rows?,
            playlists: if self.sources.is_some() { playlists? } else { playlists.unwrap_or_default() },
            server: server.unwrap_or_else(|_| "Plex".into()),
            last_played: last.ok().flatten(),
            moods,
            featured_moods,
            radio_moods,
            section_title,
            decades,
            genres: genres.unwrap_or_default().into_iter().map(|(k, t)| (format!("genre={k}"), t)).collect(),
            mixes,
        })
    }
}
