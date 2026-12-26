//! `stravia-core::test_support::Pg18V2TestDb` 轻量 3 层夹具桥接冒烟测试。

use stravia_core::test_support::Pg18V2TestDb;
use stravia_runtime_contract::db::{DbValue, ExtensionTx};

#[tokio::test]
#[ignore = "requires local PG 18 binary (STRAVIA_TEST_PG_BIN / PATH) or STRAVIA_TEST_PG18_URL"]
async fn pg18_v2_test_support_bridge_smoke() {
    let db = Pg18V2TestDb::open_from_env_or_local(&[])
        .await
        .expect("open PG 18 v2 test db");
    let caps = db.pool().capabilities().await.expect("probe capabilities");
    assert!(caps.meets_pg18_baseline());

    let mut tx = db.begin_rollback_tx().await.expect("begin rollback tx");
    tx.execute(
        "INSERT INTO projects (id, name) VALUES ($1, $2)",
        &[
            DbValue::text("pr_core_bridge_smoke"),
            DbValue::text("Bridge Smoke"),
        ],
    )
    .await
    .expect("insert inside rollback tx");
    let row = tx
        .fetch_optional(
            "SELECT name FROM projects WHERE id = $1",
            &[DbValue::text("pr_core_bridge_smoke")],
        )
        .await
        .expect("read inside rollback tx")
        .expect("row visible inside tx");
    assert_eq!(row.get_str("name").expect("name"), "Bridge Smoke");
    tx.rollback().await.expect("rollback");

    db.cleanup().await.expect("cleanup PG 18 v2 test db");
}
