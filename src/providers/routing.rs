use super::*;
use crate::plex::{AlbumDetail, ArtistInfo, HistoryItem, Home, HubItem, HubRow, SearchHit, TrackDetail};
use crate_audio::audio::Source;
use reqwest::Method;
use rusqlite::OptionalExtension;

pub(super) fn raw(key: &str) -> Result<(&str, &str)> {
    let (source, rest) = key.split_at_checked(37).context("Invalid source ID")?;
    let item = rest.get(2..).context("Invalid media ID")?;
    ensure!(
        rest.starts_with('-') && !item.is_empty() && item.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
        "Invalid item ID"
    );
    Ok((source, item))
}
impl Client {
    pub fn library(&self) -> Result<&Library> {
        self.sources.as_deref().context("Source unavailable")
    }
    pub fn has_plex(&self) -> bool {
        self.sources.as_ref().is_none_or(|s| s.plex)
    }
    pub fn can_download(&self, key: &str) -> bool {
        if jelly(key) { self.library().and_then(|s| s.server(key)?.header()).is_ok() } else { self.endpoint().is_some() }
    }
    pub async fn search(&self, query: &str, section: &str) -> Result<Vec<SearchHit>> {
        let Some(lib) = self.sources.as_ref() else { return self.plex_search(query, section).await };
        let index = lib.index();
        let q = crate::search::local::fold(query);
        let candidates = index.search.iter().map(|(name, id)| (name.as_str(), id));
        let mut results = crate::search::local::best_matches(candidates, &q, 24)
            .map(|id| {
                let t = &index.entries[id].track;
                SearchHit {
                    kind: "track".into(),
                    title: t.title.clone(),
                    rating_key: id.clone(),
                    parent_key: t.album_key.clone(),
                    thumb: t.thumb.clone(),
                    subtitle: format!("{} · {}", t.artist, t.album_title),
                }
            })
            .collect::<Vec<_>>();
        if self.endpoint().is_some()
            && let Ok(Ok(plex)) = tokio::time::timeout(std::time::Duration::from_secs(4), self.plex_search(query, section)).await
        {
            results.extend(plex);
        }
        Ok(results)
    }
    pub async fn home(&self, section: &str) -> Result<Home> {
        let Some(lib) = self.sources.as_ref() else { return self.plex_home(section).await };
        let mut home = if self.endpoint().is_some() {
            match self.plex_home(section).await {
                Ok(home) => {
                    *lib.plex_home_cache.lock().unwrap() = Some(home.clone());
                    lib.list_cache.lock().unwrap().insert("plex".into(), home.playlists.clone());
                    home
                }
                Err(e) => {
                    let mut old = lib.plex_home_cache.lock().unwrap().clone().unwrap_or_default();
                    old.retry = Some(format!("{e:#}"));
                    old
                }
            }
        } else {
            Home::default()
        };
        home.playlists = self.merged_lists(lib).await?;
        lib.update_home_sources(&mut home);
        Ok(home)
    }
    pub(crate) async fn album_order(&self, section: &str, filter: &str, albums: Arc<Vec<Album>>) -> Result<AlbumOrder> {
        let Some(lib) = self.sources.as_ref() else {
            return self.plex_album_keys_where(section, filter).await.map(AlbumOrder::Plex);
        };
        let source = filter.split('&').find_map(|s| s.strip_prefix("source="));
        let query = filter.split('&').filter(|s| !s.starts_with("source=")).collect::<Vec<_>>().join("&");
        let sort = query.rsplit("sort=").next().unwrap_or_default();
        let wants_plex = source.is_none_or(|s| s == "plex");
        let index = lib.index();
        let order = if wants_plex
            && self.endpoint().is_some()
            && (query.contains('&') || matches!(sort, "lastViewedAt:desc" | "userRating:desc" | "viewCount:desc"))
        {
            self.plex_album_keys_where(section, &query).await?
        } else {
            vec![]
        };
        let ranks: HashMap<_, _> = order.into_iter().enumerate().map(|(i, k)| (k, i)).collect();
        let ratings = if query.contains("userRating>>=") { lib.scores("userRating:desc")? } else { HashMap::new() };
        let mut indices: Vec<_> = (0..albums.len()).filter(|&i| {
            let a = &albums[i];
            if !external(&a.rating_key) {
                return wants_plex && (!query.contains('&') || ranks.contains_key(&a.rating_key));
            }
            if !source.map_or_else(|| !index.duplicates.contains(&a.rating_key), |id| a.rating_key.starts_with(id)) {
                return false;
            }
            query.split('&').all(|f| {
                f.starts_with("sort=")
                    || f.strip_prefix("decade=").is_some_and(|y| a.year.get(..3) == y.get(..3))
                    || f.strip_prefix("userRating>>=")
                        .and_then(|v| v.parse::<u64>().ok())
                        .is_some_and(|min| ratings.get(&a.rating_key).is_some_and(|r| *r >= min))
            })
        }).collect();
        match sort {
            "titleSort" => indices.sort_by_cached_key(|&i| albums[i].title.to_lowercase()),
            "artist.titleSort,titleSort" => indices.sort_by_cached_key(|&i| (albums[i].artist.to_lowercase(), albums[i].title.to_lowercase())),
            "year:desc" => indices.sort_by(|&i, &j| albums[j].year.cmp(&albums[i].year)),
            _ if !sort.starts_with("addedAt") => {
                let scores = if sort == "userRating:desc" && query.contains("userRating>>=") { ratings } else { lib.scores(sort)? };
                indices.sort_by_cached_key(|&i| {
                    let key = &albums[i].rating_key;
                    (std::cmp::Reverse(*scores.get(key).unwrap_or(&0)), ranks.get(key).copied().unwrap_or(usize::MAX))
                });
            }
            _ => {}
        }
        Ok(AlbumOrder::Snapshot { albums, indices })
    }
    pub async fn history(&self, section: &str, n: usize) -> Result<Vec<HistoryItem>> {
        let Some(lib) = self.sources.as_ref() else { return self.plex_history(section, n).await };
        let mut list = if self.endpoint().is_some() { self.plex_history(section, n).await.unwrap_or_default() } else { vec![] };
        let index = lib.index();
        let db = lib.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT id,played FROM history ORDER BY played DESC LIMIT ?")?;
        for row in stmt.query_map([n], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
            let (key, viewed_at) = row?;
            if let Some(e) = index.entries.get(&key) {
                let t = &e.track;
                list.push(HistoryItem {
                    title: t.title.clone(),
                    artist: t.artist.clone(),
                    album: t.album_title.clone(),
                    album_key: t.album_key.clone(),
                    rating_key: key,
                    viewed_at,
                    thumb: t.thumb.clone(),
                });
            }
        }
        list.sort_by_key(|h| std::cmp::Reverse(h.viewed_at));
        list.truncate(n);
        Ok(list)
    }
    pub async fn top_tracks(&self, section: &str, n: usize) -> Result<Vec<(Track, u64)>> {
        let Some(lib) = self.sources.as_ref() else { return self.plex_top_tracks(section, n).await };
        let mut list =
            if self.endpoint().is_some() { self.plex_top_tracks(section, n).await.unwrap_or_default() } else { vec![] };
        let index = lib.index();
        let db = lib.db.lock().unwrap();
        let mut stmt = db.prepare("SELECT id,count(*) FROM history GROUP BY id ORDER BY 2 DESC LIMIT ?")?;
        for row in stmt.query_map([n], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
            let (key, count) = row?;
            if let Some(e) = index.entries.get(&key) {
                list.push((e.track.clone(), count));
            }
        }
        list.sort_by_key(|h| std::cmp::Reverse(h.1));
        list.truncate(n);
        Ok(list)
    }
}
impl Index {
    pub fn format(&self, key: &str) -> String {
        self.by_album.get(key).and_then(|ids| ids.first()).map(|k| self.entries[k].codec.to_uppercase()).unwrap_or_default()
    }
    pub(crate) fn edition_info(&self, key: &str) -> (u32, String) {
        (self.track_ids(key).map_or(0, |ids| ids.len() as u32), self.format(key))
    }
    pub fn artist(&self, key: &str) -> Result<ArtistInfo> {
        let ids = self.track_ids(key)?;
        let first = ids.first().context("Artist has no tracks")?;
        let t = &self.entries[first].track;
        Ok(ArtistInfo {
            title: t.album_artist.clone(),
            thumb: t.thumb.clone(),
            popular: ids.iter().take(10).map(|id| {
                let t = &self.entries[id].track;
                (t.clone(), t.album_key.clone(), t.album_title.clone(), 0)
            }).collect(),
            ..Default::default()
        })
    }
}
const RATING_SQL: &str = "SELECT value FROM rating WHERE id=?";

