use super::*;
use crate_audio::audio::Source;
use serde_json::json;
use std::io::{Read, Write};

fn wav(path: &Path) {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(19236u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    for n in [16u32, 0x00020001, 48000, 192000, 0x00100004] {
        bytes.extend(n.to_le_bytes());
    }
    bytes.extend(b"data");
    bytes.extend(19200u32.to_le_bytes());
    bytes.extend(0i16.to_le_bytes().repeat(9600));
    std::fs::write(path, bytes).unwrap();
}
fn client(lib: Arc<Library>) -> Client {
    let mut c = Client::new("offline://crate".into(), String::new());
    c.sources = Some(lib);
    c
}

#[test]
fn existing_history_is_indexed_without_losing_repeated_plays() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE history(id TEXT,played INTEGER);
        INSERT INTO history VALUES('a',1),('b',3),('a',2),('a',2);")?;
    let lib = Library::new(Config { sources: vec![] }, false, db)?;
    let db = lib.db.lock().unwrap();
    let plays: (usize, i64) = db.query_row("SELECT count(*),max(played) FROM history WHERE id='a'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    assert_eq!(plays, (3, 2));
    for (query, index) in [
        ("SELECT count(*),max(played) FROM history WHERE id='a'", "history_by_track"),
        ("SELECT id,played FROM history ORDER BY played DESC LIMIT 200", "history_by_date"),
    ] {
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {query}"))?;
        let plan = stmt.query_map([], |row| row.get::<_, String>(3))?.collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(plan.iter().any(|step| step.contains(index)), "{plan:?}");
    }
    Ok(())
}

#[tokio::test]
async fn local_catalog_survives_restart_and_preserves_list_occurrences() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("Music");
    std::fs::create_dir(&root)?;
    let song = root.join("Beyoncé.wav");
    wav(&song);
    std::fs::write(root.join("cover.jpg"), b"fixture")?;
    std::os::unix::fs::symlink(&song, root.join("link.wav"))?;
    let p = Config::folder(root.to_str().unwrap())?;
    let id = p.id();
    let open = || Library::new(Config { sources: vec![p.clone()] }, false, Connection::open(dir.path().join("db"))?);
    let lib = open()?;
    let c = client(lib.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (reload, rr) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn({
        let c = c.clone();
        let lib = lib.clone();
        async move { lib.sync(c, "music".into(), tx, rr).await }
    });
    let albums = rx.recv().await.unwrap().1?;
    assert_eq!(albums.len(), 1);
    let a = &albums[0];
    let tracks = c.tracks(&a.rating_key).await?;
    assert_eq!(tracks.len(), 1);
    let track = &tracks[0];
    assert_eq!(track.duration_ms, 100);
    assert_eq!(c.art(&a.thumb).await?, b"fixture");
    assert_eq!(c.search("beyonce", "").await?[0].rating_key, track.rating_key);
    assert_eq!(c.artist(&a.artist_key, "").await?.popular.len(), 1);
    assert!(matches!(lib.source(track,96)?,Source::File(p) if p==song));
    c.rate(&track.rating_key, Some(10)).await?;
    c.timeline(&track.rating_key, "playing", 0, 100).await?;
    c.timeline(&track.rating_key, "stopped", 100, 100).await?;
    assert_eq!(c.history("", 10).await?.len(), 1);
    let (key, n) = c.create_playlist("Both", &[a.rating_key.clone(), track.rating_key.clone()]).await?;
    assert_eq!(n, 2);
    let list = c.playlist_detail(&key, 100).await?;
    assert_ne!(list.item_ids[0], list.item_ids[1]);
    c.move_playlist_item(&key, list.item_ids[1], None).await?;
    assert_eq!(c.playlist_detail(&key, 100).await?.item_ids[0], list.item_ids[1]);
    c.remove_from_playlist(&key, list.item_ids[0]).await?;
    c.rename_playlist(&key, "Other").await?;
    drop(reload);
    task.await?;
    drop(c);
    drop(lib);
    let lib = open()?;
    let c = client(lib.clone());
    assert_eq!(c.track_detail(&track.rating_key, 0).await?.rating, Some(10.));
    assert_eq!(c.playlist_detail(&key, 100).await?.title, "Other");
    assert_eq!(c.playlists().await?[0].count, 1);
    c.delete_playlist(&key).await?;
    assert!(c.playlists().await?.is_empty());
    assert!(song.exists());
    let old = lib.index();
    let Provider::Local { registration, .. } = &p else { unreachable!() };
    let mut repeated = local::scan(&root, &id, &old, registration.as_deref())?.0;
    repeated.push(repeated[0].clone());
    assert!(lib.replace(&id, repeated).is_err());
    lib.reload()?;
    assert_eq!(lib.index().albums.len(), 1);
    std::fs::remove_file(song)?;
    lib.replace(&id, local::scan(&root, &id, &old, registration.as_deref())?.0)?;
    lib.reload()?;
    assert!(lib.index().albums.is_empty());
    Ok(())
}

#[test]
fn source_config_is_private_and_removal_preserves_originals() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().to_str().unwrap();
    for _ in 0..2 {
        Config::add(Config::folder(path)?)?;
    }
    assert_eq!(Config::load()?.sources.len(), 1);
    assert_eq!(Config::path().metadata()?.permissions().mode() & 0o777, 0o600);
    Config::remove(&Config::load()?.sources[0].id())?;
    assert!(dir.path().is_dir());
    assert!(Config::load()?.sources.is_empty());
    Ok(())
}

fn fixture(replies: Vec<serde_json::Value>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/base", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut requests = vec![];
        for reply in replies {
            let start = Instant::now();
            let mut s = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if start.elapsed() < Duration::from_secs(6) => std::thread::sleep(Duration::from_millis(2)),
                    Err(e) => panic!("fixture {e}"),
                }
            };
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut input = BufReader::new(&s);
            let head = (&mut input).lines().map(|l| l.unwrap()).take_while(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
            let n =
                head.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length: ")?.parse::<usize>().ok()).unwrap_or(0);
            let mut bytes = vec![0; n];
            input.read_exact(&mut bytes).unwrap();
            requests.push(format!("{head}\n{}", String::from_utf8_lossy(&bytes)));
            let status = match reply.as_str() {
                Some("rejected") => "401 Unauthorized",
                Some("restarting") => "503 Service Unavailable",
                _ => "200 OK",
            };
            let data = reply.to_string();
            write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len()
            )
            .unwrap();
        }
        requests
    });
    (url, handle)
}
fn login() -> serde_json::Value {
    json!({"AccessToken":"fixtureSecret","ServerId":"ab","User":{"Id":"cd"}})
}
fn item() -> serde_json::Value {
    json!({"Id":"abcd","AlbumId":"ef","Album":"Music","Artists":["Band"],"Name":"The Song","Container":"flac","IndexNumber":2,"RunTimeTicks":20000000,"UserData":{"IsFavorite":true}})
}
#[tokio::test]
async fn older_playlists_gain_order_index_and_load_only_requested_tracks() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE lists(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL);
        CREATE TABLE members(id INTEGER PRIMARY KEY AUTOINCREMENT,list INTEGER REFERENCES lists ON DELETE CASCADE,pos INTEGER,track TEXT);
        INSERT INTO lists(name) VALUES('Empty'),('Favorites');
        INSERT INTO members(list,pos,track) VALUES(2,9,'broken'),(2,5,'{\"title\":\"Second\",\"duration_ms\":42}'),
            (2,0,'{\"title\":\"First\",\"duration_ms\":100}');")?;
    let lib = Library::new(Config { sources: vec![] }, false, db)?;
    {
        let db = lib.db.lock().unwrap();
        let mut stmt = db.prepare("EXPLAIN QUERY PLAN SELECT id,track FROM members WHERE list=2 ORDER BY pos,id LIMIT 2")?;
        let plan = stmt.query_map([], |row| row.get::<_, String>(3))?.collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(plan.iter().any(|line| line.contains("members_by_list_pos")), "{plan:?}");
    }
    let lists = lib.local_lists()?;
    assert_eq!((lists[0].count, lists[1].count), (3, 0));
    let limited = lib.playlist("src-p2", 2).await?;
    assert_eq!((limited.title.as_str(), limited.count, limited.loaded, limited.duration_ms), ("Favorites", 3, 2, 142));
    assert!(limited.capped);
    assert_eq!(limited.item_ids, [3, 2]);
    assert_eq!(limited.tracks[0].title, "First");
    assert!(lib.playlist("src-p2", 3).await.is_err());
    let zero = lib.playlist("src-p2", 0).await?;
    assert!(zero.capped && zero.tracks.is_empty() && zero.count == 3);
    assert!(!lib.playlist("src-p1", usize::MAX).await?.capped);
    Ok(())
}

