//! Object-store operations for the sync protocol: manifest fetch, conditional manifest writes,
//! and immutable content-addressed blobs.

use std::sync::Arc;

use object_store::aws::{AmazonS3Builder, S3ConditionalPut};
use object_store::{
    Error as ObjectStoreError, ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, PutPayload,
    UpdateVersion,
};

use crate::config::S3Config;

use super::SyncError;
use super::manifest::{ObjectPathBase, manifest_path, object_path};

/// Result of attempting to write the manifest with a precondition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestWrite {
    /// The manifest was written.
    Written,
    /// Another device changed the manifest first (`If-Match` / `If-None-Match` failed).
    Conflict,
}

/// Fetch opaque remote manifest bytes, returning its version when present.
pub async fn fetch_manifest(
    store: &dyn ObjectStore,
    prefix: &str,
) -> Result<Option<(Vec<u8>, UpdateVersion)>, SyncError> {
    let path = manifest_path(prefix);
    match store.get(&path).await {
        Ok(result) => {
            let meta = result.meta.clone();
            let bytes = result.bytes().await?.to_vec();
            Ok(Some((
                bytes,
                UpdateVersion {
                    e_tag: meta.e_tag,
                    version: meta.version,
                },
            )))
        }
        Err(ObjectStoreError::NotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Write the manifest with `If-None-Match: *` (when `version` is `None`) or `If-Match: <etag>`
/// (when `version` is present). Precondition failures are returned as [`ManifestWrite::Conflict`].
pub async fn put_manifest(
    store: &dyn ObjectStore,
    prefix: &str,
    bytes: Vec<u8>,
    version: Option<UpdateVersion>,
) -> Result<ManifestWrite, SyncError> {
    let mode = match version {
        Some(version) => PutMode::Update(version),
        None => PutMode::Create,
    };
    let options = PutOptions {
        mode,
        ..Default::default()
    };
    match store
        .put_opts(&manifest_path(prefix), PutPayload::from(bytes), options)
        .await
    {
        Ok(_) => Ok(ManifestWrite::Written),
        Err(ObjectStoreError::AlreadyExists { .. } | ObjectStoreError::Precondition { .. }) => {
            Ok(ManifestWrite::Conflict)
        }
        Err(ObjectStoreError::NotImplemented { .. } | ObjectStoreError::NotSupported { .. }) => {
            Err(SyncError::ConditionalWritesUnsupported(
                "the storage backend or bucket does not support conditional writes; \
                 enable conditional writes or use a compatible S3 service"
                    .into(),
            ))
        }
        Err(error) => Err(error.into()),
    }
}

/// Verify connectivity and credentials without interpreting vault contents.
pub async fn check_connection(store: &dyn ObjectStore, prefix: &str) -> Result<(), SyncError> {
    match store.head(&manifest_path(prefix)).await {
        Ok(_) | Err(ObjectStoreError::NotFound { .. }) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn get_optional_bytes(
    store: &dyn ObjectStore,
    path: &object_store::path::Path,
) -> Result<Option<Vec<u8>>, SyncError> {
    match store.get(path).await {
        Ok(result) => Ok(Some(result.bytes().await?.to_vec())),
        Err(ObjectStoreError::NotFound { .. }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn put_bytes_create(
    store: &dyn ObjectStore,
    path: &object_store::path::Path,
    bytes: Vec<u8>,
) -> Result<ManifestWrite, SyncError> {
    let options = PutOptions {
        mode: PutMode::Create,
        ..Default::default()
    };
    match store.put_opts(path, PutPayload::from(bytes), options).await {
        Ok(_) => Ok(ManifestWrite::Written),
        Err(ObjectStoreError::AlreadyExists { .. } | ObjectStoreError::Precondition { .. }) => {
            Ok(ManifestWrite::Conflict)
        }
        Err(error) => Err(error.into()),
    }
}

/// Fetch a content-addressed blob and verify its BLAKE3 hash.
pub async fn get_blob(
    store: &dyn ObjectStore,
    prefix: &str,
    hash: &str,
) -> Result<Vec<u8>, SyncError> {
    let path = object_path(prefix, hash);
    get_blob_at(store, &path, hash).await
}

pub(crate) async fn get_blob_in(
    store: &dyn ObjectStore,
    base: &ObjectPathBase,
    hash: &str,
) -> Result<Vec<u8>, SyncError> {
    let path = base.object_path(hash)?;
    get_blob_at(store, &path, hash).await
}

async fn get_blob_at(
    store: &dyn ObjectStore,
    path: &object_store::path::Path,
    hash: &str,
) -> Result<Vec<u8>, SyncError> {
    let result = match store.get(path).await {
        Ok(result) => result,
        Err(ObjectStoreError::NotFound { .. }) => {
            return Err(SyncError::MissingObject {
                hash: hash.to_string(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    let bytes = result.bytes().await?.to_vec();
    let actual = blake3::hash(&bytes).to_hex().to_string();
    if actual != hash {
        return Err(SyncError::CorruptObject {
            hash: hash.to_string(),
            actual,
        });
    }
    Ok(bytes)
}

/// Upload a blob if it is not already present. Conditional creation preserves immutability.
pub async fn put_blob_if_missing(
    store: &dyn ObjectStore,
    prefix: &str,
    hash: &str,
    bytes: Vec<u8>,
) -> Result<(), SyncError> {
    let path = object_path(prefix, hash);
    put_blob_if_missing_at(store, &path, hash, bytes).await
}

pub(crate) async fn put_blob_if_missing_in(
    store: &dyn ObjectStore,
    base: &ObjectPathBase,
    hash: &str,
    bytes: Vec<u8>,
) -> Result<(), SyncError> {
    let path = base.object_path(hash)?;
    put_blob_if_missing_at(store, &path, hash, bytes).await
}

async fn put_blob_if_missing_at(
    store: &dyn ObjectStore,
    path: &object_store::path::Path,
    hash: &str,
    bytes: Vec<u8>,
) -> Result<(), SyncError> {
    match store.head(path).await {
        Ok(_) => return get_blob_at(store, path, hash).await.map(|_| ()),
        Err(ObjectStoreError::NotFound { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    let options = PutOptions {
        mode: PutMode::Create,
        ..Default::default()
    };
    match store.put_opts(path, PutPayload::from(bytes), options).await {
        Ok(_) => Ok(()),
        Err(ObjectStoreError::AlreadyExists { .. } | ObjectStoreError::Precondition { .. }) => {
            get_blob_at(store, path, hash).await.map(|_| ())
        }
        Err(error) => Err(error.into()),
    }
}

/// Build an Amazon S3-compatible client from configuration. Conditional manifest writes use
/// ETag matching (`If-Match` / `If-None-Match`).
pub fn build_s3_store(config: &S3Config) -> Result<Arc<dyn ObjectStore>, SyncError> {
    if config.bucket.trim().is_empty() {
        return Err(SyncError::Other("S3 bucket is not configured".into()));
    }
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(config.bucket.trim())
        .with_region(config.normalized_region())
        .with_access_key_id(config.access_key_id.trim())
        .with_secret_access_key(&config.secret_access_key)
        .with_conditional_put(S3ConditionalPut::ETagMatch)
        .with_virtual_hosted_style_request(!config.path_style)
        .with_allow_http(config.allow_http);
    if let Some(endpoint) = config.normalized_endpoint() {
        builder = builder.with_endpoint(endpoint);
    }
    let store = builder
        .build()
        .map_err(|error| SyncError::Other(format!("failed to create S3 client: {error}")))?;
    Ok(Arc::new(store))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{Manifest, ManifestEntry};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutResult,
    };

    #[tokio::test]
    async fn manifest_writes_use_create_and_etag_preconditions() {
        let store = InMemory::new();
        let mut manifest = Manifest::new("vault");
        assert!(fetch_manifest(&store, "notas").await.unwrap().is_none());

        let first = put_manifest(
            &store,
            "notas",
            serde_json::to_vec(&manifest).unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(first, ManifestWrite::Written);

        // Creating again must report a conflict instead of overwriting.
        let second = put_manifest(
            &store,
            "notas",
            serde_json::to_vec(&manifest).unwrap(),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(second, ManifestWrite::Conflict));

        let (_, version) = fetch_manifest(&store, "notas").await.unwrap().unwrap();

        // A stale update after another writer changed the manifest conflicts.
        manifest.entries.insert(
            "a.md".into(),
            ManifestEntry::active("a".repeat(64), 1, 0, "dev"),
        );
        let written = put_manifest(
            &store,
            "notas",
            serde_json::to_vec(&manifest).unwrap(),
            Some(version.clone()),
        )
        .await
        .unwrap();
        assert_eq!(written, ManifestWrite::Written);

        let stale = put_manifest(
            &store,
            "notas",
            serde_json::to_vec(&manifest).unwrap(),
            Some(version),
        )
        .await
        .unwrap();
        assert!(matches!(stale, ManifestWrite::Conflict));

        // A fresh version succeeds.
        let (_, fresh_version) = fetch_manifest(&store, "notas").await.unwrap().unwrap();
        manifest.entries.insert(
            "b.md".into(),
            ManifestEntry::active("b".repeat(64), 1, 0, "dev"),
        );
        let updated = put_manifest(
            &store,
            "notas",
            serde_json::to_vec(&manifest).unwrap(),
            Some(fresh_version),
        )
        .await
        .unwrap();
        assert_eq!(updated, ManifestWrite::Written);
        let (stored, _) = fetch_manifest(&store, "notas").await.unwrap().unwrap();
        let stored: Manifest = serde_json::from_slice(&stored).unwrap();
        assert_eq!(stored.entries.len(), 2);
    }

    #[tokio::test]
    async fn blob_roundtrip_verifies_hashes() {
        let store = InMemory::new();
        let bytes = b"hello blob".to_vec();
        let hash = blake3::hash(&bytes).to_hex().to_string();
        put_blob_if_missing(&store, "notas", &hash, bytes.clone())
            .await
            .unwrap();
        // Second put is a no-op.
        put_blob_if_missing(&store, "notas", &hash, bytes.clone())
            .await
            .unwrap();
        assert_eq!(get_blob(&store, "notas", &hash).await.unwrap(), bytes);

        let missing_hash = blake3::hash(b"missing").to_hex().to_string();
        assert!(matches!(
            get_blob(&store, "notas", &missing_hash).await,
            Err(SyncError::MissingObject { .. })
        ));

        let wrong_hash = "0".repeat(64);
        put_blob_if_missing(&store, "notas", &wrong_hash, b"content".to_vec())
            .await
            .unwrap();
        assert!(matches!(
            get_blob(&store, "notas", &wrong_hash).await,
            Err(SyncError::CorruptObject { .. })
        ));
    }

    #[tokio::test]
    async fn existing_blob_is_rehashed_before_upload_success() {
        let store = InMemory::new();
        let expected = b"expected contents".to_vec();
        let hash = blake3::hash(&expected).to_hex().to_string();
        store
            .put(
                &object_path("notas", &hash),
                PutPayload::from(b"attacker contents".to_vec()),
            )
            .await
            .unwrap();

        let error = put_blob_if_missing(&store, "notas", &hash, expected)
            .await
            .unwrap_err();
        assert!(matches!(error, SyncError::CorruptObject { .. }));
    }

    #[derive(Debug)]
    struct CreateRaceStore {
        inner: InMemory,
    }

    impl std::fmt::Display for CreateRaceStore {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("create-race-store")
        }
    }

    #[async_trait]
    impl ObjectStore for CreateRaceStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            options: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner
                .put_opts(
                    location,
                    PutPayload::from(b"racing corrupt object".to_vec()),
                    PutOptions::default(),
                )
                .await?;
            self.inner.put_opts(location, payload, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            options: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, options).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            if options.head {
                return Err(ObjectStoreError::NotFound {
                    path: location.to_string(),
                    source: Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "injected create race",
                    )),
                });
            }
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn create_conflict_is_also_rehashed_before_success() {
        let store = CreateRaceStore {
            inner: InMemory::new(),
        };
        let expected = b"expected after race".to_vec();
        let hash = blake3::hash(&expected).to_hex().to_string();

        let error = put_blob_if_missing(&store, "notas", &hash, expected)
            .await
            .unwrap_err();
        assert!(matches!(error, SyncError::CorruptObject { .. }));
    }
}
