//! File storage behind one interface: local disk, memory, S3, Azure Blob or GCS, chosen by URL.
//!
//! Built on [`object_store`], so every backend gets the same streaming and multipart behaviour.

use std::sync::Arc;

use bytes::Bytes;
use object_store::path::Path;
use object_store::{GetResult, ObjectStore, ObjectStoreExt, PutPayload, WriteMultipart};

use crate::error::AdminError;

/// Files smaller than this are written with a single request instead of a multipart upload
/// (S3 refuses multipart parts below 5 MiB, except the last).
const MULTIPART_THRESHOLD: usize = 5 * 1024 * 1024;
/// In-flight part uploads per file; more parts wait, which is what applies backpressure to
/// the client.
const PART_CONCURRENCY: usize = 4;

/// A storage backend plus the key prefix this app writes under.
#[derive(Clone, Debug)]
pub struct Storage {
    store: Arc<dyn ObjectStore>,
    prefix: Path,
}

impl Storage {
    /// Opens the backend named by `url`:
    ///
    /// | URL | Backend | Cargo feature |
    /// |---|---|---|
    /// | `file:///var/lib/app/uploads` | local directory | (built in) |
    /// | `memory:///` | in-process, for tests | (built in) |
    /// | `s3://bucket/prefix` | Amazon S3 and compatibles | `s3` |
    /// | `az://container/prefix` | Azure Blob Storage | `azure` |
    /// | `gs://bucket/prefix` | Google Cloud Storage | `gcs` |
    ///
    /// `options` are backend settings such as `aws_access_key_id`, `aws_region`,
    /// `aws_endpoint` or `azure_storage_account_name`; unknown keys are ignored, so passing
    /// the whole environment is fine.
    ///
    /// # Errors
    /// Returns [`AdminError::Config`] if the URL is invalid, names a backend whose feature is
    /// not enabled, or the backend rejects its settings.
    pub fn from_url<I>(url: &str, options: I) -> Result<Self, AdminError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let parsed = url::Url::parse(url)
            .map_err(|e| AdminError::Config(format!("invalid storage URL: {e}")))?;
        let options = allow_plain_http_endpoint(options.into_iter().collect());
        let (store, prefix) = object_store::parse_url_opts(&parsed, options).map_err(|e| {
            AdminError::Config(format!(
                "cannot open storage `{}` (is the matching Cargo feature enabled?): {e}",
                parsed.scheme()
            ))
        })?;
        Ok(Self {
            store: Arc::from(store),
            prefix,
        })
    }

    /// Reads `STORAGE_URL` and the backend's own variables (`AWS_ACCESS_KEY_ID`,
    /// `AZURE_STORAGE_ACCOUNT_NAME`, …). Returns `None` when `STORAGE_URL` is unset.
    ///
    /// # Errors
    /// See [`Storage::from_url`].
    pub fn from_env() -> Result<Option<Self>, AdminError> {
        match std::env::var("STORAGE_URL") {
            Ok(url) => Self::from_url(&url, std::env::vars()).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// Wraps any [`ObjectStore`], writing under `prefix`.
    #[must_use]
    pub fn new(store: Arc<dyn ObjectStore>, prefix: &str) -> Self {
        Self {
            store,
            prefix: Path::from(prefix),
        }
    }

    /// An in-process backend for tests.
    #[must_use]
    pub fn memory() -> Self {
        Self::new(Arc::new(object_store::memory::InMemory::new()), "")
    }

    fn path(&self, key: &str) -> Path {
        key.split('/')
            .filter(|part| !part.is_empty())
            .fold(self.prefix.clone(), |path, part| path.join(part))
    }

    /// Writes a whole object.
    ///
    /// # Errors
    /// Returns [`AdminError::Storage`] if the backend fails.
    pub async fn put(&self, key: &str, bytes: Bytes) -> Result<(), AdminError> {
        self.store
            .put(&self.path(key), PutPayload::from(bytes))
            .await?;
        Ok(())
    }

    /// Opens an object for reading; stream it with [`GetResult::into_stream`].
    ///
    /// # Errors
    /// Returns [`AdminError::NotFound`] if there is no such object, [`AdminError::Storage`] on
    /// other backend failures.
    pub async fn get(&self, key: &str) -> Result<GetResult, AdminError> {
        match self.store.get(&self.path(key)).await {
            Ok(result) => Ok(result),
            Err(object_store::Error::NotFound { .. }) => {
                Err(AdminError::NotFound("stored object".into()))
            }
            Err(other) => Err(other.into()),
        }
    }

    /// Deletes an object. Deleting one that is already gone succeeds.
    ///
    /// # Errors
    /// Returns [`AdminError::Storage`] if the backend fails.
    pub async fn delete(&self, key: &str) -> Result<(), AdminError> {
        match self.store.delete(&self.path(key)).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(other) => Err(other.into()),
        }
    }

    /// Deletes every object under `prefix` (a whole path segment, such as `uploads/abc`), and
    /// says how many.
    ///
    /// # Errors
    /// Returns [`AdminError::Storage`] if the backend fails to list or delete them.
    pub(crate) async fn delete_all(&self, prefix: &str) -> Result<u64, AdminError> {
        use futures_util::StreamExt;
        let mut found = self.store.list(Some(&self.path(prefix)));
        let mut deleted = 0;
        while let Some(meta) = found.next().await {
            match self.store.delete(&meta?.location).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => deleted += 1,
                Err(other) => return Err(other.into()),
            }
        }
        Ok(deleted)
    }

    /// Starts a streaming write to `key`.
    #[must_use]
    pub fn sink(&self, key: &str) -> Sink {
        Sink {
            storage: self.clone(),
            key: key.to_owned(),
            buffer: Vec::new(),
            multipart: None,
            written: 0,
        }
    }
}

