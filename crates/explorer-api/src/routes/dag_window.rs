//! `GET /info/dag-window`: the newest blocks (or the blocks after a DAA score) with
//! their parent links, for the explorer's live DAG view. Ported from legacy
//! `endpoints/get_dag_window.py`; served from the database only, as in legacy.

use axum::{
    extract::{Query, State},
    http::{header::CACHE_CONTROL, HeaderName, HeaderValue},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashMap;

use crate::{error::ApiError, miner::parse_coinbase_payload, AppState};

const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 1000;
/// `details` reads the parents and the coinbase of every block, so it is capped lower.
const MAX_DETAIL_LIMIT: i64 = 300;
const COINBASE_SUBNETWORK: &str = "0100000000000000000000000000000000000000";

#[derive(Debug, Deserialize)]
pub struct DagWindowQuery {
    limit: Option<i64>,
    since_daa: Option<i64>,
    /// `true`: real parents plus `timestamp`, `txCount` and `miner` for every block.
    #[serde(default)]
    details: bool,
}

#[derive(Debug, Serialize)]
pub struct DagWindowBlock {
    hash: String,
    #[serde(rename = "daaScore")]
    daa_score: i64,
    #[serde(rename = "blueScore")]
    blue_score: i64,
    /// Selected parent plus the merge set (legacy). With `details` the parents from
    /// the block header: a merge set also holds blocks reached only through others.
    parents: Vec<String>,
    /// Always `null`: legacy never filled it in.
    #[serde(rename = "isChainBlock")]
    is_chain_block: Option<bool>,
    #[serde(rename = "selectedParentHash")]
    selected_parent_hash: Option<String>,
    #[serde(rename = "mergeSetBluesHashes")]
    merge_set_blues_hashes: Vec<String>,
    #[serde(rename = "mergeSetRedsHashes")]
    merge_set_reds_hashes: Vec<String>,
    #[serde(flatten)]
    details: Option<Details>,
}

#[derive(Debug, Serialize)]
struct Details {
    /// Block time in milliseconds.
    timestamp: Option<i64>,
    /// Transactions including the coinbase; `null` while the indexer has not stored
    /// them yet (a stored block always has at least one).
    #[serde(rename = "txCount")]
    tx_count: Option<i64>,
    /// Address in the coinbase payload.
    miner: Option<String>,
}

#[derive(sqlx::FromRow)]
struct DetailRow {
    hash: Vec<u8>,
    time: Option<i64>,
    parents: Vec<Vec<u8>>,
    tx_count: i64,
    coinbase: Option<Vec<u8>>,
}

/// Parents, transaction count and coinbase payload of the given blocks. Every part is
/// a correlated subquery on a primary key, so the planner cannot turn it into a scan
/// of `block_parent`, `blocks_transactions` or `transactions` (docs/INDEXES.md).
async fn load_details(
    db: &PgPool,
    hashes: &[Vec<u8>],
) -> Result<HashMap<Vec<u8>, DetailRow>, sqlx::Error> {
    let coinbase_ids: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM subnetworks WHERE subnetwork_id = $1")
            .bind(COINBASE_SUBNETWORK)
            .fetch_all(db)
            .await?;
    let rows: Vec<DetailRow> = sqlx::query_as(
        r#"SELECT q.hash,
                  (SELECT b."timestamp" FROM blocks b WHERE b.hash = q.hash) AS time,
                  ARRAY(SELECT p.parent_hash FROM block_parent p
                        WHERE p.block_hash = q.hash ORDER BY p.parent_hash) AS parents,
                  (SELECT count(*) FROM blocks_transactions x
                   WHERE x.block_hash = q.hash) AS tx_count,
                  (SELECT t.payload FROM blocks_transactions x
                   JOIN transactions t ON t.transaction_id = x.transaction_id
                   WHERE x.block_hash = q.hash AND t.subnetwork_id = ANY($2)
                   LIMIT 1) AS coinbase
           FROM unnest($1::bytea[]) AS q(hash)"#,
    )
    .bind(hashes)
    .bind(&coinbase_ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|r| (r.hash.clone(), r)).collect())
}

fn add_details(block: &mut DagWindowBlock, d: &DetailRow) {
    if !d.parents.is_empty() {
        let real: Vec<String> = d.parents.iter().map(hex::encode).collect();
        block.parents = parents(&block.selected_parent_hash, &real, &[]);
    }
    block.details = Some(Details {
        timestamp: d.time,
        tx_count: (d.tx_count > 0).then_some(d.tx_count),
        miner: d
            .coinbase
            .as_deref()
            .and_then(parse_coinbase_payload)
            .map(|(address, _)| address),
    });
}

#[derive(Debug, Serialize)]
pub struct DagWindow {
    count: usize,
    #[serde(rename = "newestDaa")]
    newest_daa: Option<i64>,
    #[serde(rename = "oldestDaa")]
    oldest_daa: Option<i64>,
    blocks: Vec<DagWindowBlock>,
}

