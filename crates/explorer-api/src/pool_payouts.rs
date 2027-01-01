//! Who gets paid by the mining pools: rolling 7-day payouts per pool, for the
//! KGI leaderboard's "miners behind a pool" view.
//!
//! A pool finds blocks under one address and pays its miners in ordinary
//! transactions, so the payouts can be read from the chain. Two things make
//! this more than "outputs of the pool address":
//!
//!   1. A pool pays from several addresses. WoolyPooly's payouts spend its
//!      change address next to the coinbase address, and its larger ones spend
//!      the change address alone. Addresses spent together in one transaction
//!      are controlled by the same keys (common-input rule), so each pool is
//!      followed as a wallet: every address reachable that way from the address
//!      that finds the blocks. Payments inside the wallet are not payouts.
//!      Some pools (Miningcore) send the change of every payment to a brand-new
//!      address instead. Until that change is spent next to a known address it
//!      looks like a miner that was paid once, see `fresh_change`.
//!   2. Some miners are paid once a day or less, so one day is too short. The
//!      window is seven days.
//!
//! A recipient is an address, not a person: it can be one of several addresses
//! of a miner, an exchange deposit address or the pool operator's own wallet.
//!
//! All non-coinbase transactions of the window are kept in memory (sender
//! addresses, outputs), because an address can turn out to belong to a pool
//! after transactions that spend it were read. One background pass reads the
//! window in hourly slices, newest first; afterwards each refresh reads only
//! the most recent part. Nothing is written to the database.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::PgPool;

use crate::address::{script_to_address, MAINNET_PREFIX};

const HOUR_MS: i64 = 3600 * 1000;
pub const WINDOW_DAYS: i64 = 7;
const WINDOW_MS: i64 = WINDOW_DAYS * 24 * HOUR_MS;
/// Re-read on every refresh, so late acceptances are still counted.
const REPLAY_MS: i64 = HOUR_MS;
/// Pause between backfill slices: the explorer's own queries go first.
const SLICE_PAUSE: Duration = Duration::from_millis(200);
/// Bounds memory if the network suddenly carries far more transactions.
const MAX_TXS: usize = 600_000;
/// A pool wallet has a handful of addresses. More means the common-input rule
/// ran into something else, and the result would be wrong.
const MAX_WALLET: usize = 500;
/// One payment that looks like it has fresh change may just be a new miner.
/// A pool whose wallet works that way does it all the time.
const MIN_FRESH_CHANGE: usize = 3;

type Addr = Arc<str>;

/// One accepted non-coinbase transaction.
#[derive(Debug, Clone)]
pub struct Tx {
    pub time_ms: i64,
    /// Distinct addresses whose outputs it spends.
    pub senders: Vec<Addr>,
    pub outputs: Vec<(Addr, i64)>,
}

/// An address that finds blocks under a pool's name.
#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    pub address: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Recipient {
    pub address: Addr,
    pub sompi: i64,
    pub payments: u32,
    pub last_ms: i64,
}

#[derive(Debug, Clone)]
pub struct PoolPayouts {
    pub pool: Pool,
    /// Largest first.
    pub recipients: Vec<Recipient>,
    pub total_sompi: i64,
    pub day_sompi: i64,
    /// False when the wallet could not be told apart reliably.
    pub reliable: bool,
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub updated_ms: i64,
    /// Oldest instant covered so far; `complete` once the window is filled.
    pub from_ms: i64,
    pub complete: bool,
    pub pools: Vec<PoolPayouts>,
}

fn latest() -> &'static RwLock<Option<Arc<Summary>>> {
    static S: OnceLock<RwLock<Option<Arc<Summary>>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

