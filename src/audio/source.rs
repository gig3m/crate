//! Track sources. `Progressive` downloads a Plex file to the local cache on a
//! background thread while the decoder reads from it, blocking only when it
//! gets ahead of the download.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use symphonia::core::io::MediaSource;

/// Cached tracks can be queued before the server identity check completes.
#[derive(Default)]
pub struct JellyfinAuth(std::sync::RwLock<Session>);

#[derive(Default)]
enum Session {
    #[default]
    Pending,
    Offline,
    Ready(String),
    Rejected,
}

impl std::fmt::Debug for JellyfinAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JellyfinAuth")
    }
}

impl JellyfinAuth {
    pub fn set(&self, header: Option<String>) {
        let mut state = self.0.write().unwrap();
        // A concurrent identity probe cannot revive a revoked session.
        if !matches!(*state, Session::Rejected) {
            *state = header.map_or(Session::Offline, Session::Ready);
        }
    }

    pub fn reject(&self) {
        *self.0.write().unwrap() = Session::Rejected;
    }

    pub fn rejected(&self) -> bool {
        matches!(*self.0.read().unwrap(), Session::Rejected)
    }

    pub fn header(&self) -> Option<String> {
        match &*self.0.read().unwrap() {
            Session::Ready(value) => Some(value.clone()),
            _ => None,
        }
    }