#[derive(sqlx::FromRow)]
struct Row {
    hash: Vec<u8>,
    daa_score: Option<i64>,
    blue_score: Option<i64>,
    selected_parent_hash: Option<Vec<u8>>,
    merge_set_blues_hashes: Option<Vec<Vec<u8>>>,
    merge_set_reds_hashes: Option<Vec<Vec<u8>>>,
}

fn hexes(v: Option<Vec<Vec<u8>>>) -> Vec<String> {
    v.into_iter().flatten().map(hex::encode).collect()
}

/// Selected parent first, then merge-set blues and reds, without duplicates
/// (the legacy order).
fn parents(selected: &Option<String>, blues: &[String], reds: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(1 + blues.len() + reds.len());
    for h in selected.iter().chain(blues).chain(reds) {
        if !h.is_empty() && !out.contains(h) {
            out.push(h.clone());
        }
    }
    out
}

fn block_model(r: Row) -> DagWindowBlock {
    let selected = r.selected_parent_hash.as_deref().map(hex::encode);
    let blues = hexes(r.merge_set_blues_hashes);
    let reds = hexes(r.merge_set_reds_hashes);
    DagWindowBlock {
        hash: hex::encode(&r.hash),
        daa_score: r.daa_score.unwrap_or(0),
        blue_score: r.blue_score.unwrap_or(0),
        parents: parents(&selected, &blues, &reds),
        is_chain_block: None,
        selected_parent_hash: selected,
        merge_set_blues_hashes: blues,
        merge_set_reds_hashes: reds,
        details: None,
    }
}

pub async fn dag_window(
    State(state): State<AppState>,
    Query(q): Query<DagWindowQuery>,
) -> Result<Response, ApiError> {
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::Validation(format!(
            "limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    if q.details && limit > MAX_DETAIL_LIMIT {
        return Err(ApiError::Validation(format!(
            "limit must be at most {MAX_DETAIL_LIMIT} with details"
        )));
    }
    if q.since_daa.is_some_and(|d| d < 0) {
        return Err(ApiError::Validation("since_daa must be >= 0".into()));
    }

    // Ties on daa_score are broken by hash so repeated calls return the same list
    // (legacy left the order of equal scores to Postgres).
    //
    // Both orders must stay walkable from `idx_blocks_daa_score (daa_score DESC)`
    // plus an incremental sort on hash. Do not add `NULLS LAST` here: it no longer
    // matches the index, and Postgres falls back to sorting all ~18M blocks
    // (110 s per call, which took the VPS down on 2026-10-19). See docs/INDEXES.md.
    let rows: Vec<Row> = match q.since_daa {
        Some(since) => {
            sqlx::query_as(
                "SELECT hash, daa_score, blue_score, selected_parent_hash,
                        merge_set_blues_hashes, merge_set_reds_hashes
                 FROM blocks WHERE daa_score > $1
                 ORDER BY daa_score ASC, hash ASC LIMIT $2",
            )
            .bind(since)
            .bind(limit)
            .fetch_all(&state.db)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT hash, daa_score, blue_score, selected_parent_hash,
                        merge_set_blues_hashes, merge_set_reds_hashes
                 FROM blocks WHERE daa_score IS NOT NULL
                 ORDER BY daa_score DESC, hash DESC LIMIT $1",
            )
            .bind(limit)
            .fetch_all(&state.db)
            .await?
        }
    };

    let hashes: Vec<Vec<u8>> = rows.iter().map(|r| r.hash.clone()).collect();
    let mut blocks: Vec<DagWindowBlock> = rows.into_iter().map(block_model).collect();
    if q.details && !hashes.is_empty() {
        let details = load_details(&state.db, &hashes).await?;
        for (block, hash) in blocks.iter_mut().zip(&hashes) {
            if let Some(d) = details.get(hash) {
                add_details(block, d);
            }
        }
    }
    let body = DagWindow {
        count: blocks.len(),
        newest_daa: blocks.iter().map(|b| b.daa_score).max(),
        oldest_daa: blocks.iter().map(|b| b.daa_score).min(),
        blocks,
    };

    let cache = if q.since_daa.is_some() {
        "no-store"
    } else {
        "public, max-age=2"
    };
    let mut resp = Json(body).into_response();
    let h = resp.headers_mut();
    h.insert(CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(
        HeaderName::from_static("x-data-source"),
        HeaderValue::from_static("Database"),
    );
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::parents;

    #[test]
    fn selected_parent_first_without_duplicates() {
        let sel = Some("aa".to_string());
        let blues = vec!["aa".to_string(), "bb".to_string()];
        let reds = vec!["cc".to_string(), "bb".to_string()];
        assert_eq!(parents(&sel, &blues, &reds), ["aa", "bb", "cc"]);
    }

    #[test]
    fn missing_selected_parent() {
        assert_eq!(parents(&None, &["bb".into()], &[]), ["bb"]);
    }
}