#[tokio::test]
async fn tied_playlist_positions_keep_row_order_and_roll_back_failed_moves() -> Result<()> {
    let lib = Library::new(Config { sources: vec![] }, false, Connection::open_in_memory()?)?;
    lib.db.lock().unwrap().execute_batch(
        "INSERT INTO lists(name) VALUES('Ties');
         INSERT INTO members(list,pos,track) VALUES(1,0,'{}'),(1,0,'{}'),(1,1,'{}'),(1,2,'{}');",
    )?;
    let c = client(lib.clone());
    let key = "src-p1";
    c.move_playlist_item(key, 2, None).await?;
    assert_eq!(c.playlist_detail(key, 10).await?.item_ids, [2, 1, 3, 4]);
    lib.db.lock().unwrap().execute_batch(
        "CREATE TEMP TRIGGER fail_move BEFORE UPDATE ON members WHEN OLD.id=4 BEGIN SELECT RAISE(ABORT,'blocked'); END;",
    )?;
    assert!(c.move_playlist_item(key, 4, Some(2)).await.is_err());
    let db = lib.db.lock().unwrap();
    let distinct: usize = db.query_row("SELECT count(DISTINCT pos) FROM members", [], |r| r.get(0))?;
    assert_eq!(distinct, 4);
    Ok(())
}

#[tokio::test]
async fn jellyfin_rechecks_an_earlier_page_before_a_positional_move() -> Result<()> {
    let row = |id: &str| json!({"PlaylistItemId":id});
    let (url, server) = fixture(vec![
        login(),
        json!({"Id":"ab"}),
        json!({"TotalRecordCount":4,"Items":[row("A"),row("B")]}),
        json!({"TotalRecordCount":4,"Items":[row("C"),row("D")]}),
        json!({"TotalRecordCount":4,"Items":[row("B"),row("A"),row("C"),row("D")]}),
        json!({"TotalRecordCount":4,"Items":[row("A"),row("B")]}),
        json!({"TotalRecordCount":4,"Items":[row("C"),row("D")]}),
        json!({"TotalRecordCount":4,"Items":[row("A"),row("C")]}),
    ]);
    let provider = Config::login(url, "user".into(), "pw".into()).await?;
    let Provider::Jellyfin(s) = &provider else { unreachable!() };
    s.verify().await?;
    let key = format!("{}-p123", provider.id());
    let lib = Library::new(Config { sources: vec![provider] }, false, Connection::open_in_memory()?)?;
    let id = |s: &str| u64::from_str_radix(&hash(s)[..16], 16).unwrap();
    let c = client(lib);
    // In the second case the moving track is still at index zero but the
    // anchor has moved. A failed POST must not count as detecting this.
    for (item, anchor) in [("D", "A"), ("A", "B")] {
        let err = c.move_playlist_item(&key, id(item), Some(id(anchor))).await.unwrap_err();
        assert!(err.to_string().starts_with("Playlist changed"), "{err}");
    }
    let requests = server.join().unwrap();
    assert!(requests[4].starts_with("GET /base/Playlists/123/Items?userId=cd&startIndex=0&limit=4 "));
    assert!(requests[7].starts_with("GET /base/Playlists/123/Items?userId=cd&startIndex=0&limit=2 "));
    assert!(requests[1..].iter().all(|r| r.starts_with("GET ")));
    Ok(())
}

#[tokio::test]
async fn jellyfin_partial_append_reports_the_confirmed_count() -> Result<()> {
    let (url, server) = fixture(vec![login(), json!({"Id":"ab"}), json!({}), json!("restarting")]);
    let provider = Config::login(url, "user".into(), "pw".into()).await?;
    let Provider::Jellyfin(s) = &provider else { unreachable!() };
    s.verify().await?;
    let id = provider.id();
    let lib = Library::new(Config { sources: vec![provider] }, false, Connection::open_in_memory()?)?;
    lib.replace(&id, vec![jellyfin::entry(&id, &item())?])?;
    lib.reload()?;
    let keys = vec![format!("{id}-tabcd"); 101];
    let err = client(lib).add_to_playlist(&format!("{id}-p123"), &keys).await.unwrap_err();
    assert_eq!(server.join().unwrap().len(), 4);
    assert!(err.to_string().contains("100 of 101"), "{err}");
    Ok(())
}

#[tokio::test]
async fn local_moves_match_vector_order_across_gaps_repeats_and_failed_edits() -> Result<()> {
    let lib = Library::new(Config { sources: vec![] }, false, Connection::open_in_memory()?)?;
    let c = client(lib.clone());
    let song = jellyfin::entry("src-l00000000000000000000000000000000", &item())?;
    let keys = vec![song.track.rating_key.clone(); 12];
    *lib.data.write().unwrap() = Arc::new(Index::build(vec![song]));
    let (key, _) = c.create_playlist("Repeats", &keys).await?;
    let (other, _) = c.create_playlist("Other", &keys[..1]).await?;
    let foreign = c.playlist_detail(&other, 1).await?.item_ids[0];
    let mut ids = c.playlist_detail(&key, usize::MAX).await?.item_ids;
    let removed = ids.remove(4);
    c.remove_from_playlist(&key, removed).await?;
    for (from, after) in
        [(foreign, None), (removed, None), (ids[1], Some(ids[1])), (ids[2], Some(foreign)), (ids[2], Some(removed))]
    {
        assert!(c.move_playlist_item(&key, from, after).await.is_err());
    }
    assert_eq!(c.playlist_detail(&key, 100).await?.item_ids, ids);
    let changes = || lib.db.lock().unwrap().total_changes();
    let before = changes();
    c.move_playlist_item(&key, ids[1], Some(ids[2])).await?;
    ids.swap(1, 2);
    assert_eq!(changes() - before, 2);
    for from in 0..ids.len() {
        for to in 0..ids.len() {
            let item = ids.remove(from);
            let after = to.checked_sub(1).map(|i| ids[i]);
            ids.insert(to, item);
            c.move_playlist_item(&key, item, after).await?;
            assert_eq!(c.playlist_detail(&key, 100).await?.item_ids, ids);
        }
    }
    c.add_to_playlist(&key, &keys[..1]).await?;
    let saved = c.playlist_detail(&key, 100).await?;
    assert_eq!(&saved.item_ids[..ids.len()], ids);
    assert_eq!(saved.loaded, ids.len() + 1);
    assert_eq!(c.playlist_detail(&other, 1).await?.item_ids, [foreign]);
    Ok(())
}

