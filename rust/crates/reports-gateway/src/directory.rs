use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use reports_core::BoxFuture;
use reports_hosting::{RendererRecord, RendererRecordStore, StoreError};

use crate::shared::{Clock, Defer, Shared, lock};

/// How long a tenant without a record stays without one before the store is asked again.
const MISSING_RECORD_DURATION: Duration = Duration::from_secs(5);

/// Bounds one store call, which must not hang even when every request waiting for it gave up.
const STORE_TIMEOUT: Duration = Duration::from_secs(30);

/// How often expired answers are cleared out. Callers with a prefix can name any number of tenants.
const SWEEP_INTERVAL: Duration = Duration::from_mins(1);

/// How long an expired record is kept, so that refreshing it does not count as a new tenant's
/// lookup (see [`RendererDirectory::is_known`]).
const KNOWN_RECORD_RETENTION: Duration = Duration::from_mins(10);

/// A lookup's answer: the tenant's record, if it has one.
pub(crate) type Lookup = Result<Option<Arc<RendererRecord>>, StoreError>;

/// Looks up renderer records, reusing a found one for `Records:CacheDuration` and a missing one for
/// a few seconds. Concurrent lookups for a tenant share one store call. Failures are not cached.
///
/// A replaced record is noticed when the cached one expires, or sooner: the gateway evicts a record
/// whose renderer rejected its credential, could not be reached, or no longer exists. A lookup that
/// finishes after a later one, or after an eviction, never replaces the later one's answer, since it
/// may have read the store before the change.
pub(crate) struct RendererDirectory {
    store: Arc<dyn RendererRecordStore>,
    cache_duration: Duration,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    entries: HashMap<Arc<str>, Entry>,
    loads: HashMap<Arc<str>, Load>,
    /// Numbers lookups and evictions in the order they start.
    last_number: u64,
    next_sweep: Duration,
}

struct Entry {
    answer: Answer,
    expires_at: Duration,
    /// The lookup or eviction that made the entry.
    number: u64,
}

enum Answer {
    Record(Arc<RendererRecord>),
    Missing,
    /// Answers nothing; keeps the lookups that started before it from being cached.
    Evicted,
}

struct Load {
    number: u64,
    result: Shared<Lookup>,
}

impl State {
    /// Stores an entry unless a later lookup or eviction already did.
    fn put(&mut self, tenant_id: &Arc<str>, entry: Entry) {
        let newer = |cached: &Entry| cached.number > entry.number;
        if !self.entries.get(tenant_id).is_some_and(newer) {
            self.entries.insert(tenant_id.clone(), entry);
        }
    }

    fn evict(&mut self, tenant_id: &Arc<str>, now: Duration) {
        self.last_number += 1;
        let marker = Entry {
            answer: Answer::Evicted,
            // Outlasts the store calls it must outrank.
            expires_at: now + STORE_TIMEOUT,
            number: self.last_number,
        };
        self.put(tenant_id, marker);
        self.loads.remove(tenant_id);
    }

    fn sweep(&mut self, now: Duration) {
        if now < self.next_sweep {
            return;
        }
        self.next_sweep = now + SWEEP_INTERVAL;
        self.entries.retain(|_, entry| {
            let kept = match entry.answer {
                Answer::Record(_) => KNOWN_RECORD_RETENTION,
                Answer::Missing | Answer::Evicted => Duration::ZERO,
            };
            now < entry.expires_at + kept
        });
    }
}

