use super::*;
use reqwest::{Client as Http, Method, RequestBuilder};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Serialize, Deserialize, Clone)]
pub struct Server {
    pub(super) base: String,
    pub(super) server: String,
    pub(super) user: String,
    token: String,
    device: String,
    #[serde(skip)]
    pub(super) auth: Arc<crate_audio::audio::source::JellyfinAuth>,
    #[serde(skip)]
    remote: Arc<AtomicBool>,
}
fn http() -> Http {
    Http::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(45))
        .build()
        .unwrap()
}
fn id(value: &Value) -> Result<String> {
    let value = value.as_str().context("Missing Jellyfin ID")?;
    ensure!(!value.is_empty() && value.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'), "Invalid Jellyfin ID");
    Ok(value.to_owned())
}
fn auth(device: &str) -> String {
    format!(r#"MediaBrowser Client="Crate", Device="Linux", DeviceId="{device}", Version="{}""#, env!("CARGO_PKG_VERSION"))
}
impl Server {
    pub(super) async fn login(base: String, user: String, password: String) -> Result<Self> {
        let base = base.trim().trim_end_matches('/').to_string();
        let url = reqwest::Url::parse(&base)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Enter only the Jellyfin server URL"
        );
        ensure!(
            url.scheme() == "https" || crate::account::resolves_private(&base).await,
            "Use HTTPS for remote Jellyfin servers"
        );
        let device = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().to_owned();
        let reply = http()
            .post(format!("{base}/Users/AuthenticateByName"))
            .header("Authorization", auth(&device))
            .json(&json!({"Username":user,"Pw":password}))
            .send()
            .await?;
        ensure!(reply.status().is_success(), "Jellyfin sign-in failed ({})", reply.status());
        let v: Value = reply.json().await?;
        let token = v["AccessToken"]
            .as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
            .context("Missing Jellyfin token")?
            .into();
        Ok(Self {
            base,
            device,
            server: id(&v["ServerId"])?,
            user: id(&v["User"]["Id"])?,
            token,
            remote: Default::default(),
            auth: Default::default(),
        })
    }
    pub(super) fn header(&self) -> Result<String> {
        ensure!(!self.auth.rejected(), "Sign in to Jellyfin again");
        self.auth.header().context("Jellyfin is offline")
    }
    pub(super) fn request(&self, m: Method, path: &str) -> Result<RequestBuilder> {
        Ok(http().request(m, format!("{}{path}", self.base)).header("Authorization", self.header()?))
    }
    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        Ok(self.send(Method::GET, path, None).await?.json().await?)
    }
    pub(super) async fn send(&self, m: Method, path: &str, body: Option<Value>) -> Result<reqwest::Response> {
        let mut r = self.request(m, path)?;
        if let Some(body) = body {
            r = r.json(&body)
        }
        let res = r.send().await?;
        if matches!(res.status().as_u16(), 401 | 403) && (res.status().as_u16() == 401 || path.starts_with("/Items?")) {
            self.auth.reject();
            anyhow::bail!("Jellyfin rejected this session. Sign in again");
        }
        let res = res.error_for_status()?;
        ensure!(res.status().is_success(), "Unexpected Jellyfin reply");
        Ok(res)
    }
    pub(super) fn offline(&self) -> bool {
        !self.auth.rejected() && self.auth.header().is_none()
    }
    pub(super) fn remote(&self) -> bool {
        self.auth.header().is_none() || self.remote.load(Ordering::Acquire)
    }
    async fn identity(&self) -> Result<Value> {
        let response = http()
            .get(format!("{}/System/Info/Public", self.base))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?;
        ensure!(response.status().is_success(), "Invalid Jellyfin identity response");
        Ok(response.json().await?)
    }
    pub(super) async fn verify(&self) -> Result<()> {
        // Let interrupted direct streams recover inside their range retry
        // window. Retry public probes on network or server errors, never a
        // rejected login, changed identity, or insecure remote endpoint.
        let started = std::time::Instant::now();
        let connected = self.auth.header().is_some();
        let mut result = self.verify_once().await;
        if connected {
            for ms in [750, 1500, 3000] {
                let transient = result.as_ref().is_err_and(|error| {
                    crate::plex::unreachable(error)
                        || error
                            .downcast_ref::<reqwest::Error>()
                            .and_then(reqwest::Error::status)
                            .is_some_and(|status| status.is_server_error())
                });
                if !transient || started.elapsed() + std::time::Duration::from_millis(ms) > std::time::Duration::from_secs(8) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                result = self.verify_once().await;
            }
        }
        result
    }

    async fn verify_once(&self) -> Result<()> {
        ensure!(!self.auth.rejected(), "Sign in to Jellyfin again");
        let remote = !crate::account::resolves_private(&self.base).await;
        if remote && !self.base.starts_with("https://") {
            self.auth.set(None);
            anyhow::bail!("Remote Jellyfin requires HTTPS");
        }
        let info: Value = match self.identity().await {
            Ok(info) => info,
            Err(e) => {
                self.auth.set(None);
                return Err(e);
            }
        };
        let ok = !self.auth.rejected() && info["Id"].as_str() == Some(&self.server);
        self.remote.store(remote, Ordering::Release);
        self.auth.set(ok.then(|| format!(r#"{}, Token="{}""#, auth(&self.device), self.token)));
        ensure!(ok, "Unexpected Jellyfin server");
        Ok(())
    }
    pub(super) async fn scan(&self, source: &str) -> Result<Vec<Entry>> {
        self.verify().await?;
        self.listing(source).await
    }
    pub(super) async fn listing(&self, source: &str) -> Result<Vec<Entry>> {
        let mut favorites = HashMap::new();
        let mut offset = 0;
        let mut result = vec![];
        let mut seen = HashSet::new();
        let mut total = None;
        loop {
            let data=self.get(&format!("/Items?userId={}&recursive=true&includeItemTypes=Audio,MusicAlbum&fields=MediaSources,DateCreated&enableUserData=true&sortBy=SortName&startIndex={}&limit=500",self.user,offset)).await?;
            let n = data["TotalRecordCount"].as_u64().context("Incomplete Jellyfin listing")? as usize;
            ensure!(*total.get_or_insert(n) == n, "Jellyfin library changed while scanning");
            let items = data["Items"].as_array().context("Missing Jellyfin items")?;
            ensure!(offset + items.len() <= n && (!items.is_empty() || offset == n), "Incomplete Jellyfin page");
            offset += items.len();
            for item in items {
                if item["Type"] == "MusicAlbum" {
                    let key = format!("{source}-a{}", id(&item["Id"])?);
                    ensure!(seen.insert(key.clone()), "Repeated Jellyfin album");
                    if let Some(favorite) = item["UserData"]["IsFavorite"].as_bool() {
                        favorites.insert(key, favorite);
                    }
                    continue;
                }
                let e = entry(source, item)?;
                ensure!(seen.insert(e.track.rating_key.clone()), "Repeated Jellyfin item");
                result.push(e);
            }
            if offset == n {
                break;
            }
        }
        for e in &mut result {
            e.album_favorite = favorites.get(&e.track.album_key).copied();
        }
        Ok(result)
    }
    pub(super) fn audio(&self, item: &str, kbps: u32) -> String {
        let mode = if kbps == 0 {
            "static=true".into()
        } else {
            format!("static=false&container=mp3&audioCodec=mp3&audioBitRate={}&enableAutoStreamCopy=false", kbps * 1000)
        };
        format!("{}/Audio/{item}/stream?{mode}", self.base)
    }
    pub(super) async fn report(&self, item: &str, state: &str, ms: u64, first: bool) -> Result<()> {
        let path = match state {
            "stopped" => "/Sessions/Playing/Stopped",
            _ if first => "/Sessions/Playing",
            _ => "/Sessions/Playing/Progress",
        };
        self.send(
            Method::POST,
            path,
            Some(json!({"ItemId":item,"PositionTicks":ms.saturating_mul(10000),"IsPaused":state=="paused","CanSeek":true})),
        )
        .await?;
        Ok(())
    }
}

pub(super) fn entry(source: &str, v: &Value) -> Result<Entry> {
    let item = id(&v["Id"])?;
    let key = format!("{source}-t{item}");
    let album = id(&v["AlbumId"]).unwrap_or_else(|_| item.clone());
    let album_artist = v["AlbumArtist"].as_str().or_else(|| v["Artists"][0].as_str()).unwrap_or("Unknown artist");
    let artist = v["Artists"][0].as_str().unwrap_or(album_artist);
    let codec = v["Container"]
        .as_str()
        .or_else(|| v["MediaSources"][0]["Container"].as_str())
        .filter(|c| c.len() <= 6 && !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("bin")
        .to_ascii_lowercase();
    let artist_key = format!("{source}-r{}", id(&v["AlbumArtists"][0]["Id"]).unwrap_or_else(|_| hash(album_artist)));
    let media = &v["MediaSources"][0];
    let revision = hash(&format!("{}:{}:{}", media["ETag"], media["Size"], v["RunTimeTicks"]));
    let track = Track {
        rating_key: key.clone(),
        album_key: format!("{source}-a{album}"),
        part_key: format!("{key}.{revision}.{codec}"),
        thumb: format!("{source}-i{}", if v["ImageTags"]["Primary"].is_string() { &item } else { &album }),
        title: v["Name"].as_str().context("Untitled Jellyfin item")?.into(),
        artist: artist.into(),
        album_artist: album_artist.into(),
        album_title: v["Album"].as_str().or_else(|| v["Name"].as_str()).unwrap_or_default().into(),
        duration_ms: v["RunTimeTicks"].as_u64().unwrap_or(0) / 10000,
        track_no: v["IndexNumber"].as_u64().unwrap_or(0) as u32,
        disc: v["ParentIndexNumber"].as_u64().unwrap_or(0) as u32,
        rating: (v["UserData"]["IsFavorite"] == true).then_some(10.),
        ..Default::default()
    };
    Ok(Entry {
        track,
        artist_key,
        year: v["ProductionYear"].as_u64().map(|y| y.to_string()).unwrap_or_default(),
        path: None,
        stamp: 0,
        root: None,
        mount: None,
        registration: None,
        album_favorite: None,
        added_at: v["DateCreated"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map_or(0, |t| t.timestamp()),
        codec,
    })
}