#[tokio::test]
async fn jellyfin_limits_reads_but_checks_all_entries_before_an_edit() -> Result<()> {
    let row = |id: &str| json!({"Id":"abc","Name":"Repeat","PlaylistItemId":id});
    let first = json!({"TotalRecordCount":3,"Items":[row("first"),row("second")]});
    let (url, server) = fixture(vec![
        login(),
        json!({"Id":"ab"}),
        json!({"Name":"List"}),
        first.clone(),
        first.clone(),
        json!({"TotalRecordCount":3,"Items":[row("first")]}),
        first.clone(),
        json!({"TotalRecordCount":4,"Items":[row("third"),row("fourth")]}),
        first,
        json!({"TotalRecordCount":3,"Items":[row("third")]}),
        json!({"TotalRecordCount":3,"Items":[row("first"),row("second")]}),
        json!({}),
    ]);
    let provider = Config::login(url, "user".into(), "pw".into()).await?;
    let Provider::Jellyfin(s) = &provider else { unreachable!() };
    s.verify().await?;
    let key = format!("{}-p123", provider.id());
    let lib = Library::new(Config { sources: vec![provider] }, false, Connection::open_in_memory()?)?;
    let c = client(lib);
    let d = c.playlist_detail(&key, 2).await?;
    assert_eq!((d.count, d.loaded, d.capped), (3, 2, true));
    assert_ne!(d.item_ids[0], d.item_ids[1]);
    assert!(c.remove_from_playlist(&key, d.item_ids[0]).await.is_err());
    assert!(c.move_playlist_item(&key, d.item_ids[1], None).await.is_err());
    c.move_playlist_item(&key, d.item_ids[0], Some(d.item_ids[1])).await?;
    let requests = server.join().unwrap();
    assert!(requests[3].starts_with("GET /base/Playlists/123/Items?userId=cd&startIndex=0&limit=2 "));
    assert!(requests[4..11].iter().all(|r| r.starts_with("GET ")));
    assert!(requests[11].starts_with("POST /base/Playlists/123/Items/first/Move/1 "));
    Ok(())
}

#[tokio::test]
async fn mixed_playlist_keeps_repeated_tracks_in_order_and_aborts_on_missing_metadata() -> Result<()> {
    let lib = Library::new(Config { sources: vec![] }, true, Connection::open_in_memory()?)?;
    let song = jellyfin::entry("src-l00000000000000000000000000000000", &item())?;
    let local = song.track.rating_key.clone();
    *lib.data.write().unwrap() = Arc::new(Index::build(vec![song]));
    let track = json!({"MediaContainer":{"Metadata":[
        {"ratingKey":"42","title":"Song","Media":[{"Part":[{"key":"/42"}]}]}
    ]}});
    let empty = json!({"MediaContainer":{"Metadata":[]}});
    let unavailable = json!({"MediaContainer":{"Metadata":[{"ratingKey":"100","title":"Unavailable"}]}});
    let (url, server) = fixture(vec![track.clone(), track, empty.clone(), unavailable, empty]);
    let mut c = Client::new(url, "fixture".into());
    c.sources = Some(lib.clone());
    let keys = vec!["42".to_owned(), local.clone(), "42".to_owned(), local.clone()];
    let (key, count) = c.create_playlist_chunked("Mixed", &keys).await?;
    assert_eq!(count, 4);
    assert!(c.add_to_playlist(&key, &[local.clone(), "99".to_owned()]).await.is_err());
    assert!(c.add_to_playlist(&key, &[local, "100".to_owned()]).await.is_err());
    let saved = c.playlist_tracks(&key, 10).await?;
    assert_eq!(saved.into_iter().map(|t| t.rating_key).collect::<Vec<_>>(), keys);
    assert_eq!(server.join().unwrap().len(), 5);
    Ok(())
}

#[tokio::test]
async fn jellyfin_checks_identity_before_sending_token_and_rejects_partial_lists() -> Result<()> {
    let (url, server) = fixture(vec![login(), json!({"Id":"ba"}), json!({"Id":"ab"}), json!({"TotalRecordCount":1,"Items":[]})]);
    let p = Config::login(url, "user".into(), "pw".into()).await?;
    let Provider::Jellyfin(s) = &p else { unreachable!() };
    assert!(s.scan(&p.id()).await.is_err());
    assert!(s.header().is_err());
    assert!(s.scan(&p.id()).await.is_err());
    let requests = server.join().unwrap();
    assert!(requests[..3].iter().all(|r| !r.contains("fixtureSecret")));
    assert!(requests[3].contains("fixtureSecret"));
    Ok(())
}
#[tokio::test]
async fn jellyfin_routes_playback_downloads_and_writes_only_to_its_own_server() -> Result<()> {
    let (url, server) = fixture(vec![
        login(),
        json!({"Id":"ab"}),
        json!({"TotalRecordCount":1,"Items":[item()]}),
        json!("cover"),
        json!("music"),
        json!({}),
        json!({}),
        json!({}),
        json!({}),
        json!({"Id":"ef01"}),
        json!({"Name":"List","Type":"Playlist"}),
        json!({"TotalRecordCount":1,"Items":[{"Id":"abcd","Name":"The Song","AlbumId":"ef","PlaylistItemId":"1234"}]}),
    ]);
    let provider = Config::login(url, "user".into(), "pw".into()).await?;
    let id = provider.id();
    let cfg = Config { sources: vec![provider] };
    let config = toml::to_string(&cfg)?;
    assert!(!config.contains("\"pw\""));
    let lib = Library::new(toml::from_str(&config)?, false, Connection::open_in_memory()?)?;
    let Provider::Jellyfin(s) = &lib.sources[0] else { unreachable!() };
    let data = s.scan(&id).await?;
    lib.replace(&id, data)?;
    lib.reload()?;
    let c = client(lib.clone());
    let album = lib.snapshot()?.remove(0);
    let track = c.tracks(&album.rating_key).await?.remove(0);
    assert_eq!((track.track_no, track.duration_ms, track.rating), (2, 2000, Some(10.)));
    assert!(s.audio("abcd", 192).contains("audioBitRate=192000"));
    assert!(s.audio("abcd", 0).contains("static=true"));
    assert_eq!(c.art(&album.thumb).await?, b"\"cover\"");
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("song.flac");
    c.download(&track.part_key, &dest, Default::default(), Default::default()).await?;
    assert_eq!(std::fs::read(dest)?, b"\"music\"");
    c.rate(&track.rating_key, None).await?;
    // A stale page from an in-flight scan must not undo the clear.
    lib.replace(&id, vec![jellyfin::entry(&id, &item())?])?;
    assert_eq!(lib.rating(&track.rating_key)?, None);
    for (state, ms) in [("playing", 0), ("paused", 1100), ("stopped", 1200)] {
        c.timeline(&track.rating_key, state, ms, 2000).await?;
    }
    let (list, count) = c.create_playlist("List", &[track.rating_key]).await?;
    assert_eq!(count, 1);
    assert_eq!(c.playlist_detail(&list, 50).await?.tracks.len(), 1);
    let requests = server.join().unwrap();
    assert!(requests[0].contains("/base/Users/AuthenticateByName") && requests[0].contains("\"Pw\":\"pw\""));
    for r in &requests[2..] {
        assert!(
            r.contains("fixtureSecret")
                && !r.to_lowercase().contains("x-plex")
                && !r.lines().next().unwrap().contains("fixtureSecret")
        );
    }
    assert!(requests[4].contains("/Audio/abcd/stream?static=true"));
    assert!(requests[5].starts_with("DELETE /base/UserFavoriteItems/abcd"));
    assert!(requests[6].starts_with("POST /base/Sessions/Playing "));
    assert!(requests[7].contains("/Playing/Progress") && requests[7].contains("11000000"));
    assert!(requests[8].contains("/Playing/Stopped"));
    assert!(requests[9].contains("\"Ids\":[\"abcd\"]"));
    Ok(())
}

