//! Crate's own Plex sign-in: server URL, token and music library, stored in
//! ~/.config/crate/account.toml (mode 0600). PLEX_URL / PLEX_TOKEN /
//! PLEX_SECTION in the environment override the stored values (handy for
//! testing); without either, Crate shows its sign-in screen.

use std::{io::Write as _, os::unix::fs::OpenOptionsExt, path::PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Account {
    /// Server base URL, e.g. http://192.168.1.10:32400.
    pub url: String,
    pub token: String,
    /// Music library section key.
    pub section: String,
    /// Server name, for display.
    #[serde(default)]
    pub server: String,
    /// The server's machine identifier and every address Plex listed for it,
    /// so Crate can find it again when `url` stops answering (another network).
    #[serde(default)]
    pub server_id: String,
    #[serde(default)]
    pub connections: Vec<Conn>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Conn {
    pub uri: String,
    #[serde(default)]
    pub local: bool,
    #[serde(default)]
    pub relay: bool,
}

impl Account {
    /// The stored addresses as a Server for pick_connection.
    pub fn as_server(&self) -> Server {
        Server {
            name: self.server.clone(),
            id: self.server_id.clone(),
            token: self.token.clone(),
            connections: self.connections.iter().map(|c| (c.uri.clone(), c.local, c.relay)).collect(),
        }
    }

    pub fn remember(&mut self, s: &Server) {
        self.server = s.name.clone();
        self.server_id = s.id.clone();
        self.connections = s.connections.iter().map(|(uri, local, relay)| Conn { uri: uri.clone(), local: *local, relay: *relay }).collect();
    }
}

static SCOPE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

static PLEX_SCOPE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn init_scope(a: &Account, extra: &str) {
    let primary = crate_audio::library_scope(&a.server_id, &a.url, &a.section, &a.token);
    PLEX_SCOPE.set(primary.clone()).expect("Plex scope already set");
    SCOPE.set(if extra.is_empty() { primary } else { format!("{primary}-{extra}") }).expect("scope already set");
}

pub fn plex_scope() -> &'static str {
    PLEX_SCOPE.get().expect("library selected")
}

pub fn scope() -> &'static str {
    SCOPE.get().expect("library selected")
}

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder().redirect(crate_audio::plex_redirects()).timeout(std::time::Duration::from_secs(20)).build().expect("Plex client")
}

fn identity_matches(expected: &str, actual: Option<&str>) -> bool {
    actual.is_some_and(|id| !id.is_empty() && (expected.is_empty() || expected == id))
}

pub async fn server_identity(http: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let v: serde_json::Value = http.get(format!("{url}/identity"))
        .header("Accept", "application/json")
        .timeout(std::time::Duration::from_secs(2))
        .send().await?.error_for_status()?.json().await?;
    let id = v["MediaContainer"]["machineIdentifier"].as_str().filter(|id| !id.is_empty()).context("missing Plex server identity")?;
    Ok(id.to_owned())
}

/// Offline retries are read-only and unauthenticated, including alternate
/// routes. Never adopt a different library in an already running player.
pub async fn probe_saved(saved: &Account, expected_scope: &str) -> Option<Account> {
    if crate_audio::library_scope(&saved.server_id, &saved.url, &saved.section, &saved.token) != expected_scope {
        return None;
    }
    let http = http_client();
    let id = server_identity(&http, &saved.url).await.ok();
    if identity_matches(&saved.server_id, id.as_deref()) {
        return Some(saved.clone());
    }
    if saved.server_id.is_empty() {
        return None;
    }
    let mut routes: Vec<_> = saved.connections.iter()
        .filter(|c| c.uri != saved.url && c.uri.starts_with("https://")).collect();
    routes.sort_by_key(|c| rank(c.local, true, c.relay));
    for c in routes {
        let id = server_identity(&http, &c.uri).await.ok();
        if identity_matches(&saved.server_id, id.as_deref()) {
            return Some(Account { url: c.uri.clone(), ..saved.clone() });
        }
    }
    None
}