/// The newest result, or `None` until the first day has been read.
pub fn summary() -> Option<Arc<Summary>> {
    latest().read().ok()?.clone()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---- Analysis (pure) ----

/// Every address that `start` is spent together with, directly or through
/// others. `None` when the set grows past `MAX_WALLET` or reaches another pool.
fn wallet_of(
    start: &str,
    by_sender: &HashMap<Addr, Vec<&Tx>>,
    other_pools: &HashSet<&str>,
) -> Option<HashSet<Addr>> {
    let mut wallet: HashSet<Addr> = HashSet::from([Addr::from(start)]);
    let mut todo: Vec<Addr> = vec![Addr::from(start)];
    while let Some(addr) = todo.pop() {
        for tx in by_sender.get(&addr).into_iter().flatten() {
            for s in &tx.senders {
                if other_pools.contains(&**s) {
                    return None;
                }
                if wallet.insert(s.clone()) {
                    if wallet.len() > MAX_WALLET {
                        return None;
                    }
                    todo.push(s.clone());
                }
            }
        }
    }
    Some(wallet)
}

/// The address that received the change of a payment, if the payment looks like
/// change went to a brand-new address: it is the last of several outputs, it
/// was paid nowhere else in the window, and nothing returned to the wallet.
///
/// A new miner's first payment can look the same. It is then missing until its
/// second payment, which is better than counting every payment as a new miner.
fn fresh_change<'a>(
    tx: &'a Tx,
    wallet: &HashSet<Addr>,
    paid_in: &HashMap<&str, u32>,
) -> Option<&'a Addr> {
    let (last, _) = tx.outputs.last()?;
    let paid_others = tx.outputs.iter().any(|(a, _)| a != last);
    let returned = tx.outputs.iter().any(|(a, _)| wallet.contains(a));
    (paid_others && !returned && paid_in.get(&**last) == Some(&1)).then_some(last)
}

pub fn analyse(txs: &HashMap<Vec<u8>, Tx>, pools: &[Pool], now: i64) -> Vec<PoolPayouts> {
    let mut by_sender: HashMap<Addr, Vec<&Tx>> = HashMap::new();
    for tx in txs.values() {
        for s in &tx.senders {
            by_sender.entry(s.clone()).or_default().push(tx);
        }
    }
    // In how many transactions each address was paid, by anybody.
    let mut paid_in: HashMap<&str, u32> = HashMap::new();
    for tx in txs.values() {
        let to: HashSet<&str> = tx.outputs.iter().map(|(a, _)| &**a).collect();
        for a in to {
            *paid_in.entry(a).or_default() += 1;
        }
    }
    pools
        .iter()
        .map(|pool| {
            let others: HashSet<&str> = pools
                .iter()
                .filter(|p| p.name != pool.name)
                .map(|p| p.address.as_str())
                .collect();
            let wallet = wallet_of(&pool.address, &by_sender, &others);
            let reliable = wallet.is_some();
            let wallet = wallet.unwrap_or_default();

            let mut paid: HashMap<Addr, Recipient> = HashMap::new();
            let (mut total_sompi, mut day_sompi) = (0, 0);
            // All senders of a wallet transaction are in the wallet, so taking
            // it from its first sender counts it exactly once.
            let own: Vec<&Tx> = wallet
                .iter()
                .filter_map(|a| by_sender.get(a).map(|t| (a, t)))
                .flat_map(|(a, t)| t.iter().filter(move |tx| tx.senders.first() == Some(a)))
                .copied()
                .collect();
            let mut change: HashSet<&Addr> = own
                .iter()
                .filter_map(|tx| fresh_change(tx, &wallet, &paid_in))
                .collect();
            if change.len() < MIN_FRESH_CHANGE {
                change.clear();
            }
            for tx in own {
                let mut seen: HashSet<&Addr> = HashSet::new();
                for (addr, sompi) in &tx.outputs {
                    if wallet.contains(addr) || change.contains(addr) {
                        continue;
                    }
                    let r = paid.entry(addr.clone()).or_insert_with(|| Recipient {
                        address: addr.clone(),
                        sompi: 0,
                        payments: 0,
                        last_ms: 0,
                    });
                    r.sompi += sompi;
                    r.last_ms = r.last_ms.max(tx.time_ms);
                    if seen.insert(addr) {
                        r.payments += 1;
                    }
                    total_sompi += sompi;
                    if tx.time_ms >= now - 24 * HOUR_MS {
                        day_sompi += sompi;
                    }
                }
            }
            let mut recipients: Vec<Recipient> = paid.into_values().collect();
            recipients.sort_by(|a, b| b.sompi.cmp(&a.sompi).then(a.address.cmp(&b.address)));
            PoolPayouts {
                pool: pool.clone(),
                recipients,
                total_sompi,
                day_sompi,
                reliable,
            }
        })
        .collect()
}