    fn wait(&self, stop: &AtomicBool) -> anyhow::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
            match &*self.0.read().unwrap() {
                Session::Ready(value) => return Ok(value.clone()),
                Session::Pending => {}
                Session::Offline => anyhow::bail!("Jellyfin is offline"),
                Session::Rejected => anyhow::bail!("Sign in to Jellyfin again in Music sources"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        anyhow::bail!("Jellyfin verification interrupted or timed out")
    }
}

#[derive(Clone, Debug)]
pub enum Source {
    File(PathBuf),
    /// A Plex URL (absolute) fetched with the token, cached at `cache`.
    /// `prepare`, when set, is fetched first and must succeed (a transcode
    /// decision); `{session}` in both URLs becomes a fresh id per open.
    /// `len_ms` overrides the container's length, for streams that don't
    /// carry a reliable one (Plex's transcoded MP3 has no Xing header).
    /// `start_ms` > 0: a transcode Plex starts at that point of the track
    /// (a seek), so the stream's first sample is there, not at 0:00.
    Http { url: String, token: String, jellyfin: Option<Arc<JellyfinAuth>>, cache: PathBuf, prepare: Option<String>, len_ms: Option<u64>, start_ms: u64 },
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::File(p) => p.file_name().unwrap_or_default().to_string_lossy().into(),
            Source::Http { cache, .. } => {
                format!("plex:{}", cache.file_name().unwrap_or_default().to_string_lossy())
            }
        }
    }

    /// Where in the track this source's first sample is (0 unless it's a
    /// transcode started at a seek point).
    pub fn start_ms(&self) -> u64 {
        match self {
            Source::Http { start_ms, .. } => *start_ms,
            Source::File(_) => 0,
        }
    }

    /// The same transcode, started by Plex at `ms` (rounded down to whole
    /// seconds) instead of 0:00, so a seek doesn't wait for the encode to
    /// reach it. None for direct play, or when the whole track is cached.
    pub fn starting_at(&self, ms: u64) -> Option<Source> {
        let Source::Http { url, token, cache, prepare: Some(prepare), len_ms, .. } = self else { return None };
        let secs = ms / 1000;
        if secs == 0 || has_audio(cache) || !url.contains("&offset=0&") {
            return None;
        }
        let at = format!("&offset={secs}&");
        Some(Source::Http {
            url: url.replace("&offset=0&", &at),
            token: token.clone(),
            jellyfin: None,
            // Its own name: a partial stream must never pass for the track.
            cache: cache.with_extension(format!("at{secs}.ogg")),
            prepare: Some(prepare.replace("&offset=0&", &at)),
            len_ms: *len_ms,
            start_ms: secs * 1000,
        })
    }

    /// Known length, when the container's own can't be trusted.
    pub fn len_ms(&self) -> Option<u64> {
        match self {
            Source::Http { len_ms, .. } => *len_ms,
            Source::File(_) => None,
        }
    }

    /// The cached copy of a streamed source.
    pub fn cache_path(&self) -> Option<&std::path::Path> {
        match self {
            Source::Http { cache, .. } => Some(cache),
            Source::File(_) => None,
        }
    }

    pub fn ext(&self) -> Option<String> {
        let p = match self {
            Source::File(p) => p.clone(),
            Source::Http { cache, .. } => cache.clone(),
        };
        p.extension().map(|e| e.to_string_lossy().into_owned())
    }

    /// Download into the cache ahead of time, so this track's start doesn't
    /// wait on the network (the decoder opens the next track only when it
    /// reaches it). A no-op for local files and tracks already cached; `stop`
    /// (the engine's) abandons it.
    /// Returns the prefetch's own stop flag (set it to abandon it);
    /// `register` gets it before the worker starts, so a stop can't slip in
    /// between.
    pub fn prefetch(&self, register: impl FnOnce(&Arc<AtomicBool>)) -> Option<Arc<AtomicBool>> {
        let Source::Http { cache, .. } = self else { return None };
        if has_audio(cache) {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut inflight = INFLIGHT.lock().unwrap();
            if inflight.contains_key(cache) {
                return None;
            }
            inflight.insert(cache.clone(), stop.clone());
        }
        register(&stop);
        let (src, flag, path) = (self.clone(), stop.clone(), cache.clone());
        let _ = std::thread::Builder::new().name("prefetch".into()).spawn(move || {
            match src.open_as(flag.clone(), true) {
                // Reading to the end waits for the download, which publishes
                // the cache file when complete.
                Ok(mut s) => {
                    let _ = std::io::copy(&mut s, &mut std::io::sink());
                }
                Err(e) if !flag.load(Ordering::Acquire) => eprintln!("[prefetch] {}: {e:#}", src.label()),
                Err(_) => {}
            }
            let mut inflight = INFLIGHT.lock().unwrap();
            if inflight.get(&path).is_some_and(|f| Arc::ptr_eq(f, &flag)) {
                inflight.remove(&path);
            }
        });
        Some(stop)
    }

    /// Open for decoding. For HTTP, a complete cached copy is used if present.
    /// `stop` aborts a read that is waiting on the network.
    pub fn open(&self, stop: Arc<AtomicBool>) -> anyhow::Result<Box<dyn MediaSource>> {
        self.open_as(stop, false)
    }

    fn open_as(&self, stop: Arc<AtomicBool>, prefetch: bool) -> anyhow::Result<Box<dyn MediaSource>> {
        // Playback reaching a track whose prefetch hasn't finished: stop
        // that one rather than downloading (or transcoding) it twice.
        if !prefetch && let Source::Http { cache, .. } = self {
            let mut inflight = INFLIGHT.lock().unwrap();
            // A stopped decoder retrying with a fallback must not cancel
            // a newer engine's prefetch for the same track.
            anyhow::ensure!(!stop.load(Ordering::Acquire), "stopped");
            if let Some(flag) = inflight.remove(cache) {
                flag.store(true, Ordering::Release);
            }
        }
        anyhow::ensure!(!stop.load(Ordering::Acquire), "stopped");
        // A complete cached copy, opened once: a prune that removes it after
        // this still leaves the open file readable; one that removed it
        // before (NotFound) means download it again.
        if let Source::Http { cache, prepare, .. } = self
            && let Some(f) = open_cached(cache)?
        {
            return Ok(if prepare.is_some() { Box::new(NoLength(f)) } else { Box::new(f) });
        }
        match self {
            Source::File(p) => Ok(Box::new(File::open(p)?)),
            // Plex's transcoded MP3 is VBR without a Xing header: symphonia
            // would estimate its length from the first frames, then trim
            // decoded audio and refuse seeks past that guess. Unseekable
            // with no length, it estimates nothing; seeks scan forward from
            // the start, which is fine since every seek reopens the source.
            Source::Http { url, token, cache, prepare: None, jellyfin, .. } => {
                let input = if let Some(auth) = jellyfin {
                    Progressive::start(url, &auth.wait(&stop)?, "jellyfin", cache, stop, Some(auth.clone()))?
                } else {
                    Progressive::start(url, token, CLIENT, cache, stop, None)?
                };
                Ok(Box::new(input))
            }
            Source::Http { url, token, cache, prepare: Some(prepare), .. } => {
                // One transcode session per open, so a reopen (seek, restart)
                // never shares a server-side job with an attempt being dropped.
                let session = format!("crate-{}-{}", std::process::id(), ATTEMPT.fetch_add(1, Ordering::Relaxed));
                let d: serde_json::Value = plex_client()
                    .get(prepare.replace("{session}", &session))
                    .header("X-Plex-Token", token.as_str())
                    .header("X-Plex-Client-Identifier", TRANSCODE_CLIENT)
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(10))
                    .send()?
                    .error_for_status()?
                    .json()?;
                anyhow::ensure!(!stop.load(Ordering::Acquire), "stopped");
                // Without an accepted transcode decision, start ignores the
                // bitrate (or fails): say what Plex said instead.
                let mc = &d["MediaContainer"];
                let part = &mc["Metadata"][0]["Media"][0]["Part"][0];
                anyhow::ensure!(
                    part["decision"].as_str() == Some("transcode"),
                    "Plex won't transcode this track: {}",
                    mc["generalDecisionText"].as_str().or(mc["transcodeDecisionText"].as_str()).unwrap_or("no decision")
                );
                // Crate asks for Opus in Ogg (gapless); anything else still
                // plays, without exact track edges.
                let media = &mc["Metadata"][0]["Media"][0];
                if (media["container"].as_str(), media["audioCodec"].as_str()) != (Some("ogg"), Some("opus")) {
                    eprintln!("[transcode] Plex offered {:?}/{:?}, not ogg/opus: no gapless", media["container"].as_str(), media["audioCodec"].as_str());
                }
                let base = prepare.split("/music/").next().unwrap_or_default();
                let stop_url = format!("{base}/video/:/transcode/universal/stop?session={session}");
                match Progressive::start(&url.replace("{session}", &session), token, TRANSCODE_CLIENT, cache, stop, None) {
                    Ok(p) => Ok(Box::new(Transcode { p, stop_url, token: token.clone() })),
                    Err(e) => {
                        stop_transcode(stop_url, token.clone());
                        Err(e)
                    }
                }
            }
        }
    }
}

