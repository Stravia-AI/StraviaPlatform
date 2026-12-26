//! 仅访问 loopback；大对象测试在独立子进程测量 RSS，不污染其他用例的代理环境。
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::{StreamExt, TryStreamExt};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use stravia_core::agent::artifact::{
    ArtifactS3Settings, ArtifactSettings, ArtifactStore, LocalArtifactStore,
};
use stravia_runtime_contract::artifact_stream::ArtifactStreamStore;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Notify,
};
use tokio_util::io::{ReaderStream, StreamReader};

const PART: usize = 8 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const SIZE: usize = 32 * PART;

async fn fixture() -> (tempfile::TempDir, LocalArtifactStore) {
    let dir = tempfile::tempdir().unwrap();
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("db").display()
    ))
    .await
    .unwrap();
    sqlx::query("CREATE TABLE settings(name TEXT PRIMARY KEY, value TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    let store = LocalArtifactStore::sqlite(pool, dir.path().join("artifacts"));
    (dir, store)
}

fn settings(endpoint: String) -> ArtifactSettings {
    ArtifactSettings {
        s3: Some(ArtifactS3Settings {
            endpoint,
            region: "us-east-1".into(),
            bucket: "bucket".into(),
            access_key_id: uuid::Uuid::new_v4().to_string(),
            secret_access_key: uuid::Uuid::new_v4().to_string(),
            session_token: None,
            credentials_expires_at: None,
        }),
        ..Default::default()
    }
}

#[test]
fn rejects_invalid_s3_before_save() {
    let mut config = settings("https://example.invalid".into());
    for bucket in [".", "..", "", "a/b", "b?x", "b#x", "b%2F", "b c", "桶"] {
        config.s3.as_mut().unwrap().bucket = bucket.into();
        assert!(
            config.validate().is_err(),
            "invalid bucket accepted: {bucket}"
        );
    }
    let mut config = settings(" https://example.invalid".into());
    assert!(config.validate().is_err());
    config.s3.as_mut().unwrap().endpoint = "HTTP://localhost:9000".into();
    config.validate().unwrap();
}

#[tokio::test]
async fn hot_switch_after_local_miss() {
    let (_dir, store) = fixture().await;
    assert!(store.get_stream("missing").await.unwrap().is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = settings(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(|| async { StatusCode::NOT_FOUND }),
        )
        .await
        .unwrap();
    });
    store.configure(&config).await.unwrap();
    assert!(store.get_stream("missing").await.unwrap().is_none());
    server.abort();
}

struct Mock {
    path: std::path::PathBuf,
    trap: String,
    peers: Mutex<HashSet<SocketAddr>>,
    parts: Mutex<Vec<usize>>,
    started: Notify,
    resume_create: Notify,
    aborted: Notify,
}

async fn mock(
    State(state): State<Arc<Mock>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    state.peers.lock().unwrap().insert(peer);
    assert!(req.headers().contains_key(header::AUTHORIZATION));
    let (namespace, key) = req.uri().path().split_once("/raw/").unwrap();
    let path = match namespace {
        "/base/bucket" => state.path.join("a"),
        "/base/other" => state.path.join("b"),
        "/another/other" => state.path.join("c"),
        _ => panic!("unexpected S3 namespace"),
    };
    if let Ok(code) = key.parse::<u16>() {
        return (
            StatusCode::from_u16(code).unwrap(),
            [(header::LOCATION, state.trap.clone())],
        )
            .into_response();
    }
    let query = req.uri().query().unwrap_or_default();
    match *req.method() {
        Method::POST if query == "uploads=" => {
            state.parts.lock().unwrap().clear();
            if key == "cancel" {
                state.started.notify_one();
                state.resume_create.notified().await;
            }
            "<InitiateMultipartUploadResult><UploadId>test</UploadId></InitiateMultipartUploadResult>".into_response()
        }
        Method::PUT => {
            assert!(query.contains("uploadId=test"));
            if key == "fail" {
                return StatusCode::FORBIDDEN.into_response();
            }
            let index = state.parts.lock().unwrap().len() + 1;
            assert!(query.split('&').any(|v| v == format!("partNumber={index}")));
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await
                .unwrap();
            let mut input = StreamReader::new(
                req.into_body()
                    .into_data_stream()
                    .map_err(std::io::Error::other),
            );
            let n = tokio::io::copy(&mut input, &mut file).await.unwrap();
            file.flush().await.unwrap();
            state.parts.lock().unwrap().push(n as usize);
            ([(header::ETAG, format!("\"part-{index}\""))], ()).into_response()
        }
        Method::POST => {
            assert_eq!(query, "uploadId=test");
            let body = axum::body::to_bytes(req.into_body(), CHUNK).await.unwrap();
            let xml = std::str::from_utf8(&body).unwrap();
            for index in 1..=state.parts.lock().unwrap().len() {
                assert!(xml.contains(&format!("<PartNumber>{index}</PartNumber>")));
                assert!(xml.contains(&format!("part-{index}")));
            }
            "<CompleteMultipartUploadResult><ETag>done</ETag></CompleteMultipartUploadResult>"
                .into_response()
        }
        Method::GET => {
            let Ok(file) = tokio::fs::File::open(&path).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            (
                [
                    (
                        header::CONTENT_LENGTH,
                        file.metadata().await.unwrap().len().to_string(),
                    ),
                    (header::ETAG, "\"done\"".into()),
                    (
                        header::LAST_MODIFIED,
                        "Wed, 21 Oct 2015 07:28:00 GMT".into(),
                    ),
                ],
                Body::from_stream(ReaderStream::with_capacity(file, CHUNK)),
            )
                .into_response()
        }
        Method::DELETE if query == "uploadId=test" => {
            state.aborted.notify_one();
            StatusCode::NO_CONTENT.into_response()
        }
        Method::DELETE => match tokio::fs::remove_file(&path).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                StatusCode::NOT_FOUND.into_response()
            }
            Err(e) => panic!("{e}"),
        },
        _ => panic!("unexpected S3 request"),
    }
}

