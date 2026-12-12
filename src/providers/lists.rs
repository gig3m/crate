use super::routing::raw;
use super::*;
use crate::plex::PlaylistDetail;
use reqwest::Method;
use serde_json::{Value, json};

pub enum Edit<'a> {
    Rename(&'a str),
    Delete,
    Remove(u64),
    Move(u64, Option<u64>),
}

fn list_id(key: &str) -> Result<i64> {
    Ok(key.strip_prefix("src-p").context("Unknown playlist")?.parse()?)
}
fn detail(title: String, mut tracks: Vec<Track>, limit: usize) -> PlaylistDetail {
    let count = tracks.len() as u64;
    tracks.truncate(limit);
    PlaylistDetail {
        title,
        count,
        duration_ms: tracks.iter().map(|t| t.duration_ms).sum(),
        thumb: tracks.first().map(|t| t.thumb.clone()).unwrap_or_default(),
        item_ids: tracks.iter().map(|t| t.playlist_item).collect(),
        loaded: tracks.len(),
        capped: tracks.len() < count as usize,
        tracks,
        ..Default::default()
    }
}
fn occurrence(v: &Value) -> Result<(u64, String)> {
    let entry = v["PlaylistItemId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .context("Missing playlist entry ID")?;
    Ok((u64::from_str_radix(&hash(entry)[..16], 16)?, entry.into()))
}
impl Library {
    pub fn local_lists(&self) -> Result<Vec<Playlist>> {
        let db = self.db.lock().unwrap();
        let mut stmt=db.prepare("SELECT lists.id,name,count(members.id) FROM lists LEFT JOIN members ON lists.id=list GROUP BY lists.id ORDER BY lists.id DESC")?;
        Ok(stmt
            .query_map([], |r| {
                Ok(Playlist {
                    rating_key: format!("src-p{}", r.get::<_, i64>(0)?),
                    title: r.get(1)?,
                    count: r.get(2)?,
                    smart: false,
                    thumb: String::new(),
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    fn insert(&self, new: Option<&str>, key: &str, tracks: &[Track]) -> Result<(String, u64)> {
        ensure!(!tracks.is_empty(), "No tracks selected");
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let list = if let Some(title) = new {
            tx.execute("INSERT INTO lists(name) VALUES(?)", [title])?;
            tx.last_insert_rowid()
        } else {
            list_id(key)?
        };
        let pos: i64 = tx.query_row("SELECT coalesce(max(pos),-1)+1 FROM members WHERE list=?", [list], |r| r.get(0))?;
        for (i, t) in tracks.iter().enumerate() {
            tx.execute(
                "INSERT INTO members(list,pos,track) VALUES(?,?,?)",
                params![list, pos + i as i64, serde_json::to_string(t)?],
            )?;
        }
        tx.commit()?;
        Ok((format!("src-p{list}"), tracks.len() as u64))
    }
    async fn items(&self, key: &str) -> Result<Vec<Value>> {
        let s = self.server(key)?;
        let mut items = vec![];
        let mut seen = HashSet::new();
        loop {
            let page = s
                .get(&format!("/Playlists/{}/Items?userId={}&startIndex={}&limit=500", raw(key)?.1, s.user, items.len()))
                .await?;
            let total = page["TotalRecordCount"].as_u64().context("Incomplete playlist")? as usize;
            let rows = page["Items"].as_array().context("Missing playlist items")?;
            ensure!(items.len() + rows.len() <= total && (!rows.is_empty() || items.len() == total), "Invalid playlist page");
            for row in rows {
                ensure!(seen.insert(occurrence(row)?.0), "Duplicate playlist entry ID");
                items.push(row.clone());
            }
            if items.len() == total {
                return Ok(items);
            }
        }
    }
    pub async fn playlist(&self, key: &str, limit: usize) -> Result<PlaylistDetail> {
        if jelly(key) {
            let (source, id) = raw(key)?;
            let server = self.server(key)?;
            let info = server.get(&format!("/Items/{id}?userId={}", server.user)).await?;
            let mut tracks = vec![];
            for v in self.items(key).await? {
                let mut t = jellyfin::entry(source, &v)?.track;
                if let Some(e) = self.index().entries.get(&t.rating_key) {
                    t = e.track.clone();
                }
                t.playlist_item = occurrence(&v)?.0;
                tracks.push(t);
            }
            return Ok(detail(info["Name"].as_str().unwrap_or("Playlist").into(), tracks, limit));
        }
        let id = list_id(key)?;
        let db = self.db.lock().unwrap();
        let title = db.query_row("SELECT name FROM lists WHERE id=?", [id], |r| r.get(0))?;
        let mut stmt = db.prepare("SELECT id,track FROM members WHERE list=? ORDER BY pos")?;
        let mut tracks = vec![];
        for row in stmt.query_map([id], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
            let (id, json) = row?;
            let mut track: Track = serde_json::from_str(&json)?;
            if let Some(e) = self.index().entries.get(&track.rating_key) {
                track = e.track.clone()
            }
            track.playlist_item = id;
            tracks.push(track);
        }
        Ok(detail(title, tracks, limit))
    }
    pub async fn edit(&self, key: &str, edit: Edit<'_>) -> Result<()> {
        if jelly(key) {
            let server = self.server(key)?;
            let id = raw(key)?.1;
            let base = format!("/Playlists/{id}");
            match edit {
                Edit::Rename(name) => {
                    server.send(Method::POST, &base, Some(json!({"Name":name}))).await?;
                }
                Edit::Delete => {
                    let info = server.get(&format!("/Items/{id}?userId={}", server.user)).await?;
                    ensure!(info["Type"] == "Playlist", "Expected a playlist");
                    server.send(Method::DELETE, &format!("/Items/{id}"), None).await?;
                }
                op => {
                    let mut rows = self.items(key).await?.iter().map(occurrence).collect::<Result<Vec<_>>>()?;
                    let (item, after) = match op {
                        Edit::Remove(i) => (i, None),
                        Edit::Move(i, a) => (i, Some(a)),
                        _ => unreachable!(),
                    };
                    let pos = rows.iter().position(|r| r.0 == item).context("Playlist changed")?;
                    let entry = rows.remove(pos).1;
                    if let Some(after) = after {
                        let to = match after {
                            Some(prev) => rows.iter().position(|r| r.0 == prev).context("Playlist changed")? + 1,
                            None => 0,
                        };
                        server.send(Method::POST, &format!("{base}/Items/{entry}/Move/{to}"), None).await?;
                    } else {
                        server.send(Method::DELETE, &format!("{base}/Items?entryIds={entry}"), None).await?;
                    }
                }
            }
            return Ok(());
        }
        let id = list_id(key)?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let changed = match edit {
            Edit::Rename(name) => tx.execute("UPDATE lists SET name=? WHERE id=?", params![name, id])?,
            Edit::Delete => tx.execute("DELETE FROM lists WHERE id=?", [id])?,
            Edit::Remove(item) => tx.execute("DELETE FROM members WHERE id=? AND list=?", params![item, id])?,
            Edit::Move(item, after) => {
                let mut order = tx
                    .prepare("SELECT id FROM members WHERE list=? ORDER BY pos")?
                    .query_map([id], |r| r.get::<_, u64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let from = order.iter().position(|v| *v == item).context("Playlist changed")?;
                order.remove(from);
                let to = match after {
                    Some(prev) => order.iter().position(|v| *v == prev).context("Playlist changed")? + 1,
                    None => 0,
                };
                order.insert(to, item);
                for (pos, key) in order.iter().enumerate() {
                    tx.execute("UPDATE members SET pos=? WHERE id=?", params![pos, key])?;
                }
                1
            }
        };
        ensure!(changed > 0, "Playlist changed");
        tx.commit()?;
        Ok(())
    }
}

impl Client {
    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let Some(lib) = self.sources.as_ref() else { return self.plex_playlists().await };
        if self.endpoint().is_some()
            && let Ok(rows) = self.plex_playlists().await
        {
            lib.list_cache.lock().unwrap().insert("plex".into(), rows);
        }
        self.merged_lists(lib).await
    }
    pub(super) async fn merged_lists(&self, lib: &Library) -> Result<Vec<Playlist>> {
        let mut lists = lib.local_lists()?;
        for provider in &lib.sources {
            let Provider::Jellyfin(s) = provider else { continue };
            let start = lists.len();
            let Ok(data) =
                s.get(&format!("/Items?userId={}&recursive=true&includeItemTypes=Playlist&fields=ChildCount", s.user)).await
            else {
                if let Some(old) = lib.list_cache.lock().unwrap().get(&provider.id()) {
                    lists.extend(old.clone());
                }
                continue;
            };
            for item in data["Items"].as_array().into_iter().flatten() {
                if item["MediaType"].as_str().is_some_and(|v| v != "Audio") {
                    continue;
                }
                let Some(id) = item["Id"].as_str().filter(|id| id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')) else {
                    continue;
                };
                lists.push(Playlist {
                    rating_key: format!("{}-p{id}", provider.id()),
                    title: item["Name"].as_str().unwrap_or("Playlist").into(),
                    count: item["ChildCount"].as_u64().unwrap_or_default(),
                    thumb: format!("{}-i{id}", provider.id()),
                    smart: false,
                });
            }
            lib.list_cache.lock().unwrap().insert(provider.id(), lists[start..].to_vec());
        }
        if let Some(old) = lib.list_cache.lock().unwrap().get("plex") {
            lists.extend(old.clone());
        }
        Ok(lists)
    }
    pub async fn write_list(&self, title: Option<&str>, key: &str, keys: &[String]) -> Result<(String, u64)> {
        let lib = self.library()?;
        let index = lib.index();
        let mut tracks = vec![];
        for k in keys {
            if let Some(e) = index.entries.get(k) {
                tracks.push(e.track.clone())
            } else if external(k) {
                tracks.extend(index.tracks(k)?)
            } else {
                tracks.extend(self.plex_list_item(k).await?)
            }
        }
        ensure!(!tracks.is_empty(), "No tracks");
        let first = &tracks[0].rating_key;
        let native = jelly(first) && tracks.iter().all(|t| t.rating_key.get(..37) == first.get(..37));
        if (title.is_some() && native) || jelly(key) {
            ensure!(
                native && (title.is_some() || first.get(..37) == key.get(..37)),
                "Choose a playlist on the same Jellyfin server"
            );
            let server = lib.server(first)?;
            let ids = tracks.iter().map(|t| raw(&t.rating_key).map(|(_, id)| id)).collect::<Result<Vec<_>>>()?;
            if let Some(title) = title {
                let resp: Value = server
                    .send(
                        Method::POST,
                        "/Playlists",
                        Some(json!({"Name":title,"Ids":ids,"UserId":server.user,"MediaType":"Audio","IsPublic":false})),
                    )
                    .await?
                    .json()
                    .await?;
                let id = resp["Id"].as_str().context("Missing playlist ID")?;
                return Ok((format!("{}-p{id}", raw(first)?.0), ids.len() as u64));
            }
            for chunk in ids.chunks(100) {
                server
                    .send(
                        Method::POST,
                        &format!("/Playlists/{}/Items?ids={}&userId={}", raw(key)?.1, chunk.join(","), server.user),
                        None,
                    )
                    .await?;
            }
            return Ok((key.into(), ids.len() as u64));
        }
        lib.insert(title, key, &tracks)
    }
}
