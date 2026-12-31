//! `pool_payouts::fetch` against Postgres: which rows count and how inputs and
//! outputs turn into addresses.

mod common;

use karlsen_explorer_api::{
    address::{script_to_address, MAINNET_PREFIX},
    pool_payouts::{analyse, fetch, Pool},
};

const T: i64 = 1_900_000_000_000;

fn script(tag: u8) -> String {
    format!("20{}ac", hex::encode([tag; 32]))
}

fn addr(tag: u8) -> String {
    script_to_address(MAINNET_PREFIX, &hex::decode(script(tag)).unwrap()).unwrap()
}

/// (id, time, inputs as (prev id, index), outputs as (script tag, sompi), accepted)
type Seed<'a> = (u8, i64, &'a [(u8, i16)], &'a [(u8, i64)], bool);

async fn insert(pool: &sqlx::PgPool, (id, time, inputs, outputs, accepted): Seed<'_>) {
    let tx = hex::encode([id; 32]);
    let ins = inputs
        .iter()
        .enumerate()
        .map(|(i, (p, n))| {
            let prev = hex::encode([*p; 32]);
            format!("ROW({i},'\\x{prev}',{n},NULL,1,NULL,NULL)::transactions_inputs")
        })
        .collect::<Vec<_>>()
        .join(",");
    let outs = outputs
        .iter()
        .enumerate()
        .map(|(i, (s, v))| {
            format!(
                "ROW({i},{v},'\\x{}',NULL)::transactions_outputs",
                script(*s)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "INSERT INTO transactions (transaction_id, block_time, inputs, outputs)
         VALUES ('\\x{tx}', {time}, ARRAY[{ins}]::transactions_inputs[], ARRAY[{outs}]::transactions_outputs[]);"
    );
    sqlx::raw_sql(&sql).execute(pool).await.unwrap();
    if accepted {
        let sql = format!("INSERT INTO transactions_acceptances VALUES ('\\x{tx}', '\\x01');");
        sqlx::raw_sql(&sql).execute(pool).await.unwrap();
    }
}

#[tokio::test]
async fn reads_accepted_payouts_of_the_whole_pool_wallet() {
    let Some(db) = common::setup().await else {
        return;
    };
    let (pool, change, m1, m2) = (0xa1, 0xa2, 0xb1, 0xb2);
    // Coinbases to the pool (no inputs), then its spends.
    insert(&db.pool, (0x10, T, &[], &[(pool, 100), (0xee, 7)], true)).await;
    insert(&db.pool, (0x11, T, &[], &[(pool, 100)], true)).await;
    insert(
        &db.pool,
        (0x12, T + 10, &[(0x10, 0)], &[(change, 100)], true),
    )
    .await;
    insert(
        &db.pool,
        (
            0x13,
            T + 20,
            &[(0x12, 0), (0x11, 0)],
            &[(m1, 150), (change, 50)],
            true,
        ),
    )
    .await;
    insert(&db.pool, (0x14, T + 30, &[(0x13, 1)], &[(m2, 49)], true)).await;
    // Not accepted, outside the range, and an input that was never indexed.
    insert(&db.pool, (0x15, T + 40, &[(0x13, 1)], &[(0xcc, 50)], false)).await;
    insert(
        &db.pool,
        (0x16, T + 1000, &[(0x13, 1)], &[(0xcd, 50)], true),
    )
    .await;
    insert(&db.pool, (0x17, T + 50, &[(0x99, 0)], &[(0xce, 50)], true)).await;

    let txs = fetch(&db.pool, T, T + 1000).await.unwrap();
    assert_eq!(txs.len(), 4);
    assert!(txs[&vec![0x17; 32]].senders.is_empty());

    let pools = [Pool {
        address: addr(pool),
        name: "acme (pool)".into(),
    }];
    let out = analyse(&txs, &pools, T + 60);
    let got: Vec<_> = out[0]
        .recipients
        .iter()
        .map(|r| (r.address.to_string(), r.sompi))
        .collect();
    assert_eq!(got, [(addr(m1), 150), (addr(m2), 49)]);
    db.teardown().await;
}
