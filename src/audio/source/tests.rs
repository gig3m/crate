//! Loopback only. The fixture serves a scripted sequence of Plex part responses.
use super::*;
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    thread,
};

fn fixture(dir: &std::path::Path, replies: Vec<&'static str>) -> (Source, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/library/parts/1/file.flac", listener.local_addr().unwrap());
    let src =
        Source::Http { jellyfin: None, url, token: "fixture".into(), cache: dir.join("track.flac"), prepare: None, len_ms: None, start_ms: 0 };
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        let mut requests = vec![];
        for reply in replies {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("fixture accept: {e}"),
                }
            };
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let headers = BufReader::new(&socket)
                .lines()
                .map_while(Result::ok)
                .take_while(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            requests.push(headers.to_ascii_lowercase());
            write!(socket, "HTTP/1.1 {reply}").unwrap();
        }
        requests
    });
    (src, server)
}

fn read(src: &Source) -> anyhow::Result<Vec<u8>> {
    let mut bytes = vec![];
    src.open(Arc::default())?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

const CUT: &str = "200 OK\r\nContent-Length: 6\r\nETag: \"one\"\r\n\r\nabc";
const FULL: &str = "200 OK\r\nContent-Length: 6\r\n\r\nabcdef";

#[test]
fn stopped_fallback_leaves_another_engines_prefetch_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(dir.path(), vec![]);
    let cache = src.cache_path().unwrap();
    std::fs::write(cache, b"cached").unwrap();
    let flag = Arc::new(AtomicBool::new(false));
    INFLIGHT.lock().unwrap().insert(cache.to_owned(), flag.clone());
    assert!(src.open(Arc::new(AtomicBool::new(true))).is_err());
    assert!(!flag.load(Ordering::Acquire));
    // A live decoder should still take over the same cache entry.
    assert_eq!(read(&src).unwrap(), b"cached");
    assert!(flag.load(Ordering::Acquire));
    assert!(server.join().unwrap().is_empty());
}

#[test]
fn dropped_stream_resumes_exactly_once_then_plays_offline() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(
        dir.path(),
        vec![CUT, "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\nETag: \"one\"\r\n\r\ndef"],
    );
    assert_eq!(read(&src).unwrap(), b"abcdef");
    let requests = server.join().unwrap();
    assert!(requests[1].contains("range: bytes=3-"));
    assert!(requests[1].contains("if-range: \"one\""));
    assert_eq!(read(&src).unwrap(), b"abcdef");
}

#[test]
fn changed_validator_never_splices_two_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(
        dir.path(),
        vec![CUT, "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\nETag: \"two\"\r\n\r\nxyz"],
    );
    assert!(read(&src).is_err());
    server.join().unwrap();
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn empty_or_unsolicited_partial_response_cannot_poison_cache() {
    for bad in [
        "200 OK\r\nContent-Length: 0\r\n\r\n",
        "206 Partial Content\r\nContent-Range: bytes 0-2/6\r\nContent-Length: 3\r\n\r\nabc",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (src, server) = fixture(dir.path(), vec![bad, FULL]);
        assert!(read(&src).is_err(), "{bad}");
        assert!(!src.cache_path().unwrap().exists());
        assert_eq!(read(&src).unwrap(), b"abcdef");
        server.join().unwrap();
    }
}

#[test]
fn empty_old_cache_is_replaced_after_reconnect() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(dir.path(), vec![FULL]);
    std::fs::write(src.cache_path().unwrap(), []).unwrap();
    assert_eq!(read(&src).unwrap(), b"abcdef");
    server.join().unwrap();
    assert_eq!(read(&src).unwrap(), b"abcdef");
}

#[test]
fn stopped_stream_does_not_serve_buffered_audio() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(dir.path(), vec![FULL]);
    let stop = Arc::new(AtomicBool::new(false));
    let mut input = src.open(stop.clone()).unwrap();
    let mut b = [0];
    input.read_exact(&mut b).unwrap();
    stop.store(true, Ordering::Release);
    assert!(input.read(&mut b).is_err());
    server.join().unwrap();
}

