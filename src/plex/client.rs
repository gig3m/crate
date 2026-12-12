//! HTTP transport, playback reports, downloads and client identity.
use super::{cache_dir, partial_path};
use anyhow::Context as _;
use reqwest::{Method, RequestBuilder};

#[derive(Clone)]
pub struct Client {
    pub base: String,
    pub token: String,
    http: reqwest::Client,
}

/// The error means the server couldn't be reached (refused, no route,
/// DNS, timed out), as opposed to the server answering with an error.
pub fn unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() || r.is_timeout()))
}

impl Client {
    pub fn new(base: String, token: String) -> Self {
        // A server that's asleep or a tailnet path that's down must fail,
        // not hang: every request gets these unless it sets its own (the
        // library listing and offline downloads do).
        let http = reqwest::Client::builder()
            .redirect(crate_audio::plex_redirects())
            .pool_max_idle_per_host(16)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(45))
            .build()
            .unwrap();
        Self { base, token, http }
    }

    pub(super) fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http.request(method, format!("{}{path}", self.base)).header("X-Plex-Token", &self.token)
    }

    pub(super) fn json_request(&self, method: Method, path: &str) -> RequestBuilder {
        self.request(method, path)
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Crate")
            .header("X-Plex-Client-Identifier", client_id())
    }

    pub(super) fn first_page(&self, path: &str, limit: usize) -> RequestBuilder {
        self.request(Method::GET, path)
            .header("Accept", "application/json")
            .header("X-Plex-Container-Start", "0")
            .header("X-Plex-Container-Size", limit.to_string())
    }

    pub(super) async fn get(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        self.get_within(path, std::time::Duration::from_secs(45)).await
    }

    /// `get` with its own limit on the whole response.
    pub(super) async fn get_within(&self, path: &str, limit: std::time::Duration) -> anyhow::Result<reqwest::Response> {
        let res = self.json_request(Method::GET, path).timeout(limit).send().await?;
        anyhow::ensure!(res.status().is_success(), "{} -> {}", path, res.status());
        Ok(res)
    }

    /// (key, title) directory entries such as `/library/sections/5/mood`.
    pub(super) async fn directory(&self, path: &str) -> anyhow::Result<Vec<(String, String)>> {
        let v: serde_json::Value = self.get(path).await?.json().await.context("directory")?;
        Ok(v["MediaContainer"]["Directory"]
            .as_array()
            .map(|a| a.iter().filter_map(|d| Some((d["key"].as_str()?.to_string(), d["title"].as_str()?.to_string()))).collect())
            .unwrap_or_default())
    }

    fn write_req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "Linux".into());
        self.json_request(method, path)
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Platform", "Linux")
            .header("X-Plex-Device-Name", host)
    }

    /// Report playback to the server (`state` = playing | paused | stopped).
    /// The server shows it as a session, and records a play (and any Last.fm
    /// scrobble) when a track stops past ~90%.
    pub async fn timeline(&self, rating_key: &str, state: &str, time_ms: u64, duration_ms: u64) -> anyhow::Result<()> {
        let path = format!(
            "/:/timeline?ratingKey={rating_key}&key=%2Flibrary%2Fmetadata%2F{rating_key}&state={state}&time={time_ms}&duration={duration_ms}"
        );
        let res = self.write_req(reqwest::Method::GET, &path).send().await?;
        anyhow::ensure!(res.status().is_success(), "timeline -> {}", res.status());
        Ok(())
    }

    /// Set your rating (0–10) on a track or album, or clear it with None.
    pub async fn rate(&self, rating_key: &str, rating: Option<u8>) -> anyhow::Result<()> {
        let r = rating.map(|r| r.min(10) as i32).unwrap_or(-1);
        let path = format!("/:/rate?key={rating_key}&identifier=com.plexapp.plugins.library&rating={r}");
        let res = self.write_req(reqwest::Method::PUT, &path).send().await?;
        anyhow::ensure!(res.status().is_success(), "rate -> {}", res.status());
        Ok(())
    }

    /// Download a part (original file) to `dest` via a temp file, counting
    /// bytes into `progress`. Stops early (Err) when `cancel` is set.
    pub async fn download(
        &self,
        part_key: &str,
        dest: &std::path::Path,
        progress: std::sync::Arc<std::sync::atomic::AtomicU64>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> anyhow::Result<u64> {
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncWriteExt;
        let send = self
            .request(Method::GET, part_key)
            .header("X-Plex-Client-Identifier", client_id())
            // A whole album file over a slow link: no overall limit (the
            // answer and each chunk are watched below).
            .timeout(std::time::Duration::from_secs(24 * 3600))
            .send();
        let mut res = tokio::time::timeout(std::time::Duration::from_secs(30), send)
            .await
            .map_err(|_| anyhow::anyhow!("server didn't answer"))??
            .error_for_status()?;
        anyhow::ensure!(res.status() == reqwest::StatusCode::OK, "unexpected audio response: {}", res.status());
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        // Read before the body: reqwest reports what's left once chunks are consumed.
        let expected = res.content_length();
        let tmp = partial_path(dest);
        let mut f = tokio::fs::File::create(&tmp).await?;
        let mut n = 0u64;
        let r: anyhow::Result<()> = async {
            // Wait for each chunk in 1 s slices so cancel takes effect even when
            // the server stalls; 30 s with no data is a failure.
            let mut idle = 0;
            loop {
                anyhow::ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
                let chunk = match tokio::time::timeout(std::time::Duration::from_secs(1), res.chunk()).await {
                    Err(_) => {
                        idle += 1;
                        anyhow::ensure!(idle < 30, "the server stopped sending data");
                        continue;
                    }
                    Ok(c) => match c? {
                        Some(c) => c,
                        None => break,
                    },
                };
                idle = 0;
                f.write_all(&chunk).await?;
                n += chunk.len() as u64;
                progress.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            anyhow::ensure!(n > 0, "empty audio response");
            if let Some(len) = expected {
                anyhow::ensure!(n == len, "short download ({n} of {len} bytes)");
            }
            f.flush().await?;
            f.sync_all().await?;
            anyhow::ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
            Ok(())
        }
        .await;
        drop(f);
        match r {
            Ok(()) => {
                tokio::fs::rename(&tmp, dest).await?;
                Ok(n)
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(e)
            }
        }
    }

    pub async fn server_name(&self) -> anyhow::Result<String> {
        let v: serde_json::Value = self.get("/").await?.json().await.context("server")?;
        Ok(v["MediaContainer"]["friendlyName"].as_str().unwrap_or("Plex").to_string())
    }

    pub async fn art(&self, thumb: &str) -> anyhow::Result<Vec<u8>> {
        // Server-side resize to the size we draw at (2x for HiDPI).
        let url = format!("/photo/:/transcode?width=368&height=368&minSize=1&upscale=1&url={}", urlencode(thumb));
        Ok(self.get(&url).await?.bytes().await?.to_vec())
    }
}

pub(super) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A per-install client id, so two machines running Crate are two clients
/// to the server (their sessions and plays don't collide). Kept in cache_dir().
pub fn client_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let path = cache_dir().join("client-id");
        if let Ok(id) = std::fs::read_to_string(&path)
            && !id.trim().is_empty()
        {
            return id.trim().to_string();
        }
        let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
            .map(|u| format!("crate-{}", u.trim()))
            .unwrap_or_else(|_| format!("crate-{}", std::process::id()));
        let _ = std::fs::create_dir_all(cache_dir());
        let _ = std::fs::write(&path, &id);
        id
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_page_preserves_server_prefix_and_uses_header_auth() {
        let client = Client::new("http://localhost/plex".into(), "fixture".into());
        let req = client.first_page("/playlists/12/items", 75).build().unwrap();
        assert_eq!(req.method(), Method::GET);
        assert_eq!(req.url().as_str(), "http://localhost/plex/playlists/12/items");
        assert_eq!(req.headers()["X-Plex-Token"], "fixture");
        assert_eq!(req.headers()["Accept"], "application/json");
        assert_eq!(req.headers()["X-Plex-Container-Start"], "0");
        assert_eq!(req.headers()["X-Plex-Container-Size"], "75");
    }

    #[test]
    fn search_and_playlist_parameters_are_encoded_as_utf8_bytes() {
        assert_eq!(urlencode("A&B / Björk + 10%"), "A%26B%20%2F%20Bj%C3%B6rk%20%2B%2010%25");
    }
}
