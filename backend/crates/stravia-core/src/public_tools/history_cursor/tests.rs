use super::*;
use crate::history_retention::HistoryRetention;
use crate::storage::{MemoryStorage, SqliteStorage, WorkerStorage};
use stravia_web_access_contract::read_path::{HISTORY_ROOT, HistoryNode};

const OWNER: (&str, &str) = ("one", "project");

fn root(cursor: Option<String>) -> HistoryPath {
    HistoryPath {
        node: HistoryNode::Root,
        lines: None,
        cursor,
        question: None,
    }
}

fn link(page: &HistoryPage<'_>, bytes: &[u8]) -> String {
    let mut position = bytes.to_vec();
    page.seal(HISTORY_ROOT, &mut position).unwrap();
    URL_SAFE_NO_PAD.encode(position)
}

#[tokio::test]
async fn links_require_original_reader_query_position_and_deadline() -> anyhow::Result<()> {
    let store = MemoryStorage::new(vec![], vec![], vec![]);
    let issuer = HistoryCursors::load(store.settings()).await?;
    let peer = HistoryCursors::load(store.settings()).await?;
    let retention = HistoryRetention::new(7);
    let first = issuer
        .open(OWNER, &mut root(None), 123, &retention)
        .unwrap();
    let raw = br#"{"query":"term","at":123}"#;
    let cursor = link(&first, raw);
    let original = root(Some(cursor.clone()));
    for other in [("one", "other"), ("two", "project")] {
        assert!(
            peer.open(other, &mut original.clone(), 124, &retention)
                .is_none()
        );
    }
    let mut moved = original.clone();
    moved.node = HistoryNode::Chain {
        root_id: "other".into(),
    };
    assert!(peer.open(OWNER, &mut moved, 124, &retention).is_none());
    let bytes = URL_SAFE_NO_PAD.decode(&cursor)?;
    for offset in [10, raw.len() - 2, raw.len() + 7, bytes.len() - 1] {
        let mut altered = bytes.clone();
        altered[offset] ^= 1;
        let mut path = root(Some(URL_SAFE_NO_PAD.encode(altered)));
        assert!(peer.open(OWNER, &mut path, 124, &retention).is_none());
    }
    let end = retention.deadline(123);
    retention.set_days(30);
    let mut path = original;
    let second = peer.open(OWNER, &mut path, end - 1, &retention).unwrap();
    assert!(path.cursor.unwrap() == URL_SAFE_NO_PAD.encode(raw));
    let next = link(&second, br#"{"query":"term","at":100}"#);
    assert!(
        issuer
            .open(OWNER, &mut root(Some(next)), end, &retention)
            .is_none()
    );
    store
        .settings()
        .set(CLI_HISTORY_CURSOR_KEY_SETTING, "invalid")
        .await?;
    assert!(HistoryCursors::load(store.settings()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn signed_cursor_at_limit_is_accepted_but_extra_input_is_not() -> anyhow::Result<()> {
    let store = MemoryStorage::new(vec![], vec![], vec![]);
    let issuer = HistoryCursors::load(store.settings()).await?;
    let retention = HistoryRetention::new(7);
    let first = issuer.open(OWNER, &mut root(None), 1, &retention).unwrap();
    let raw = vec![b'a'; 6144 - TRAILER];
    let mut cursor = link(&first, &raw);
    assert_eq!(cursor.len(), 8192);
    assert!(
        issuer
            .open(OWNER, &mut root(Some(cursor.clone())), 2, &retention)
            .is_some()
    );
    cursor.push('x');
    assert!(
        issuer
            .open(OWNER, &mut root(Some(cursor)), 2, &retention)
            .is_none()
    );
    Ok(())
}

// SQLite 服务独占数据目录。两个测试进程只共享临时数据库，不传递签发密钥。
#[tokio::test]
async fn sqlite_processes_share_issuer() -> anyhow::Result<()> {
    use std::{fs, process::Command};
    const CHILD: &str = "STRAVIA_TEST_CURSOR_PEER";
    let retention = HistoryRetention::new(7);
    if std::env::var_os(CHILD).is_some() {
        let mut path = root(Some(fs::read_to_string("first.page")?));
        let pool = crate::db::init_pool(&std::env::current_dir()?).await?;
        let store = SqliteStorage::from_pool(pool.clone());
        let peer = HistoryCursors::load(store.settings()).await?;
        let second = peer.open(OWNER, &mut path, 2, &retention).unwrap();
        fs::write("second.page", link(&second, b"second"))?;
        pool.close().await;
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(dir.path()).await?;
    let store = SqliteStorage::from_pool(pool.clone());
    let issuer = HistoryCursors::load(store.settings()).await?;
    let first = issuer.open(OWNER, &mut root(None), 1, &retention).unwrap();
    fs::write(dir.path().join("first.page"), link(&first, b"first"))?;
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "public_tools::history_cursor::tests::sqlite_processes_share_issuer",
        ])
        .env(CHILD, "1")
        .current_dir(dir.path())
        .status()?;
    assert!(status.success());
    let mut path = root(Some(fs::read_to_string(dir.path().join("second.page"))?));
    assert!(issuer.open(OWNER, &mut path, 3, &retention).is_some());
    assert!(path.cursor.unwrap() == URL_SAFE_NO_PAD.encode(b"second"));
    pool.close().await;
    Ok(())
}