#[test]
fn seek_handles_boundaries_without_wrapping() {
    let dir = tempfile::tempdir().unwrap();
    let (src, server) = fixture(dir.path(), vec![FULL]);
    let mut input = src.open(Arc::default()).unwrap();
    let mut b = [0];
    input.read_exact(&mut b).unwrap();
    for offset in [5, 0, 3, 1, 4, 2].into_iter().cycle().take(120) {
        input.seek(SeekFrom::Start(offset)).unwrap();
        input.read_exact(&mut b).unwrap();
        assert_eq!(b[0], b'a' + offset as u8);
    }
    assert!(input.seek(SeekFrom::End(-7)).is_err());
    assert_eq!(input.seek(SeekFrom::End(-1)).unwrap(), 5);
    assert_eq!(input.seek(SeekFrom::Start(u64::MAX)).unwrap(), u64::MAX);
    assert!(input.seek(SeekFrom::Current(1)).is_err());
    server.join().unwrap();
}

#[test]
fn stop_interrupts_a_stalled_read_and_discards_the_late_body() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("stalled");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/track", listener.local_addr().unwrap());
    let (release, wait) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        for line in BufReader::new(&socket).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(socket, "HTTP/1.1 {CUT}").unwrap();
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let _ = socket.write_all(b"def");
    });
    let stop = Arc::new(AtomicBool::new(false));
    let mut input = Progressive::start(&url, "fixture", CLIENT, &cache, stop.clone(), None).unwrap();
    input.read_exact(&mut [0; 3]).unwrap();
    let state = input.st.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        tx.send(input.read(&mut [0])).unwrap();
        input
    });
    thread::sleep(Duration::from_millis(20));
    stop.store(true, Ordering::Release);
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().is_err());
    let _input = reader.join().unwrap();
    release.send(()).unwrap();
    server.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !state.done.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn jellyfin_stream_and_range_retry_use_only_its_own_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let (mut src, server) = fixture(dir.path(), vec![CUT, "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\nETag: \"one\"\r\n\r\ndef"]);
    if let Source::Http { jellyfin, url, .. } = &mut src {
        let auth = Arc::new(JellyfinAuth::default());
        *jellyfin = Some(auth.clone());
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            auth.set(Some("fixture".into()));
        });
        url.push_str("?static=true");
    }
    assert_eq!(read(&src).unwrap(), b"abcdef");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 2);
    for r in requests {
        assert!(r.contains("authorization: fixture") && !r.contains("x-plex"));
    }
}

#[test]
fn jellyfin_rejection_stops_queued_tracks_and_range_retries() {
    const DENIED: &str = "401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
    for script in [vec![DENIED], vec![CUT, DENIED]] {
        let dir = tempfile::tempdir().unwrap();
        let expected = script.len();
        let (mut src, server) = fixture(dir.path(), script);
        let auth = Arc::new(JellyfinAuth::default());
        auth.set(Some("fixture".into()));
        if let Source::Http { jellyfin, url, .. } = &mut src {
            *jellyfin = Some(auth.clone());
            url.push_str("?static=true");
        }
        assert!(read(&src).is_err());
        assert_eq!(server.join().unwrap().len(), expected);
        auth.set(Some("stale identity response".into()));
        assert!(auth.rejected());
        assert!(read(&src).unwrap_err().to_string().contains("Sign in"));
    }
}

#[test]
fn jellyfin_resume_waits_for_reverification_after_a_dropped_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (mut src, server) = fixture(dir.path(), vec![CUT, "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\nETag: \"one\"\r\n\r\ndef"]);
    let auth = Arc::new(JellyfinAuth::default());
    auth.set(Some("fixture".into()));
    if let Source::Http { jellyfin, url, .. } = &mut src {
        *jellyfin = Some(auth.clone());
        url.push_str("?static=true");
    }
    let mut input = src.open(Arc::default()).unwrap();
    input.read_exact(&mut [0; 3]).unwrap();
    auth.set(None);
    thread::sleep(Duration::from_millis(750));
    assert!(!server.is_finished());
    auth.set(Some("fixture".into()));
    let mut rest = Vec::new();
    input.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"def");
    assert_eq!(server.join().unwrap().len(), 2);
}
