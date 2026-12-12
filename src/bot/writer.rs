//! Where outgoing `ToRadio` frames go.
//!
//! Single topology: the read link. Split topology: a task that opens the write address when
//! there is something to send and closes it again after a short linger.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use meshtastic::protobufs::{from_radio, FromRadio, ToRadio};
use rand::rngs::StdRng;
use rand::SeedableRng;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};

use super::backoff::Backoff;
use crate::link::{self, Handshake, Link};

/// A failed send. The caller keeps the message queued and waits at least `retry_after`.
#[derive(Debug)]
pub(super) struct SendError {
    pub(super) reason: String,
    pub(super) retry_after: Duration,
}

pub(super) enum Writer {
    /// Single topology: writes go out on the same link that reads.
    Shared(mpsc::Sender<ToRadio>),
    /// Split topology: a write link that opens on demand.
    OnDemand(WriteHandle),
}

impl Writer {
    pub(super) async fn send(&mut self, msg: ToRadio) -> Result<(), SendError> {
        match self {
            Writer::Shared(tx) => tx.send(msg).await.map_err(|_| SendError {
                reason: "link closed".to_string(),
                retry_after: Duration::ZERO,
            }),
            Writer::OnDemand(handle) => handle.send(msg).await,
        }
    }
}

type Command = (ToRadio, oneshot::Sender<Result<(), SendError>>);

/// Handle to the write task. Dropping it stops the task and closes the write link.
pub(super) struct WriteHandle {
    commands: mpsc::Sender<Command>,
    task: JoinHandle<()>,
}

impl Drop for WriteHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WriteHandle {
    /// `queue_depth` is the outgoing queue length: the link stays open while it is non-zero.
    pub(super) fn spawn(
        addr: String,
        linger: Duration,
        backoff_cap: Duration,
        queue_depth: Arc<AtomicUsize>,
    ) -> Self {
        let (commands, rx) = mpsc::channel(1);
        let task = tokio::spawn(write_task(
            WriteSide {
                addr,
                linger,
                queue_depth,
                link: None,
                backoff: Backoff::new(backoff_cap),
                retry_at: None,
                rng: StdRng::from_entropy(),
            },
            rx,
        ));
        Self { commands, task }
    }

    async fn send(&self, msg: ToRadio) -> Result<(), SendError> {
        let gone = || SendError {
            reason: "write task stopped".to_string(),
            retry_after: Duration::from_secs(1),
        };
        let (reply, answer) = oneshot::channel();
        self.commands.send((msg, reply)).await.map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }
}

struct WriteSide {
    addr: String,
    linger: Duration,
    queue_depth: Arc<AtomicUsize>,
    link: Option<Link>,
    backoff: Backoff,
    /// Do not try to open before this instant.
    retry_at: Option<Instant>,
    rng: StdRng,
}

impl WriteSide {
    fn fail(&mut self, reason: String) -> SendError {
        let delay = self.backoff.next_delay(&mut self.rng);
        self.retry_at = Some(Instant::now() + delay);
        log::warn!(
            "Write link to {}: {}; retrying in {:.1}s",
            self.addr,
            reason,
            delay.as_secs_f64()
        );
        SendError {
            reason,
            retry_after: delay,
        }
    }

    async fn deliver(&mut self, msg: ToRadio) -> Result<(), SendError> {
        if let Some(at) = self.retry_at {
            let now = Instant::now();
            if now < at {
                return Err(SendError {
                    reason: "write link is backing off".to_string(),
                    retry_after: at - now,
                });
            }
        }

        // A reused link may have died since the last send: reopen once before counting a failure.
        for attempt in 0..2 {
            let reused = self.link.is_some();
            if self.link.is_none() {
                match link::open(&self.addr, Handshake::None, link::HEARTBEAT_EVERY, None).await {
                    Ok(l) => {
                        log::debug!("Write link to {} open", self.addr);
                        self.link = Some(l);
                    }
                    Err(e) => return Err(self.fail(format!("connect failed: {e}"))),
                }
            }
            let link = self.link.as_ref().expect("opened above");
            match link.to_radio.send(msg.clone()).await {
                Ok(()) => {
                    self.backoff.reset();
                    self.retry_at = None;
                    return Ok(());
                }
                Err(_) => {
                    self.link = None;
                    if !(reused && attempt == 0) {
                        return Err(self.fail("write link closed".to_string()));
                    }
                }
            }
        }
        Err(self.fail("write link closed".to_string()))
    }
}

async fn recv_from_write_link(link: &mut Option<Link>) -> Option<FromRadio> {
    match link {
        Some(l) => l.from_radio.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_task(mut side: WriteSide, mut commands: mpsc::Receiver<Command>) {
    let mut last_activity = Instant::now();
    loop {
        let linger_at = side.link.as_ref().map(|_| last_activity + side.linger);
        tokio::select! {
            command = commands.recv() => {
                let Some((msg, reply)) = command else { return };
                let result = side.deliver(msg).await;
                if result.is_ok() {
                    last_activity = Instant::now();
                }
                let _ = reply.send(result);
            }
            frame = recv_from_write_link(&mut side.link) => match frame {
                Some(frame) => log_discarded(&frame),
                None => {
                    log::debug!("Write link to {} closed by peer", side.addr);
                    side.link = None;
                }
            },
            _ = async { sleep_until(linger_at.expect("guarded")).await }, if linger_at.is_some() => {
                if side.queue_depth.load(Ordering::Relaxed) == 0 {
                    log::debug!("Closing idle write link to {}", side.addr);
                    side.link = None;
                } else {
                    last_activity = Instant::now();
                }
            }
        }
    }
}

/// Nothing arriving on the write link is ingested. Only the proxy's replies to our own sends
/// are worth a log line.
fn log_discarded(frame: &FromRadio) {
    match &frame.payload_variant {
        Some(from_radio::PayloadVariant::QueueStatus(q)) if q.mesh_packet_id != 0 => {
            if q.res == 0 {
                log::debug!(
                    "Write link: packet {} queued by node (free={})",
                    q.mesh_packet_id,
                    q.free
                );
            } else {
                log::warn!(
                    "Write link: node refused packet {} (res={}, free={})",
                    q.mesh_packet_id,
                    q.res,
                    q.free
                );
            }
        }
        Some(from_radio::PayloadVariant::ClientNotification(n)) => {
            log::info!("Write link: node notification: {}", n.message);
        }
        _ => {}
    }
}
