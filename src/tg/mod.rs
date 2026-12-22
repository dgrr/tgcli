use anyhow::{Context, Result};
use grammers_client::Client;
use grammers_mtsender::{ConnectionParams, SenderPool};
use grammers_session::storages::SqliteSession;
use grammers_session::updates::UpdatesLike;
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Built-in app credentials, used when TGCLI_API_ID/TGCLI_API_HASH are unset.
const DEFAULT_API_ID: i32 = 32529142;
const DEFAULT_API_HASH: &str = "cf7543485b4c077f67423f57fe42911f";

/// Telegram app credentials (from https://my.telegram.org).
pub struct ApiCredentials {
    pub id: i32,
    pub hash: String,
}

impl ApiCredentials {
    /// Read TGCLI_API_ID and TGCLI_API_HASH, falling back to the built-in app.
    /// Both must be set together.
    pub fn from_env() -> Result<Self> {
        let id = std::env::var("TGCLI_API_ID").ok();
        let hash = std::env::var("TGCLI_API_HASH").ok();
        match (id, hash) {
            (None, None) => Ok(Self {
                id: DEFAULT_API_ID,
                hash: DEFAULT_API_HASH.to_string(),
            }),
            (Some(id), Some(hash)) => Ok(Self {
                id: id
                    .trim()
                    .parse()
                    .with_context(|| format!("TGCLI_API_ID is not a number: '{}'", id))?,
                hash: hash.trim().to_string(),
            }),
            _ => anyhow::bail!("Set both TGCLI_API_ID and TGCLI_API_HASH, or neither"),
        }
    }
}

/// Updates buffered before grammers starts dropping them. The default (100)
/// is too small for the daemon during bursts, such as after a reconnect.
const UPDATES_CAPACITY: NonZeroUsize = NonZeroUsize::new(10_000).expect("non-zero literal");

/// A connected Telegram client with its pool runner handle.
pub struct TgClient {
    pub client: Client,
    #[allow(dead_code)]
    pub session: Arc<SqliteSession>,
    pool_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TgClient {
    /// Connect with updates support.
    /// Returns the client and an updates receiver.
    pub async fn connect_with_updates(
        session_path: &str,
    ) -> Result<(Self, mpsc::Receiver<UpdatesLike>)> {
        let session = Arc::new(SqliteSession::open(session_path).await.with_context(|| {
            format!(
                "Failed to open session database at '{}'. Check file permissions.",
                session_path
            )
        })?);

        let SenderPool {
            runner,
            updates,
            handle,
        } = SenderPool::with_configuration(
            Arc::clone(&session),
            ApiCredentials::from_env()?.id,
            ConnectionParams {
                updates_channel_capacity: UPDATES_CAPACITY,
                ..Default::default()
            },
        );
        let client = Client::new(handle);

        let pool_handle = tokio::spawn(async move {
            runner.run().await;
        });

        Ok((
            TgClient {
                client,
                session,
                pool_handle: Some(pool_handle),
            },
            updates,
        ))
    }

    /// Disconnect and wait for the background sender pool to release its session handle.
    pub async fn close(mut self) {
        self.client.disconnect();
        if let Some(handle) = self.pool_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for TgClient {
    fn drop(&mut self) {
        self.client.disconnect();
        if let Some(handle) = self.pool_handle.take() {
            handle.abort();
        }
    }
}

/// A peer's reference for API calls. Falls back to the ambient (zero) access
/// hash when the session has none, as grammers 0.8 did.
pub async fn peer_ref(
    peer: &grammers_client::peer::Peer,
) -> Result<grammers_session::types::PeerRef> {
    let found = peer.to_ref().await.map_err(|e| {
        anyhow::anyhow!(
            "Failed to look up peer {}: {e}",
            peer.id().bare_id_unchecked()
        )
    })?;
    Ok(found.unwrap_or(grammers_session::types::PeerRef {
        id: peer.id(),
        auth: grammers_session::types::PeerAuth::default(),
    }))
}

/// Convert a grammers timestamp to chrono.
pub fn to_chrono(ts: jiff::Timestamp) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(ts.as_second(), ts.subsec_nanosecond().unsigned_abs())
        .unwrap_or_default()
}