#[test]
#[ignore = "generates silent tagged fixtures using ffmpeg"]
fn tagged_formats_and_embedded_cover() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let run = |args: &[&str]| -> Result<()> {
        let status = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-threads", "1"])
            .args(args)
            .current_dir(dir.path())
            .status()?;
        ensure!(status.success(), "fixture generation failed");
        Ok(())
    };
    run(&["-f", "lavfi", "-i", "color=red:size=32x32", "-frames:v", "1", "-threads", "1", "example.png"])?;
    for (codec, ext) in
        [("flac", "flac"), ("libmp3lame", "mp3"), ("alac", "m4a"), ("aac", "m4a"), ("libvorbis", "ogg"), ("libopus", "opus")]
    {
        let mut args = vec!["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo"];
        if codec == "flac" {
            args.extend(["-i", "example.png", "-map", "0:a", "-map", "1:v", "-c:v", "copy", "-disposition:v", "attached_pic"]);
        }
        let file = format!("{codec}.{ext}");
        args.extend([
            "-t",
            "0.5",
            "-c:a",
            codec,
            "-metadata",
            "title=Song",
            "-metadata",
            "album=Album",
            "-metadata",
            "artist=Björk",
            "-metadata",
            "track=3",
            "-metadata",
            "disc=2",
            &file,
        ]);
        run(&args)?;
    }
    let items = local::scan(dir.path(), "src-ltest", &Index::default(), None)?.0;
    assert_eq!(items.len(), 6);
    assert!(items.iter().any(|e| e.codec == "alac"));
    for entry in items {
        let t = &entry.track;
        assert_eq!(
            (&*t.title, &*t.album_title, &*t.artist, t.track_no, t.disc),
            ("Song", "Album", "Björk", 3, 2),
            "{:?}",
            entry.path
        );
        assert!((400..650).contains(&t.duration_ms), "{:?} {}", entry.path, t.duration_ms);
        if entry.codec == "flac" {
            assert_eq!(local::cover(&entry)?, std::fs::read(dir.path().join("example.png"))?)
        }
    }
    Ok(())
}

#[tokio::test]
async fn merged_catalog_preserves_distinct_editions_and_isolates_source_filters() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cfg = Config { sources: vec![Config::folder(dir.path().to_str().unwrap())?] };
    let id = cfg.sources[0].id();
    let lib = Library::new(cfg, true, Connection::open_in_memory()?)?;
    let mut local = jellyfin::entry(&id, &item())?;
    local.path = Some(dir.path().join("t.flac"));
    std::fs::write(local.path.as_ref().unwrap(), b"test")?;
    let remote = jellyfin::entry("src-j00000000000000000000000000000000", &item())?;
    let mut edition = remote.clone();
    edition.track.album_key.push('2');
    edition.track.rating_key.push('2');
    edition.track.duration_ms += 5000;
    let plex = Album {
        added_at: 0,
        rating_key: "1".into(),
        artist_key: "2".into(),
        title: "Music".into(),
        artist: "Band".into(),
        thumb: String::new(),
        year: String::new(),
    };
    lib.db.lock().unwrap().execute("INSERT INTO albums VALUES('plex',?)", [serde_json::to_vec(&vec![plex])?])?;
    *lib.data.write().unwrap() = Arc::new(Index::build(vec![local.clone(), remote.clone(), edition.clone()]));
    let c = client(lib.clone());
    let albums = Arc::new(lib.snapshot()?);
    assert_eq!(albums.len(), 4);
    assert_eq!(lib.preferred(&remote.track), local.path);
    assert!(lib.preferred(&edition.track).is_none());
    let order = async |filter: &str| -> Result<Vec<String>> {
        let AlbumOrder::Snapshot { indices, .. } = c.album_order("", filter, albums.clone()).await? else { panic!("expected a mixed order") };
        Ok(indices.iter().map(|&i| albums[i].rating_key.clone()).collect())
    };
    assert_eq!(order("sort=titleSort").await?.len(), 3);
    assert_eq!(order("source=plex&sort=titleSort").await?, vec!["1"]);
    assert_eq!(order(&format!("source={id}&sort=titleSort")).await?, vec![local.track.album_key]);
    let hits = c.search(&local.track.title, "").await?;
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().any(|h| h.rating_key == local.track.rating_key));
    assert!(hits.iter().any(|h| h.rating_key == edition.track.rating_key));
    let mixed = [local.track.rating_key, remote.track.rating_key];
    let (key, count) = c.create_playlist("Across sources", &mixed).await?;
    assert_eq!(count, 2);
    assert_eq!(c.playlist_tracks(&key, 10).await?[1].rating_key, mixed[1]);
    assert!(c.add_to_playlist("123", &mixed).await.is_err());
    Ok(())
}

