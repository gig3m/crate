//! Connections made once at launch and handed to the GPUI application.
use crate::{
    mpris::{self, Transport, Update},
    plex, theme,
};
use tokio::sync::mpsc;

/// The music library section key for this account.
static SECTION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// Whether the server address in use is remote (set once on connection).
pub(crate) static REMOTE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub(crate) fn section() -> String {
    SECTION.get().cloned().unwrap_or_else(|| "1".into())
}

/// The tokio runtime and Plex client, for one-off requests from the UI.
pub(crate) static PLEX: std::sync::OnceLock<(tokio::runtime::Handle, plex::Client)> = std::sync::OnceLock::new();

/// Run a Plex request on the tokio side; await the receiver from `cx.spawn`.
pub(crate) fn plex_call<T, F>(f: impl FnOnce(plex::Client) -> F) -> tokio::sync::oneshot::Receiver<anyhow::Result<T>>
where
    T: Send + 'static,
    F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (handle, client) = PLEX.get().expect("plex runtime");
    let fut = f(client.clone());
    handle.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx
}

pub(crate) struct Services {
    pub(crate) channels: plex::Channels,
    pub(crate) plex: plex::Client,
    pub(crate) transport_rx: mpsc::UnboundedReceiver<Transport>,
    pub(crate) mpris: mpsc::UnboundedSender<Update>,
}

impl Services {
    pub(crate) fn start(
        rt: tokio::runtime::Runtime,
        client: plex::Client,
        section: String,
        remote: bool,
        transport_tx: mpsc::UnboundedSender<Transport>,
        transport_rx: mpsc::UnboundedReceiver<Transport>,
        library: plex::LibraryCache,
    ) -> Self {
        if client.endpoint().is_some() {
            let _ = REMOTE.set(remote);
        }
        let _ = SECTION.set(section.clone());
        let mpris = mpris::start(transport_tx);
        let _ = mpris.send(Update::Volume(theme::saved_volume() as f64));
        let plex = client.clone();
        let _ = PLEX.set((rt.handle().clone(), client.clone()));
        let channels = plex::start(rt, client, section, library);
        Self { channels, plex, transport_rx, mpris }
    }
}
