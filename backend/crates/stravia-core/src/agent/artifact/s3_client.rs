use super::*;
use object_store::{
    ClientOptions,
    aws::{AmazonS3, AmazonS3Builder},
    client::{HttpClient, HttpConnector},
};

#[derive(Debug)]
struct Direct(reqwest::Client);

impl HttpConnector for Direct {
    fn connect(&self, _: &ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(self.0.clone()))
    }
}

pub(super) struct S3Client {
    key: [u8; 32],
    pub(super) http: reqwest::Client,
    pub(super) store: AmazonS3,
}

impl S3Client {
    fn build(settings: &ArtifactS3Settings, key: [u8; 32]) -> Result<Self, ArtifactError> {
        // bucket 作为单一路径段传给 SDK，不能被解释为 URL 控制字符。
        if matches!(settings.bucket.as_str(), "." | "..")
            || !settings
                .bucket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return Err(ArtifactError::Invalid("invalid S3 bucket".into()));
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(900))
            .build()
            .map_err(storage_error)?;
        let mut builder = AmazonS3Builder::new()
            .with_endpoint(settings.endpoint.trim_end_matches('/'))
            .with_region(&settings.region)
            .with_bucket_name(&settings.bucket)
            .with_access_key_id(&settings.access_key_id)
            .with_secret_access_key(&settings.secret_access_key)
            .with_virtual_hosted_style_request(false)
            .with_disable_bulk_delete(true)
            .with_allow_http(settings.endpoint.starts_with("http://"))
            .with_http_connector(Direct(http.clone()));
        if let Some(token) = &settings.session_token {
            builder = builder.with_token(token);
        }
        let store = builder
            .build()
            .map_err(|_| ArtifactError::Storage("S3 client configuration failed".into()))?;
        Ok(Self { key, http, store })
    }
}

impl LocalArtifactStore {
    pub(super) fn s3_client(
        &self,
        settings: &ArtifactS3Settings,
    ) -> Result<Arc<S3Client>, ArtifactError> {
        // 固定 path-style；逐字段加长度，避免不同配置拼接后产生相同缓存键。
        let mut hash = Sha256::new();
        for value in [
            &settings.endpoint,
            &settings.bucket,
            &settings.region,
            &settings.access_key_id,
            &settings.secret_access_key,
        ]
        .into_iter()
        .chain(&settings.session_token)
        {
            hash.update(value.len().to_le_bytes());
            hash.update(value.as_bytes());
        }
        let key = hash.finalize().into();
        if let Some(client) = self.s3.load_full().filter(|c| c.key == key) {
            return Ok(client);
        }
        let client = Arc::new(S3Client::build(settings, key)?);
        self.s3.store(Some(client.clone()));
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::{ObjectStoreExt, path::Path, signer::Signer};

    #[tokio::test]
    async fn s3_path_style_and_presigning() {
        for endpoint in [
            "http://127.0.0.1:9000/base",
            "https://s3.us-east-1.amazonaws.com",
            "https://test.r2.cloudflarestorage.com",
        ] {
            let settings = ArtifactS3Settings {
                endpoint: endpoint.into(),
                region: "us-east-1".into(),
                bucket: "bucket".into(),
                access_key_id: uuid::Uuid::new_v4().to_string(),
                secret_access_key: uuid::Uuid::new_v4().to_string(),
                session_token: None,
                credentials_expires_at: None,
            };
            let client = S3Client::build(&settings, [0; 32]).unwrap();
            let url = client
                .store
                .signed_url(
                    reqwest::Method::GET,
                    &Path::from("raw/item"),
                    Duration::from_secs(60),
                )
                .await
                .unwrap();
            assert!(
                url.as_str()
                    .starts_with(&format!("{endpoint}/bucket/raw/item?"))
            );
            assert!(url.query_pairs().any(|(k, _)| k == "X-Amz-Signature"));
        }
    }

    #[tokio::test]
    async fn s3_direct_connector() {
        use axum::{
            Router,
            http::{StatusCode, header},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(|uri: axum::http::Uri| async move {
            let code = uri
                .path()
                .strip_prefix("/bucket/")
                .unwrap()
                .parse::<u16>()
                .unwrap();
            (
                StatusCode::from_u16(code).unwrap(),
                [(header::LOCATION, "/bucket/204")],
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let settings = ArtifactS3Settings {
            endpoint,
            region: "us-east-1".into(),
            bucket: "bucket".into(),
            access_key_id: uuid::Uuid::new_v4().to_string(),
            secret_access_key: uuid::Uuid::new_v4().to_string(),
            session_token: None,
            credentials_expires_at: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let store = LocalArtifactStore::sqlite(pool, dir.path());
        let client = store.s3_client(&settings).unwrap();
        assert!(Arc::ptr_eq(&client, &store.s3_client(&settings).unwrap()));
        let mut rotated = settings.clone();
        rotated.secret_access_key = uuid::Uuid::new_v4().to_string();
        assert!(!Arc::ptr_eq(&client, &store.s3_client(&rotated).unwrap()));
        client.store.delete(&Path::from("204")).await.unwrap();
        for status in ["301", "302", "307"] {
            assert!(client.store.delete(&Path::from(status)).await.is_err());
        }
        server.abort();
    }
}