#[tokio::test]
async fn mixed_orders_use_the_displayed_albums_and_keep_ties_and_plex_ranks() -> Result<()> {
    let lib = Library::new(Config::default(), true, Connection::open_in_memory()?)?;
    let c = client(lib.clone());
    // The displayed snapshot can be ahead of or behind the database.
    // This one has two tied local albums and three Plex albums.
    let albums = Arc::new(["3", "src-lb", "2", "src-la", "1"].map(|key| Album {
        rating_key: key.into(), artist_key: String::new(), title: "Tie".into(), artist: "Band".into(),
        added_at: 123, year: "1993".into(), thumb: String::new(),
    }).to_vec());
    let order = async |query: &str| -> Result<Vec<usize>> {
        let AlbumOrder::Snapshot { indices, .. } = c.album_order("1", query, albums.clone()).await? else { panic!("expected a mixed order") };
        Ok(indices)
    };
    assert_eq!(order("sort=titleSort").await?, [0, 1, 2, 3, 4]);
    assert_eq!(order("source=src-l&decade=1990&sort=year:desc").await?, [1, 3]);
    lib.db.lock().unwrap().execute_batch("INSERT INTO rating VALUES('src-la',9),('src-lb',9)")?;
    let (url, server) = fixture(vec![json!({"MediaContainer":{"Metadata":[
        {"ratingKey":"1","title":"One"},{"ratingKey":"3","title":"Three"}
    ]}})]);
    c.connect(url, String::new());
    assert_eq!(order("userRating>>=8&sort=userRating:desc").await?, [1, 3, 4, 0]);
    assert_eq!(server.join().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn indexed_edition_counts_preserve_order_repeats_and_unknown_albums() -> Result<()> {
    let lib = Library::new(Config::default(), false, Connection::open_in_memory()?)?;
    let mut first = jellyfin::entry("src-j00000000000000000000000000000000", &item())?;
    first.codec = "flac".into();
    let mut second = first.clone();
    second.track.rating_key.push('2');
    let album = first.track.album_key.clone();
    *lib.data.write().unwrap() = Arc::new(Index::build(vec![first, second]));
    let facts = client(lib).edition_info(vec![album.clone(), "src-l-absent".into(), album.clone()]).await?;
    assert_eq!(facts, [(album.clone(), 2, "FLAC".into()), ("src-l-absent".into(), 0, String::new()), (album, 2, "FLAC".into())]);
    Ok(())
}

#[test]
fn artist_preview_and_album_stats_keep_track_order_plays_and_cleared_ratings() -> Result<()> {
    let lib = Library::new(Config::default(), false, Connection::open_in_memory()?)?;
    let mut entries = Vec::new();
    for i in (1..=12).rev() {
        let mut e = jellyfin::entry("src-j00000000000000000000000000000000", &item())?;
        e.track.rating_key = format!("track{i}");
        e.track.album_key = "album".into();
        e.track.track_no = i;
        e.track.rating = Some(6.0);
        e.artist_key = "artist".into();
        entries.push(e);
    }
    *lib.data.write().unwrap() = Arc::new(Index::build(entries));
    lib.db.lock().unwrap().execute_batch("
        INSERT INTO rating VALUES('album',10),('track1',NULL),('track2',8);
        INSERT INTO history VALUES('track1',1),('track1',1),('track12',2);")?;
    let artist = lib.index().artist("artist")?;
    assert_eq!(artist.popular.iter().map(|row| row.0.track_no).collect::<Vec<_>>(), (1..=10).collect::<Vec<_>>());
    let detail = lib.album_detail("album")?;
    assert_eq!(detail.rating, Some(10.0));
    assert_eq!(detail.stats.len(), 12);
    assert_eq!(detail.stats["track1"], (2, None));
    assert_eq!(detail.stats["track2"], (0, Some(8.0)));
    assert_eq!(detail.stats["track12"], (1, Some(6.0)));
    assert!(lib.album_detail("absent").is_err());
    Ok(())
}

#[test]
fn scan_preserves_unreadable_subtrees_and_rejects_an_empty_replacement_root() -> Result<()> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("music");
    let sub = root.join("private");
    fs::create_dir_all(&sub)?;
    wav(&sub.join("first.wav"));
    let id = Config::folder(root.to_str().unwrap())?.id();
    let old = Index::build(local::scan(&root, &id, &Index::default(), None)?.0);
    assert_eq!(old.entries.len(), 1);
    wav(&root.join("second.wav"));
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))?;
    let entries = local::scan(&root, &id, &old, None);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700))?;
    assert_eq!(entries?.0.len(), 2);
    let mut detached = old;
    for entry in detached.entries.values_mut() {
        entry.mount = Some(sub.clone());
    }
    let (preserved, skipped) = local::scan(&root, &id, &detached, None)?;
    assert_eq!((preserved.len(), skipped), (2, 1));
    let old = detached;
    fs::rename(&root, dir.path().join("unmounted"))?;
    fs::create_dir(&root)?;
    assert!(local::scan(&root, &id, &old, None).is_err());
    let replacement = Config::folder(root.to_str().unwrap())?;
    assert_eq!(replacement.id(), id);
    let Provider::Local { registration, .. } = &replacement else { unreachable!() };
    assert!(local::scan(&root, &id, &old, registration.as_deref()).is_err());
    wav(&root.join("new.wav"));
    assert!(local::scan(&root, &id, &old, None).is_err());
    let (new, skipped) = local::scan(&root, &id, &old, registration.as_deref())?;
    assert_eq!((new.len(), skipped), (1, 0));
    assert_eq!(new[0].path.as_ref().unwrap(), &root.join("new.wav"));
    let accepted = Index::build(new);
    fs::rename(&root, dir.path().join("second-unmount"))?;
    fs::create_dir(&root)?;
    assert!(local::scan(&root, &id, &accepted, registration.as_deref()).is_err());
    Ok(())
}

#[test]
fn jellyfin_file_revisions_and_favorites_follow_refresh() -> Result<()> {
    let id = "src-j00000000000000000000000000000000";
    let lib = Library::new(Config { sources: vec![] }, false, Connection::open_in_memory()?)?;
    let mut v = item();
    v["DateCreated"] = json!("2024-01-01T00:00:00Z");
    v["MediaSources"] = json!([{"ETag":"old","Size":500}]);
    let mut old = jellyfin::entry(id, &v)?;
    assert_eq!(old.added_at, 1704067200);
    let track = &old.track;
    old.album_favorite = Some(false);
    lib.replace(id, vec![old.clone()])?;
    *lib.data.write().unwrap() = Arc::new(Index::build(vec![old.clone()]));
    assert_eq!(lib.rating(&track.rating_key)?, Some(10.));
    assert!(lib.scores("userRating:desc")?.is_empty());
    lib.db.lock().unwrap().execute("UPDATE rating SET value=6 WHERE id=?", [&track.rating_key])?;
    lib.replace(id, vec![old.clone()])?;
    assert_eq!(lib.rating(&track.rating_key)?, Some(6.));
    v["MediaSources"][0]["ETag"] = json!("new");
    v["UserData"]["IsFavorite"] = json!(false);
    let mut new = jellyfin::entry(id, &v)?;
    new.album_favorite = Some(true);
    assert_ne!(new.track.part_key, track.part_key);
    lib.replace(id, vec![new])?;
    assert_eq!(lib.rating(&track.rating_key)?, None);
    assert_eq!(lib.rating(&track.album_key)?, Some(10.));
    Ok(())
}

#[tokio::test]
async fn rejected_session_stops_automatic_requests() -> Result<()> {
    let (url, server) = fixture(vec![login(), json!({"Id":"ab"}), json!("rejected")]);
    let p = Config::login(url, "user".into(), "pw".into()).await?;
    let Provider::Jellyfin(s) = &p else { unreachable!() };
    assert!(s.scan(&p.id()).await.is_err());
    assert!(!s.offline());
    assert!(s.header().is_err());
    assert!(s.verify().await.unwrap_err().to_string().contains("Sign in"));
    assert_eq!(server.join().unwrap().len(), 3);
    Ok(())
}

