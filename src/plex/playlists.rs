//! Playlist reads and edits. Item IDs identify individual occurrences of a track.
use super::{Client, Meta, Track, client::urlencode, client_id};
use anyhow::Context as _;
use reqwest::Method;
use crate::providers::{external, lists::Edit};

#[derive(Clone, Debug, Default)]
pub struct PlaylistDetail {
    pub title: String,
    pub smart: bool,
    /// Items in the playlist (may exceed `tracks` when capped).
    pub count: u64,
    pub duration_ms: u64,
    pub thumb: String,
    pub tracks: Vec<Track>,
    /// Plex playlist item id per track, same order.
    pub item_ids: Vec<u64>,
    /// Items fetched, playable or not (to tell a cap from missing files).
    pub loaded: usize,
    /// The fetch hit its limit: there may be items past the last row.
    pub capped: bool,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub rating_key: String,
    pub title: String,
    pub smart: bool,
    pub count: u64,
    pub thumb: String,
}

/// Borrow individual rows so a malformed track can be skipped without building
/// a JSON tree for the whole playlist. The cap counts even unplayable rows.
fn playlist_items(bytes: &[u8]) -> serde_json::Result<(Vec<Track>, usize)> {
    #[derive(serde::Deserialize)]
    struct Page<'a> {
        #[serde(rename = "MediaContainer", borrow)]
        container: Option<Items<'a>>,
    }
    #[derive(serde::Deserialize)]
    struct Items<'a> {
        #[serde(rename = "Metadata", borrow)]
        rows: Option<Vec<&'a serde_json::value::RawValue>>,
    }

    let page: Page = serde_json::from_slice(bytes)?;
    let rows = page.container.and_then(|c| c.rows).unwrap_or_default();
    let mut tracks: Vec<Track> = Vec::with_capacity(rows.len());
    let mut positions = std::collections::HashMap::with_capacity(rows.len());
    for row in &rows {
        let (id, mut track) = match serde_json::from_str::<Meta>(row.get()) {
            Ok(meta) => (meta.playlist_item, meta.into_track()),
            Err(_) => {
                // Even an unplayable row can make another row's edit ID ambiguous.
                let value = serde_json::from_str::<serde_json::Value>(row.get()).unwrap_or_default();
                (value["playlistItemID"].as_u64().unwrap_or_default(), None)
            }
        };
        // Repeated songs are valid. Repeated occurrence IDs cannot safely
        // identify either row for a move or removal.
        if id != 0 && let Some(previous) = positions.insert(id, track.as_ref().map(|_| tracks.len())) {
            if let Some(i) = previous {
                tracks[i].playlist_item = 0;
            }
            if let Some(t) = &mut track {
                t.playlist_item = 0;
            }
        }
        tracks.extend(track);
    }
    Ok((tracks, rows.len()))
}

impl Client {
    pub(crate) async fn plex_list_item(&self, key: &str) -> anyhow::Result<Vec<Track>> {
        anyhow::ensure!(key.bytes().all(|c| c.is_ascii_digit()), "Invalid Plex item");
        let env: super::Envelope = self.get(&format!("/library/metadata/{key}")).await?.json().await?;
        let meta = env.mc.metadata.into_iter().next().context("Missing Plex item")?;
        if let Some(track) = meta.into_track() { return Ok(vec![track]); }
        self.tracks(key).await
    }

    /// The first `limit` tracks of a playlist.
    pub async fn playlist_tracks(&self, rating_key: &str, limit: usize) -> anyhow::Result<Vec<Track>> {
        if external(rating_key) { return Ok(self.library()?.playlist(rating_key, limit).await?.tracks); }
        let res = self.first_page(&format!("/playlists/{rating_key}/items"), limit).send().await?;
        anyhow::ensure!(res.status().is_success(), "playlist {rating_key} -> {}", res.status());
        let (tracks, _) = playlist_items(&res.bytes().await?).context("playlist")?;
        Ok(tracks)
    }