#[cfg(target_os = "linux")]
fn rss_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn multipart_and_transport() {
    if std::env::var_os("STRAVIA_ARTIFACT_MOCK_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "multipart_and_transport", "--nocapture"])
            .env("STRAVIA_ARTIFACT_MOCK_CHILD", "1")
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .envs(
                [
                    "HTTP_PROXY",
                    "HTTPS_PROXY",
                    "http_proxy",
                    "https_proxy",
                    "ALL_PROXY",
                    "all_proxy",
                ]
                .map(|k| (k, "http://127.0.0.1:1")),
            )
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let (dir, store) = fixture().await;
    let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let state = Arc::new(Mock {
        path: dir.path().to_owned(),
        trap: format!("http://{}/trap", trap.local_addr().unwrap()),
        peers: Default::default(),
        parts: Default::default(),
        started: Notify::new(),
        resume_create: Notify::new(),
        aborted: Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = settings(format!("http://{}/base", listener.local_addr().unwrap()));
    let app = Router::new().fallback(mock).with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let key = "ee/snapshot";
    store
        .put_stream(key, Box::new(&b"local"[..]), 5)
        .await
        .unwrap();
    store.configure(&config).await.unwrap();
    assert!(store.get_stream(key).await.unwrap().is_none());
    #[cfg(target_os = "linux")]
    let base = rss_kib("VmRSS:");
    let start = Instant::now();
    let chunks = futures::stream::iter(0..SIZE / CHUNK)
        .map(|n| Ok::<_, std::io::Error>(Bytes::from(vec![n as u8; CHUNK])));
    store
        .put_stream(key, Box::new(StreamReader::new(chunks)), SIZE as u64)
        .await
        .unwrap();
    assert_eq!(*state.parts.lock().unwrap(), vec![PART; 32]);
    let mut reader = store.get_stream(key).await.unwrap().unwrap();
    let mut buf = vec![0; CHUNK];
    for n in 0..SIZE / CHUNK {
        reader.read_exact(&mut buf).await.unwrap();
        assert!(buf.iter().all(|&b| b == n as u8));
    }
    assert_eq!(reader.read(&mut buf).await.unwrap(), 0);
    eprintln!("256 MiB PUT + GET: {:?}", start.elapsed());
    #[cfg(target_os = "linux")]
    {
        let delta = rss_kib("VmHWM:").saturating_sub(base);
        eprintln!("peak RSS delta: {delta} KiB");
        assert!(delta < 32 * 1024);
    }
    store.delete_object(key).await.unwrap();
    store.delete_object(key).await.unwrap();
    assert!(store.get_stream(key).await.unwrap().is_none());
    assert_eq!(state.peers.lock().unwrap().len(), 1);
    for code in ["301", "302", "303", "307", "308"] {
        assert!(store.get_stream(code).await.is_err());
        assert!(store.delete_object(code).await.is_err());
        assert!(
            store
                .put_stream(code, Box::new(tokio::io::empty()), 0)
                .await
                .is_err()
        );
    }
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let error = store
        .put_stream("fail", Box::new(&b"x"[..]), 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("403"));
    assert!(!error.to_string().contains("uploadId"));
    wait_abort(&state).await;
    for len in [0, 2] {
        assert!(
            store
                .put_stream("mismatch", Box::new(&b"x"[..]), len)
                .await
                .is_err()
        );
        wait_abort(&state).await;
        store.delete_object("mismatch").await.unwrap();
    }
    let error = store
        .put_stream("reader", failing_reader(), 2)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("private-query"));
    wait_abort(&state).await;
    let (input, _pending) = tokio::io::duplex(1);
    let task = tokio::spawn({
        let store = store.clone();
        async move { store.put_stream("cancel", Box::new(input), 1).await }
    });
    tokio::time::timeout(Duration::from_secs(5), state.started.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    state.resume_create.notify_one();
    wait_abort(&state).await;
    for (len, parts) in [(0, vec![0]), (PART, vec![PART]), (PART + 1, vec![PART, 1])] {
        let data = vec![42; len];
        store
            .put_stream(
                key,
                Box::new(std::io::Cursor::new(data.clone())),
                len as u64,
            )
            .await
            .unwrap();
        assert_eq!(*state.parts.lock().unwrap(), parts);
        assert_eq!(read(&store, key).await, data);
        if len > PART {
            let mut stream = store.get_stream(key).await.unwrap().unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 42);
            drop(stream);
        }
        store.delete_object(key).await.unwrap();
    }
    let original = config.clone();
    store
        .put_stream(key, Box::new(&b"one"[..]), 3)
        .await
        .unwrap();
    for session in [false, true] {
        let before = state.peers.lock().unwrap().len();
        let s3 = config.s3.as_mut().unwrap();
        if session {
            s3.session_token = Some(uuid::Uuid::new_v4().to_string());
        } else {
            s3.secret_access_key = uuid::Uuid::new_v4().to_string();
        }
        store.configure(&config).await.unwrap();
        assert_eq!(read(&store, key).await, b"one");
        assert!(state.peers.lock().unwrap().len() > before);
    }
    config.s3.as_mut().unwrap().bucket = "other".into();
    store.configure(&config).await.unwrap();
    assert!(store.get_stream(key).await.unwrap().is_none());
    store
        .put_stream(key, Box::new(&b"two"[..]), 3)
        .await
        .unwrap();
    assert_eq!(read(&store, key).await, b"two");
    let s3 = config.s3.as_mut().unwrap();
    s3.endpoint = s3.endpoint.replace("/base", "/another");
    store.configure(&config).await.unwrap();
    assert!(store.get_stream(key).await.unwrap().is_none());
    store
        .put_stream(key, Box::new(&b"three"[..]), 5)
        .await
        .unwrap();
    assert_eq!(read(&store, key).await, b"three");
    store.delete_object(key).await.unwrap();
    store.configure(&original).await.unwrap();
    assert_eq!(read(&store, key).await, b"one");
    store.configure(&ArtifactSettings::default()).await.unwrap();
    assert_eq!(read(&store, key).await, b"local");
    assert_eq!(
        trap.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    server.abort();
}

async fn wait_abort(state: &Mock) {
    tokio::time::timeout(Duration::from_secs(5), state.aborted.notified())
        .await
        .unwrap();
}

fn failing_reader() -> stravia_runtime_contract::artifact_stream::RawObjectReader {
    Box::new(StreamReader::new(futures::stream::iter([
        Ok(Bytes::from_static(b"x")),
        Err(std::io::Error::other("input failed ?private-query")),
    ])))
}

async fn read(store: &LocalArtifactStore, key: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    store
        .get_stream(key)
        .await
        .unwrap()
        .unwrap()
        .read_to_end(&mut bytes)
        .await
        .unwrap();
    bytes
}

#[tokio::test]
async fn local_cleanup_on_cancel_and_failure() {
    let (dir, store) = fixture().await;
    let key = "ee/empty";
    store
        .put_stream(key, Box::new(tokio::io::empty()), 0)
        .await
        .unwrap();
    assert!(read(&store, key).await.is_empty());
    let count = || {
        std::fs::read_dir(dir.path().join("artifacts/raw"))
            .unwrap()
            .count()
    };
    let error = store
        .put_stream(key, failing_reader(), 2)
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("private-query"));
    assert_eq!(count(), 1);
    let (input, mut output) = tokio::io::duplex(1);
    let task = tokio::spawn({
        let store = store.clone();
        async move { store.put_stream(key, Box::new(input), 4).await }
    });
    tokio::time::timeout(Duration::from_secs(5), output.write_all(b"abc"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count(), 2);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(5), async {
        while count() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(read(&store, key).await.is_empty());
}

#[tokio::test]
async fn local_atomic_length_and_key_validation() {
    let (_dir, store) = fixture().await;
    for key in [
        "",
        "../bad",
        "a/../b",
        "/absolute",
        "a//b",
        "a\\b",
        "%2e%2e",
    ] {
        assert!(
            store
                .put_stream(key, Box::new(tokio::io::empty()), 0)
                .await
                .is_err()
        );
        assert!(store.get_stream(key).await.is_err());
        assert!(store.delete_object(key).await.is_err());
    }
    let key = "ee/item";
    store
        .put_stream(key, Box::new(&b"original"[..]), 8)
        .await
        .unwrap();
    for len in [2, 4] {
        assert!(
            store
                .put_stream(key, Box::new(&b"new"[..]), len)
                .await
                .is_err()
        );
    }
    let mut value = Vec::new();
    store
        .get_stream(key)
        .await
        .unwrap()
        .unwrap()
        .read_to_end(&mut value)
        .await
        .unwrap();
    assert_eq!(value, b"original");
    store.delete_object(key).await.unwrap();
    store.delete_object(key).await.unwrap();
    assert!(store.get_stream(key).await.unwrap().is_none());
}