// ---- Reading ----

type Row = (
    Vec<u8>,
    i64,
    Vec<Option<Vec<u8>>>,
    Vec<Option<Vec<u8>>>,
    Vec<Option<i64>>,
);

/// Accepted non-coinbase transactions with `block_time` in `[from_ms, to_ms)`.
pub async fn fetch(
    db: &PgPool,
    from_ms: i64,
    to_ms: i64,
) -> Result<HashMap<Vec<u8>, Tx>, sqlx::Error> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT t.transaction_id, t.block_time,
                ARRAY(SELECT DISTINCT (o).script_public_key
                      FROM   unnest(t.inputs) AS i
                      JOIN   transactions p ON p.transaction_id = (i).previous_outpoint_hash
                      CROSS  JOIN LATERAL unnest(p.outputs) AS o
                      WHERE  (o).index = (i).previous_outpoint_index),
                ARRAY(SELECT (o).script_public_key FROM unnest(t.outputs) AS o ORDER BY (o).index),
                ARRAY(SELECT (o).amount            FROM unnest(t.outputs) AS o ORDER BY (o).index)
         FROM   transactions t
         WHERE  t.block_time >= $1 AND t.block_time < $2
           AND  cardinality(t.inputs) > 0
           AND  EXISTS (SELECT 1 FROM transactions_acceptances a
                        WHERE a.transaction_id = t.transaction_id)",
    )
    .bind(from_ms)
    .bind(to_ms)
    .fetch_all(db)
    .await?;

    // One allocation per distinct address of the slice.
    let mut known: HashMap<Vec<u8>, Option<Addr>> = HashMap::new();
    let mut addr = |script: Option<Vec<u8>>| -> Option<Addr> {
        let script = script?;
        known
            .entry(script)
            .or_insert_with_key(|s| script_to_address(MAINNET_PREFIX, s).map(Addr::from))
            .clone()
    };
    Ok(rows
        .into_iter()
        .map(|(id, time_ms, senders, scripts, amounts)| {
            let senders = senders.into_iter().filter_map(&mut addr).collect();
            let outputs = scripts
                .into_iter()
                .zip(amounts)
                .filter_map(|(s, v)| Some((addr(s)?, v?)))
                .collect();
            (
                id,
                Tx {
                    time_ms,
                    senders,
                    outputs,
                },
            )
        })
        .collect())
}

async fn publish(txs: HashMap<Vec<u8>, Tx>, from_ms: i64, complete: bool) -> HashMap<Vec<u8>, Tx> {
    let (txs, done) = tokio::task::spawn_blocking(move || {
        let now = now_ms();
        let done = crate::routes::miners::pool_addresses(now - WINDOW_MS)
            .map(|pools| Summary {
                updated_ms: now,
                from_ms,
                complete,
                pools: analyse(&txs, &pools, now),
            })
            .map_err(|e| tracing::warn!(error = %e, "pool_payouts: pool list unavailable"));
        (txs, done)
    })
    .await
    .expect("pool_payouts analysis panicked");
    if let Ok(s) = done {
        *latest().write().expect("pool_payouts lock poisoned") = Some(Arc::new(s));
    }
    txs
}

