//! Refresh and cache the model catalog without changing a session's frozen version (#159).

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use verona_config::lock::FileLock;
use verona_model::id::{IdGen, ObjectRef, SessionId, SystemIdGen};
use verona_provider::http::{BodyError, HttpClient, HttpError};
use verona_types::time::{Clock, SystemClock, Timestamp};

use crate::{
    model::{Catalog, CatalogError, Model},
    snapshot::{self, SNAPSHOT_CHANGED},
};

const MAX_BYTES: usize = 32 * 1024 * 1024;
const CACHE_FILE: &str = "models-dev.json";

impl Catalog {
    /// Encodes the effective catalog, including overrides, in canonical model
    /// order. The content digest of these bytes is the session's version.
    ///
    /// # Errors
    ///
    /// When a model cannot be encoded.
    pub fn freeze(&self) -> Result<Vec<u8>, CatalogError> {
        #[derive(Serialize)]
        struct Frozen<'a> {
            version: u8,
            date: Option<&'a str>,
            models: Vec<&'a Model>,
        }
        Ok(serde_json::to_vec(&Frozen {
            version: 1,
            date: self.snapshot_date(),
            models: self.models().collect(),
        })?)
    }

    /// Restores an immutable session catalog and rebuilds its lookup indexes.
    ///
    /// # Errors
    ///
    /// When the representation is invalid or its version is unsupported.
    pub fn thaw(bytes: &[u8]) -> Result<Self, CatalogError> {
        #[derive(Deserialize)]
        struct Frozen {
            version: u8,
            date: Option<String>,
            models: Vec<Model>,
        }
        let frozen: Frozen = serde_json::from_slice(bytes)?;
        if frozen.version != 1 {
            return Err(CatalogError::Shape(format!(
                "unsupported frozen catalog version {}",
                frozen.version
            )));
        }
        Self::new(frozen.date, frozen.models)
    }
}

/// Which source supplied a loaded catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The snapshot compiled into this Verona binary.
    Bundled,
    /// A previously validated refresh.
    Cached,
    /// The data just downloaded and published.
    Fetched,
}

/// An offline-ready catalog and the source from which it was loaded.
#[derive(Debug)]
pub struct Loaded {
    /// The catalog available for role resolution and pricing.
    pub catalog: Catalog,
    /// Where its model data came from.
    pub source: Source,
    /// Why the bundled snapshot is in use although there is a saved catalog.
    pub passed_over: Option<PassedOver>,
}

/// Why [`CatalogCache::load`] did not use the saved catalog.
#[derive(Debug, thiserror::Error)]
pub enum PassedOver {
    /// It was saved before the bundled snapshot last changed, at
    /// [`SNAPSHOT_CHANGED`].
    #[error("older than the bundled one")]
    Outdated,
    /// It could not be read, or it holds no usable catalog.
    #[error(transparent)]
    Unusable(#[from] RefreshError),
}

impl Loaded {
    /// The catalog compiled into this binary.
    ///
    /// # Errors
    ///
    /// When the bundled snapshot is invalid.
    pub fn bundled() -> Result<Self, CatalogError> {
        Ok(Self {
            catalog: snapshot::bundled()?,
            source: Source::Bundled,
            passed_over: None,
        })
    }

    /// Whether there is a saved catalog, in use or passed over. Another
    /// refresh may then add a model that this catalog lacks.
    #[must_use]
    pub fn has_saved(&self) -> bool {
        self.source != Source::Bundled || self.passed_over.is_some()
    }