fn read_rating(stmt: &mut rusqlite::Statement<'_>, index: &Index, key: &str) -> Result<Option<f32>> {
    // A stored NULL clears an embedded rating. Only an absent row falls back.
    let value = stmt.query_row([key], |r| r.get::<_, Option<f32>>(0)).optional()?;
    Ok(value.unwrap_or_else(|| index.entries.get(key).and_then(|e| e.track.rating)))
}

impl Library {
    pub fn update_home_sources(&self, home: &mut Home) {
        home.rows.retain(|row| !external(&row.id));
        home.decades = self.plex_home_cache.lock().unwrap().as_ref().map(|h| h.decades.clone()).unwrap_or_default();
        let index = self.index();
        for source in &self.sources {
            let id = source.id();
            let items = index
                .albums
                .iter()
                .filter(|a| a.rating_key.starts_with(&id))
                .take(12)
                .map(|a| HubItem {
                    rating_key: a.rating_key.clone(),
                    title: a.title.clone(),
                    subtitle: a.artist.clone(),
                    thumb: a.thumb.clone(),
                    key: String::new(),
                    format: index.format(&a.rating_key),
                })
                .collect::<Vec<_>>();
            if !items.is_empty() {
                home.rows.push(HubRow { id, title: source.name(), kind: "album".into(), items });
            }
        }
        home.server = if self.plex {
            "Plex + sources".into()
        } else if self.sources.len() == 1 {
            if matches!(self.sources[0], Provider::Local { .. }) { "Local".into() } else { "Jellyfin".into() }
        } else {
            "All sources".into()
        };
        home.section_title = "Music".into();
        let mut seen = HashSet::new();
        for album in &index.albums {
            if let Ok(y) = album.year.parse::<u32>() && seen.insert(y / 10) {
                let decade = y / 10 * 10;
                let choice = (format!("decade={decade}"), format!("{decade}s"));
                if !home.decades.contains(&choice) {
                    home.decades.push(choice)
                }
            }
        }
    }
    pub fn tracks(&self, key: &str) -> Result<Vec<Track>> {
        self.index().tracks(key)
    }
    pub fn source(&self, t: &Track, remote_kbps: u32) -> Result<Source> {
        let index = self.index();
        let e = index.entries.get(&t.rating_key).context("Track unavailable")?;
        if let Some(path) = &e.path {
            return Ok(Source::File(path.clone()));
        }
        let s = self.server(&t.rating_key)?;
        let (_, item) = raw(&t.rating_key)?;
        let kbps = if s.remote() { remote_kbps } else { 0 };
        let ext = if kbps > 0 { format!("tx{kbps}.mp3") } else { e.codec.clone() };
        let cache = crate::plex::audio_cache_dir().join(format!("part-{}.{ext}", e.track.part_key.rsplit_once('.').unwrap().0));
        Ok(Source::Http {
            url: s.audio(item, kbps),
            token: String::new(),
            jellyfin: Some(s.auth.clone()),
            cache,
            prepare: None,
            len_ms: (kbps > 0 && t.duration_ms > 0).then_some(t.duration_ms),
            start_ms: 0,
        })
    }
    pub fn download(&self, part: &str) -> Result<(reqwest::RequestBuilder, Arc<crate_audio::audio::source::JellyfinAuth>)> {
        let key = part.split('.').next().unwrap_or_default();
        let (_, item) = raw(key)?;
        let s = self.server(key)?;
        Ok((s.request(Method::GET, &format!("/Audio/{item}/stream?static=true"))?, s.auth.clone()))
    }
    pub async fn art(&self, key: &str) -> Result<Vec<u8>> {
        if local_key(key) {
            let index = self.index();
            let id = key.rsplit_once('-').context("Missing cover")?.0.to_string();
            return tokio::task::spawn_blocking(move || local::cover(index.entries.get(&id).context("Missing track")?)).await?;
        }
        let (_, item) = raw(key)?;
        let response =
            self.server(key)?.send(Method::GET, &format!("/Items/{item}/Images/Primary?maxWidth=500&format=Jpg"), None).await?;
        Ok(response.bytes().await?.to_vec())
    }
    pub fn rating(&self, key: &str) -> Result<Option<f32>> {
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare_cached(RATING_SQL)?;
        read_rating(&mut stmt, &self.index(), key)
    }
    pub async fn rate(&self, key: &str, value: Option<u8>) -> Result<()> {
        if jelly(key) {
            let s = self.server(key)?;
            let (_, item) = raw(key)?;
            let m = if value.is_some() { Method::POST } else { Method::DELETE };
            s.send(m, &format!("/UserFavoriteItems/{item}?userId={}", s.user), None).await?;
        }
        let db = self.db.lock().unwrap();
        db.execute("INSERT OR REPLACE INTO rating VALUES(?,?)", params![key, value])?;
        if jelly(key) {
            self.rated_since_scan.lock().unwrap().insert(key.to_owned());
        }
        Ok(())
    }
    pub async fn timeline(&self, key: &str, state: &str, ms: u64, duration: u64) -> Result<()> {
        let first = {
            let mut active = self.sessions.lock().unwrap();
            if state == "stopped" {
                if active.remove(key) && ms > 0 && (ms >= 30000 || ms >= duration / 2) {
                    self.db.lock().unwrap().execute("INSERT INTO history VALUES(?,unixepoch())", [key])?;
                }
                false
            } else {
                active.insert(key.to_string())
            }
        };
        if jelly(key) {
            self.server(key)?.report(raw(key)?.1, state, ms, first).await?;
        }
        Ok(())
    }
    pub(super) fn scores(&self, sort: &str) -> Result<HashMap<String, u64>> {
        let index = self.index();
        let db = self.db.lock().unwrap();
        let sql = match sort {
            "userRating:desc" => "SELECT id,cast(value as integer) FROM rating WHERE value IS NOT NULL",
            "lastViewedAt:desc" => "SELECT id,max(played) FROM history GROUP BY id",
            _ => "SELECT id,count(*) FROM history GROUP BY id",
        };
        let mut stmt = db.prepare(sql)?;
        let mut scores = HashMap::<String, u64>::new();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))? {
            let (id, score) = row?;
            if sort == "userRating:desc" && index.entries.contains_key(&id) {
                continue;
            }
            let album = match index.entries.get(&id) {
                Some(e) => e.track.album_key.clone(),
                None => id,
            };
            let v = scores.entry(album).or_default();
            if sort == "viewCount:desc" { *v += score } else { *v = (*v).max(score) }
        }
        Ok(scores)
    }
    pub fn track_detail(&self, key: &str) -> Result<TrackDetail> {
        let index = self.index();
        let e = index.entries.get(key).context("Missing track")?;
        let (plays, last_viewed) =
            self.db.lock().unwrap().query_row("SELECT count(*),coalesce(max(played),0) FROM history WHERE id=?", [key], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        Ok(TrackDetail {
            codec: e.codec.clone(),
            file: e.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            rating: self.rating(key)?,
            plays,
            last_viewed,
            ..Default::default()
        })
    }
    pub fn album_detail(&self, key: &str) -> Result<AlbumDetail> {
        let index = self.index();
        let ids = index.track_ids(key)?;
        let db = self.db.lock().unwrap();
        let mut ratings = db.prepare_cached(RATING_SQL)?;
        let mut plays = db.prepare_cached("SELECT count(*) FROM history WHERE id=?")?;
        let mut detail = AlbumDetail {
            format: index.format(key),
            rating: read_rating(&mut ratings, &index, key)?,
            stats: HashMap::with_capacity(ids.len()),
            ..Default::default()
        };
        for id in ids {
            let count = plays.query_row([id], |r| r.get(0))?;
            detail.stats.insert(id.clone(), (count, read_rating(&mut ratings, &index, id)?));
        }
        Ok(detail)
    }
}