/// At launch: make sure the saved address is still this server, and move
/// to a better one when it isn't (bounded to ~5 s; a relay address is used
/// for the session but never saved), or when it isn't the best (a remote or
/// relay address saved while away): a local one that answers within 300 ms
/// is used now, else the search goes on in the background for next launch.
pub async fn ensure_reachable(mut a: Account) -> Account {
    let http = http_client();
    // The saved address must still be this server (not some other host that
    // now answers there): check its machine id when we know it.
    let actual = match server_identity(&http, &a.url).await {
        // A manual address has no alternate route. Give transient network
        // failures a second chance, never retry an identity mismatch.
        Err(e) if a.connections.is_empty() && crate::plex::unreachable(&e) => {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            server_identity(&http, &a.url).await.ok()
        }
        result => result.ok(),
    };
    let ok = identity_matches(&a.server_id, actual.as_deref());
    let saved_rank = a.connections.iter().find(|c| c.uri == a.url).map(|c| rank(c.local, c.uri.starts_with("https://"), c.relay));
    if ok && (a.connections.is_empty() || saved_rank.is_none_or(|r| r == 0)) {
        return a;
    }
    if ok {
        // The saved address works, but a better (local) one may answer. At
        // home one does within a LAN round trip, and this session uses it.
        // Away, none does and the search waits out every local address
        // (seconds), so it finishes in the background and only the next
        // launch gets what it finds.
        let old = a.clone();
        let mut search = tokio::spawn(async move {
            let found = tokio::time::timeout(std::time::Duration::from_secs(10), pick_connection_with(&http, &old.as_server(), true)).await;
            let Ok(Ok((url, _))) = found else { return None };
            let new_rank = old.connections.iter().find(|c| c.uri == url).map(|c| rank(c.local, true, c.relay)).unwrap_or(3);
            (url != old.url && saved_rank.is_some_and(|r| new_rank < r)).then_some(url)
        });
        match tokio::time::timeout(std::time::Duration::from_millis(300), &mut search).await {
            Ok(Ok(Some(url))) => {
                eprintln!("[crate] using {url} instead of {}", a.url);
                keep_url(&a, &url);
                a.url = url;
            }
            Ok(_) => {}
            Err(_) => {
                let old = a.clone();
                tokio::spawn(async move {
                    if let Ok(Some(url)) = search.await
                        && keep_url(&old, &url)
                    {
                        eprintln!("[crate] next launch uses {url} instead of {}", old.url);
                    }
                });
            }
        }
        return a;
    }
    let found = tokio::time::timeout(std::time::Duration::from_secs(5), pick_connection_with(&http, &a.as_server(), true)).await;
    if let Ok(Ok((url, _))) = found {
        let relay = a.connections.iter().any(|c| c.uri == url && c.relay);
        if !relay && from_env().is_none() {
            keep_url(&a, &url);
        }
        a.url = url;
    } else {
        // Preserve the selected library and its offline files. Neither the API
        // nor the audio engine gets a network destination or a credential.
        eprintln!("[crate] couldn't verify the Plex server, starting offline");
        a.url = "offline://crate".into();
        a.token.clear();
    }
    a
}

#[cfg(test)]
pub(crate) fn path() -> PathBuf {
    thread_local! {
        static DIR: tempfile::TempDir = tempfile::tempdir().expect("isolated test account");
    }
    DIR.with(|d| d.path().join("account.toml"))
}

#[cfg(not(test))]
pub(crate) fn path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("crate/account.toml")
}

/// Older files contain no owner ID. Import only on explicit request, with
/// no overwrite of either the original or an existing library's state.
pub fn import_legacy() -> anyhow::Result<()> {
    let _lock = lock()?;
    let a = stored().context("no saved sign-in")?;
    let root = path().parent().context("config directory")?.to_owned();
    let dest = root.join("libraries").join(crate_audio::library_scope(&a.server_id, &a.url, &a.section, &a.token));
    let mut found = false;
    for name in ["pins.json", "resume.json"] {
        let original = root.join(name);
        if !original.try_exists()? {
            continue;
        }
        found = true;
        let target = dest.join(name);
        if target.try_exists()? {
            println!("Kept existing {name}");
            continue;
        }
        let data = std::fs::read(&original)?;
        if name == "pins.json" {
            serde_json::from_slice::<Vec<serde_json::Value>>(&data)?;
        } else {
            serde_json::from_slice::<crate::resume::Saved>(&data)?;
        }
        std::fs::create_dir_all(&dest)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dest)?;
        tmp.write_all(&data)?;
        tmp.persist_noclobber(target)?;
        println!("Imported {name} for library {}", a.section);
    }
    anyhow::ensure!(found, "no legacy pins or queue found");
    Ok(())
}

/// The account from the environment, used only when PLEX_TOKEN, PLEX_URL and
/// PLEX_SECTION are all set (never mixed with the stored account).
pub fn from_env() -> Option<Account> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let token = env("PLEX_TOKEN")?;
    match (env("PLEX_URL"), env("PLEX_SECTION")) {
        (Some(url), Some(section)) => Some(Account { url, token, section, ..Default::default() }),
        _ => {
            eprintln!("[crate] PLEX_TOKEN is set without PLEX_URL and PLEX_SECTION; ignoring the environment");
            None
        }
    }
}