/// A source that tells the demuxer it can't seek and has no known length
/// (see `Source::open`).
struct NoLength<S>(S);

impl<S: Read> Read for NoLength<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl<S: Seek> Seek for NoLength<S> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

impl<S: Read + Seek + Send + Sync> MediaSource for NoLength<S> {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// A transcode being downloaded: unseekable with no length (as NoLength),
/// and dropping it before the download finishes stops the server's job,
/// which would otherwise run on (and upload) until Plex times it out.
struct Transcode {
    p: Progressive,
    stop_url: String,
    token: String,
}

impl Drop for Transcode {
    fn drop(&mut self) {
        // Done and no error: the whole transcode arrived, nothing to stop.
        if self.p.st.done.load(Ordering::Acquire) && self.p.st.error.lock().unwrap().is_none() {
            return;
        }
        // Cancel first, so the stream the stop closes is never published.
        self.p.cancel.store(true, Ordering::Release);
        stop_transcode(std::mem::take(&mut self.stop_url), std::mem::take(&mut self.token));
    }
}

fn plex_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder().redirect(crate::plex_redirects()).build().expect("Plex audio client")
}

/// Ask Plex to end a transcode session, off-thread.
fn stop_transcode(url: String, token: String) {
    let _ = std::thread::Builder::new().name("transcode-stop".into()).spawn(move || {
        let _ = plex_client()
            .get(url)
            .header("X-Plex-Token", token)
            .header("X-Plex-Client-Identifier", TRANSCODE_CLIENT)
            .timeout(Duration::from_secs(5))
            .send();
    });
}

