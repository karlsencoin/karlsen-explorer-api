//! Live block feed.
//!
//! One background task keeps a single persistent `BlockAdded` subscription to
//! karlsend, converts each block into a compact summary and fans it out to every
//! connected browser through a broadcast channel. Blocks are batched (default
//! 250 ms) so that at 10 BPS a client receives four small messages per second
//! instead of ten, and the per-block cost on the node stays constant regardless
//! of how many browsers are watching.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::broadcast;

use crate::{
    address::{script_to_address, MAINNET_PREFIX},
    node::{
        proto::{karlsend_response::Payload as Resp, RpcBlock, RpcTransaction},
        NodeClient,
    },
};

/// Transactions listed per block in the feed; `txCount` always carries the total.
const MAX_TXS_PER_BLOCK: usize = 50;

#[derive(Debug, Clone)]
pub struct LiveConfig {
    /// How long blocks are collected before one batch is sent.
    pub batch_interval: Duration,
    /// Blocks kept for the snapshot a new client receives first.
    pub recent_blocks: usize,
    /// Non-coinbase transactions kept for the snapshot. Kept apart from the blocks: on
    /// a quiet network 50 blocks (under a minute) rarely hold one.
    pub recent_transfers: usize,
    /// Reconnect when the node has sent nothing for this long.
    pub idle_timeout: Duration,
    /// Upper bound on concurrent stream clients.
    pub max_clients: usize,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            batch_interval: Duration::from_millis(250),
            recent_blocks: 50,
            recent_transfers: 50,
            idle_timeout: Duration::from_secs(60),
            max_clients: 500,
        }
    }
}

impl LiveConfig {
    pub fn from_env() -> Self {
        let d = Self::default();
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Self {
            batch_interval: num("LIVE_BATCH_MS").map_or(d.batch_interval, Duration::from_millis),
            recent_blocks: num("LIVE_RECENT_BLOCKS").map_or(d.recent_blocks, |v| v as usize),
            recent_transfers: num("LIVE_RECENT_TRANSFERS")
                .map_or(d.recent_transfers, |v| v as usize),
            idle_timeout: num("LIVE_IDLE_TIMEOUT_S").map_or(d.idle_timeout, Duration::from_secs),
            max_clients: num("LIVE_MAX_CLIENTS").map_or(d.max_clients, |v| v as usize),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTx {
    pub id: String,
    /// Sum of all outputs, sompi, as a string (exceeds JS safe integers).
    pub amount: String,
    /// Address of the first output, derived from its script.
    pub to: String,
    pub outputs: usize,
    pub coinbase: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveBlock {
    pub hash: String,
    /// Block timestamp, unix milliseconds.
    pub timestamp: i64,
    pub blue_score: String,
    pub daa_score: String,
    pub tx_count: usize,
    pub txs: Vec<LiveTx>,
}

/// A non-coinbase transaction with the block it was first seen in.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTransfer {
    pub block_hash: String,
    /// Block timestamp, unix milliseconds.
    pub timestamp: i64,
    #[serde(flatten)]
    pub tx: LiveTx,
}

fn live_tx(t: RpcTransaction) -> LiveTx {
    let amount: u128 = t.outputs.iter().map(|o| u128::from(o.amount)).sum();
    let to = t
        .outputs
        .first()
        .and_then(|o| o.script_public_key.as_ref())
        .and_then(|spk| hex::decode(&spk.script_public_key).ok())
        .and_then(|script| script_to_address(MAINNET_PREFIX, &script))
        .unwrap_or_default();
    LiveTx {
        id: t.verbose_data.map(|v| v.transaction_id).unwrap_or_default(),
        amount: amount.to_string(),
        to,
        outputs: t.outputs.len(),
        coinbase: t.inputs.is_empty(),
    }
}

pub fn live_block(b: RpcBlock) -> LiveBlock {
    let h = b.header.unwrap_or_default();
    let v = b.verbose_data.unwrap_or_default();
    let tx_count = v.transaction_ids.len().max(b.transactions.len());
    LiveBlock {
        hash: v.hash,
        timestamp: h.timestamp,
        blue_score: h.blue_score.to_string(),
        daa_score: h.daa_score.to_string(),
        tx_count,
        txs: b
            .transactions
            .into_iter()
            .take(MAX_TXS_PER_BLOCK)
            .map(live_tx)
            .collect(),
    }
}

#[derive(Serialize)]
struct Batch<'a> {
    blocks: &'a [LiveBlock],
}

/// What a new client receives first: a batch plus the newest transfers.
#[derive(Serialize)]
struct Snapshot<'a> {
    blocks: &'a VecDeque<LiveBlock>,
    transfers: &'a VecDeque<LiveTransfer>,
}

/// Newest last, both.
#[derive(Default)]
struct Recent {
    blocks: VecDeque<LiveBlock>,
    transfers: VecDeque<LiveTransfer>,
}

impl Recent {
    fn knows_transfer(&self, id: &str) -> bool {
        self.transfers.iter().any(|t| t.tx.id == id)
    }
}

pub struct LiveHub {
    config: LiveConfig,
    tx: broadcast::Sender<Arc<str>>,
    recent: Mutex<Recent>,
    connected: AtomicBool,
}

impl LiveHub {
    pub fn new(config: LiveConfig) -> Arc<Self> {
        // Capacity in batches: ~16 s of history at 250 ms before a slow client lags.
        let (tx, _) = broadcast::channel(64);
        Arc::new(Self {
            recent: Mutex::default(),
            config,
            tx,
            connected: AtomicBool::new(false),
        })
    }