/// The account to use: a complete environment override, else the stored one.
pub fn load() -> Option<Account> {
    from_env().or_else(|| stored().filter(|a| !a.token.is_empty() && !a.url.is_empty() && !a.section.is_empty()))
}

/// The saved account alone, without environment overrides.
pub fn stored() -> Option<Account> {
    std::fs::read_to_string(path()).ok().and_then(|r| toml::from_str(&r).ok())
}

/// Save with owner-only permissions: the temp file is created new with mode
/// 0600 before any bytes are written (no window where the token is
/// readable), under a unique name, then renamed over the old file.
pub fn save(a: &Account) -> anyhow::Result<()> {
    let _lock = lock()?;
    write(a)
}

/// Save `url` as the address of the sign-in `old` was read from, only if
/// that sign-in is still the stored one (not replaced or signed out since).
fn keep_url(old: &Account, url: &str) -> bool {
    let mut new = old.clone();
    new.url = url.into();
    save_if_current(old, &new).is_ok()
}

pub fn save_if_current(old: &Account, new: &Account) -> anyhow::Result<()> {
    let _lock = lock()?;
    anyhow::ensure!(stored().as_ref() == Some(old), "sign-in changed during server discovery");
    write(new)
}

/// Held (an advisory lock on account.lock) while the sign-in is written or
/// removed, and across the background address upgrade's check and write,
/// so the upgrade can't resurrect a sign-out or clobber a new sign-in from
/// another process.
pub(crate) fn lock() -> anyhow::Result<std::fs::File> {
    let p = path();
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p.parent().context("config dir")?)?;
    }
    let f = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(p.with_extension("lock"))?;
    f.lock()?;
    Ok(f)
}

/// Write the sign-in; the caller holds lock().
fn write(a: &Account) -> anyhow::Result<()> {
    let p = path();
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = p.with_extension(format!("toml.{}.{nonce}.tmp", std::process::id()));
    let res = (|| -> anyhow::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(toml::to_string(a)?.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Relaunch Crate as a fresh process that reads the stored account, without
/// the PLEX_* overrides this process may have been started with.
pub fn relaunch() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    // After a reinstall the running binary shows as "<path> (deleted)": start the new one.
    let exe = std::path::PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)").to_string());
    std::process::Command::new(exe).env_remove("PLEX_URL").env_remove("PLEX_TOKEN").env_remove("PLEX_SECTION").spawn()?;
    Ok(())
}

/// Forget the sign-in.
pub fn remove() -> std::io::Result<()> {
    let _lock = lock().map_err(std::io::Error::other)?;
    match std::fs::remove_file(path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---- plex.tv sign-in (PIN flow) and server discovery ----

const PLEX_TV: &str = "https://plex.tv/api/v2";

fn tv(http: &reqwest::Client, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
    http.request(method, format!("{PLEX_TV}{path}"))
        .header("Accept", "application/json")
        .header("X-Plex-Product", "Crate")
        .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
        .header("X-Plex-Client-Identifier", crate::plex::client_id())
        .header("X-Plex-Platform", "Linux")
}

/// Start a sign-in: (pin id, code). The user approves it at `auth_url`.
pub async fn create_pin(http: &reqwest::Client) -> anyhow::Result<(u64, String)> {
    let v: serde_json::Value =
        tv(http, reqwest::Method::POST, "/pins?strong=true").send().await?.error_for_status()?.json().await.context("pin")?;
    Ok((v["id"].as_u64().context("pin id")?, v["code"].as_str().context("pin code")?.to_string()))
}

pub fn auth_url(code: &str) -> String {
    format!(
        "https://app.plex.tv/auth#?clientID={}&code={code}&context%5Bdevice%5D%5Bproduct%5D=Crate",
        crate::plex::client_id()
    )
}

/// The account token once the user has approved the PIN.
/// Err(PinExpired) once plex.tv no longer knows the PIN.
pub async fn poll_pin(http: &reqwest::Client, id: u64, code: &str) -> anyhow::Result<Option<String>> {
    let res = tv(http, reqwest::Method::GET, &format!("/pins/{id}?code={code}")).send().await?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(anyhow::Error::new(PinExpired));
    }
    let v: serde_json::Value = res.error_for_status()?.json().await?;
    Ok(v["authToken"].as_str().filter(|t| !t.is_empty()).map(String::from))
}

#[derive(Debug)]
pub struct PinExpired;
impl std::fmt::Display for PinExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the sign-in code expired")
    }
}
impl std::error::Error for PinExpired {}