/// A streaming write of unknown length.
///
/// Small objects are written with one request; larger ones switch to a multipart upload with
/// bounded concurrency, so memory use stays flat however large the file is. Nothing is visible
/// at the key until [`Sink::finish`] succeeds.
///
/// A sink dropped before [`Sink::finish`] or [`Sink::abort`], as when the request writing it is
/// abandoned (its time limit, or the client leaving), aborts its multipart upload in the
/// background. Cloud stores keep the parts of an upload that was never finished or aborted,
/// and charge for them, until a lifecycle rule of the bucket removes them.
pub struct Sink {
    storage: Storage,
    key: String,
    buffer: Vec<u8>,
    multipart: Option<WriteMultipart>,
    written: u64,
}

impl Sink {
    /// Bytes accepted so far.
    #[must_use]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Appends bytes.
    ///
    /// # Errors
    /// Returns [`AdminError::Storage`] if the backend fails.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), AdminError> {
        self.written += bytes.len() as u64;
        if self.multipart.is_none() && self.buffer.len() + bytes.len() <= MULTIPART_THRESHOLD {
            self.buffer.extend_from_slice(bytes);
            return Ok(());
        }
        if self.multipart.is_none() {
            let upload = self
                .storage
                .store
                .put_multipart(&self.storage.path(&self.key))
                .await?;
            let mut writer = WriteMultipart::new_with_chunk_size(upload, MULTIPART_THRESHOLD);
            writer.write(&std::mem::take(&mut self.buffer));
            self.multipart = Some(writer);
        }
        if let Some(writer) = &mut self.multipart {
            writer.wait_for_capacity(PART_CONCURRENCY).await?;
            writer.write(bytes);
        }
        Ok(())
    }

    /// Completes the write and returns the total size.
    ///
    /// # Errors
    /// Returns [`AdminError::Storage`] if the backend fails; a failed multipart upload is
    /// aborted by the backend client.
    pub async fn finish(mut self) -> Result<u64, AdminError> {
        match self.multipart.take() {
            // Abandoned while finishing, the upload is not aborted: it may be complete.
            Some(writer) => {
                writer.finish().await?;
            }
            None => {
                let buffer = std::mem::take(&mut self.buffer);
                self.storage.put(&self.key, Bytes::from(buffer)).await?;
            }
        }
        Ok(self.written)
    }

    /// Abandons the write, releasing any parts already uploaded.
    pub async fn abort(mut self) {
        if let Some(writer) = self.multipart.take() {
            abort_upload(writer).await;
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Some(writer) = self.multipart.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(abort_upload(writer));
        }
    }
}

async fn abort_upload(writer: WriteMultipart) {
    if let Err(error) = writer.abort().await {
        tracing::warn!(%error, "could not abort multipart upload");
    }
}