async fn run(db: PgPool, every: Duration) {
    let mut txs: HashMap<Vec<u8>, Tx> = HashMap::new();
    let t0 = std::time::Instant::now();
    let start = now_ms();
    let mut to = start;
    // Newest first: a day is usable long before the whole week is read.
    while to > start - WINDOW_MS {
        let from = (to - HOUR_MS).max(start - WINDOW_MS);
        match fetch(&db, from, to).await {
            Ok(slice) => txs.extend(slice),
            Err(e) => {
                tracing::warn!(error = %e, "pool_payouts: slice failed, retrying in 60s");
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }
        }
        to = from;
        if txs.len() > MAX_TXS {
            break;
        }
        if (start - to) % (24 * HOUR_MS) == 0 && to > start - WINDOW_MS {
            txs = publish(txs, to, false).await;
        }
        tokio::time::sleep(SLICE_PAUSE).await;
    }
    let complete = to <= start - WINDOW_MS;
    let mut covered = to;
    txs = publish(txs, covered, complete).await;
    tracing::info!(
        secs = t0.elapsed().as_secs(),
        transactions = txs.len(),
        complete,
        "pool_payouts: backfill done"
    );

    let mut read_to = start;
    loop {
        tokio::time::sleep(every).await;
        let now = now_ms();
        let from = read_to - REPLAY_MS;
        match fetch(&db, from, now + 60_000).await {
            Ok(fresh) => {
                txs.retain(|_, t| t.time_ms < from && t.time_ms >= now - WINDOW_MS);
                txs.extend(fresh);
                read_to = now;
            }
            Err(e) => {
                tracing::warn!(error = %e, "pool_payouts: refresh failed");
                continue;
            }
        }
        if txs.len() > MAX_TXS {
            // Keep the newest; the window shown gets shorter instead of memory growing.
            let mut times: Vec<i64> = txs.values().map(|t| t.time_ms).collect();
            let cut = times.len() - MAX_TXS;
            covered = *times.select_nth_unstable(cut).1;
            txs.retain(|_, t| t.time_ms >= covered);
        }
        covered = covered.max(now - WINDOW_MS);
        let complete = covered <= now - WINDOW_MS;
        txs = publish(txs, covered, complete).await;
    }
}