    /// Content identity used when a session freezes this catalog.
    ///
    /// # Errors
    ///
    /// When the catalog cannot be encoded.
    pub fn version(&self) -> Result<ObjectRef, CatalogError> {
        Ok(ObjectRef::of(&self.catalog.freeze()?))
    }
}

/// Why a refresh did not publish a replacement.
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    /// Another writer already owns this cache's refresh.
    #[error("another catalog refresh is running")]
    Busy,
    /// The download or HTTP status failed.
    #[error(transparent)]
    Http(#[from] HttpError),
    /// The feed exceeded the accepted size while streaming.
    #[error("catalog exceeds the {MAX_BYTES}-byte limit")]
    TooLarge,
    /// The response was malformed or unusable.
    #[error(transparent)]
    Invalid(#[from] CatalogError),
    /// A cache directory, lock or file could not be accessed.
    #[error("catalog cache I/O")]
    Io(#[from] io::Error),
    /// The runtime shut down before the refresh could read or replace the
    /// cache.
    #[error("the catalog refresh did not finish")]
    Unfinished(#[source] tokio::task::JoinError),
}

/// A cache directory containing the last validated models.dev document.
#[derive(Debug, Clone)]
pub struct CatalogCache {
    dir: PathBuf,
    clock: Arc<dyn Clock>,
}

impl CatalogCache {
    /// Addresses the catalog cache below the host's cache root. Reading this
    /// handle never creates directories or makes a network request.
    #[must_use]
    pub fn new(cache_root: &Path) -> Self {
        Self {
            dir: cache_root.join("model-catalog"),
            clock: Arc::new(SystemClock),
        }
    }

    /// Measures the cached document's age by the time `clock` reads,
    /// instead of the system's.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The file that holds the saved catalog, if a refresh has saved one.
    #[must_use]
    pub fn file(&self) -> PathBuf {
        self.dir.join(CACHE_FILE)
    }

    /// Uses the cached catalog when it is readable, valid and no older than
    /// the bundled snapshot, otherwise the bundled snapshot. The original
    /// cache stays available for inspection.
    ///
    /// The file's modification time says when it was saved. It is compared
    /// with [`SNAPSHOT_CHANGED`] and not with the current time, so a clock
    /// that is wrong now does not matter. A file saved while the clock was
    /// ahead stays in use until the next refresh.
    ///
    /// # Errors
    ///
    /// When the bundled snapshot itself is invalid.
    pub fn load(&self) -> Result<Loaded, CatalogError> {
        let passed_over = match self.read_cache() {
            Ok(catalog) => {
                return Ok(Loaded {
                    catalog,
                    source: Source::Cached,
                    passed_over: None,
                });
            }
            Err(PassedOver::Unusable(RefreshError::Io(error)))
                if error.kind() == io::ErrorKind::NotFound =>
            {
                None
            }
            Err(reason) => Some(reason),
        };
        Ok(Loaded {
            passed_over,
            ..Loaded::bundled()?
        })
    }

    fn read_cache(&self) -> Result<Catalog, PassedOver> {
        let file = File::open(self.file()).map_err(RefreshError::Io)?;
        let saved = file
            .metadata()
            .and_then(|m| m.modified())
            .map_err(RefreshError::Io)?;
        if Timestamp::from(saved) < SNAPSHOT_CHANGED {
            return Err(PassedOver::Outdated);
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(RefreshError::Io)?;
        Ok(validate(&bytes)?)
    }

    /// Takes the lock that one refresh holds, or fails at once.
    fn lock(&self) -> Result<FileLock, RefreshError> {
        fs::create_dir_all(&self.dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("refresh.lock"))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => RefreshError::Busy,
            TryLockError::Error(error) => RefreshError::Io(error),
        })?;
        Ok(FileLock::new(lock))
    }

    /// Fetches and validates the full response before atomically replacing
    /// the cache. When supplied, `max_age` skips the fetch for a fresh, valid
    /// cache: one that [`load`](Self::load) would use, modified less than
    /// `max_age` before the cache's clock reads, and not after it. A
    /// scheduler can invoke this repeatedly. Concurrent refreshes have one
    /// writer, and readers always see an entire document.
    ///
    /// Only the download runs on the calling task. The steps before and after
    /// it, which use the lock and the files, run on the runtime's blocking
    /// pool. If the caller drops the refresh during such a step, the step still
    /// finishes, and holds the lock until it has.
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// An invalid or failed fetch leaves the previous catalog in place.
    pub async fn refresh(
        &self,
        client: &HttpClient,
        url: &str,
        max_age: Option<Duration>,
    ) -> Result<Loaded, RefreshError> {
        let cache = self.clone();
        let download = match blocking(move || cache.begin(max_age)).await? {
            Begun::Fresh(loaded) => return Ok(loaded),
            Begun::Needed(download) => download,
        };
        let bytes = client
            .send(client.reqwest().get(url))
            .await?
            .bytes_limited(MAX_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => RefreshError::TooLarge,
                BodyError::Read(error) => RefreshError::Http(error),
            })?;
        blocking(move || download.publish(&bytes)).await
    }

    /// Takes the lock, then decides whether the cached document is still
    /// fresh. This blocks on the file system.
    fn begin(self, max_age: Option<Duration>) -> Result<Begun, RefreshError> {
        let lock = self.lock()?;
        let now = self.clock.now();
        if let Some(max_age) = max_age
            && fs::metadata(self.file())
                .and_then(|m| m.modified())
                // absent-ok: a document whose age is not known is not fresh, so
                // a new one is downloaded.
                .ok()
                .map(Timestamp::from)
                .is_some_and(|modified| {
                    modified <= now && now.saturating_duration_since(modified) < max_age
                })
            && let Ok(catalog) = self.read_cache()
        {
            return Ok(Begun::Fresh(Loaded {
                catalog,
                source: Source::Cached,
                passed_over: None,
            }));
        }
        Ok(Begun::Needed(Download {
            cache: self,
            began: now,
            _lock: lock,
        }))
    }
}

/// What the first step of a refresh found.
enum Begun {
    /// The cached document is fresh, so there is nothing to download.
    Fresh(Loaded),
    /// The cache needs a new document.
    Needed(Download),
}

/// A download that will replace the cached document. It holds the cache's
/// lock, so no other refresh runs until it is published or dropped.
struct Download {
    cache: CatalogCache,
    /// When the refresh began, by the cache's clock.
    began: Timestamp,
    _lock: FileLock,
}

impl Download {
    /// Validates the downloaded document and atomically replaces the cached
    /// one with it. This blocks on the file system, and parses up to
    /// [`MAX_BYTES`].
    fn publish(self, bytes: &[u8]) -> Result<Loaded, RefreshError> {
        let catalog = validate(bytes)?;
        let dir = &self.cache.dir;
        let temporary = dir.join(format!("{}.tmp", SystemIdGen.next_id::<SessionId>()));
        let mut out = File::create_new(&temporary)?;
        let publish = || -> io::Result<()> {
            out.write_all(bytes)?;
            // This binary holds the bundled snapshot, so it cannot be running
            // before the snapshot changed. A clock that says so is behind, and
            // its time would make `load` pass over this new download.
            if self.began < SNAPSHOT_CHANGED {
                let changed = SNAPSHOT_CHANGED.saturating_duration_since(Timestamp::UNIX_EPOCH);
                out.set_modified(UNIX_EPOCH + changed)?;
            }
            out.sync_all()?;
            drop(out);
            fs::rename(&temporary, self.cache.file())?;
            #[cfg(unix)]
            File::open(dir)?.sync_all()?;
            Ok(())
        };
        if let Err(error) = publish() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the failure to publish is the one to report, and no cache reads a temporary file"
            )]
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        Ok(Loaded {
            catalog,
            source: Source::Fetched,
            passed_over: None,
        })
    }
}