    /// A playlist's header and items (up to `limit`), with each item's
    /// playlist item id (what removing it needs).
    pub async fn playlist_detail(&self, key: &str, limit: usize) -> anyhow::Result<PlaylistDetail> {
        if external(key) { return self.library()?.playlist(key, limit).await; }
        let (mp, ip) = (format!("/playlists/{key}"), format!("/playlists/{key}/items"));
        let items = async {
            let res = self
                .first_page(&ip, limit)
                .header("X-Plex-Client-Identifier", client_id())
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await?;
            anyhow::ensure!(res.status().is_success(), "playlist {key} -> {}", res.status());
            playlist_items(&res.bytes().await?).context("playlist items")
        };
        let (meta, items) = tokio::join!(self.get(&mp), items);
        let meta: serde_json::Value = meta?.json().await.context("playlist")?;
        let (tracks, loaded) = items?;
        let item_ids = tracks.iter().map(|t| t.playlist_item).collect();
        let m = &meta["MediaContainer"]["Metadata"][0];
        Ok(PlaylistDetail {
            title: m["title"].as_str().unwrap_or_default().to_string(),
            smart: m["smart"].as_bool().unwrap_or(false),
            count: m["leafCount"].as_u64().unwrap_or(tracks.len() as u64),
            duration_ms: m["duration"].as_u64().unwrap_or(0),
            thumb: m["thumb"].as_str().or(m["composite"].as_str()).unwrap_or_default().to_string(),
            tracks,
            item_ids,
            capped: loaded >= limit && m["leafCount"].as_u64().is_some_and(|c| c > loaded as u64),
            loaded,
        })
    }

    async fn edit_playlist(&self, method: Method, path: &str) -> anyhow::Result<()> {
        let res = self
            .request(method, path)
            .timeout(std::time::Duration::from_secs(30))
            .header("Accept", "application/json")
            .header("X-Plex-Client-Identifier", client_id())
            .send()
            .await?;
        anyhow::ensure!(res.status().is_success(), "Plex answered {}", res.status());
        Ok(())
    }

    /// Rename a playlist.
    pub async fn rename_playlist(&self, playlist: &str, title: &str) -> anyhow::Result<()> {
        if external(playlist) { return self.library()?.edit(playlist, Edit::Rename(title)).await; }
        self.edit_playlist(Method::PUT, &format!("/playlists/{playlist}?title={}", urlencode(title))).await
    }

    /// Delete a playlist (its tracks stay in the library).
    pub async fn delete_playlist(&self, playlist: &str) -> anyhow::Result<()> {
        if external(playlist) { return self.library()?.edit(playlist, Edit::Delete).await; }
        self.edit_playlist(Method::DELETE, &format!("/playlists/{playlist}")).await
    }

    /// Move one item of a regular playlist to just after `after` (another
    /// item id), or to the top when `None`. Plex also puts it at the top
    /// for an `after` it doesn't know, so pass ids from the current order.
    pub async fn move_playlist_item(&self, playlist: &str, item_id: u64, after: Option<u64>) -> anyhow::Result<()> {
        if external(playlist) { return self.library()?.edit(playlist, Edit::Move(item_id, after)).await; }
        let q = after.map(|a| format!("?after={a}")).unwrap_or_default();
        self.edit_playlist(Method::PUT, &format!("/playlists/{playlist}/items/{item_id}/move{q}")).await
    }

    /// Remove one item (by playlist item id) from a regular playlist.
    pub async fn remove_from_playlist(&self, playlist: &str, item_id: u64) -> anyhow::Result<()> {
        if external(playlist) { return self.library()?.edit(playlist, Edit::Remove(item_id)).await; }
        self.edit_playlist(Method::DELETE, &format!("/playlists/{playlist}/items/{item_id}")).await
    }

    /// `server://<machine id>/com.plexapp.plugins.library<path>`, URL-encoded:
    /// how Plex names library items for playlists and play queues.
    async fn library_uri(&self, path: &str) -> anyhow::Result<String> {
        let root: serde_json::Value =
            tokio::time::timeout(std::time::Duration::from_secs(15), async { anyhow::Ok(self.get("/").await?.json().await?) })
                .await
                .context("server didn't answer")??;
        let mid = root["MediaContainer"]["machineIdentifier"].as_str().context("no machine id")?;
        Ok(urlencode(&format!("server://{mid}/com.plexapp.plugins.library{path}")))
    }

