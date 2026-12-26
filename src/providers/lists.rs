use super::routing::raw;
use super::*;
use crate::plex::PlaylistDetail;
use futures_util::{StreamExt, stream};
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
fn detail(title: String, tracks: Vec<Track>, count: u64) -> PlaylistDetail {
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
// Positions are ordered, not necessarily contiguous. Reuse a gap or an
// outside position when possible. Otherwise shift just the crossed rows.
fn move_member(tx: &rusqlite::Transaction<'_>, list: i64, item: u64, after: Option<u64>) -> Result<usize> {
    // Older databases allow tied or NULL positions. Only repair the list if
    // the move would have an ambiguous boundary, within the edit transaction.
    let ambiguous: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM members WHERE list=?1 AND pos IS NULL)
         OR EXISTS(SELECT 1 FROM members WHERE list=?1 AND pos IN
                   (SELECT pos FROM members WHERE id IN (?2,?3)) GROUP BY pos HAVING count(*)>1)",
        params![list, item, after],
        |r| r.get(0),
    )?;
    if ambiguous {
        tx.execute(
            "WITH numbered AS MATERIALIZED (SELECT id,row_number() OVER (ORDER BY pos,id) AS slot FROM members WHERE list=?)
             UPDATE members SET pos=numbered.slot FROM numbered WHERE members.id=numbered.id",
            [list],
        )?;
    }
    let position = |id: u64| -> Result<i64> {
        tx.query_row("SELECT pos FROM members WHERE list=? AND id=?", params![list, id], |r| r.get(0)).context("Playlist changed")
    };
    let from = position(item)?;
    let to = if let Some(prev) = after {
        ensure!(prev != item, "Playlist changed");
        let anchor = position(prev)?;
        let next: Option<i64> =
            tx.query_row("SELECT min(pos) FROM members WHERE list=? AND pos>?", params![list, anchor], |r| r.get(0))?;
        let target = anchor.checked_add(1).context("Playlist position overflow")?;
        if next == Some(from) {
            return Ok(1);
        }
        if next != Some(target) {
            target
        } else if from < anchor {
            tx.execute("UPDATE members SET pos=pos-1 WHERE list=? AND pos>? AND pos<=?", params![list, from, anchor])?;
            anchor
        } else {
            tx.execute("UPDATE members SET pos=pos+1 WHERE list=? AND pos>? AND pos<?", params![list, anchor, from])?;
            target
        }
    } else {
        let first: i64 = tx.query_row("SELECT min(pos) FROM members WHERE list=?", [list], |r| r.get(0))?;
        if first == from {
            return Ok(1);
        }
        first.checked_sub(1).context("Playlist position overflow")?
    };
    Ok(tx.execute("UPDATE members SET pos=? WHERE list=? AND id=?", params![to, list, item])?)
}