/// Runs one step of a refresh on the runtime's blocking pool. A panic in the
/// step resumes in the caller.
async fn blocking<T: Send + 'static>(
    step: impl FnOnce() -> Result<T, RefreshError> + Send + 'static,
) -> Result<T, RefreshError> {
    tokio::task::spawn_blocking(step)
        .await
        .unwrap_or_else(|error| match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(stopped) => Err(RefreshError::Unfinished(stopped)),
        })
}

fn validate(bytes: &[u8]) -> Result<Catalog, RefreshError> {
    if bytes.len() > MAX_BYTES {
        return Err(RefreshError::TooLarge);
    }
    let value = serde_json::from_slice(bytes).map_err(CatalogError::from)?;
    let catalog = snapshot::from_models_dev_value(value, None)?;
    if catalog.is_empty() {
        return Err(CatalogError::Shape("no supported models in catalog".into()).into());
    }
    // Reading the feed has already refused a negative or non-finite price:
    // each rate is a `UsdPerMTok`.
    for model in catalog.models() {
        if model.provider.as_str().is_empty() || model.id.as_str().is_empty() {
            return Err(CatalogError::Shape("missing model or provider identifier".into()).into());
        }
    }
    // Some upstream chat placeholders advertise a limit of zero tokens.
    // They cannot serve a role yet. Keep the usable models from
    // the same feed, and reject an entirely unusable replacement.
    if catalog.models().any(|m| !m.has_usable_limits()) {
        let usable = catalog.models().filter(|m| m.has_usable_limits());
        let available = Catalog::new(None, usable.cloned())?;
        if available.is_empty() {
            return Err(CatalogError::Shape("no models with usable token limits".into()).into());
        }
        return Ok(available);
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::{Value, json};
    use std::{
        pin::pin,
        sync::Mutex,
        task::{Context, Poll, Waker},
    };
    use tokio::sync::mpsc;
    use verona_types::{error::ErrorChain, escape::Escaped};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    fn feed(input: u32) -> Value {
        json!({"example":{"models":{"one":{"limit":{"context":1000,"output":90},
            "cost":{"input":input,"output":2},"aliases":["latest"]}}}})
    }

    /// [`feed`] with `rate` as the price of output.
    fn priced(rate: &Value) -> Value {
        let mut feed = feed(1);
        feed["example"]["models"]["one"]["cost"]["output"] = rate.clone();
        feed
    }

    #[test]
    fn placeholder_limits_are_skipped_and_an_entirely_unusable_feed_is_rejected() {
        let mut feed = feed(2);
        feed["example"]["models"]["pending"] = json!({"limit":{"context":0,"output":0}});
        feed["example"]["models"]["closed"] =
            json!({"limit":{"context":1000,"input":0,"output":90}});
        let parsed = validate(&serde_json::to_vec(&feed).unwrap()).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed.get("example", "one").is_some());
        feed["example"]["models"]
            .as_object_mut()
            .unwrap()
            .remove("one");
        assert!(validate(&serde_json::to_vec(&feed).unwrap()).is_err());
    }

    #[tokio::test]
    async fn refresh_publishes_valid_data_preserves_it_on_error_and_honors_the_schedule() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("catalog");
        let cache = CatalogCache::new(&dir);
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        let loaded = cache.load().unwrap();
        assert_eq!(loaded.source, Source::Bundled);
        assert!(loaded.passed_over.is_none() && !loaded.has_saved());
        assert!(!dir.exists());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(2)))
            .expect(1)
            .mount(&server)
            .await;
        let fetched = cache.refresh(&http, &server.uri(), None).await.unwrap();
        assert_eq!(fetched.source, Source::Fetched);
        assert!(fetched.catalog.get("example", "latest").is_some());
        let original = cache.load().unwrap().version().unwrap();
        assert_eq!(original, fetched.version().unwrap());
        assert_eq!(
            cache
                .refresh(&http, &server.uri(), Some(Duration::from_secs(3600)))
                .await
                .unwrap()
                .source,
            Source::Cached
        );
        server.verify().await;
        server.reset().await;
        for response in [
            ResponseTemplate::new(503),
            ResponseTemplate::new(200).set_body_string("{"),
            ResponseTemplate::new(200).set_body_json(json!({})),
            ResponseTemplate::new(200).set_body_json(json!({"bad":{"models":{"broken":{}}}})),
            ResponseTemplate::new(200).set_body_json(priced(&json!(-1))),
        ] {
            Mock::given(method("GET"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            assert!(cache.refresh(&http, &server.uri(), None).await.is_err());
            assert_eq!(cache.load().unwrap().version().unwrap(), original);
            server.verify().await;
            server.reset().await;
        }
        fs::write(cache.file(), b"damaged").unwrap();
        let loaded = cache.load().unwrap();
        assert_eq!(loaded.source, Source::Bundled);
        assert!(matches!(
            loaded.passed_over,
            Some(PassedOver::Unusable(RefreshError::Invalid(_)))
        ));
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(4)))
            .expect(1)
            .mount(&server)
            .await;
        let replacement = cache
            .refresh(&http, &server.uri(), Some(Duration::from_secs(3600)))
            .await
            .unwrap();
        assert_ne!(replacement.version().unwrap(), original);
    }

    #[tokio::test]
    async fn a_catalog_saved_before_the_bundled_one_changed_is_kept_but_not_used() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(verona_types::time::ManualClock::new(SNAPSHOT_CHANGED));
        let cache = CatalogCache::new(tmp.path()).with_clock(clock);
        let saved = serde_json::to_vec(&feed(2)).unwrap();
        let save_at = |at: std::time::SystemTime| {
            fs::create_dir_all(&cache.dir).unwrap();
            fs::write(cache.file(), &saved).unwrap();
            let file = OpenOptions::new().write(true).open(cache.file()).unwrap();
            file.set_modified(at).unwrap();
        };
        let changed =
            UNIX_EPOCH + SNAPSHOT_CHANGED.saturating_duration_since(Timestamp::UNIX_EPOCH);
        let second = Duration::from_secs(1);
        // `load` never reads the cache's clock, so a file from its future
        // still counts.
        for at in [changed, changed + second, changed + 1000 * 86_400 * second] {
            save_at(at);
            let loaded = cache.load().unwrap();
            assert_eq!(loaded.source, Source::Cached, "{at:?}");
            assert!(loaded.passed_over.is_none() && loaded.has_saved());
        }

        save_at(changed - second);
        let loaded = cache.load().unwrap();
        assert_eq!(loaded.source, Source::Bundled);
        assert!(matches!(loaded.passed_over, Some(PassedOver::Outdated)));
        assert!(loaded.has_saved());
        assert_eq!(loaded.catalog, snapshot::bundled().unwrap());
        assert_eq!(fs::read(cache.file()).unwrap(), saved);

        // The file is one second old by the cache's clock, but no session
        // would use it.
        let server = MockServer::start().await;
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(3)))
            .expect(1)
            .mount(&server)
            .await;
        let hour = Some(3600 * second);
        let refreshed = cache.refresh(&http, &server.uri(), hour).await.unwrap();
        assert_eq!(refreshed.source, Source::Fetched);
        let loaded = cache.load().unwrap();
        assert_eq!(loaded.source, Source::Cached);
        assert_eq!(loaded.version().unwrap(), refreshed.version().unwrap());
    }

    #[tokio::test]
    async fn a_download_is_used_although_the_clock_is_behind_the_bundled_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(verona_types::time::ManualClock::default());
        let cache = CatalogCache::new(tmp.path()).with_clock(clock);
        let server = MockServer::start().await;
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(2)))
            .mount(&server)
            .await;
        cache.refresh(&http, &server.uri(), None).await.unwrap();
        let modified = fs::metadata(cache.file()).unwrap().modified().unwrap();
        assert_eq!(Timestamp::from(modified), SNAPSHOT_CHANGED);
        assert_eq!(cache.load().unwrap().source, Source::Cached);
    }

    #[tokio::test]
    async fn the_cache_clock_decides_whether_a_cached_document_is_fresh() {
        use verona_types::time::ManualClock;
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::default());
        let cache = CatalogCache::new(&tmp.path().join("catalog"))
            .with_clock(Arc::<ManualClock>::clone(&clock));
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        let server = MockServer::start().await;
        let hour = Some(Duration::from_secs(3600));
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(2)))
            .expect(3)
            .mount(&server)
            .await;
        cache.refresh(&http, &server.uri(), None).await.unwrap();
        let fetch = || async {
            cache
                .refresh(&http, &server.uri(), hour)
                .await
                .unwrap()
                .source
        };
        // A clock before the file's time, as after the system clock moved
        // back, cannot vouch for it.
        clock.set(Timestamp::UNIX_EPOCH);
        assert_eq!(fetch().await, Source::Fetched);
        let modified = fs::metadata(cache.file())
            .and_then(|m| m.modified())
            .map(Timestamp::from)
            .unwrap();
        clock.set(modified.saturating_add(Duration::from_secs(3599)));
        assert_eq!(fetch().await, Source::Cached);
        clock.set(Timestamp::MAX);
        assert_eq!(fetch().await, Source::Fetched);
        server.verify().await;
    }

    /// Serves [`feed`] once. The receiver hears of the request before the
    /// response is sent.
    async fn serve_once(server: &MockServer, input: u32) -> mpsc::UnboundedReceiver<()> {
        let (requested, request) = mpsc::unbounded_channel();
        Mock::given(method("GET"))
            .respond_with(move |_: &wiremock::Request| {
                requested.send(()).unwrap();
                ResponseTemplate::new(200).set_body_json(feed(input))
            })
            .expect(1)
            .mount(server)
            .await;
        request
    }

    /// Drives `refresh` until its request arrives, and no further. It then
    /// holds the lock.
    async fn until_requested(
        request: &mut mpsc::UnboundedReceiver<()>,
        refresh: impl Future<Output = Result<Loaded, RefreshError>>,
    ) {
        tokio::select! {
            biased;
            arrived = request.recv() => arrived.unwrap(),
            ended = refresh => panic!("the refresh ended before its download: {ended:?}"),
        }
    }

    /// A clock whose reading waits for the test, as a slow disk would.
    #[derive(Debug)]
    struct HeldClock {
        reading: mpsc::UnboundedSender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Clock for HeldClock {
        fn now(&self) -> Timestamp {
            self.reading.send(()).unwrap();
            let release = self.release.lock().unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
            SNAPSHOT_CHANGED
        }
    }

    #[tokio::test]
    async fn a_dropped_refresh_keeps_the_lock_until_its_file_work_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let (reading, mut read) = mpsc::unbounded_channel();
        let (release, held) = std::sync::mpsc::channel();
        let cache = CatalogCache::new(tmp.path()).with_clock(Arc::new(HeldClock {
            reading,
            release: Mutex::new(held),
        }));
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        // The refresh reads the clock once it has the lock. This test's only
        // thread stays free meanwhile.
        tokio::select! {
            ended = cache.refresh(&http, "http://127.0.0.1:9", None) => panic!("{ended:?}"),
            clock = read.recv() => clock.unwrap(),
        }
        assert!(matches!(cache.lock(), Err(RefreshError::Busy)));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while matches!(cache.lock(), Err(RefreshError::Busy)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the abandoned refresh kept the lock");
    }

    #[test]
    fn a_download_is_published_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let tmp = tempfile::tempdir().unwrap();
            let cache = CatalogCache::new(tmp.path());
            let server = MockServer::start().await;
            let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
            let mut request = serve_once(&server, 2).await;
            let uri = server.uri();
            let mut refresh = Box::pin(cache.refresh(&http, &uri, None));
            until_requested(&mut request, &mut refresh).await;
            // Occupy the only blocking thread. The download arrives and waits
            // for that thread to publish it.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let busy = tokio::task::spawn_blocking(move || held.recv().unwrap());
            tokio::time::timeout(Duration::from_millis(300), &mut refresh)
                .await
                .expect_err("the refresh published on the async thread");
            assert_eq!(cache.load().unwrap().source, Source::Bundled);
            release.send(()).unwrap();
            busy.await.unwrap();
            assert_eq!(refresh.await.unwrap().source, Source::Fetched);
            assert_eq!(cache.load().unwrap().source, Source::Cached);
        });
    }

    #[test]
    fn a_refresh_on_a_stopped_runtime_fails_without_touching_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = CatalogCache::new(tmp.path());
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        // The runtime stops at the end of this statement. After that it drops
        // blocking work at once, so one poll is enough.
        let stopped = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .handle()
            .clone();
        let _entered = stopped.enter();
        let refresh = pin!(cache.refresh(&http, "http://127.0.0.1:9", None));
        let ended = refresh.poll(&mut Context::from_waker(Waker::noop()));
        let Poll::Ready(Err(error @ RefreshError::Unfinished(_))) = ended else {
            panic!("{ended:?}");
        };
        assert_eq!(error.to_string(), "the catalog refresh did not finish");
        assert!(std::error::Error::source(&error).is_some());
        assert!(!cache.dir.exists());
    }

    #[tokio::test]
    async fn an_active_refresh_excludes_other_writers_without_blocking_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(CatalogCache::new(&tmp.path().join("catalog")));
        let server = MockServer::start().await;
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        let mut request = serve_once(&server, 1).await;
        let uri = server.uri();
        let mut first = Box::pin(cache.refresh(&http, &uri, None));
        until_requested(&mut request, &mut first).await;
        assert!(matches!(
            cache.refresh(&http, &uri, None).await,
            Err(RefreshError::Busy)
        ));
        assert_eq!(cache.load().unwrap().source, Source::Bundled);
        first.await.unwrap();
        assert_eq!(cache.load().unwrap().source, Source::Cached);
    }

    #[tokio::test]
    async fn an_inherited_descriptor_cannot_keep_the_next_refresh_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = CatalogCache::new(tmp.path());
        let server = MockServer::start().await;
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed(1)))
            .expect(1)
            .mount(&server)
            .await;
        let owner = cache.lock().unwrap();
        // Model a launch between fork and exec without depending on its timing.
        let inherited = owner.file().try_clone().unwrap();
        assert!(matches!(
            cache.refresh(&http, &server.uri(), None).await,
            Err(RefreshError::Busy)
        ));
        drop(owner);
        let refreshed = cache.refresh(&http, &server.uri(), None).await.unwrap();
        assert_eq!(refreshed.source, Source::Fetched);
        drop(inherited);
    }

    #[test]
    fn a_feed_with_a_negative_price_is_refused() {
        assert!(validate(&serde_json::to_vec(&priced(&json!(0))).unwrap()).is_ok());
        for rate in [json!(-1), json!(-0.000_001)] {
            let error = validate(&serde_json::to_vec(&priced(&rate)).unwrap()).unwrap_err();
            assert!(
                matches!(
                    &error,
                    RefreshError::Invalid(CatalogError::InvalidModel { provider, model, .. })
                        if provider == "example" && model == "one"
                ),
                "{error:?}"
            );
        }
        // The price is read before the loader skips a model that is not a
        // language model.
        let mut feed = priced(&json!(2));
        feed["example"]["models"]["embed"] = json!({"type":"embedding","limit":{"context":10,"output":1},"cost":{"input":-1,"output":0}});
        assert!(validate(&serde_json::to_vec(&feed).unwrap()).is_err());
    }

    #[tokio::test]
    async fn a_name_in_a_refused_feed_cannot_add_a_line_to_the_error() {
        const NAME: &str = "x\u{1b}\u{202e}\nForged line";
        const SHOWN: &str = r"x\u001B\u202E\nForged line";
        let limit = json!({"context":10,"output":1});
        let cases = [
            (
                json!({NAME:{"models":{NAME:{}}}}),
                format!("model {SHOWN}/{SHOWN} is invalid: "),
            ),
            (
                json!({NAME:{"models":{"a":{"id":NAME,"limit":limit},"b":{"id":NAME,"limit":limit}}}}),
                format!("model {SHOWN}/{SHOWN} appears more than once"),
            ),
            (
                json!({NAME:{"models":{"a":{"limit":limit,"aliases":[NAME]},NAME:{"limit":limit}}}}),
                format!("alias {SHOWN} of {SHOWN}/a is already taken"),
            ),
            (json!({NAME:1}), format!("provider {SHOWN} is invalid: ")),
            // serde repeats a value that it does not know.
            (
                json!({"p":{"models":{"m":{"kind":NAME,"limit":limit}}}}),
                format!("model p/m is invalid: unknown variant `{SHOWN}`"),
            ),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let cache = CatalogCache::new(tmp.path());
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        for (feed, expected) in cases {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(feed))
                .expect(1)
                .mount(&server)
                .await;
            let error = cache.refresh(&http, &server.uri(), None).await.unwrap_err();
            let shown = ErrorChain::new(&error).to_string();
            assert!(shown.starts_with(&expected), "{shown:?}");
            assert_eq!(Escaped::line(&shown).to_string(), shown);
        }
    }

    #[test]
    fn a_stored_catalog_with_an_unknown_kind_escapes_it_in_the_error() {
        let bytes = snapshot::from_models_dev_value(feed(1), None)
            .unwrap()
            .freeze()
            .unwrap();
        let mut stored: Value = serde_json::from_slice(&bytes).unwrap();
        stored["models"][0]["kind"] = json!("x\nForged line");
        let error = Catalog::thaw(&serde_json::to_vec(&stored).unwrap()).unwrap_err();
        let shown = ErrorChain::new(&error).to_string();
        assert!(
            shown.starts_with(r"catalog JSON is invalid: unknown variant `x\nForged line`"),
            "{shown:?}"
        );
    }

    #[test]
    fn a_stored_catalog_with_a_negative_price_fails_to_thaw() {
        let bytes = snapshot::from_models_dev_value(feed(1), None)
            .unwrap()
            .freeze()
            .unwrap();
        let mut stored: Value = serde_json::from_slice(&bytes).unwrap();
        stored["models"][0]["pricing"]["output"] = json!(-2);
        let error = Catalog::thaw(&serde_json::to_vec(&stored).unwrap()).unwrap_err();
        // `CatalogError::Json`'s message leaves out serde's, so read the chain.
        let chain = ErrorChain::new(&error).to_string();
        assert!(
            chain.contains("US dollars per million tokens, not -2"),
            "{chain}"
        );
    }

    #[test]
    fn frozen_prices_keep_their_bytes() {
        let mut feed = feed(3);
        feed["example"]["models"]["one"]["cost"] =
            json!({"input": 3, "output": 15.0, "cache_read": 0.3});
        let bytes = snapshot::from_models_dev_value(feed, None)
            .unwrap()
            .freeze()
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(
            text.contains(
                r#""pricing":{"input":3.0,"output":15.0,"cache_read":0.3,"cache_write":null}"#
            ),
            "{text}"
        );
    }

    #[test]
    fn the_bundled_snapshot_loads_freezes_and_thaws_unchanged() {
        let bundled = snapshot::bundled().unwrap();
        let bytes = bundled.freeze().unwrap();
        let thawed = Catalog::thaw(&bytes).unwrap();
        assert_eq!(thawed, bundled);
        assert_eq!(thawed.freeze().unwrap(), bytes);
    }

    proptest! {
        #[test]
        fn frozen_versions_are_stable_and_distinguish_effective_price_changes(input in 0_u32..1_000_000) {
            let original = snapshot::from_models_dev_value(feed(input), None).unwrap();
            let bytes = original.freeze().unwrap();
            let replay = Catalog::thaw(&bytes).unwrap();
            prop_assert_eq!(&original, &replay);
            prop_assert_eq!(&bytes, &replay.freeze().unwrap());
            let changed = snapshot::from_models_dev_value(feed(input+1), None).unwrap().freeze().unwrap();
            prop_assert_ne!(ObjectRef::of(&bytes), ObjectRef::of(&changed));
        }
    }
}