/// Start the background backfill and the periodic refresh.
pub fn spawn(db: PgPool, every: Duration) {
    tokio::spawn(run(db, every));
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 10 * 24 * HOUR_MS;

    fn tx(time_ms: i64, senders: &[&str], outputs: &[(&str, i64)]) -> Tx {
        Tx {
            time_ms,
            senders: senders.iter().map(|s| Addr::from(*s)).collect(),
            outputs: outputs.iter().map(|(a, v)| (Addr::from(*a), *v)).collect(),
        }
    }

    fn set(list: Vec<Tx>) -> HashMap<Vec<u8>, Tx> {
        list.into_iter()
            .enumerate()
            .map(|(i, t)| (vec![i as u8, (i >> 8) as u8], t))
            .collect()
    }

    fn pool(address: &str, name: &str) -> Pool {
        Pool {
            address: address.into(),
            name: name.into(),
        }
    }

    #[test]
    fn follows_the_pool_wallet_through_its_change_address() {
        let txs = set(vec![
            // Change address next to the coinbase address, in either order.
            tx(
                NOW - 1000,
                &["change", "pool"],
                &[("m1", 70), ("change", 5)],
            ),
            tx(
                NOW - 2000,
                &["pool", "change"],
                &[("m2", 20), ("m2", 10), ("change", 1)],
            ),
            // Consolidation inside the wallet: not a payout.
            tx(NOW - 3000, &["pool"], &[("change", 500)]),
            // Paid by the change address alone, two days ago.
            tx(
                NOW - 48 * HOUR_MS,
                &["change"],
                &[("big", 900), ("change", 2)],
            ),
            // Somebody else, and a miner spending its payout.
            tx(NOW - 10, &["stranger"], &[("m1", 9999)]),
            tx(NOW - 5, &["m1"], &[("exchange", 70)]),
        ]);
        let out = analyse(&txs, &[pool("pool", "acme (pool)")], NOW);
        let p = &out[0];
        assert!(p.reliable);
        let got: Vec<_> = p
            .recipients
            .iter()
            .map(|r| (&*r.address, r.sompi, r.payments, r.last_ms))
            .collect();
        assert_eq!(
            got,
            [
                ("big", 900, 1, NOW - 48 * HOUR_MS),
                ("m1", 70, 1, NOW - 1000),
                ("m2", 30, 1, NOW - 2000),
            ]
        );
        assert_eq!((p.total_sompi, p.day_sompi), (1000, 100));
    }

    /// What Miningcore does on mainnet: one miner, new change address each time.
    #[test]
    fn change_to_brand_new_addresses_is_not_a_miner() {
        let names: Vec<String> = (0..50).map(|i| format!("c{i}")).collect();
        let mut list: Vec<Tx> = names
            .iter()
            .enumerate()
            .map(|(i, c)| tx(NOW - i as i64, &["pool"], &[("m1", 18), (c, 19)]))
            .collect();
        // Change that was already spent next to the pool address.
        list.push(tx(NOW - 60, &["c0", "pool"], &[("m1", 36), ("c50", 19)]));
        // No change at all: the only output is a miner, even if paid once.
        list.push(tx(NOW - 61, &["pool"], &[("m2", 7)]));
        // Paid twice, once in the place of the change: a miner.
        list.push(tx(NOW - 62, &["pool"], &[("m1", 1), ("m3", 2)]));
        list.push(tx(NOW - 63, &["pool"], &[("m3", 2), ("c51", 19)]));
        let out = analyse(&set(list), &[pool("pool", "acme (pool)")], NOW);
        let p = &out[0];
        let got: Vec<_> = p
            .recipients
            .iter()
            .map(|r| (&*r.address, r.sompi, r.payments))
            .collect();
        assert_eq!(got, [("m1", 937, 52), ("m2", 7, 1), ("m3", 4, 2)]);
        assert_eq!((p.total_sompi, p.day_sompi), (948, 948));
    }

    #[test]
    fn miners_paid_once_stay_when_the_pool_reuses_its_change_address() {
        let mut list: Vec<Tx> = ["a", "b", "c", "d"]
            .iter()
            .map(|m| {
                tx(
                    NOW,
                    &["pool", "change"],
                    &[("change", 5), ("m1", 10), (m, 1)],
                )
            })
            .collect();
        // Too few lookalikes to call them change.
        list.push(tx(NOW, &["pool"], &[("m1", 10), ("e", 1)]));
        list.push(tx(NOW, &["pool"], &[("m1", 10), ("f", 1)]));
        let out = analyse(&set(list), &[pool("pool", "acme (pool)")], NOW);
        assert_eq!(out[0].recipients.len(), 7);
    }

    #[test]
    fn a_wallet_that_reaches_another_pool_is_not_trusted() {
        let txs = set(vec![tx(NOW - 1, &["a", "b"], &[("m", 5)])]);
        let out = analyse(
            &txs,
            &[pool("a", "one (pool)"), pool("b", "two (pool)")],
            NOW,
        );
        assert!(out.iter().all(|p| !p.reliable && p.recipients.is_empty()));
        // Two addresses of one pool may well be spent together.
        let out = analyse(
            &txs,
            &[pool("a", "one (pool)"), pool("b", "one (pool)")],
            NOW,
        );
        assert!(out.iter().all(|p| p.reliable));
    }

    #[test]
    fn a_runaway_wallet_is_not_trusted() {
        let names: Vec<String> = (0..=MAX_WALLET).map(|i| format!("x{i}")).collect();
        let mut senders: Vec<&str> = names.iter().map(String::as_str).collect();
        senders.push("pool");
        let out = analyse(
            &set(vec![tx(NOW, &senders, &[("m", 1)])]),
            &[pool("pool", "p (pool)")],
            NOW,
        );
        assert!(!out[0].reliable);
    }

    #[test]
    fn a_pool_without_payouts_is_listed_empty() {
        let out = analyse(&HashMap::new(), &[pool("pool", "p (pool)")], NOW);
        assert!(out[0].reliable && out[0].recipients.is_empty());
    }
}