    async fn send_playlist(&self, method: Method, path: &str) -> anyhow::Result<serde_json::Value> {
        let res = self.json_request(method, path).timeout(std::time::Duration::from_secs(30)).send().await?;
        anyhow::ensure!(res.status().is_success(), "Plex answered {}", res.status());
        res.json().await.context("playlist")
    }

    /// A new playlist of these items (albums add all their tracks).
    /// Returns (rating key, track count).
    pub async fn create_playlist(&self, title: &str, keys: &[String]) -> anyhow::Result<(String, u64)> {
        if keys.iter().any(|k| external(k)) { return self.write_list(Some(title), "", keys).await; }
        anyhow::ensure!(!keys.is_empty(), "nothing to add");
        let uri = self.library_uri(&format!("/library/metadata/{}", keys.join(","))).await?;
        let v = self.send_playlist(Method::POST, &format!("/playlists?type=audio&smart=0&title={}&uri={uri}", urlencode(title))).await?;
        let m = &v["MediaContainer"]["Metadata"][0];
        Ok((m["ratingKey"].as_str().context("no playlist key")?.to_string(), m["leafCount"].as_u64().unwrap_or(0)))
    }

    /// A playlist of these tracks in order, created from the first chunk and
    /// filled in chunks (keeps each request URL short for long queues).
    /// Returns (rating key, track count).
    pub async fn create_playlist_chunked(&self, title: &str, keys: &[String]) -> anyhow::Result<(String, u64)> {
        if keys.iter().any(|k| external(k)) { return self.write_list(Some(title), "", keys).await; }
        const CHUNK: usize = 200;
        let (first, rest) = keys.split_at(keys.len().min(CHUNK));
        let (key, mut n) = self.create_playlist(title, first).await.context("couldn't create it")?;
        for part in rest.chunks(CHUNK) {
            n += self
                .add_to_playlist(&key, part)
                .await
                .with_context(|| format!("saved {n} of {} tracks, then adding the rest failed", keys.len()))?;
        }
        Ok((key, n))
    }

    /// Append these items to a (non-smart) playlist; returns tracks added.
    pub async fn add_to_playlist(&self, playlist: &str, keys: &[String]) -> anyhow::Result<u64> {
        if external(playlist) { return Ok(self.write_list(None, playlist, keys).await?.1); }
        anyhow::ensure!(!keys.iter().any(|k| external(k)), "Only Plex items can be added to a Plex playlist");
        anyhow::ensure!(!keys.is_empty(), "nothing to add");
        let uri = self.library_uri(&format!("/library/metadata/{}", keys.join(","))).await?;
        let v = self.send_playlist(Method::PUT, &format!("/playlists/{playlist}/items?uri={uri}")).await?;
        Ok(v["MediaContainer"]["leafCountAdded"].as_u64().unwrap_or(0))
    }

    /// A smart playlist of the tracks on albums matching `album_query`
    /// (the library's album filters, e.g. `decade=1990&genre=12`).
    /// Returns (rating key, track count).
    pub async fn create_smart_playlist(&self, section: &str, title: &str, album_query: &str) -> anyhow::Result<(String, u64)> {
        let uri = self.library_uri(&format!("/library/sections/{section}/all?type=10&{}", track_query(album_query))).await?;
        let v = self.send_playlist(Method::POST, &format!("/playlists?type=audio&smart=1&title={}&uri={uri}", urlencode(title))).await?;
        let key = v["MediaContainer"]["Metadata"][0]["ratingKey"].as_str().context("no playlist key")?.to_string();
        // The create answer doesn't carry the count; ask.
        let n = async {
            let v: serde_json::Value = self.get(&format!("/playlists/{key}")).await.ok()?.json().await.ok()?;
            v["MediaContainer"]["Metadata"][0]["leafCount"].as_u64()
        }
        .await
        .unwrap_or(0);
        Ok((key, n))
    }

