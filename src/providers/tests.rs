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
    let open = || {
        Library::new(
            Config { sources: vec![Config::folder(root.to_str().unwrap())?] },
            false,
            Connection::open(dir.path().join("db"))?,
        )
    };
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
    let mut repeated = local::scan(&root, &id, &old)?.0;
    repeated.push(repeated[0].clone());
    assert!(lib.replace(&id, repeated).is_err());
    lib.reload()?;
    assert_eq!(lib.index().albums.len(), 1);
    std::fs::remove_file(song)?;
    lib.replace(&id, local::scan(&root, &id, &old)?.0)?;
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
            let status = if reply == json!("rejected") { "401 Unauthorized" } else { "200 OK" };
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
    let items = local::scan(dir.path(), "src-ltest", &Index::default())?.0;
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
    assert_eq!(lib.snapshot()?.len(), 4);
    assert_eq!(lib.preferred(&remote.track), local.path);
    assert!(lib.preferred(&edition.track).is_none());
    assert_eq!(c.album_keys_where("", "sort=titleSort").await?.len(), 3);
    assert_eq!(c.album_keys_where("", "source=plex&sort=titleSort").await?, vec!["1"]);
    assert_eq!(c.album_keys_where("", &format!("source={id}&sort=titleSort")).await?, vec![local.track.album_key]);
    let mixed = [local.track.rating_key, remote.track.rating_key];
    let (key, count) = c.create_playlist("Across sources", &mixed).await?;
    assert_eq!(count, 2);
    assert_eq!(c.playlist_tracks(&key, 10).await?[1].rating_key, mixed[1]);
    assert!(c.add_to_playlist("123", &mixed).await.is_err());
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
    let old = Index::build(local::scan(&root, &id, &Index::default())?.0);
    assert_eq!(old.entries.len(), 1);
    wav(&root.join("second.wav"));
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))?;
    let entries = local::scan(&root, &id, &old);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700))?;
    assert_eq!(entries?.0.len(), 2);
    let mut detached = old;
    for entry in detached.entries.values_mut() {
        entry.mount = Some(sub.clone());
    }
    let (preserved, skipped) = local::scan(&root, &id, &detached)?;
    assert_eq!((preserved.len(), skipped), (2, 1));
    let old = detached;
    fs::rename(&root, dir.path().join("unmounted"))?;
    fs::create_dir(&root)?;
    assert!(local::scan(&root, &id, &old).is_err());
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
async fn unavailable_plex_preserves_local_home_and_lists() -> Result<()> {
    let dir = tempfile::tempdir()?;
    wav(&dir.path().join("track.wav"));
    let folder = Config::folder(dir.path().to_str().unwrap())?;
    let id = folder.id();
    let lib = Library::new(Config { sources: vec![folder] }, true, Connection::open_in_memory()?)?;
    lib.replace(&id, local::scan(dir.path(), &id, &Index::default())?.0)?;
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
