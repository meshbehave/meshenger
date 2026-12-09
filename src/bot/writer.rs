//! Where outgoing `ToRadio` frames go.

use std::time::Duration;

use meshtastic::protobufs::ToRadio;
use tokio::sync::mpsc;

/// A failed send. The caller keeps the message queued and waits at least `retry_after`.
#[derive(Debug)]
pub(super) struct SendError {
    pub(super) reason: String,
    pub(super) retry_after: Duration,
}

pub(super) enum Writer {
    /// Single topology: writes go out on the same link that reads.
    Shared(mpsc::Sender<ToRadio>),
}

impl Writer {
    pub(super) async fn send(&mut self, msg: ToRadio) -> Result<(), SendError> {
        match self {
            Writer::Shared(tx) => tx.send(msg).await.map_err(|_| SendError {
                reason: "link closed".to_string(),
                retry_after: Duration::ZERO,
            }),
        }
    }
}
