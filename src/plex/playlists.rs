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
        let v: serde_json::Value = res.json().await.context("playlist")?;
        // Keep each item's playlist item id, so the playlist page can light
        // up the row playing.
        let raw = v["MediaContainer"]["Metadata"].as_array().cloned().unwrap_or_default();
        Ok(raw
            .into_iter()
            .filter_map(|it| {
                let id = it["playlistItemID"].as_u64().unwrap_or(0);
                let mut t = serde_json::from_value::<Meta>(it).ok().and_then(Meta::into_track)?;
                t.playlist_item = id;
                Some(t)
            })
            .collect())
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
            anyhow::Ok(res.json::<serde_json::Value>().await.context("playlist items")?)
        };
        let (meta, items) = tokio::join!(self.get(&mp), items);
        let meta: serde_json::Value = meta?.json().await.context("playlist")?;
        let items = items?;
        let m = &meta["MediaContainer"]["Metadata"][0];
        let (mut tracks, mut item_ids) = (Vec::new(), Vec::new());
        let raw = items["MediaContainer"]["Metadata"].as_array().cloned().unwrap_or_default();
        let loaded = raw.len();
        for it in raw {
            let id = it["playlistItemID"].as_u64().unwrap_or(0);
            if let Some(mut t) = serde_json::from_value::<Meta>(it).ok().and_then(Meta::into_track) {
                t.playlist_item = id;
                tracks.push(t);
                item_ids.push(id);
            }
        }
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
        let items = v["MediaContainer"]["Metadata"].as_array().cloned().unwrap_or_default();
        Ok(items
            .iter()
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
    fn album_filters_become_track_filters() {
        assert_eq!(super::track_query("decade=1990&userRating>>=8"), "album.decade=1990&album.userRating>>=8");
        assert_eq!(super::track_query("mood=1,2"), "album.mood=1,2");
        assert_eq!(super::track_query(""), "");
    }
}