    /// Audio playlists, most recently played first.
    pub async fn plex_playlists(&self) -> anyhow::Result<Vec<Playlist>> {
        let v: serde_json::Value =
            self.get("/playlists?playlistType=audio&sort=lastViewedAt:desc").await?.json().await.context("playlists")?;
        Ok(v["MediaContainer"]["Metadata"].as_array().into_iter().flatten()
            .map(|m| Playlist {
                rating_key: m["ratingKey"].as_str().unwrap_or_default().to_string(),
                title: m["title"].as_str().unwrap_or_default().to_string(),
                smart: m["smart"].as_bool().unwrap_or(false),
                count: m["leafCount"].as_u64().unwrap_or(0),
                // The playlist's own poster; the auto collage only when there's none.
                thumb: m["thumb"].as_str().or(m["composite"].as_str()).unwrap_or_default().to_string(),
            })
            .collect())
    }
}

/// The library's album filter (`decade=1990&userRating>>=8`) as a track
/// query: each field moves to the album (`album.decade=1990&album.userRating>>=8`).
pub(crate) fn track_query(album_query: &str) -> String {
    album_query.split('&').filter(|t| !t.is_empty()).map(|t| format!("album.{t}")).collect::<Vec<_>>().join("&")
}

#[cfg(test)]
mod playlist_tests {
    #[test]
    fn playlist_occurrences_survive_skipped_rows() {
        let (tracks, loaded) = super::playlist_items(br#"{"MediaContainer":{"Metadata":[
            {"ratingKey":"7","title":"Again","playlistItemID":41,"Media":[{"Part":[{"key":"/1"}]}]},
            {"title":"Missing file","playlistItemID":42,"Media":[]},
            {"title":false,"playlistItemID":43,"Media":[{"Part":[{"key":"/2"}]}]},
            null,
            {"ratingKey":"7","title":"Again","playlistItemID":45,"Media":[{"Part":[{"key":"/1"}]}]},
            {"title":"Bad ID","playlistItemID":"46","Media":[{"Part":[{"key":"/3"}]}]},
            {"title":"No ID","Media":[{"Part":[{"key":"/4"}]}]}
        ]}}"#).unwrap();
        assert_eq!(loaded, 7);
        let playable: Vec<_> = tracks.iter().map(|t| (t.part_key.as_str(), t.playlist_item)).collect();
        assert_eq!(playable, [("/1", 41), ("/1", 45), ("/3", 0), ("/4", 0)]);
    }

    #[test]
    fn duplicate_occurrence_ids_disable_edits_without_losing_playable_tracks() {
        let (tracks, loaded) = super::playlist_items(br#"{"MediaContainer":{"Metadata":[
            {"title":"A","playlistItemID":10,"Media":[{"Part":[{"key":"/1"}]}]},
            {"title":"B","playlistItemID":10,"Media":[{"Part":[{"key":"/2"}]}]},
            {"title":"C","playlistItemID":10,"Media":[{"Part":[{"key":"/3"}]}]},
            {"title":"D","playlistItemID":20,"Media":[{"Part":[{"key":"/4"}]}]},
            {"title":false,"playlistItemID":20},
            {"title":"No file","playlistItemID":30},
            {"title":"E","playlistItemID":30,"Media":[{"Part":[{"key":"/5"}]}]},
            {"title":"F","playlistItemID":40,"Media":[{"Part":[{"key":"/6"}]}]}
        ]}}"#).unwrap();
        assert_eq!(loaded, 8);
        assert_eq!(tracks.iter().map(|t| t.playlist_item).collect::<Vec<_>>(), [0, 0, 0, 0, 0, 40]);
    }

    #[test]
    fn empty_playlist_pages_and_invalid_json() {
        for page in [r#"{}"#, r#"{"MediaContainer":{}}"#, r#"{"MediaContainer":{"Metadata":null}}"#, r#"{"MediaContainer":{"Metadata":[]}}"#] {
            let (tracks, loaded) = super::playlist_items(page.as_bytes()).unwrap();
            assert_eq!(loaded, 0);
            assert!(tracks.is_empty());
        }
        assert!(super::playlist_items(br#"{"MediaContainer":{"Metadata":["#).is_err());
    }

    #[test]
    fn album_filters_become_track_filters() {
        assert_eq!(super::track_query("decade=1990&userRating>>=8"), "album.decade=1990&album.userRating>>=8");
        assert_eq!(super::track_query("mood=1,2"), "album.mood=1,2");
        assert_eq!(super::track_query(""), "");
    }
}