impl Read for Transcode {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.p.read(buf)
    }
}

impl Seek for Transcode {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.p.seek(pos)
    }
}

impl MediaSource for Transcode {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// Client id for direct file fetches.
const CLIENT: &str = "crate";
/// Transcodes go under their own client id: a transcode decision leaves
/// Plex denying that client direct play of the part ("session lacking
/// permission to direct play", 503) for a while, which would break
/// original-quality and offline fetches of the same track.
const TRANSCODE_CLIENT: &str = "crate-transcode";

struct DlState {
    written: AtomicU64,
    total: AtomicU64,
    done: AtomicBool,
    error: Mutex<Option<String>>,
    started: Instant,
    first_byte_ms: AtomicU64,
}

pub struct Progressive {
    file: File,
    pos: u64,
    st: Arc<DlState>,
    /// Engine stop: unblocks reads waiting for bytes.
    stop: Arc<AtomicBool>,
    /// Set on drop: the downloader abandons this attempt and deletes its temp file.
    cancel: Arc<AtomicBool>,
}

impl Drop for Progressive {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

static ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Prefetches in flight, by cache path, with their stop flags.
static INFLIGHT: std::sync::LazyLock<Mutex<std::collections::HashMap<std::path::PathBuf, Arc<AtomicBool>>>> =
    std::sync::LazyLock::new(Default::default);

/// Stops the prefetches an engine started when it goes away.
#[derive(Default)]
pub struct Prefetches(Vec<Arc<AtomicBool>>);

impl Prefetches {
    pub fn add(&mut self, flag: Option<Arc<AtomicBool>>) {
        self.0.extend(flag);
    }
}

impl Drop for Prefetches {
    fn drop(&mut self) {
        for f in &self.0 {
            f.store(true, Ordering::Release);
        }
    }
}

/// Empty downloads from older versions are cache misses, including offline copies.
pub fn has_audio(path: &std::path::Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Open a cached track (None when there isn't one) and mark it just played
/// through the same descriptor, so the cache's pruning (oldest modified
/// first) keeps what's in use. Read-only when it can't be written (then
/// it isn't marked, and ages from its download).
fn open_cached(path: &std::path::Path) -> std::io::Result<Option<File>> {
    use std::io::ErrorKind::NotFound;
    let f = match File::options().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == NotFound => return Ok(None),
        Err(_) => match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == NotFound => return Ok(None),
            Err(e) => return Err(e),
        },
    };
    let metadata = f.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Ok(None);
    }
    let _ = f.set_modified(std::time::SystemTime::now());
    Ok(Some(f))
}

impl Progressive {
    fn start(url: &str, token: &str, client: &str, cache: &std::path::Path, stop: Arc<AtomicBool>, auth: Option<Arc<JellyfinAuth>>) -> anyhow::Result<Self> {
        // One temp file per attempt: overlapping downloads of the same track
        // (seek, restart) never share or truncate each other's file.
        // Request first, so a 404 or auth failure surfaces as itself.
        let http = plex_client();
        fn authorized(r: reqwest::blocking::RequestBuilder, token: &str, client: &str) -> reqwest::blocking::RequestBuilder {
            if client == "jellyfin" {
                r.header("Authorization", token)
            } else {
                r.header("X-Plex-Token", token).header("X-Plex-Client-Identifier", client)
            }
        }
        anyhow::ensure!(client != "jellyfin" || !token.is_empty(), "Jellyfin is offline");
        let response = authorized(http.get(url), token, client).send()?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && let Some(session) = &auth {
            session.reject();
            anyhow::bail!("Sign in to Jellyfin again in Music sources");
        }
        let mut resp = response.error_for_status()?;
        anyhow::ensure!(resp.status() == reqwest::StatusCode::OK, "unexpected audio response: {}", resp.status());
        anyhow::ensure!(!stop.load(Ordering::Acquire), "stopped");
        let (url, token, client) = (url.to_string(), token.to_string(), client.to_string());
        // What a resume must still be: the same file (If-Range answers the
        // whole thing, not 206, if it changed). No validator, no resume.
        // Transcodes never resume: a new request is a new encode.
        // Plex ignores If-Range (checked 2026-11-11: a stale one still gets
        // 206), so the 206 must also carry the same validator. Weak ETags
        // can't be used for ranges.
        let validator = ["etag", "last-modified"]
            .iter()
            .find_map(|h| resp.headers().get(*h).and_then(|v| v.to_str().ok()).filter(|v| !v.starts_with("W/")).map(|v| (*h, v.to_string())))
            .filter(|_| client == CLIENT || (client == "jellyfin" && url.contains("static=true")));
        let n = ATTEMPT.fetch_add(1, Ordering::Relaxed);
        let part = cache.with_extension(format!("part.{}.{n}", std::process::id()));
        if let Some(dir) = cache.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let writer = File::create(&part)?;
        let reader = File::open(&part)?;
        let st = Arc::new(DlState {
            written: AtomicU64::new(0),
            total: AtomicU64::new(0),
            done: AtomicBool::new(false),
            error: Mutex::new(None),
            started: Instant::now(),
            first_byte_ms: AtomicU64::new(0),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (cache, st2, cancel2) = (cache.to_path_buf(), st.clone(), cancel.clone());
        std::thread::Builder::new().name("download".into()).spawn(move || {
            let res = (|| -> anyhow::Result<()> {
                let mut w = writer;
                if let Some(len) = resp.content_length() {
                    st2.total.store(len, Ordering::Release);
                }
                let mut buf = vec![0u8; 256 * 1024];
                let mut resumes = 0u32;
                loop {
                    if cancel2.load(Ordering::Acquire) || stopped.load(Ordering::Acquire) {
                        anyhow::bail!("cancelled");
                    }
                    let n = match resp.read(&mut buf) {
                        Ok(n) => n,
                        Err(e) => {
                            // A dropped connection (Plex sometimes cuts one
                            // mid-file): pick up where it stopped, when the
                            // length is known and the server does ranges.
                            let (got, total) = (st2.written.load(Ordering::Acquire), st2.total.load(Ordering::Acquire));
                            let mut resumed = None;
                            while resumed.is_none() && resumes < 5 && total > 0 && got < total && let Some((vname, validator)) = validator.as_ref() {
                                std::thread::sleep(Duration::from_millis(500 << resumes));
                                resumes += 1;
                                if cancel2.load(Ordering::Acquire) || stopped.load(Ordering::Acquire) {
                                    anyhow::bail!("cancelled");
                                }
                                if let Some(session) = &auth {
                                    if session.rejected() {
                                        break;
                                    }
                                    // Wait for a new successful identity check. Never send the
                                    // captured token while the endpoint is unverified.
                                    if session.header().is_none() {
                                        continue;
                                    }
                                }
                                let r = authorized(http.get(&url), &token, &client)
                                    .header("Range", format!("bytes={got}-"))
                                    .header("If-Range", validator.as_str())
                                    .send();
                                // Only exactly the missing bytes, of a file the same size.
                                let want = format!("bytes {got}-{}/{total}", total - 1);
                                match r {
                                    Ok(r)
                                        if r.status() == reqwest::StatusCode::PARTIAL_CONTENT
                                            && r.headers().get("content-range").and_then(|v| v.to_str().ok()) == Some(want.as_str())
                                            && r.headers().get(*vname).and_then(|v| v.to_str().ok()) == Some(validator.as_str()) =>
                                    {
                                        resumed = Some(r)
                                    }
                                    Ok(r) if r.status() == reqwest::StatusCode::PARTIAL_CONTENT => {
                                        eprintln!("[download] resume at {got}: not the same bytes of the same file ({:?})", r.headers().get("content-range"));
                                        break;
                                    }
                                    // 200 to an If-Range: the file changed; don't splice.
                                    Ok(r) if r.status() == reqwest::StatusCode::OK => {
                                        eprintln!("[download] resume at {got}: the server sent the whole file (changed, or no ranges)");
                                        break;
                                    }
                                    Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                                        if let Some(session) = &auth {
                                            session.reject();
                                        }
                                        break;
                                    }
                                    Ok(r) => eprintln!("[download] resume at {got}: {}", r.status()),
                                    Err(e) => eprintln!("[download] resume at {got}: {e}"),
                                }
                            }
                            match resumed {
                                Some(r) => {
                                    eprintln!("[download] {} resumed at {got} of {total} bytes after: {e}", cache.display());
                                    resp = r;
                                    continue;
                                }
                                None => return Err(e.into()),
                            }
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    w.write_all(&buf[..n])?;
                    if st2.written.load(Ordering::Relaxed) == 0 {
                        st2.first_byte_ms.store(st2.started.elapsed().as_millis() as u64, Ordering::Relaxed);
                    }
                    st2.written.fetch_add(n as u64, Ordering::Release);
                }
                w.flush()?;
                // An abandoned attempt can also end in a clean EOF (stopping a
                // transcode closes the stream), and with no Content-Length
                // that would look complete: never publish it.
                if cancel2.load(Ordering::Acquire) || stopped.load(Ordering::Acquire) {
                    anyhow::bail!("cancelled");
                }
                let total = st2.total.load(Ordering::Acquire);
                let got = st2.written.load(Ordering::Acquire);
                anyhow::ensure!(total == 0 || got == total, "short download: {got} of {total} bytes");
                anyhow::ensure!(got > 0, "empty audio response");
                if has_audio(&cache) {
                    // Another attempt already published this track.
                    let _ = std::fs::remove_file(&part);
                } else {
                    std::fs::rename(&part, &cache)?;
                }
                eprintln!(
                    "[download] {} complete: {:.1} MB in {:?} (first byte {} ms)",
                    cache.display(),
                    st2.written.load(Ordering::Relaxed) as f64 / 1e6,
                    st2.started.elapsed(),
                    st2.first_byte_ms.load(Ordering::Relaxed)
                );
                Ok(())
            })();
            if let Err(e) = res {
                let _ = std::fs::remove_file(&part);
                *st2.error.lock().unwrap() = Some(format!("{e:#}"));
            }
            st2.done.store(true, Ordering::Release);
        })?;
        Ok(Self { file: reader, pos: 0, st, stop, cancel })
    }
}

impl Read for Progressive {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(std::io::Error::other("stopped"));
            }
            // Acquire completion before reading the byte count. Otherwise the final
            // write can land between the two loads and look like premature EOF.
            let done = self.st.done.load(Ordering::Acquire);
            let written = self.st.written.load(Ordering::Acquire);
            if self.pos < written {
                let n = (written - self.pos).min(buf.len() as u64) as usize;
                let got = self.file.read_at(&mut buf[..n], self.pos)?;
                self.pos += got as u64;
                return Ok(got);
            }
            if done {
                if let Some(e) = self.st.error.lock().unwrap().clone() {
                    return Err(std::io::Error::other(e));
                }
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Seek for Progressive {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let total = self.st.total.load(Ordering::Acquire);
        let new = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(_) if total == 0 => return Err(std::io::Error::other("length unknown")),
            SeekFrom::End(d) => total.checked_add_signed(d),
        };
        self.pos = new.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid seek offset"))?;
        Ok(self.pos)
    }
}

impl MediaSource for Progressive {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        match self.st.total.load(Ordering::Acquire) {
            0 => None,
            n => Some(n),
        }
    }
}

#[cfg(test)]
mod tests;
