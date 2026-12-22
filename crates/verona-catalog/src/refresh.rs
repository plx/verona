//! Refresh and cache the model catalog without changing a session's frozen version (#159).

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use verona_config::lock::FileLock;
use verona_model::id::{IdGen, ObjectRef, SessionId, SystemIdGen};
use verona_provider::http::{BodyError, HttpClient, HttpError};
use verona_types::{
    BilledTokens,
    time::{Clock, SystemClock, Timestamp},
};

use crate::{
    model::{Catalog, CatalogError, Model},
    snapshot,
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
}

impl Loaded {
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
}

/// A cache directory containing the last validated models.dev document.
#[derive(Debug)]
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

    /// Uses the cached catalog when it is readable and valid, otherwise the
    /// bundled snapshot. The original cache stays available for inspection.
    ///
    /// # Errors
    ///
    /// When the bundled snapshot itself is invalid.
    pub fn load(&self) -> Result<Loaded, CatalogError> {
        if let Ok(catalog) = self.read_cache() {
            return Ok(Loaded {
                catalog,
                source: Source::Cached,
            });
        }
        Ok(Loaded {
            catalog: snapshot::bundled()?,
            source: Source::Bundled,
        })
    }

    fn read_cache(&self) -> Result<Catalog, RefreshError> {
        let file = File::open(self.dir.join(CACHE_FILE))?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        validate(&bytes)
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
    /// cache: one modified less than `max_age` before the cache's clock
    /// reads, and not after it. A scheduler can invoke this repeatedly.
    /// Concurrent refreshes have one writer, and readers always see an
    /// entire document.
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
        let _lock = self.lock()?;
        let destination = self.dir.join(CACHE_FILE);
        let now = self.clock.now();
        if let Some(max_age) = max_age
            && fs::metadata(&destination)
                .and_then(|m| m.modified())
                .ok()
                .map(Timestamp::from)
                .is_some_and(|modified| {
                    modified <= now && now.saturating_duration_since(modified) < max_age
                })
            && let Ok(catalog) = self.read_cache()
        {
            return Ok(Loaded {
                catalog,
                source: Source::Cached,
            });
        }
        let bytes = client
            .send(client.reqwest().get(url))
            .await?
            .bytes_limited(MAX_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => RefreshError::TooLarge,
                BodyError::Read(error) => RefreshError::Http(error),
            })?;
        let catalog = validate(&bytes)?;
        let temporary = self
            .dir
            .join(format!("{}.tmp", SystemIdGen.next_id::<SessionId>()));
        let mut out = File::create_new(&temporary)?;
        let publish = || -> io::Result<()> {
            out.write_all(&bytes)?;
            out.sync_all()?;
            drop(out);
            fs::rename(&temporary, &destination)?;
            #[cfg(unix)]
            File::open(&self.dir)?.sync_all()?;
            Ok(())
        };
        if let Err(error) = publish() {
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        Ok(Loaded {
            catalog,
            source: Source::Fetched,
        })
    }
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
    // Some upstream chat placeholders advertise zero context or output
    // tokens. They cannot serve a role yet. Keep the usable models from
    // the same feed, and reject an entirely unusable replacement.
    let usable = |m: &Model| {
        m.context_window > BilledTokens::ZERO
            && m.output_limit > BilledTokens::ZERO
            && m.output_limit <= m.context_window
    };
    if catalog.models().any(|m| !usable(m)) {
        let available = Catalog::new(None, catalog.models().filter(|m| usable(m)).cloned())?;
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
    use verona_types::error::ErrorChain;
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
        assert_eq!(cache.load().unwrap().source, Source::Bundled);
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
        fs::write(cache.dir.join(CACHE_FILE), b"damaged").unwrap();
        assert_eq!(cache.load().unwrap().source, Source::Bundled);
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
    async fn the_cache_clock_decides_whether_a_cached_document_is_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let clock = Arc::new(verona_types::time::ManualClock::default());
        let cache = CatalogCache::new(&tmp.path().join("catalog")).with_clock(clock.clone());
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
        let modified = fs::metadata(cache.dir.join(CACHE_FILE))
            .and_then(|m| m.modified())
            .map(Timestamp::from)
            .unwrap();
        clock.set(modified.saturating_add(Duration::from_secs(3599)));
        assert_eq!(fetch().await, Source::Cached);
        clock.set(Timestamp::MAX);
        assert_eq!(fetch().await, Source::Fetched);
        server.verify().await;
    }

    #[tokio::test]
    async fn an_active_refresh_excludes_other_writers_without_blocking_readers() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Arc::new(CatalogCache::new(&tmp.path().join("catalog")));
        let server = MockServer::start().await;
        let http = HttpClient::new(verona_provider::http::HttpConfig::default()).unwrap();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(feed(1))
                    .set_delay(Duration::from_millis(100)),
            )
            .expect(1)
            .mount(&server)
            .await;
        let uri = server.uri();
        let mut first = Box::pin(cache.refresh(&http, &uri, None));
        assert!(futures::future::poll_immediate(&mut first).await.is_none());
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