/// An S3 endpoint given as `http://...` (MinIO, SeaweedFS or LocalStack on your machine) only
/// works with `AWS_ALLOW_HTTP=true`; without it every request fails with an unhelpful
/// "builder error". Naming a plain-http endpoint says as much, so allow it unless the
/// setting is given either way.
fn allow_plain_http_endpoint(mut options: Vec<(String, String)>) -> Vec<(String, String)> {
    let named = |key: &str, names: &[&str]| names.iter().any(|n| key.eq_ignore_ascii_case(n));
    let http_endpoint = options.iter().any(|(key, value)| {
        named(
            key,
            &[
                "aws_endpoint",
                "aws_endpoint_url",
                "endpoint",
                "endpoint_url",
            ],
        ) && value.trim().to_ascii_lowercase().starts_with("http://")
    });
    let decided = options
        .iter()
        .any(|(key, _)| named(key, &["aws_allow_http", "allow_http"]));
    if http_endpoint && !decided {
        options.push(("aws_allow_http".into(), "true".into()));
    }
    options
}

#[cfg(test)]
mod tests {
    use super::{Storage, allow_plain_http_endpoint};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures_util::stream::BoxStream;
    use object_store::path::Path;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
        PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart, memory::InMemory,
    };

    /// An in-memory store that counts the multipart uploads aborted.
    #[derive(Debug, Default)]
    struct Counting {
        inner: InMemory,
        aborted: Arc<AtomicUsize>,
    }

    impl std::fmt::Display for Counting {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Counting")
        }
    }

    #[derive(Debug)]
    struct CountingUpload {
        inner: Box<dyn MultipartUpload>,
        aborted: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MultipartUpload for CountingUpload {
        fn put_part(&mut self, data: PutPayload) -> UploadPart {
            self.inner.put_part(data)
        }
        async fn complete(&mut self) -> object_store::Result<PutResult> {
            self.inner.complete().await
        }
        async fn abort(&mut self) -> object_store::Result<()> {
            self.aborted.fetch_add(1, Ordering::SeqCst);
            self.inner.abort().await
        }
    }

    #[async_trait]
    impl ObjectStore for Counting {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }
        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            let inner = self.inner.put_multipart_opts(location, opts).await?;
            Ok(Box::new(CountingUpload {
                inner,
                aborted: self.aborted.clone(),
            }))
        }
        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            self.inner.get_opts(location, options).await
        }
        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }
        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }
        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }
        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn a_sink_dropped_halfway_aborts_its_multipart_upload() {
        let store = Arc::new(Counting::default());
        let aborted = store.aborted.clone();
        let storage = Storage::new(store, "");
        let big = vec![7u8; super::MULTIPART_THRESHOLD + 1];

        // Large enough to have started a multipart upload, then abandoned.
        let mut sink = storage.sink("files/abandoned");
        sink.write(&big).await.unwrap();
        drop(sink);
        // The abort runs in the background.
        for _ in 0..100 {
            if aborted.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        assert!(storage.get("files/abandoned").await.is_err());

        // A finished one is kept, and a small one never started an upload.
        let mut sink = storage.sink("files/kept");
        sink.write(&big).await.unwrap();
        assert_eq!(sink.finish().await.unwrap(), big.len() as u64);
        let mut small = storage.sink("files/small");
        small.write(b"tiny").await.unwrap();
        drop(small);
        tokio::task::yield_now().await;
        assert_eq!(aborted.load(Ordering::SeqCst), 1);
        assert!(storage.get("files/kept").await.is_ok());
    }

    fn opts(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn allows(options: &[(String, String)]) -> Option<&str> {
        options
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("aws_allow_http"))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_plain_http_endpoint_is_allowed_unless_said_otherwise() {
        let local = allow_plain_http_endpoint(opts(&[("AWS_ENDPOINT", "http://localhost:9000")]));
        assert_eq!(allows(&local), Some("true"));
        let https = allow_plain_http_endpoint(opts(&[("AWS_ENDPOINT", "https://s3.example.com")]));
        assert_eq!(allows(&https), None);
        let refused = allow_plain_http_endpoint(opts(&[
            ("aws_endpoint", "http://localhost:9000"),
            ("AWS_ALLOW_HTTP", "false"),
        ]));
        assert_eq!(allows(&refused), Some("false"));
        assert_eq!(allows(&allow_plain_http_endpoint(opts(&[]))), None);
    }
}
