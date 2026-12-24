//! Repeated fit measurements of immutable entries (#639).

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use verona_content::item::{Item, Role};
use verona_core::{
    prepare::{ContextFit, NoHooks, PrepareHooks, RequestPreamble, entry_source},
    session::{Session, SessionEnv},
};
use verona_model::pressure::PressureThresholds;
use verona_provider::{
    adapter::{AdapterInfo, Capabilities, LoweredRequest, SourceMap},
    request::{CanonicalRequest, RequestItem},
};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_tokens::estimator::{Precision, TokenEstimate, TokenEstimator, TokenizerFamily};

#[derive(Debug)]
struct Counting {
    family: TokenizerFamily,
    calls: AtomicUsize,
}

impl TokenEstimator for Counting {
    fn family(&self) -> &TokenizerFamily {
        &self.family
    }

    fn count_text(&self, text: &str) -> TokenEstimate {
        self.calls.fetch_add(1, Ordering::SeqCst);
        TokenEstimate::new(text.chars().count() as u64, Precision::Offline)
    }
}

#[test]
fn repeated_fit_of_an_unchanged_request_reuses_the_entry_count() {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut session = Session::create(env).unwrap();
    session.start_epoch(&RequestPreamble::default()).unwrap();
    let item = Item::text(Role::User, "synthetic fixture text");
    session.receive_user_message(&item).unwrap();
    let path = session.state().context.head().unwrap();
    let mut request = CanonicalRequest::new("fixture-model");
    request.items.push(RequestItem::new(
        entry_source(path.head_id().unwrap()),
        item,
    ));

    let estimator = Counting {
        family: TokenizerFamily::new("fixture"),
        calls: AtomicUsize::new(0),
    };
    let lowered = LoweredRequest::new(
        AdapterInfo::new("fixture", "1"),
        request.model.clone(),
        Vec::new(),
        SourceMap::new(),
    );
    let fit = ContextFit::new(&estimator, PressureThresholds::new(1000, 2000).unwrap());
    let measure = || {
        fit.check_fit(path, &request, &lowered, &Capabilities::default())
            .unwrap();
        fit.measurement().unwrap()
    };
    let first = measure();
    let initial = estimator.calls.load(Ordering::SeqCst);
    assert_eq!(initial, 1);
    assert_eq!(measure(), first);
    assert_eq!(
        estimator.calls.load(Ordering::SeqCst),
        initial,
        "the same immutable entry was counted again on the second fit check"
    );

    let fit = fit.with_placement(NoHooks);
    request.items.push(request.items[0].clone());
    fit.check_fit(path, &request, &lowered, &Capabilities::default())
        .unwrap();
    assert!(fit.measurement().unwrap().estimated_tokens > first.estimated_tokens);
    assert_eq!(estimator.calls.load(Ordering::SeqCst), initial);

    // A projection can change while its entry identity stays the same.
    request.items[1].item = Item::text(Role::User, "a different rendering");
    fit.check_fit(path, &request, &lowered, &Capabilities::default())
        .unwrap();
    assert_eq!(estimator.calls.load(Ordering::SeqCst), initial + 1);

    let fresh = ContextFit::new(&estimator, PressureThresholds::new(1000, 2000).unwrap());
    fresh
        .check_fit(path, &request, &lowered, &Capabilities::default())
        .unwrap();
    assert_eq!(estimator.calls.load(Ordering::SeqCst), initial + 3);
    assert_eq!(fresh.measurement(), fit.measurement());
}