#[tokio::test]
async fn selected_tracks_preserve_pick_order_and_failed_slots_across_sources() -> Result<()> {
    let dir = tempfile::tempdir()?;
    wav(&dir.path().join("local.wav"));
    let folder = Config::folder(dir.path().to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, true, Connection::open_in_memory()?)?;
    let entries = local::scan(dir.path(), &id, &Index::default(), None)?.0;
    let local = entries[0].track.clone();
    *lib.data.write().unwrap() = Arc::new(Index::build(entries));
    let (url, server) = fixture(vec![json!({"MediaContainer":{"Metadata":[
        {"ratingKey":"11","title":"First","Media":[{"Part":[{"key":"/1"}]}]},
        {"ratingKey":"12","title":"Second","Media":[{"Part":[{"key":"/2"}]}]}
    ]}})]);
    let mut c = Client::new(url, "fixture".into());
    c.sources = Some(lib);

    // Both local lookups resolve before the first HTTP response.
    let mut rows = c.selected_tracks(vec!["1".into(), "src-missing".into(), local.album_key]).await.into_iter();
    let first = rows.next().unwrap()?;
    assert_eq!(first.iter().map(|t| t.rating_key.as_str()).collect::<Vec<_>>(), ["11", "12"]);
    assert!(rows.next().unwrap().is_err());
    assert_eq!(rows.next().unwrap()?[0].rating_key, local.rating_key);
    assert!(rows.next().is_none());
    assert!(server.join().unwrap()[0].starts_with("GET /base/library/metadata/1/children "));
    Ok(())
}

#[tokio::test]
async fn unavailable_plex_preserves_local_home_and_lists() -> Result<()> {
    let dir = tempfile::tempdir()?;
    wav(&dir.path().join("track.wav"));
    let folder = Config::folder(dir.path().to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, true, Connection::open_in_memory()?)?;
    lib.replace(&id, local::scan(dir.path(), &id, &Index::default(), None)?.0)?;
    lib.reload()?;
    lib.db.lock().unwrap().execute("INSERT INTO lists(name) VALUES('Local')", [])?;
    // An unsupported scheme fails locally without any network request.
    let mut c = Client::new("fixture://unavailable".into(), "fixture".into());
    c.sources = Some(lib);
    let home = c.home("1").await?;
    assert!(home.retry.is_some());
    assert_eq!(home.rows[0].id, id);
    assert_eq!(home.playlists[0].title, "Local");
    assert_eq!(c.playlists().await?[0].title, "Local");
    Ok(())
}

#[tokio::test]
async fn legacy_nested_mount_warns_without_failing_refresh_and_can_be_replaced() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let sub = root.join("nested");
    std::fs::create_dir(&sub)?;
    wav(&sub.join("original.wav"));
    let cfg: Config = toml::from_str(&format!("[[sources]]\nkind='local'\nfolder='{}'", root.display()))?;
    let id = cfg.sources[0].id();
    let lib = Library::new(cfg, false, Connection::open_in_memory()?)?;
    let (mut entries, _) = local::scan(root, &id, &Index::default(), None)?;
    entries[0].mount = Some(sub.clone());
    // Match the 0.5.0 blob format, including the full 128-bit file stamp.
    assert!(!serde_json::to_string(&entries[0])?.contains("registration"));
    lib.replace(&id, entries)?;
    lib.reload()?;
    std::fs::rename(sub.join("original.wav"), sub.join("moved.wav"))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (reload, rr) = tokio::sync::mpsc::unbounded_channel();
    drop(reload);
    lib.sync(client(lib.clone()), String::new(), tx, rr).await;
    assert_eq!(rx.recv().await.unwrap().0, "cache");
    assert_eq!(rx.recv().await.unwrap().1?.len(), 1);
    assert!(lib.status.read().unwrap().is_empty());
    assert_eq!(lib.warnings.read().unwrap().len(), 1);
    Config::add(Config::folder(root.to_str().unwrap())?)?;
    let Provider::Local { registration, .. } = &Config::load()?.sources[0] else { unreachable!() };
    let (new, skipped) = local::scan(root, &id, &lib.index(), registration.as_deref())?;
    assert_eq!(skipped, 0);
    assert_eq!(new[0].path.as_ref().unwrap(), &sub.join("moved.wav"));
    Ok(())
}

#[tokio::test]
async fn rejected_download_blocks_future_requests_without_replacing_the_file() -> Result<()> {
    let (url, server) = fixture(vec![login(), json!({"Id":"ab"}), json!("rejected")]);
    let p = Config::login(url, "user".into(), "pw".into()).await?;
    let key = jellyfin::entry(&p.id(), &item())?.track.part_key;
    let lib = Library::new(Config { sources: vec![p] }, false, Connection::open_in_memory()?)?;
    let Provider::Jellyfin(s) = &lib.sources[0] else { unreachable!() };
    s.verify().await?;
    let c = client(lib.clone());
    let dir = tempfile::tempdir()?;
    let dest = dir.path().join("kept.flac");
    std::fs::write(&dest, b"kept")?;
    for _ in 0..2 {
        let e = c.download(&key, &dest, Default::default(), Default::default()).await.unwrap_err();
        assert!(e.to_string().contains("Sign in"));
    }
    assert!(s.auth.rejected());
    assert_eq!(std::fs::read(dest)?, b"kept");
    assert_eq!(server.join().unwrap().len(), 3);
    Ok(())
}

#[test]
fn readding_a_folder_retains_unreadable_tracks_and_reports_them() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let sub = root.join("nested");
    std::fs::create_dir(&sub)?;
    let path = sub.join("bad.wav");
    wav(&path);
    let id = Config::folder(root.to_str().unwrap())?.id();
    let mut old = Index::build(local::scan(root, &id, &Index::default(), None)?.0);
    old.entries.values_mut().next().unwrap().mount = Some(sub.clone());
    std::fs::write(&path, b"unreadable")?;
    std::fs::write(sub.join("._song.mp3"), b"sidecar")?;
    wav(&sub.join("good.wav"));
    let (new, skipped) = local::scan(root, &id, &old, Some("accepted"))?;
    assert_eq!((new.len(), skipped), (2, 1));
    assert!(new.iter().all(|e| e.registration.as_deref() == Some("accepted") && e.mount.is_none()));
    wav(&sub.join("another.wav"));
    let (next, skipped) = local::scan(root, &id, &Index::build(new), Some("accepted"))?;
    assert_eq!((next.len(), skipped), (3, 1));
    Ok(())
}

#[tokio::test]
async fn verified_server_recovers_after_a_temporary_public_probe_failure() -> Result<()> {
    let (url, server) = fixture(vec![login(), json!({"Id":"ab"}), json!("restarting"), json!({"Id":"ab"})]);
    let Provider::Jellyfin(s) = Config::login(url, "user".into(), "pw".into()).await? else { unreachable!() };
    s.verify().await?;
    s.verify().await?;
    assert!(s.header().is_ok());
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[1..].iter().all(|r| r.contains("/System/Info/Public") && !r.contains("fixtureSecret")));
    Ok(())
}