fn occurrence(v: &Value) -> Result<(u64, &str)> {
    let entry = v["PlaylistItemId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        .context("Missing playlist entry ID")?;
    Ok((u64::from_str_radix(&hash(entry)[..16], 16)?, entry))
}

// Jellyfin takes a numeric destination. Recheck positions from earlier pages
// because an intervening reorder can leave the total and all IDs unchanged.
async fn move_destination(
    server: &jellyfin::Server,
    base: &str,
    rows: &[(u64, String)],
    last_page: usize,
    pos: usize,
    after: Option<u64>,
) -> Result<usize> {
    let Some(prev) = after else { return Ok(0) };
    let anchor = rows.iter().position(|r| r.0 == prev).context("Playlist changed")?;
    ensure!(pos != anchor, "Playlist changed");
    let start = anchor.min(pos);
    if start < last_page {
        // Both endpoints must come from one response. A pair of single-row
        // requests could straddle another reorder. Reject incomplete spans.
        let expected = &rows[start..=anchor.max(pos)];
        let page = server
            .get(&format!("{base}/Items?userId={}&startIndex={start}&limit={}", server.user, expected.len()))
            .await?;
        let items = page["Items"].as_array().context("Missing playlist items")?;
        ensure!(
            page["TotalRecordCount"] == rows.len()
                && items.len() == expected.len()
                && items.iter().zip(expected).all(|(v, (_, entry))| v["PlaylistItemId"].as_str() == Some(entry.as_str())),
            "Playlist changed or Jellyfin did not return the full move range"
        );
    }
    // Removing a row above the anchor also moves the anchor up one slot.
    Ok(anchor + usize::from(pos > anchor))
}

impl Library {
    pub fn local_lists(&self) -> Result<Vec<Playlist>> {
        let db = self.db.lock().unwrap();
        let mut stmt =
            db.prepare("SELECT id,name,(SELECT count(*) FROM members WHERE list=lists.id) FROM lists ORDER BY id DESC")?;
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
        let last: i64 = tx.query_row("SELECT coalesce(max(pos),-1) FROM members WHERE list=?", [list], |r| r.get(0))?;
        let pos = last.checked_add(1).context("Playlist position overflow")?;
        {
            let mut insert = tx.prepare("INSERT INTO members(list,pos,track) VALUES(?,?,?)")?;
            for (i, t) in tracks.iter().enumerate() {
                let at = pos.checked_add(i as i64).context("Playlist position overflow")?;
                insert.execute(params![list, at, serde_json::to_string(t)?])?;
            }
        }
        tx.commit()?;
        Ok((format!("src-p{list}"), tracks.len() as u64))
    }
    // Consume one Jellyfin page at a time. Playback only needs a prefix,
    // but edits must validate occurrence IDs across the entire current list.
    // Return the total and the starting position of the last page read.
    async fn items(
        &self,
        key: &str,
        limit: usize,
        mut visit: impl FnMut(&Value, u64, &str) -> Result<()>,
    ) -> Result<(u64, usize)> {
        let s = self.server(key)?;
        let id = raw(key)?.1;
        let mut offset = 0;
        let mut count = None;
        let mut seen = HashSet::new();
        loop {
            let size = (limit - offset).clamp(1, 500);
            let page = s.get(&format!("/Playlists/{id}/Items?userId={}&startIndex={offset}&limit={size}", s.user)).await?;
            let total = usize::try_from(page["TotalRecordCount"].as_u64().context("Incomplete playlist")?)?;
            ensure!(*count.get_or_insert(total) == total, "Playlist changed");
            let rows = page["Items"].as_array().context("Missing playlist items")?;
            ensure!(offset + rows.len() <= total && (!rows.is_empty() || offset == total), "Invalid playlist page");
            for row in rows.iter().take(limit - offset) {
                let (item, entry) = occurrence(row)?;
                ensure!(seen.insert(item), "Duplicate playlist entry ID");
                visit(row, item, entry)?;
            }
            let end = offset + rows.len();
            if end >= limit || end == total {
                return Ok((total as u64, offset));
            }
            offset = end;
        }
    }
    pub async fn playlist(&self, key: &str, limit: usize) -> Result<PlaylistDetail> {
        if jelly(key) {
            let (source, id) = raw(key)?;
            let server = self.server(key)?;
            let info = server.get(&format!("/Items/{id}?userId={}", server.user)).await?;
            let index = self.index();
            let mut tracks = vec![];
            let (count, _) = self
                .items(key, limit, |v, item, _| {
                    let mut t = jellyfin::entry(source, v)?.track;
                    if let Some(e) = index.entries.get(&t.rating_key) {
                        t = e.track.clone();
                    }
                    t.playlist_item = item;
                    tracks.push(t);
                    Ok(())
                })
                .await?;
            return Ok(detail(info["Name"].as_str().unwrap_or("Playlist").into(), tracks, count));
        }
        let id = list_id(key)?;
        let index = self.index();
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let (title, count) =
            tx.query_row("SELECT name,(SELECT count(*) FROM members WHERE list=lists.id) FROM lists WHERE id=?", [id], |r| {
                Ok((r.get(0)?, r.get::<_, u64>(1)?))
            })?;
        let limit = limit.min(count as usize);
        let mut tracks = Vec::with_capacity(limit);
        {
            let mut stmt = tx.prepare("SELECT id,track FROM members WHERE list=? ORDER BY pos,id LIMIT ?")?;
            let mut rows = stmt.query(params![id, limit])?;
            while let Some(row) = rows.next()? {
                let mut track: Track = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                if let Some(e) = index.entries.get(&track.rating_key) {
                    track = e.track.clone();
                }
                track.playlist_item = row.get(0)?;
                tracks.push(track);
            }
        }
        tx.commit()?;
        drop(db);
        Ok(detail(title, tracks, count))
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
                    let mut rows = vec![];
                    let (_, last_page) = self
                        .items(key, usize::MAX, |_, item, entry| {
                            rows.push((item, entry.to_owned()));
                            Ok(())
                        })
                        .await?;
                    let (item, after) = match op {
                        Edit::Remove(i) => (i, None),
                        Edit::Move(i, a) => (i, Some(a)),
                        _ => unreachable!(),
                    };
                    let pos = rows.iter().position(|r| r.0 == item).context("Playlist changed")?;
                    let entry = &rows[pos].1;
                    if let Some(after) = after {
                        let to = move_destination(server, &base, &rows, last_page, pos, after).await?;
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
            Edit::Move(item, after) => move_member(&tx, id, item, after)?,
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
            let source = provider.id();
            let start = lists.len();
            let Ok(data) =
                s.get(&format!("/Items?userId={}&recursive=true&includeItemTypes=Playlist&fields=ChildCount", s.user)).await
            else {
                if let Some(old) = lib.list_cache.lock().unwrap().get(&source) {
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
                    rating_key: format!("{source}-p{id}"),
                    title: item["Name"].as_str().unwrap_or("Playlist").into(),
                    count: item["ChildCount"].as_u64().unwrap_or_default(),
                    thumb: format!("{source}-i{id}"),
                    smart: false,
                });
            }
            lib.list_cache.lock().unwrap().insert(source, lists[start..].to_vec());
        }
        if let Some(old) = lib.list_cache.lock().unwrap().get("plex") {
            lists.extend(old.clone());
        }
        Ok(lists)
    }
    pub async fn write_list(&self, title: Option<&str>, key: &str, keys: &[String]) -> Result<(String, u64)> {
        let lib = self.library()?;
        let index = lib.index();
        // Mixed playlists need Plex metadata for each track or album. Overlap
        // the reads, then consume each result in the original selection order.
        let reads = (0..keys.len()).filter(|&i| !external(&keys[i])).map(|i| self.plex_list_item(&keys[i]));
        let mut plex = stream::iter(reads).buffered(8);
        let mut tracks = vec![];
        for k in keys {
            if !external(k) {
                let resolved = plex.next().await.context("Missing Plex item")??;
                ensure!(!resolved.is_empty(), "No playable tracks for Plex item {k}");
                tracks.extend(resolved);
            } else if let Some(e) = index.entries.get(k) {
                tracks.push(e.track.clone())
            } else {
                tracks.extend(index.tracks(k)?)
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
            let mut confirmed = 0;
            for chunk in ids.chunks(100) {
                server
                    .send(
                        Method::POST,
                        &format!("/Playlists/{}/Items?ids={}&userId={}", raw(key)?.1, chunk.join(","), server.user),
                        None,
                    )
                    .await
                    .with_context(|| {
                        format!("Jellyfin confirmed {confirmed} of {} tracks. Check the playlist before retrying", ids.len())
                    })?;
                confirmed += chunk.len();
            }
            return Ok((key.into(), ids.len() as u64));
        }
        lib.insert(title, key, &tracks)
    }
}