    /// Starts the node subscription task; it reconnects on its own forever.
    pub fn spawn(config: LiveConfig, node: NodeClient) -> Arc<Self> {
        let hub = Self::new(config);
        tokio::spawn(run(hub.clone(), node));
        hub
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<str>> {
        self.tx.subscribe()
    }

    pub fn clients(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn max_clients(&self) -> usize {
        self.config.max_clients
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Recent blocks and transfers, newest last.
    pub fn snapshot_json(&self) -> String {
        let recent = self.recent.lock().expect("live recent lock");
        serde_json::to_string(&Snapshot {
            blocks: &recent.blocks,
            transfers: &recent.transfers,
        })
        .unwrap_or_else(|_| "{\"blocks\":[],\"transfers\":[]}".into())
    }

    /// Puts `older` (oldest first) in front of the transfers already seen live, as far
    /// as there is room.
    pub fn seed_transfers(&self, older: Vec<LiveTransfer>) {
        let mut recent = self.recent.lock().expect("live recent lock");
        for t in older.into_iter().rev() {
            if recent.transfers.len() >= self.config.recent_transfers {
                break;
            }
            if !recent.knows_transfer(&t.tx.id) {
                recent.transfers.push_front(t);
            }
        }
    }

    /// Records a batch and fans it out. Public so tests can drive the hub without a node.
    pub fn publish(&self, blocks: Vec<LiveBlock>) {
        if blocks.is_empty() {
            return;
        }
        {
            let mut recent = self.recent.lock().expect("live recent lock");
            for b in &blocks {
                for tx in b.txs.iter().filter(|t| !t.coinbase) {
                    // Parallel blocks often carry the same transaction.
                    if recent.knows_transfer(&tx.id) {
                        continue;
                    }
                    recent.transfers.push_back(LiveTransfer {
                        block_hash: b.hash.clone(),
                        timestamp: b.timestamp,
                        tx: tx.clone(),
                    });
                    if recent.transfers.len() > self.config.recent_transfers {
                        recent.transfers.pop_front();
                    }
                }
                if recent.blocks.len() == self.config.recent_blocks {
                    recent.blocks.pop_front();
                }
                recent.blocks.push_back(b.clone());
            }
        }
        if let Ok(json) = serde_json::to_string(&Batch { blocks: &blocks }) {
            // No receivers is not an error: nobody is watching right now.
            let _ = self.tx.send(Arc::from(json));
        }
    }

    pub fn set_connected(&self, v: bool) {
        self.connected.store(v, Ordering::Relaxed);
    }
}

/// How far back [`load_transfers`] looks, so a quiet network cannot turn it into a scan
/// of the whole table.
const SEED_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// The newest non-coinbase transactions from the database, oldest first. Run once at
/// start, so the list is not empty after every restart.
pub async fn load_transfers(db: &PgPool, limit: usize) -> Result<Vec<LiveTransfer>, sqlx::Error> {
    type Row = (
        Vec<u8>,
        i64,
        Option<i64>,
        Option<Vec<u8>>,
        Option<i32>,
        Option<Vec<u8>>,
    );
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(SEED_WINDOW)
        .as_millis() as i64;
    let rows: Vec<Row> = sqlx::query_as(
        r#"SELECT t.transaction_id, t.block_time,
                  (SELECT sum(o.amount)::bigint FROM unnest(t.outputs) AS o),
                  (SELECT o.script_public_key FROM unnest(t.outputs) AS o
                   ORDER BY o."index" LIMIT 1),
                  cardinality(t.outputs),
                  (SELECT bt.block_hash FROM blocks_transactions bt
                   WHERE bt.transaction_id = t.transaction_id LIMIT 1)
           FROM transactions t
           WHERE t.block_time > $1
             AND t.subnetwork_id <> ALL (ARRAY(SELECT s.id FROM subnetworks s
                                               WHERE s.subnetwork_id LIKE '01%'))
           ORDER BY t.block_time DESC
           LIMIT $2"#,
    )
    .bind(since)
    .bind(limit as i64)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .rev()
        .map(|(id, time, amount, script, outputs, block)| LiveTransfer {
            block_hash: block.map(hex::encode).unwrap_or_default(),
            timestamp: time,
            tx: LiveTx {
                id: hex::encode(id),
                amount: amount.unwrap_or_default().to_string(),
                to: script
                    .and_then(|s| script_to_address(MAINNET_PREFIX, &s))
                    .unwrap_or_default(),
                outputs: outputs.unwrap_or_default() as usize,
                coinbase: false,
            },
        })
        .collect())
}

/// Fills the transfer list from the database in the background.
pub fn spawn_seed(hub: Arc<LiveHub>, db: PgPool) {
    tokio::spawn(async move {
        match load_transfers(&db, hub.config.recent_transfers).await {
            Ok(t) => {
                tracing::info!(count = t.len(), "live: recent transfers loaded");
                hub.seed_transfers(t);
            }
            Err(e) => tracing::warn!(error = %e, "live: cannot load recent transfers"),
        }
    });
}

async fn run(hub: Arc<LiveHub>, node: NodeClient) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match node.subscribe_block_added().await {
            Ok((keep_open, mut stream)) => {
                tracing::info!("live: subscribed to block-added notifications");
                hub.set_connected(true);
                backoff = Duration::from_secs(1);

                let mut pending: Vec<LiveBlock> = Vec::new();
                let mut flush = tokio::time::interval(hub.config.batch_interval);
                flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut last_message = tokio::time::Instant::now();

                let reason = loop {
                    tokio::select! {
                        msg = stream.message() => match msg {
                            Ok(Some(m)) => {
                                last_message = tokio::time::Instant::now();
                                if let Some(Resp::BlockAddedNotification(n)) = m.payload {
                                    if let Some(b) = n.block {
                                        pending.push(live_block(b));
                                    }
                                }
                            }
                            Ok(None) => break "node closed the stream".to_string(),
                            Err(e) => break format!("stream error: {e}"),
                        },
                        _ = flush.tick() => {
                            if !pending.is_empty() {
                                hub.publish(std::mem::take(&mut pending));
                            }
                            if last_message.elapsed() > hub.config.idle_timeout {
                                break "no blocks from the node within the idle timeout".to_string();
                            }
                        }
                    }
                };
                hub.publish(pending);
                drop(keep_open);
                hub.set_connected(false);
                tracing::warn!(%reason, "live: subscription ended, reconnecting");
            }
            Err(e) => {
                hub.set_connected(false);
                tracing::warn!(error = %e, retry_in = ?backoff, "live: cannot subscribe");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}