#[tokio::test]
async fn watcher_tracks_file_and_directory_changes_without_a_server_refresh() -> Result<()> {
    use std::time::Duration;
    use tokio::time::timeout;
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("music");
    std::fs::create_dir(&root)?;
    wav(&root.join("keep.wav"));
    let folder = Config::folder(root.to_str().unwrap())?;
    let lib = Library::new(Config { sources: vec![folder] }, false, Connection::open_in_memory()?)?;
    let c = client(lib.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (reload, rr) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn({
        let c = c.clone();
        let lib = lib.clone();
        async move { lib.sync(c, "music".into(), tx, rr).await }
    });
    async fn next(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::plex::AlbumResult>,
    ) -> Result<Option<crate::plex::AlbumResult>> {
        Ok(timeout(Duration::from_secs(10), rx.recv()).await?)
    }
    let writes = || lib.db.lock().unwrap().total_changes();
    let (from, res) = next(&mut rx).await?.unwrap();
    assert_eq!(from, "plex");
    let mut home = c.home("").await?;
    assert_eq!(res?.len(), 1);
    assert_eq!(writes(), 1);
    reload.send(())?;
    assert_eq!(next(&mut rx).await?.unwrap().0, "plex");
    assert_eq!(writes(), 1, "unchanged scans must not rewrite rows");
    let new = root.join("new.wav");
    wav(&new);
    let (from, res) = next(&mut rx).await?.unwrap();
    assert_eq!(from, "local");
    res?;
    assert_eq!(writes(), 2);
    assert_eq!(lib.index().entries.len(), 2);
    assert_eq!(c.search("new", "").await?.len(), 1);
    let moved = root.join("moved.wav");
    std::fs::rename(&new, &moved)?;
    assert_eq!(next(&mut rx).await?.unwrap().0, "local");
    assert_eq!(writes(), 4);
    assert!(c.search("new", "").await?.is_empty());
    assert_eq!(c.search("moved", "").await?.len(), 1);
    std::fs::remove_file(&moved)?;
    assert_eq!(next(&mut rx).await?.unwrap().0, "local");
    assert_eq!(writes(), 5);
    let other = dir.path().join("other");
    std::fs::create_dir(&other)?;
    wav(&other.join("incoming.wav"));
    std::fs::rename(&other, root.join("album"))?;
    assert_eq!(next(&mut rx).await?.unwrap().0, "local");
    lib.update_home_sources(&mut home);
    assert_eq!(home.rows.len(), 1);
    assert_eq!(home.rows[0].items.len(), 2);
    std::fs::rename(root.join("album"), &other)?;
    assert_eq!(next(&mut rx).await?.unwrap().0, "local");
    assert_eq!(lib.index().entries.len(), 1);
    assert_eq!(writes(), 7);
    drop(reload);
    timeout(Duration::from_secs(5), task).await??;
    Ok(())
}

#[test]
fn reload_checks_matching_local_files_even_when_rows_are_unchanged() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = Config::folder(dir.path().to_str().unwrap())?;
    let local_id = folder.id();
    let server = Provider::Jellyfin(serde_json::from_value(json!({
        "base":"http://localhost","server":"ab","user":"cd","token":"fixture","device":"test"
    }))?);
    let remote_id = server.id();
    let lib = Library::new(Config { sources: vec![folder, server] }, false, Connection::open_in_memory()?)?;
    let path = dir.path().join("t.flac");
    std::fs::write(&path, b"test")?;
    let mut local = jellyfin::entry(&local_id, &item())?;
    local.path = Some(path.clone());
    let remote = jellyfin::entry(&remote_id, &item())?;
    lib.replace(&local_id, vec![local])?;
    lib.replace(&remote_id, vec![remote.clone()])?;
    lib.reload()?;
    let first = lib.index();
    assert!(first.duplicates.contains(&remote.track.album_key));
    lib.reload()?;
    assert!(Arc::ptr_eq(&first, &lib.index()));
    std::fs::remove_file(&path)?;
    lib.reload()?;
    assert!(lib.index().duplicates.is_empty());
    assert_eq!(lib.index().search.len(), 2);
    std::fs::write(&path, b"test")?;
    lib.reload()?;
    assert!(lib.index().duplicates.contains(&remote.track.album_key));
    assert_eq!(lib.index().search.len(), 1);
    Ok(())
}

#[test]
fn another_source_commit_does_not_force_unchanged_tracks_through_sqlite() -> Result<()> {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let sources = vec![Config::folder(a.path().to_str().unwrap())?, Config::folder(b.path().to_str().unwrap())?];
    let lib = Library::new(Config { sources }, false, Connection::open_in_memory()?)?;
    let scan = |ix: usize, path: &Path| local::refresh(&lib, path, &lib.sources[ix].id(), None, None);
    wav(&a.path().join("a.wav"));
    assert_eq!(scan(0, a.path())?, (true, 0));
    lib.reload()?;
    wav(&b.path().join("b.wav"));
    assert_eq!(scan(1, b.path())?, (true, 0));
    // total_changes doesn't count upserts whose WHERE filters out the update.
    lib.db.lock().unwrap().execute_batch(
        "CREATE TEMP TRIGGER reject_insert BEFORE INSERT ON media BEGIN SELECT RAISE(ABORT, 'unexpected upsert'); END;"
    )?;
    assert_eq!(scan(0, a.path())?, (false, 0));
    lib.reload()?;
    assert_eq!(lib.index().entries.len(), 2);
    Ok(())
}

#[test]
fn refresh_reuses_only_a_current_index_and_reconciles_external_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("Music");
    std::fs::create_dir(&root)?;
    wav(&root.join("track.wav"));
    let folder = Config::folder(root.to_str().unwrap())?;
    let id = folder.id();
    let db = dir.path().join("catalog.sqlite3");
    let lib = Library::new(Config { sources: vec![folder] }, true, Connection::open(&db)?)?;
    let refresh = || local::refresh(&lib, &root, &id, None, None);
    assert_eq!(refresh()?, (true, 0));
    lib.reload()?;
    let first = lib.index();
    assert_eq!(first.entries.len(), 1);
    lib.seed_plex(&[Album { rating_key: "123".into(), ..first.albums[0].clone() }])?;
    assert_eq!(refresh()?, (false, 0));
    lib.reload()?;
    assert!(Arc::ptr_eq(&first, &lib.index()));
    assert_eq!(lib.snapshot()?.len(), 2);

    // A second connection may commit during a scan. Neither full reconciliation
    // nor the next reload may assume our cached track is still in the database.
    let other = Connection::open(&db)?;
    assert_eq!(other.execute("DELETE FROM media", [])?, 1);
    assert_eq!(refresh()?, (true, 0));
    lib.reload()?;
    assert!(!Arc::ptr_eq(&first, &lib.index()));
    assert_eq!(other.execute("DELETE FROM media", [])?, 1);
    lib.reload()?;
    assert!(lib.index().entries.is_empty());

    // A second scan can also finish before the first commit has been published.
    assert_eq!(refresh()?, (true, 0));
    std::fs::remove_file(root.join("track.wav"))?;
    assert_eq!(refresh()?, (true, 0));
    lib.reload()?;
    assert!(lib.index().entries.is_empty());
    Ok(())
}

#[test]
fn stale_folder_scan_rechecks_newly_recorded_nested_mounts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("Music");
    let mount = root.join("drive");
    std::fs::create_dir_all(&mount)?;
    wav(&root.join("root.wav"));
    let folder = Config::folder(root.to_str().unwrap())?;
    let id = folder.id();
    let open = || Library::new(Config { sources: vec![folder.clone()] }, false, Connection::open(dir.path().join("db"))?);
    let lib = open()?;
    local::refresh(&lib, &root, &id, None, None)?;
    lib.reload()?;

    // A second instance sees the mounted drive before it disappears again.
    let other = open()?;
    let track = mount.join("nested.wav");
    wav(&track);
    let (mut entries, _) = local::scan(&root, &id, &other.index(), None)?;
    entries.iter_mut().find(|e| e.path.as_ref() == Some(&track)).unwrap().mount = Some(mount);
    other.replace(&id, entries)?;
    std::fs::remove_file(&track)?;
    let (_, skipped) = local::refresh(&lib, &root, &id, None, None)?;
    lib.reload()?;
    assert_eq!(lib.index().entries.len(), 2);
    assert_eq!(skipped, 1);
    Ok(())
}