impl RendererDirectory {
    pub(crate) fn new(
        store: Arc<dyn RendererRecordStore>,
        cache_duration: Duration,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            cache_duration,
            clock,
            state: Mutex::default(),
        })
    }

    /// The tenant's record, cached or from the store. Dropping the future stops only this wait.
    pub(crate) async fn get(self: &Arc<Self>, tenant_id: &Arc<str>) -> Lookup {
        let load = {
            let mut state = lock(&self.state);
            let now = self.clock.now();
            if let Some(entry) = state.entries.get(tenant_id)
                && now < entry.expires_at
            {
                match &entry.answer {
                    Answer::Record(record) => return Ok(Some(record.clone())),
                    Answer::Missing => return Ok(None),
                    Answer::Evicted => {}
                }
            }
            match state.loads.get(tenant_id) {
                Some(load) => load.result.clone(),
                None => self.start_load(&mut state, tenant_id),
            }
        };
        wait(load).await
    }

    /// Reads the record from the store again, past the cached answer and any lookup already in
    /// flight, which may have started before the record was written.
    pub(crate) async fn reload(self: &Arc<Self>, tenant_id: &Arc<str>) -> Lookup {
        let load = {
            let mut state = lock(&self.state);
            state.evict(tenant_id, self.clock.now());
            self.start_load(&mut state, tenant_id)
        };
        wait(load).await
    }

    /// Whether looking the tenant up costs its caller none of its budget for new tenants: an answer
    /// is cached, a lookup is in flight, or its last answer was a record. Refreshing a tenant that
    /// had a renderer reads the store, but such tenants are as many as renderers, unlike the IDs a
    /// caller can make up.
    pub(crate) fn is_known(&self, tenant_id: &str) -> bool {
        let state = lock(&self.state);
        state.loads.contains_key(tenant_id)
            || state
                .entries
                .get(tenant_id)
                .is_some_and(|entry| match entry.answer {
                    Answer::Record(_) => true,
                    Answer::Missing => self.clock.now() < entry.expires_at,
                    Answer::Evicted => false,
                })
    }

    /// Forgets `record` if it is still the tenant's cached one. A record loaded since stays.
    pub(crate) fn evict_record(&self, tenant_id: &str, record: &Arc<RendererRecord>) {
        let mut state = lock(&self.state);
        if let Some(entry) = state.entries.get(tenant_id)
            && let Answer::Record(cached) = &entry.answer
            && Arc::ptr_eq(cached, record)
        {
            state.entries.remove(tenant_id);
        }
    }

    /// Forgets the tenant's cached answer after its renderer was deleted. No lookup already started
    /// is cached or joined any more.
    pub(crate) fn evict(&self, tenant_id: &Arc<str>) {
        lock(&self.state).evict(tenant_id, self.clock.now());
    }

    fn start_load(self: &Arc<Self>, state: &mut State, tenant_id: &Arc<str>) -> Shared<Lookup> {
        state.last_number += 1;
        let number = state.last_number;
        let result = Shared::start(self.clone().load(tenant_id.clone(), number));
        state.loads.insert(
            tenant_id.clone(),
            Load {
                number,
                result: result.clone(),
            },
        );
        result
    }

    async fn load(self: Arc<Self>, tenant_id: Arc<str>, number: u64) -> Lookup {
        let _finished = Defer(|| {
            let mut state = lock(&self.state);
            // Only this lookup: a reload may have taken its place.
            if state
                .loads
                .get(&tenant_id)
                .is_some_and(|load| load.number == number)
            {
                state.loads.remove(&tenant_id);
            }
        });
        let record = tokio::time::timeout(STORE_TIMEOUT, self.store.get(&tenant_id))
            .await
            .unwrap_or(Err(StoreError::Timeout))?
            .map(Arc::new);
        let lifetime = match record {
            Some(_) => self.cache_duration,
            None => self.cache_duration.min(MISSING_RECORD_DURATION),
        };
        let now = self.clock.now();
        let mut state = lock(&self.state);
        if !lifetime.is_zero() {
            let entry = Entry {
                answer: record.clone().map_or(Answer::Missing, Answer::Record),
                expires_at: now + lifetime,
                number,
            };
            state.put(&tenant_id, entry);
        }
        state.sweep(now);
        Ok(record)
    }
}

async fn wait(load: Shared<Lookup>) -> Lookup {
    load.wait()
        .await
        .unwrap_or_else(|| Err(StoreError::Io("The record lookup failed.".into())))
}

/// `Records:Store=Configuration`: the renderers listed in the gateway's own settings.
pub(crate) struct ConfigurationStore(pub(crate) Vec<Arc<RendererRecord>>);

impl RendererRecordStore for ConfigurationStore {
    fn get<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RendererRecord>, StoreError>> {
        let record = self.0.iter().find(|record| record.tenant_id == tenant_id);
        Box::pin(std::future::ready(Ok(record.map(|r| (**r).clone()))))
    }
}