#[derive(Clone, Debug)]
pub struct Server {
    pub name: String,
    /// The server's machine identifier, checked against /identity.
    pub id: String,
    pub token: String,
    /// (uri, local, relay)
    pub connections: Vec<(String, bool, bool)>,
}

/// Plex Media Servers this account can reach.
pub async fn servers(http: &reqwest::Client, account_token: &str) -> anyhow::Result<Vec<Server>> {
    let v: serde_json::Value = tv(http, reqwest::Method::GET, "/resources?includeHttps=1&includeRelay=1")
        .header("X-Plex-Token", account_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(v.as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["provides"].as_str().unwrap_or_default().split(',').any(|p| p == "server"))
        // A server without its own access token would be sent the account token.
        .filter(|r| r["accessToken"].as_str().is_some_and(|t| !t.is_empty()))
        .map(|r| Server {
            name: r["name"].as_str().unwrap_or("Plex").to_string(),
            id: r["clientIdentifier"].as_str().unwrap_or_default().to_string(),
            token: r["accessToken"].as_str().unwrap_or_default().to_string(),
            connections: r["connections"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| Some((c["uri"].as_str()?.to_string(), c["local"].as_bool().unwrap_or(false), c["relay"].as_bool().unwrap_or(false))))
                .collect(),
        })
        .collect())
}

/// Try every connection at once and keep one that is really this server
/// (its /identity machineIdentifier matches) and lets this token list
/// libraries; prefer local over remote over relay. Returns (url, music
/// sections). A local address that belongs to some other host on this
/// network never wins, and a working remote route is kept as the fallback.
pub async fn pick_connection(http: &reqwest::Client, s: &Server) -> anyhow::Result<(String, Vec<(String, String)>)> {
    pick_connection_with(http, s, false).await
}

/// Rank of an address: local https 0, local http 1, remote https 2, relay 3.
pub fn rank(local: bool, https: bool, relay: bool) -> u8 {
    match (local, https, relay) {
        (_, _, true) => 3,
        (true, true, _) => 0,
        (true, false, _) => 1,
        _ => 2,
    }
}

/// `automatic` (at launch, unattended): https only, and only with a known
/// server id, so the token never goes in cleartext to whatever answers at a
/// remembered LAN address on someone else's network.
pub async fn pick_connection_with(http: &reqwest::Client, s: &Server, automatic: bool) -> anyhow::Result<(String, Vec<(String, String)>)> {
    anyhow::ensure!(!automatic || !s.id.is_empty(), "no saved server id");
    let mut set = tokio::task::JoinSet::new();
    for (uri, local, relay) in s.connections.clone() {
        let https = uri.starts_with("https://");
        // Never send the token in cleartext beyond the local network.
        if !https && (!local || automatic) {
            continue;
        }
        let (http, token, want) = (http.clone(), s.token.clone(), s.id.clone());
        set.spawn(async move {
            let rank = rank(local, https, relay);
            let check = async {
                let id: serde_json::Value = http
                    .get(format!("{uri}/identity"))
                    .header("Accept", "application/json")
                    .timeout(std::time::Duration::from_secs(4))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?; // unauthenticated: the token goes only to a verified server
                anyhow::ensure!(
                    identity_matches(&want, id["MediaContainer"]["machineIdentifier"].as_str()),
                    "a different server answered at {uri}"
                );
                music_sections(&http, &uri, &token).await
            };
            let res = check.await;
            (rank, uri, res)
        });
    }
    type Found = (u8, String, Vec<(String, String)>);
    let mut best: Option<Found> = None;
    let mut last_err = None;
    while let Some(Ok((rank, uri, res))) = set.join_next().await {
        match res {
            Ok(sections) => {
                if best.as_ref().is_none_or(|(r, _, _)| rank < *r) {
                    best = Some((rank, uri, sections));
                }
                if rank == 0 {
                    break;
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    match best {
        Some((_, uri, sections)) => Ok((uri, sections)),
        None => Err(last_err.unwrap_or_else(|| anyhow::anyhow!("the server has no addresses")).context("couldn't reach the server")),
    }
}

/// Music libraries on a server: (section key, title).
pub async fn music_sections(http: &reqwest::Client, url: &str, token: &str) -> anyhow::Result<Vec<(String, String)>> {
    let v: serde_json::Value = http
        .get(format!("{url}/library/sections"))
        .header("Accept", "application/json")
        .header("X-Plex-Token", token)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(v["MediaContainer"]["Directory"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["type"].as_str() == Some("artist"))
        .filter_map(|d| Some((d["key"].as_str()?.to_string(), d["title"].as_str()?.to_string())))
        .collect())
}

/// True when every address `url`'s host resolves to is on a private
/// network: RFC 1918, Tailscale/CGNAT (100.64/10), loopback, link-local,
/// or IPv6 ULA/link-local: a LAN or tailnet (VPN) address, as opposed to a
/// public one. A tailnet path may still cross the internet.
pub async fn resolves_private(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let Some(host) = u.host_str().map(str::to_owned) else { return false };
    let port = u.port_or_known_default().unwrap_or(443);
    let lookup = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs as _;
        (host.trim_matches(['[', ']']), port).to_socket_addrs().map(|a| a.map(|s| s.ip()).collect::<Vec<_>>())
    });
    match tokio::time::timeout(std::time::Duration::from_secs(2), lookup).await {
        Ok(Ok(Ok(ips))) => !ips.is_empty() && ips.iter().all(|ip| is_private(*ip)),
        _ => false,
    }
}

pub fn is_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private() || v.is_loopback() || v.is_link_local() || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        std::net::IpAddr::V6(v) => {
            let s = v.segments()[0];
            v.is_loopback() || (s & 0xfe00) == 0xfc00 || (s & 0xffc0) == 0xfe80
                || v.to_ipv4_mapped().is_some_and(|m| is_private(m.into()))
        }
    }
}