#[test]
fn cached_directory_move_and_changed_registration_force_full_scans() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let parent = root.join("artist.wav");
    let album = parent.join("album");
    std::fs::create_dir_all(&album)?;
    wav(&album.join("one.wav"));
    let sibling = root.join("sibling.wav");
    wav(&sibling);
    let folder = Config::folder(root.to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, false, Connection::open_in_memory()?)?;
    local::refresh(&lib, root, &id, None, None)?;
    lib.reload()?;
    std::fs::rename(&parent, root.join("moved"))?;
    // Only the vanished ancestor was reported, and its name looks like audio.
    assert_eq!(local::refresh(&lib, root, &id, None, Some(watch::Changes::file(parent)))?, (true, 0));
    lib.reload()?;
    let moved = root.join("moved/album/one.wav");
    assert!(lib.index().entries.values().any(|e| e.path.as_ref() == Some(&moved)));
    assert_eq!(lib.index().entries.len(), 2);

    std::fs::remove_file(&sibling)?;
    assert_eq!(local::refresh(&lib, root, &id, Some("new"), Some(watch::Changes::file(moved)))?, (true, 0));
    lib.reload()?;
    assert_eq!(lib.index().entries.len(), 1);
    assert_eq!(lib.index().entries.values().next().unwrap().registration.as_deref(), Some("new"));
    Ok(())
}

#[test]
fn targeted_scan_reconciles_only_selected_tracks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let first = root.join("one.wav");
    let second = root.join("two.wav");
    wav(&first);
    wav(&second);
    let p = Config::folder(root.to_str().unwrap())?;
    let id = p.id();
    let lib = Library::new(Config { sources: vec![p] }, false, Connection::open_in_memory()?)?;
    local::refresh(&lib, root, &id, None, None)?;
    lib.reload()?;
    let writes = || lib.db.lock().unwrap().total_changes();
    assert_eq!(writes(), 2);
    std::fs::remove_file(&second)?;
    let change = || watch::Changes::file(first.clone());
    assert_eq!(local::refresh(&lib, root, &id, None, Some(change()))?, (false, 0));
    assert_eq!(writes(), 2);
    std::fs::write(&first, b"incomplete")?;
    assert_eq!(local::refresh(&lib, root, &id, None, Some(change()))?, (false, 1));
    assert_eq!(writes(), 2);
    wav(&first);
    std::fs::OpenOptions::new().append(true).open(&first)?.write_all(&[0, 0])?;
    assert_eq!(local::refresh(&lib, root, &id, None, Some(change()))?, (true, 0));
    assert_eq!(writes(), 3);
    lib.reload()?;
    assert_eq!(lib.index().entries.len(), 2);
    assert_eq!(local::refresh(&lib, root, &id, None, None)?, (true, 0));
    assert_eq!(writes(), 4);
    Ok(())
}

#[tokio::test]
async fn unreadable_directory_does_not_disable_watches_and_refresh_repairs_them() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    let root = tempfile::tempdir()?;
    let closed = root.path().join("lost+found");
    let open = root.path().join("music");
    std::fs::create_dir(&closed)?;
    std::fs::create_dir(&open)?;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))?;
    let source = Config::folder(root.path().to_str().unwrap())?;
    let watches = watch::Watches::default();
    watches.register(std::slice::from_ref(&source));
    wav(&open.join("first.wav"));
    let first = tokio::time::timeout(Duration::from_secs(5), watches.batch()).await;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700))?;
    assert!(first?.contains_key(&source.id()));
    watches.register(std::slice::from_ref(&source));
    wav(&closed.join("restored.wav"));
    let restored = tokio::time::timeout(Duration::from_secs(5), watches.batch()).await?;
    assert!(restored.contains_key(&source.id()));
    Ok(())
}

#[test]
fn a_full_refresh_updates_open_local_pages_even_when_the_watch_batch_is_a_noop() -> Result<()> {
    use crate::View;
    let root = tempfile::tempdir()?;
    let folder = Config::folder(root.path().to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, false, Connection::open_in_memory()?)?;
    let first = root.path().join("one.wav");
    let second = root.path().join("two.wav");
    wav(&first);
    local::refresh(&lib, root.path(), &id, None, None)?;
    lib.reload()?;
    let mut album = View::Album { ix: 0, tracks: Some(vec![]) };
    let mut artist = View::Artist { key: lib.snapshot()?[0].artist_key.clone(), name: String::new(), info: None };
    wav(&second);
    local::refresh(&lib, root.path(), &id, None, None)?;
    lib.reload()?;
    assert_eq!(local::refresh(&lib, root.path(), &id, None, Some(watch::Changes::file(second.clone())))?, (false, 0));
    album.refresh_local(&lib.snapshot()?, &lib.index());
    artist.refresh_local(&lib.snapshot()?, &lib.index());
    assert!(matches!(album,View::Album{tracks:Some(t),..} if t.len()==2));
    assert!(matches!(&artist,View::Artist{info:Some(info),..} if info.popular.len()==2));
    std::fs::remove_file(first)?;
    std::fs::remove_file(second)?;
    local::refresh(&lib, root.path(), &id, None, None)?;
    lib.reload()?;
    artist.refresh_local(&lib.snapshot()?, &lib.index());
    assert!(matches!(artist, View::Library));
    Ok(())
}

#[test]
fn an_unrelated_watch_event_keeps_warnings_and_skips_other_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let first = root.join("first.wav");
    let other = root.join("other.wav");
    let folder = Config::folder(root.to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, false, Connection::open_in_memory()?)?;
    wav(&first);
    wav(&other);
    local::refresh(&lib, root, &id, None, None)?;
    lib.reload()?;
    std::fs::write(&first, b"broken")?;
    assert_eq!(local::refresh(&lib, root, &id, None, None)?, (false, 1));
    wav(&first);
    std::fs::remove_file(&other)?;
    assert_eq!(local::refresh(&lib, root, &id, None, Some(watch::Changes::file(other)))?, (true, 1));
    lib.reload()?;
    assert_eq!(local::refresh(&lib, root, &id, None, Some(watch::Changes::file(first)))?.1, 0);
    Ok(())
}

#[test]
fn nested_volume_cannot_confirm_the_root_drive_is_present() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let sub = root.join("nested");
    std::fs::create_dir(&sub)?;
    wav(&root.join("parent.wav"));
    wav(&sub.join("child.wav"));
    let id = Config::folder(root.to_str().unwrap())?.id();
    let (mut items, _) = local::scan(root, &id, &Index::default(), None)?;
    for entry in &mut items {
        if entry.path.as_ref().unwrap().starts_with(&sub) {
            entry.mount = Some(sub.clone());
        }
    }
    let old = Index::build(items.clone());
    assert!(local::root_tracks_overlap(&items, &old));
    items.retain(|e| e.mount.is_some());
    assert_eq!(items.len(), 1);
    assert!(!local::root_tracks_overlap(&items, &old));
    items[0].mount = None;
    assert!(!local::root_tracks_overlap(&items, &old));
    Ok(())
}
