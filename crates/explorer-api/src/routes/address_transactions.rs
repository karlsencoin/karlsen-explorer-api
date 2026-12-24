//! `GET /addresses/{address}/full-transactions` and
//! `GET /addresses/{address}/transactions-count`, from the `addresses_transactions`
//! mapping (indexed on `(address, block_time DESC)`).

use axum::{
    extract::{Path, Query, State},
    http::{header::CACHE_CONTROL, HeaderMap, HeaderValue},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::ApiError,
    routes::addresses::validate,
    transactions::{self, Resolve, TxOptions},
    AppState,
};

pub const MAX_LIMIT: i64 = 500;

/// From this offset on, a page is read from whichever end of the address's history is
/// closer. `OFFSET n` walks n index rows, so the last page of the pool address (20 M
/// rows) ran into the statement timeout and answered 503.
pub(crate) const DEEP_OFFSET: i64 = 10_000;

/// The mapping table stores addresses without the `karlsen:` prefix.
fn stored_address(address: &str) -> &str {
    address.split_once(':').map_or(address, |(_, rest)| rest)
}

fn cache(max_age: u64) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        CACHE_CONTROL,
        HeaderValue::from_str(&format!("public, max-age={max_age}")).expect("ascii"),
    );
    h
}

fn default_limit() -> i64 {
    50
}

#[derive(Debug, Deserialize)]
pub struct FullTxQuery {
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
    #[serde(default)]
    fields: String,
    #[serde(default)]
    resolve_previous_outpoints: Resolve,
}

/// Where a page sits when counted from the oldest row: `(limit, offset)` for an
/// ascending scan, or `None` when the page starts past the end.
pub(crate) fn from_oldest(total: i64, limit: i64, offset: i64) -> Option<(i64, i64)> {
    let left = total - offset;
    (left > 0).then(|| {
        let take = limit.min(left);
        (take, left - take)
    })
}

/// Rows of `addresses_transactions` for `address`, cached (see `count_cache`), with the
/// seconds the count stays fresh.
pub(crate) async fn count(state: &AppState, stored: &str) -> Result<(i64, u64), ApiError> {
    let (db, key) = (state.db.clone(), stored.to_string());
    state
        .tx_counts
        .get_or_load(stored, || async move {
            let (n,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM addresses_transactions WHERE address = $1")
                    .bind(&key)
                    .fetch_one(&db)
                    .await?;
            Ok::<_, ApiError>(n)
        })
        .await
}

pub(crate) type PageRow = (Vec<u8>, Option<i64>);

/// One page of an address's rows in `block_time` order `$dir`.
///
/// The LATERAL form keeps Postgres on `idx_at_address_block_time (address, block_time
/// DESC)`, read forwards for DESC and backwards for ASC (its DESC means NULLS FIRST, so
/// plain ASC, NULLS LAST, matches). With a plain `WHERE address = $1` the planner knows
/// how common a pool address is and may walk the index on `block_time` alone, filtering
/// by address: millions of rows when the address was not active at that end of history.
macro_rules! page_sql {
    ($dir:literal) => {
        concat!(
            "SELECT x.transaction_id, x.block_time
             FROM   unnest(ARRAY[$1::text]) AS m(address)
             CROSS  JOIN LATERAL (
                        SELECT a.transaction_id, a.block_time
                        FROM   addresses_transactions a
                        WHERE  a.address = m.address
                        ORDER  BY a.block_time ",
            $dir,
            "
                        LIMIT  $2 OFFSET $3
                    ) AS x"
        )
    };
}

/// A transaction in which the planner reads rows in index order instead of collecting
/// and sorting them.
pub(crate) async fn begin_index_order(
    db: &sqlx::PgPool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "SELECT set_config('enable_sort', 'off', true),
                set_config('enable_bitmapscan', 'off', true)",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// The transactions of one page, counted from the newest row. The set matters, not its
/// order: `transactions::load` sorts.
pub(crate) async fn page_ids(
    state: &AppState,
    stored: &str,
    limit: i64,
    offset: i64,
) -> Result<Vec<PageRow>, ApiError> {
    let mut query = (page_sql!("DESC"), limit, offset);
    if offset >= DEEP_OFFSET {
        // Without a count the page is still read from the newest end.
        if let Ok((total, _)) = count(state, stored).await {
            match from_oldest(total, limit, offset) {
                None => return Ok(vec![]),
                Some((take, skip)) if skip < offset => query = (page_sql!("ASC"), take, skip),
                Some(_) => {}
            }
        }
    }
    let (sql, limit, offset) = query;
    // Inside LATERAL the planner assumes an average address. Once OFFSET passes that
    // average it would rather collect and sort every row of the address (gigabytes of
    // temporary files for a pool), so only the ordered index scan is left to it. The
    // settings end with the transaction.
    let mut tx = begin_index_order(&state.db).await?;
    let rows = sqlx::query_as(sql)
        .bind(stored)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(rows)
}

/// Newest first; `limit` 1..=500 (default 50), `offset` paging.
pub async fn full_transactions(
    State(state): State<AppState>,
    Path(address): Path<String>,
    Query(q): Query<FullTxQuery>,
) -> Result<(HeaderMap, Json<Vec<Value>>), ApiError> {
    validate(&address)?;
    if !(1..=MAX_LIMIT).contains(&q.limit) || q.offset < 0 {
        return Err(ApiError::Validation(format!(
            "limit must be 1..={MAX_LIMIT} and offset >= 0"
        )));
    }
    let page = page_ids(&state, stored_address(&address), q.limit, q.offset).await?;

    // Legacy cache policy: first page short, deep pages by age of their newest entry.
    let newest = page.iter().filter_map(|p| p.1).max();
    let ttl = match (q.offset, newest) {
        (0, _) | (_, None) => 8,
        (_, Some(ms)) => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default();
            match (now_ms - ms) / 1000 {
                s if s < 600 => 8,
                s if s < 86_400 => 60,
                _ => 600,
            }
        }
    };

    let ids: Vec<Vec<u8>> = page.into_iter().map(|p| p.0).collect();
    let opts = TxOptions::new(&q.fields, q.resolve_previous_outpoints);
    let txs = transactions::load(&state.db, state.node.as_ref(), &ids, &opts).await?;
    Ok((cache(ttl), Json(txs)))
}

#[derive(Debug, Serialize)]
pub struct TransactionCount {
    total: i64,
}

pub async fn transactions_count(
    State(state): State<AppState>,
    Path(address): Path<String>,
) -> Result<(HeaderMap, Json<TransactionCount>), ApiError> {
    validate(&address)?;
    let (total, ttl) = count(&state, stored_address(&address)).await?;
    Ok((cache(ttl), Json(TransactionCount { total })))
}

#[cfg(test)]
mod tests {
    use super::from_oldest;

    #[test]
    fn page_position_from_the_oldest_row() {
        // 103 rows, pages of 25: the last page (offset 100) holds the 3 oldest rows.
        assert_eq!(from_oldest(103, 25, 100), Some((3, 0)));
        assert_eq!(from_oldest(103, 25, 75), Some((25, 3)));
        assert_eq!(from_oldest(103, 25, 0), Some((25, 78)));
        assert_eq!(from_oldest(103, 25, 103), None);
        assert_eq!(from_oldest(0, 25, 0), None);
    }
}