#[cfg(test)]
mod private_tests {
    use super::is_private;
    #[test]
    fn ranges() {
        for ip in ["192.168.1.10", "192.168.1.2", "172.20.0.1", "100.100.10.20", "100.127.0.1", "127.0.0.1", "fd7a:115c:a1e0::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["45.33.22.210", "100.63.0.1", "100.128.0.1", "8.8.8.8", "2606:4700::1"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn stale_discovery_does_not_restore_a_removed_or_changed_account() {
        let old = Account { url: "old".into(), section: "1".into(), ..Default::default() };
        save(&old).unwrap();
        remove().unwrap();
        assert!(!keep_url(&old, "new"));
        assert!(stored().is_none());
        let switched = Account { section: "2".into(), ..old.clone() };
        save(&switched).unwrap();
        assert!(!keep_url(&old, "new"));
        assert!(keep_url(&switched, "new"));
        assert_eq!(stored().unwrap().section, "2");
    }

    #[test]
    fn explicit_import_preserves_original_and_never_replaces_new_pins() {
        let a = Account { url: "local".into(), token: "test".into(), section: "1".into(), ..Default::default() };
        save(&a).unwrap();
        let root = path().parent().unwrap().to_owned();
        let legacy = root.join("pins.json");
        let scoped = root.join("libraries").join(crate_audio::library_scope("", "local", "1", "test")).join("pins.json");
        std::fs::write(&legacy, "[]").unwrap();
        assert!(!scoped.exists());
        import_legacy().unwrap();
        assert_eq!(std::fs::read_to_string(&scoped).unwrap(), "[]");
        std::fs::write(&scoped, "[{}]").unwrap();
        import_legacy().unwrap();
        assert_eq!(std::fs::read_to_string(&scoped).unwrap(), "[{}]");
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "[]");
    }

    #[test]
    fn verify_identity() {
        assert!(identity_matches("known", Some("known")));
        assert!(!identity_matches("known", Some("other")));
        assert!(!identity_matches("known", None));
        assert!(!identity_matches("", Some("")));
    }

    #[tokio::test]
    async fn failed_verification_cannot_reuse_credentials() {
        let a = Account { url: "invalid".into(), token: "secret".into(), server_id: "known".into(), ..Default::default() };
        let offline = ensure_reachable(a).await;
        assert!(offline.token.is_empty());
        assert_eq!(offline.url, "offline://crate");
    }

    #[tokio::test]
    async fn offline_workers_reconnect_only_to_the_selected_server() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for id in ["wrong", "known"] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /identity ") && !req.contains("secret"));
                let body = serde_json::json!({"MediaContainer":{"machineIdentifier":id}}).to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let saved = Account { url, token: "secret".into(), server_id: "known".into(), section: "1".into(), ..Default::default() };
        let scope = crate_audio::library_scope("known", "", "1", "secret");
        let client = crate::plex::Client::new("offline://crate".into(), String::new());
        let worker = client.clone();
        assert!(probe_saved(&saved, "changed").await.is_none());
        assert!(probe_saved(&saved, &scope).await.is_none());
        assert!(worker.endpoint().is_none());
        let verified = probe_saved(&saved, &scope).await.unwrap();
        client.connect(verified.url, verified.token);
        assert_eq!(worker.endpoint(), Some(&(saved.url, saved.token)));
        server.join().unwrap();
    }
}
