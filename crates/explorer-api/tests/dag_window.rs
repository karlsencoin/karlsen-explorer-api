#[allow(dead_code)]
mod common;

use common::{request, setup};

const BB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const D1: &str = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
const E1: &str = "e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1";

macro_rules! db_or_skip {
    () => {
        match setup().await {
            Some(db) => db,
            None => {
                eprintln!("TEST_DATABASE_URL not set: skipping");
                return;
            }
        }
    };
}

fn daa(b: &serde_json::Value) -> i64 {
    b["daaScore"].as_i64().unwrap()
}

#[tokio::test]
async fn newest_blocks_with_parents() {
    let db = db_or_skip!();
    let app = db.app();

    let r = request(&app, "/info/dag-window?limit=1000").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("public, max-age=2"));
    assert_eq!(r.header("x-data-source"), Some("Database"));
    let v = r.json();
    let blocks = v["blocks"].as_array().unwrap();
    assert!(blocks.len() >= 6);
    assert_eq!(v["count"].as_u64().unwrap() as usize, blocks.len());
    // Newest first; equal scores in a fixed (hash) order.
    for w in blocks.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        assert!(daa(a) > daa(b) || (daa(a) == daa(b) && a["hash"].as_str() > b["hash"].as_str()));
    }
    assert_eq!(v["newestDaa"].as_i64(), Some(daa(&blocks[0])));
    assert_eq!(v["oldestDaa"].as_i64(), Some(daa(blocks.last().unwrap())));

    let e1 = blocks.iter().find(|b| b["hash"] == E1).unwrap();
    assert_eq!(
        e1,
        &serde_json::json!({
            "hash": E1,
            "daaScore": 1000,
            "blueScore": 1001,
            "parents": [BB, D1],
            "isChainBlock": null,
            "selectedParentHash": BB,
            "mergeSetBluesHashes": [],
            "mergeSetRedsHashes": [D1],
        })
    );
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["count", "newestDaa", "oldestDaa", "blocks"]);

    let r = request(&app, "/info/dag-window?limit=2").await;
    assert_eq!(r.json()["blocks"].as_array().unwrap().len(), 2);
    db.teardown().await;
}

#[tokio::test]
async fn delta_since_daa_is_ascending_and_uncached() {
    let db = db_or_skip!();
    let app = db.app();

    let r = request(&app, "/info/dag-window?since_daa=999").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("cache-control"), Some("no-store"));
    let v = r.json();
    let blocks = v["blocks"].as_array().unwrap();
    assert!(!blocks.is_empty());
    assert!(blocks.iter().all(|b| daa(b) > 999));
    assert!(blocks.windows(2).all(|w| daa(&w[0]) <= daa(&w[1])));

    // Nothing newer: legacy shape with null bounds.
    let v = request(&app, "/info/dag-window?since_daa=999999999")
        .await
        .json();
    assert_eq!(
        v,
        serde_json::json!({"count": 0, "newestDaa": null, "oldestDaa": null, "blocks": []})
    );

    for bad in ["limit=0", "limit=1001", "since_daa=-1"] {
        let r = request(&app, &format!("/info/dag-window?{bad}")).await;
        assert_eq!(r.status, 422, "{bad}");
    }
    db.teardown().await;
}

#[tokio::test]
async fn details_add_real_parents_time_transactions_and_miner() {
    let db = db_or_skip!();
    let app = db.app();
    let (t1, t2, f1) = ("71".repeat(32), "72".repeat(32), "f1".repeat(32));
    // t1 merges bb, d1 and f1 but names only bb and f1 as parents: d1 is reached
    // through f1. t2 is a block whose transactions are not stored yet.
    let payload = "0d668b0500000000cb814d74000000000000222073c860ebc776ce87d04f348b07aaacafbbb2\
         6c2c29acbaa35107721aaa7054adac332e312e302f576f6f6c79506f6f6c79205553312d6b6c732d31";
    let sql = format!(
        "INSERT INTO blocks (hash, merge_set_blues_hashes, merge_set_reds_hashes,
                             selected_parent_hash, blue_score, daa_score, \"timestamp\")
         VALUES ('\\x{t1}', ARRAY['\\x{BB}','\\x{D1}','\\x{f1}']::bytea[], '{{}}', '\\x{BB}', 2000, 2000, 1700000009000),
                ('\\x{t2}', ARRAY['\\x{t1}']::bytea[], '{{}}', '\\x{t1}', 2001, 2001, 1700000010000);
         INSERT INTO block_parent VALUES ('\\x{t1}', '\\x{f1}'), ('\\x{t1}', '\\x{BB}');
         INSERT INTO transactions (transaction_id, subnetwork_id, payload)
         VALUES ('\\x{c}', 1, '\\x{payload}'), ('\\x{x}', 2, NULL);
         INSERT INTO blocks_transactions VALUES ('\\x{t1}', '\\x{c}'), ('\\x{t1}', '\\x{x}');",
        c = "81".repeat(32),
        x = "11".repeat(32),
    );
    sqlx::raw_sql(&sql).execute(&db.pool).await.unwrap();

    for path in [
        "/info/dag-window?limit=2&details=true",
        "/info/dag-window?since_daa=1999&details=true",
    ] {
        let v = request(&app, path).await.json();
        let find = |h: &str| {
            let blocks = v["blocks"].as_array().unwrap();
            blocks.iter().find(|b| b["hash"] == h).unwrap().clone()
        };
        let b = find(&t1);
        assert_eq!(b["parents"], serde_json::json!([BB, f1]));
        assert_eq!(b["mergeSetBluesHashes"].as_array().unwrap().len(), 3);
        assert_eq!(b["timestamp"], 1_700_000_009_000_i64);
        assert_eq!(b["txCount"], 2);
        assert_eq!(
            b["miner"],
            "karlsen:qpeusc8tcamvap7sfu6gkpa24jhmhvnv9s56ew4r2yrhyx42wp22609y5q4p0"
        );
        let b = find(&t2);
        assert_eq!(b["parents"], serde_json::json!([t1]));
        assert!(b["txCount"].is_null() && b["miner"].is_null());
    }

    // Without details the legacy shape stays as it was.
    let v = request(&app, "/info/dag-window?limit=2").await.json();
    assert_eq!(v["blocks"][1]["parents"], serde_json::json!([BB, D1, f1]));
    assert!(v["blocks"][1].get("txCount").is_none());

    let bad = request(&app, "/info/dag-window?limit=301&details=true").await;
    assert_eq!(bad.status, 422);
    let ok = request(&app, "/info/dag-window?limit=300&details=true").await;
    assert_eq!(ok.status, 200);
    db.teardown().await;
}
