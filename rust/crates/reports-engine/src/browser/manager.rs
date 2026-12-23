use std::{
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
    time::Duration,
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use reports_core::TimeSpan;
use tokio::{
    runtime::Handle,
    sync::Notify,
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{Instrument, Span};

use super::BrowserInstance;
use crate::{
    EngineOptions,
    error::EngineError,
    options::Tuning,
    page::IsolatedPage,
    telemetry::{self, Metrics, TELEMETRY_NAME, category::BROWSER_MANAGER, engine_span},
};

/// How long a browser must live to count as one that works. One that dies earlier by itself is a failed
/// launch, or a Chromium that cannot live in this container would be launched again without any pause.
const LEAST_LIFETIME: Duration = Duration::from_secs(10);

/// How long a check may take before the browser counts as failing. The engine is ready while the first page
/// opens, which takes a few hundredths of a second, and not while that hangs.
const CHECK_PATIENCE: Duration = Duration::from_secs(2);

/// Owns the engine's long-lived browser: starts it on first use, replaces it when it crashes,
/// recycles it after a number of conversions or an age, and shuts it down cleanly.
///
/// Every conversion holds a lease on the browser it runs in. A retired browser takes no new leases
/// and closes when its last one ends, so running conversions finish undisturbed while new ones go to
/// its replacement. One browser launches at a time, and everyone who needs it waits for that launch.
///
/// A browser works if it opens pages: what fails later is the document's doing, also when it takes the
/// browser along. A failed launch or page is remembered for the health check until a page opens, and
/// checked again in the background: an engine whose readiness probe fails would otherwise get no
/// conversions, and so no browser, ever again. The same check follows whenever a browser dies.
pub(crate) struct BrowserManager {
    options: Arc<EngineOptions>,
    tuning: Tuning,
    metrics: Arc<Metrics>,
    /// Never held across an await.
    state: Mutex<State>,
    /// Stops launches; cancelled once shutdown has drained.
    stopping: CancellationToken,
    /// Stops the checks; cancelled as soon as shutdown starts.
    checks_stopping: CancellationToken,
    /// Notified when a lease ends.
    released: Notify,
    /// The browsers being closed.
    closing: TaskTracker,
    /// Where work continues that a lease's `Drop` starts, on whatever thread that runs.
    runtime: OnceLock<Handle>,
}

#[derive(Default)]
struct State {
    generation: u32,
    /// The browser new conversions go to.
    current: Option<Entry>,
    /// Browsers that only finish what they are doing.
    retired: Vec<Entry>,
    launch: Option<Launch>,
    /// The task that checks the browser until it works.
    checking: Option<JoinHandle<()>>,
    /// When the attempt under way began.
    attempt_since: Option<Instant>,
    /// Whether something happened since the last check that casts doubt on the browser.
    is_doubtful: bool,
    failure: Option<BrowserFailure>,
    /// How many launches and checks have failed since a browser worked for long enough.
    failed_attempts: u32,
    /// Since when a browser has worked, whichever it was.
    works_since: Option<Instant>,
    idle_since: Option<Instant>,
    idle_timer: Option<JoinHandle<()>>,
    shutdown: Option<Shared<BoxFuture<'static, ()>>>,
}

struct Entry {
    browser: Arc<BrowserInstance>,
    conversions_started: i32,
    in_flight: usize,
    /// Whether it was dead when a conversion returned it, which may be before `terminated` runs.
    died_in_use: bool,
}

type Launch = Shared<BoxFuture<'static, Result<(), EngineError>>>;

/// Why there is no browser that works.
#[derive(Debug, Clone)]
pub(crate) struct BrowserFailure {
    /// Without the engine's own remedy for a missing sandbox, which the health check adds.
    pub(crate) reason: String,
    pub(crate) kind: FailureKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    Launch,
    /// A launch without a usable sandbox.
    Sandbox,
    /// The browser runs, but opens no page.
    Page,
}

/// What the engine knows about its browser right now, for the health check.
#[derive(Debug)]
pub(crate) struct BrowserStatus {
    pub(crate) shutting_down: bool,
    /// The generation and process ID of the browser new conversions go to.
    pub(crate) running: Option<(u32, u32)>,
    pub(crate) failure: Option<BrowserFailure>,
    pub(crate) failed_attempts: u32,
    pub(crate) retrying: bool,
}

/// Why a browser is replaced although it works.
#[derive(Clone, Copy)]
enum Recycle {
    MaxLifetime,
    MaxConversions,
}

/// What the current browser can do for a conversion that asks for it.
enum Offer {
    Lease,
    /// The lease is the browser's last.
    LastLease,
    Expired,
    Dead,
}

impl BrowserManager {
    pub(crate) fn new(
        options: Arc<EngineOptions>,
        tuning: Tuning,
        metrics: Arc<Metrics>,
    ) -> Arc<Self> {
        Arc::new(Self {
            options,
            tuning,
            metrics,
            state: Mutex::default(),
            stopping: CancellationToken::new(),
            checks_stopping: CancellationToken::new(),
            released: Notify::new(),
            closing: TaskTracker::new(),
            runtime: OnceLock::new(),
        })
    }

    pub(crate) fn status(&self) -> BrowserStatus {
        let state = self.lock();
        let is_stuck = |since: Instant| since.elapsed() > CHECK_PATIENCE;
        let stuck = || BrowserFailure {
            reason: "It is still trying.".to_owned(),
            kind: FailureKind::Page,
        };
        BrowserStatus {
            shutting_down: state.shutdown.is_some(),
            running: state
                .current
                .as_ref()
                .filter(|entry| entry.browser.is_alive())
                .map(|entry| (entry.browser.generation(), entry.browser.process_id())),
            failure: state
                .failure
                .clone()
                .or_else(|| state.attempt_since.is_some_and(is_stuck).then(stuck)),
            failed_attempts: state.failures(),
            retrying: state.checking.is_some(),
        }
    }

    /// Opens a page for one conversion, starting a browser first if none is running.
    pub(crate) async fn open_page(
        self: &Arc<Self>,
    ) -> Result<(IsolatedPage, BrowserLease), EngineError> {
        // A browser can die between the lease and the page. No conversion work has started then, so
        // trying once more on a fresh browser is safe.
        let mut retried = false;
        loop {
            let lease = self.acquire(true).await?;
            Span::current().record(
                "atli.reports.browser.generation",
                i64::from(lease.browser.generation()),
            );
            match lease.browser.create_page().await {
                Ok(page) => {
                    lease.browser.serves();
                    self.works(lease.browser.generation());
                    return Ok((page, lease));
                }
                Err(error)
                    if !retried && error.is_browser_unavailable() && !lease.browser.is_alive() =>
                {
                    retried = true;
                }
                Err(error) => {
                    self.page_failed(&lease.browser, &error);
                    return Err(error);
                }
            }
        }
    }

    /// Starts the browser now, if it is not running yet. Whether it opens a page is found out in the
    /// background.
    pub(crate) async fn warm_up(self: &Arc<Self>) -> Result<(), EngineError> {
        let lease = self.acquire(false).await?;
        self.check_soon();
        drop(lease);
        Ok(())
    }

    /// Finds out in the background whether a browser runs and opens a page, and if not, goes on until one
    /// does. For whenever there is reason to doubt it.
    pub(crate) fn check_soon(self: &Arc<Self>) {
        let mut state = self.lock();
        state.is_doubtful = true;
        self.start_checking(&mut state);
    }

    /// Stops accepting conversions, waits for running ones, then closes every browser. Later calls
    /// wait for the first, which runs to its end even if its caller goes away.
    pub(crate) async fn shut_down(self: &Arc<Self>) {
        let shutdown = {
            let mut state = self.lock();
            state
                .shutdown
                .get_or_insert_with(|| {
                    let task = tokio::spawn(Arc::clone(self).shut_down_core());
                    async move { drop(task.await) }.boxed().shared()
                })
                .clone()
        };
        shutdown.await;
    }

    async fn acquire(
        self: &Arc<Self>,
        count_conversion: bool,
    ) -> Result<BrowserLease, EngineError> {
        self.runtime.get_or_init(Handle::current);
        let mut deaths = 0;
        loop {
            let (step, recycled) = self.try_acquire(count_conversion, &mut deaths);
            if let Some((generation, reason)) = recycled {
                self.report_recycling(generation, reason);
            }
            match step? {
                Ok(lease) => return Ok(lease),
                Err(launch) => launch.await?,
            }
        }
    }

    /// Leases the current browser, or returns the launch to wait for. Also returns the browser this
    /// recycled, if any.
    #[expect(
        clippy::type_complexity,
        reason = "one caller, which takes it apart at once"
    )]
    fn try_acquire(
        self: &Arc<Self>,
        count_conversion: bool,
        deaths: &mut u32,
    ) -> (
        Result<Result<BrowserLease, Launch>, EngineError>,
        Option<(u32, Recycle)>,
    ) {
        let mut state = self.lock();
        if state.shutdown.is_some() {
            return (Err(EngineError::SHUTTING_DOWN), None);
        }
        let mut recycled = None;
        if let Some(entry) = &mut state.current {
            let browser = Arc::clone(&entry.browser);
            let generation = browser.generation();
            let offer = self.offer(entry, count_conversion);
            if matches!(offer, Offer::Lease | Offer::LastLease) {
                entry.in_flight += 1;
                if matches!(offer, Offer::LastLease) {
                    // Retire it now, so its replacement launches while its last work drains.
                    recycled = Some((generation, Recycle::MaxConversions));
                    self.retire_current(&mut state);
                    if state.launch.is_none() {
                        // Nobody waits for this launch yet, so it traces on its own.
                        state.launch = Some(self.launch(&mut state.generation, Span::none()));
                    }
                }
                let lease = BrowserLease {
                    manager: Arc::clone(self),
                    browser,
                    is_conversions: count_conversion,
                };
                return (Ok(Ok(lease)), recycled);
            }

            self.retire_current(&mut state);
            if matches!(offer, Offer::Expired) {
                recycled = Some((generation, Recycle::MaxLifetime));
            } else {
                *deaths += 1;
                if *deaths == 2 {
                    let error = EngineError::unavailable(
                        "The browser keeps exiting right after it starts.",
                    );
                    self.failed(&mut state, FailureKind::Launch, error.to_string());
                    return (Err(error), None);
                }
            }
        }

        let State {
            launch, generation, ..
        } = &mut *state;
        let launch = launch
            .get_or_insert_with(|| self.launch(generation, Span::current()))
            .clone();
        (Ok(Err(launch)), recycled)
    }

    fn offer(&self, entry: &mut Entry, count_conversion: bool) -> Offer {
        let options = &self.options.browser;
        if !entry.browser.is_alive() {
            return Offer::Dead;
        }
        if options
            .max_process_lifetime
            .limit()
            .is_some_and(|lifetime| entry.browser.started().elapsed() >= lifetime)
        {
            return Offer::Expired;
        }
        if count_conversion {
            entry.conversions_started += 1;
            let max = options.max_conversions_per_process;
            if max > 0 && entry.conversions_started >= max {
                return Offer::LastLease;
            }
        }
        Offer::Lease
    }

    fn report_recycling(&self, generation: u32, reason: Recycle) {
        let (reason, description) = match reason {
            Recycle::MaxLifetime => ("max_lifetime", "it reached its maximum lifetime"),
            Recycle::MaxConversions => (
                "max_conversions",
                "it served its maximum number of conversions",
            ),
        };
        tracing::info!(
            target: BROWSER_MANAGER,
            event_id = 302,
            "Recycling browser {generation} because {description}"
        );
        tracing::info!(
            target: TELEMETRY_NAME,
            {
                "atli.reports.browser.generation" = i64::from(generation),
                "atli.reports.browser.recycle.reason" = reason,
            },
            "atli.reports.browser.recycle"
        );
        self.metrics.browser_recycled(reason);
    }

    /// Takes the current browser out of service; it closes once nothing runs on it.
    fn retire_current(self: &Arc<Self>, state: &mut State) {
        if let Some(entry) = state.current.take() {
            if entry.in_flight == 0 {
                self.close(entry.browser);
            } else {
                state.retired.push(entry);
            }
        }
    }

    fn release(self: &Arc<Self>, generation: u32, is_conversions: bool) {
        let mut state = self.lock();
        let is = |entry: &Entry| entry.browser.generation() == generation;
        if let Some(entry) = state.current.as_mut().filter(|entry| is(entry)) {
            entry.in_flight -= 1;
            entry.died_in_use |= is_conversions && !entry.browser.is_alive();
            let (browser, is_idle) = (Arc::clone(&entry.browser), entry.in_flight == 0);
            if is_conversions
                && state.shutdown.is_none()
                && let Some(runtime) = self.runtime.get()
            {
                let _runtime = runtime.enter();
                browser.prepare();
            }
            if is_idle {
                self.schedule_idle_close(&mut state);
            }
        } else if let Some(index) = state.retired.iter().position(is) {
            state.retired[index].in_flight -= 1;
            if state.retired[index].in_flight == 0 {
                let entry = state.retired.swap_remove(index);
                self.close(entry.browser);
            }
        }
        // A browser that crashed is in neither place: it has been closed already.
        drop(state);
        self.released.notify_waiters();
    }

    /// Prepares the next page while a conversion still has its own.
    fn prepare(&self, generation: u32) {
        let state = self.lock();
        if state.shutdown.is_none()
            && let Some(entry) = &state.current
            && entry.browser.generation() == generation
            && let Some(runtime) = self.runtime.get()
        {
            let _runtime = runtime.enter();
            entry.browser.prepare();
        }
    }

    fn schedule_idle_close(self: &Arc<Self>, state: &mut State) {
        let Some(idle_timeout) = self.options.browser.idle_timeout.limit() else {
            return;
        };
        if state.shutdown.is_some() {
            return;
        }
        let now = Instant::now();
        state.idle_since = Some(now);
        // The timer that is already running looks at `idle_since` when it fires.
        if state.idle_timer.is_none() {
            let timer = close_when_idle(Arc::downgrade(self), now, idle_timeout);
            state.idle_timer = self.runtime.get().map(|runtime| runtime.spawn(timer));
        }
    }

    /// Closes the current browser if it has been idle for long enough. Otherwise returns when to look
    /// again, or `None` if the next release starts a new idle period.
    fn close_if_idle(self: &Arc<Self>, idle_timeout: Duration) -> Option<Instant> {
        let mut state = self.lock();
        let idle_until = state.idle_since.map(|since| since + idle_timeout);
        let idle = state
            .current
            .as_ref()
            .filter(|entry| entry.in_flight == 0)
            .map(|entry| entry.browser.generation());
        if let (Some(_), Some(until)) = (idle, idle_until)
            && state.shutdown.is_none()
            && until > Instant::now()
        {
            return Some(until);
        }
        state.idle_timer = None;
        let generation = idle.filter(|_| state.shutdown.is_none())?;
        self.retire_current(&mut state);
        drop(state);
        tracing::info!(
            target: BROWSER_MANAGER,
            event_id = 308,
            "Closing browser {generation}: no conversions for {}",
            self.options.browser.idle_timeout
        );
        None
    }

    /// Starts launching a browser in a task, so that nobody who waits for it can interrupt it.
    fn launch(self: &Arc<Self>, last_generation: &mut u32, parent: Span) -> Launch {
        *last_generation += 1;
        let manager = Arc::clone(self);
        let task = self
            .runtime
            .get_or_init(Handle::current)
            .spawn(manager.launch_core(*last_generation, parent));
        async move {
            task.await
                .unwrap_or_else(|error| Err(EngineError::Unexpected(error.to_string())))
        }
        .boxed()
        .shared()
    }

    async fn launch_core(
        self: Arc<Self>,
        generation: u32,
        parent: Span,
    ) -> Result<(), EngineError> {
        // Taking the lock also waits until the caller has stored this launch.
        let attempt = self.lock().failures() + 1;
        // A child of the conversion whose page needed the browser; a trace of its own otherwise.
        let span = engine_span!(
            parent: parent.id(),
            "atli.reports.browser.launch",
            "error.type" = tracing::field::Empty,
            atli.reports.browser.generation = i64::from(generation),
            atli.reports.browser.launch.attempt = i64::from(attempt),
            atli.reports.browser.pid = tracing::field::Empty,
        );
        drop(parent);

        let started = Instant::now();
        let launched =
            BrowserInstance::launch(&self.options, self.tuning, generation, &self.stopping)
                .instrument(span.clone())
                .await;
        self.metrics.launch_finished(
            started.elapsed(),
            if launched.is_ok() { "success" } else { "error" },
        );
        match launched {
            Ok(browser) => {
                span.record("atli.reports.browser.pid", i64::from(browser.process_id()));
                self.launched(Arc::new(browser), &span)
            }
            Err(error) => {
                fail_launch(&span, &error);
                telemetry::exception(&span, &error);
                tracing::error!(
                    target: BROWSER_MANAGER,
                    parent: &span,
                    event_id = 301,
                    exception = %error,
                    "Browser {generation} failed to start (attempt {attempt})"
                );
                Err(self.launch_failed(error))
            }
        }
    }

    fn launched(
        self: &Arc<Self>,
        browser: Arc<BrowserInstance>,
        span: &Span,
    ) -> Result<(), EngineError> {
        let generation = browser.generation();
        {
            let mut state = self.lock();
            state.launch = None;
            if state.shutdown.is_some() {
                self.close(browser);
                drop(state);
                fail_launch(span, &EngineError::SHUTTING_DOWN);
                return Err(EngineError::SHUTTING_DOWN);
            }
            let terminated = browser.terminated();
            let manager = Arc::downgrade(self);
            tokio::spawn(async move {
                terminated.await;
                if let Some(manager) = manager.upgrade() {
                    manager.terminated(generation);
                }
            });
            state.current = Some(Entry {
                browser,
                conversions_started: 0,
                in_flight: 0,
                died_in_use: false,
            });
            // Perhaps nobody uses it, and the timer still counts from the last use of the one before it.
            self.schedule_idle_close(&mut state);
        }
        self.metrics.browser_launched();
        Ok(())
    }

    /// Notes that a browser has opened a page.
    fn works(&self, generation: u32) {
        let failed_attempts = {
            let mut state = self.lock();
            let is_current = |entry: &Entry| entry.browser.generation() == generation;
            // An old browser says nothing about the one that new conversions go to.
            if !state.current.as_ref().is_some_and(is_current) {
                return;
            }
            state.works_since.get_or_insert_with(Instant::now);
            if state.failure.take().is_none() {
                return;
            }
            state.failed_attempts
        };
        tracing::info!(
            target: BROWSER_MANAGER,
            event_id = 310,
            "Browser {generation} works after {failed_attempts} failed attempt(s); the engine can convert again"
        );
    }

    /// Notes that `browser` opened no page.
    fn page_failed(self: &Arc<Self>, browser: &BrowserInstance, error: &EngineError) {
        let mut state = self.lock();
        let is_current = |entry: &Entry| entry.browser.generation() == browser.generation();
        let is_its_own_fault = if browser.is_alive() {
            // An old browser says nothing about the one that new conversions go to.
            state.current.as_ref().is_some_and(is_current)
        } else {
            // Perhaps a document killed it. One that never got as far as a document has only itself to blame.
            !browser.has_served()
        };
        if is_its_own_fault {
            self.failed(&mut state, FailureKind::Page, error.to_string());
        } else {
            state.is_doubtful = true;
            self.start_checking(&mut state);
        }
    }

    fn failed(self: &Arc<Self>, state: &mut State, kind: FailureKind, reason: String) {
        // What fails while the engine shuts down says nothing about the browser.
        if state.shutdown.is_none() {
            let worked = state.works_since.take();
            if worked.is_some_and(|since| since.elapsed() >= LEAST_LIFETIME) {
                state.failed_attempts = 0;
            }
            state.failed_attempts += 1;
            state.failure = Some(BrowserFailure { reason, kind });
            self.metrics.browser_failed(match kind {
                FailureKind::Launch => "launch",
                FailureKind::Sandbox => "sandbox",
                FailureKind::Page => "page",
            });
            self.start_checking(state);
        }
    }

    /// Remembers the failure and returns what those who waited for the launch are told.
    fn launch_failed(self: &Arc<Self>, error: EngineError) -> EngineError {
        // Only shutdown cancels a launch.
        let failure = match error {
            EngineError::Canceled => EngineError::SHUTTING_DOWN,
            error if error.is_browser_unavailable() => error,
            error => EngineError::unavailable(format!("The browser could not be started: {error}")),
        };
        let mut state = self.lock();
        state.launch = None;
        let (kind, reason) = match &failure {
            EngineError::SandboxUnavailable { detail } => (FailureKind::Sandbox, detail.clone()),
            failure => (FailureKind::Launch, failure.to_string()),
        };
        self.failed(&mut state, kind, reason);
        failure
    }

    fn start_checking(self: &Arc<Self>, state: &mut State) {
        if state.checking.is_none()
            && state.shutdown.is_none()
            && let Some(runtime) = self.runtime.get()
        {
            state.checking = Some(runtime.spawn(Arc::clone(self).check()));
        }
    }

    /// Checks the browser until it works or shutdown starts.
    async fn check(self: Arc<Self>) {
        let stopping = self.checks_stopping.clone();
        tokio::select! {
            biased;
            () = stopping.cancelled() => self.lock().checking = None,
            () = self.check_until_it_works() => {}
        }
    }

    async fn check_until_it_works(self: &Arc<Self>) {
        while let Some(failed_attempts) = self.needs_check() {
            if failed_attempts > 0 {
                let delay = self.retry_delay(failed_attempts);
                tracing::info!(
                    target: BROWSER_MANAGER,
                    event_id = 309,
                    "Trying the browser again in {delay} (attempt {})",
                    failed_attempts + 1
                );
                sleep(delay.limit().unwrap_or(Duration::MAX)).await;
                // A conversion may have found it working in the meantime.
                if self.needs_check().is_none() {
                    return;
                }
            }
            {
                let mut state = self.lock();
                state.is_doubtful = false;
                state.attempt_since = Some(Instant::now());
            }
            self.check_once(failed_attempts > 0).await;
            self.lock().attempt_since = None;
        }
    }

    /// The first delay, doubled by every failure after the first.
    fn retry_delay(&self, failed_attempts: u32) -> TimeSpan {
        let (first, longest) = (
            self.tuning.launch_retry_delay.ticks(),
            self.tuning.max_launch_retry_delay.ticks(),
        );
        let factor = 1_i64
            .checked_shl(failed_attempts.saturating_sub(1))
            .filter(|factor| *factor > 0)
            .unwrap_or(i64::MAX);
        TimeSpan::from_ticks(first.saturating_mul(factor).min(longest))
    }

    /// The number of failed attempts so far, or `None` when there is nothing left to check. The task ends in
    /// the same lock that decides it, so whatever happens afterwards starts a new one.
    fn needs_check(&self) -> Option<u32> {
        let mut state = self.lock();
        if state.shutdown.is_none() && (state.is_doubtful || state.failure.is_some()) {
            return Some(state.failures());
        }
        state.checking = None;
        None
    }

    /// Launches the browser if none runs, and has it open a page. One that fails `again` is replaced.
    async fn check_once(self: &Arc<Self>, again: bool) {
        // A launch already under way is waited for, not duplicated. One that fails has noted and logged why.
        let Ok(lease) = self.acquire(false).await else {
            return;
        };
        let generation = lease.browser.generation();
        match lease.browser.check().await {
            Ok(()) => self.works(generation),
            // One that has died is replaced by the next attempt anyway.
            Err(error) => {
                self.page_failed(&lease.browser, &error);
                let mut state = self.lock();
                let is_current = |entry: &Entry| entry.browser.generation() == generation;
                if again && state.current.as_ref().is_some_and(is_current) {
                    self.retire_current(&mut state);
                }
            }
        }
    }

    /// Cleans up after a browser that exited or disconnected on its own.
    fn terminated(self: &Arc<Self>, generation: u32) {
        let browser = {
            let mut state = self.lock();
            let is = |entry: &Entry| entry.browser.generation() == generation;
            let entry = match state.retired.iter().position(is) {
                Some(index) => Some(state.retired.swap_remove(index)),
                None => state.current.take_if(|entry| is(entry)),
            };
            // Otherwise the engine closed it.
            let Some(entry) = entry else { return };
            let lifetime = entry.browser.started().elapsed();
            let was_in_use = entry.in_flight > 0 || entry.died_in_use;
            if !was_in_use && lifetime < LEAST_LIFETIME {
                // It had nothing to do, so no document killed it.
                let reason = format!(
                    "It exited {:.1}s after it had started.",
                    lifetime.as_secs_f64()
                );
                self.failed(&mut state, FailureKind::Launch, reason);
            } else {
                // Whatever killed it, the next one has to work.
                state.is_doubtful = true;
                self.start_checking(&mut state);
            }
            // Conversions still running on it fail on their own as the connection closes. Kill
            // whatever is left of the process right away.
            self.close(Arc::clone(&entry.browser));
            entry.browser
        };
        tracing::warn!(
            target: BROWSER_MANAGER,
            event_id = 303,
            "Browser {generation} (process {}) exited or disconnected unexpectedly; a new one starts",
            browser.process_id()
        );
        self.metrics.browser_crashed();
        self.released.notify_waiters();
    }

    /// Closes a browser that is in neither `current` nor `retired` any more.
    fn close(&self, browser: Arc<BrowserInstance>) {
        let Some(runtime) = self.runtime.get() else {
            return;
        };
        let (generation, process_id) = (browser.generation(), browser.process_id());
        let disposed = runtime.spawn(async move { browser.dispose().await });
        self.closing.spawn_on(
            async move {
                match disposed.await {
                    Ok(()) => tracing::info!(
                        target: BROWSER_MANAGER,
                        event_id = 304,
                        "Browser {generation} (process {process_id}) closed"
                    ),
                    Err(error) => tracing::warn!(
                        target: BROWSER_MANAGER,
                        event_id = 305,
                        exception = %error,
                        "Closing browser {generation} failed"
                    ),
                }
            },
            runtime,
        );
    }

    async fn shut_down_core(self: Arc<Self>) {
        // Nothing may start a browser from now on.
        self.checks_stopping.cancel();
        let checking = self.lock().checking.take();
        if let Some(checking) = checking {
            drop(checking.await);
        }

        let drain = self.options.browser.shutdown_timeout.limit();
        if timeout(drain.unwrap_or(Duration::MAX), self.drained())
            .await
            .is_err()
        {
            tracing::warn!(
                target: BROWSER_MANAGER,
                event_id = 306,
                "Shutdown stopped waiting for {} running conversion(s); closing the browser",
                self.lock().in_flight()
            );
        }

        self.stopping.cancel();
        let launch = {
            let mut state = self.lock();
            if let Some(timer) = state.idle_timer.take() {
                timer.abort();
            }
            state.launch.clone()
        };
        if let Some(launch) = launch {
            // A launch that finishes now closes its own browser, because shutdown has started.
            let _ = launch.await;
        }

        {
            let mut state = self.lock();
            let current = state.current.take();
            for entry in state.retired.drain(..).chain(current) {
                self.close(entry.browser);
            }
        }
        self.closing.close();
        self.closing.wait().await;
    }

    /// Completes when no conversion holds a browser.
    async fn drained(&self) {
        loop {
            let mut released = std::pin::pin!(self.released.notified());
            released.as_mut().enable();
            if self.lock().in_flight() == 0 {
                return;
            }
            released.await;
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// How many attempts in a row have failed, if the last one did.
    fn failures(&self) -> u32 {
        self.failure.as_ref().map_or(0, |_| self.failed_attempts)
    }

    fn in_flight(&self) -> usize {
        self.current
            .iter()
            .chain(&self.retired)
            .map(|entry| entry.in_flight)
            .sum()
    }
}

fn fail_launch(span: &Span, error: &EngineError) {
    span.record("error.type", error.type_name());
    telemetry::failed(span, &error.to_string());
}

async fn close_when_idle(manager: Weak<BrowserManager>, since: Instant, idle_timeout: Duration) {
    let mut look_at = Some(since + idle_timeout);
    while let Some(at) = look_at {
        sleep_until(at).await;
        look_at = manager
            .upgrade()
            .and_then(|manager| manager.close_if_idle(idle_timeout));
    }
}

/// The hold of a conversion or a check on the browser it runs in; dropping it releases it.
pub(crate) struct BrowserLease {
    manager: Arc<BrowserManager>,
    browser: Arc<BrowserInstance>,
    /// The end of a conversion is the time to open the next one's page.
    is_conversions: bool,
}

impl BrowserLease {
    /// Opens the next conversion's page now, not when this lease ends. Worth it while this one's page only waits.
    pub(crate) fn prepare_next(&self) {
        self.manager.prepare(self.browser.generation());
    }
}

impl Drop for BrowserLease {
    fn drop(&mut self) {
        self.manager
            .release(self.browser.generation(), self.is_conversions);
    }
}

#[cfg(test)]
impl BrowserManager {
    pub(crate) fn current(&self) -> Option<Arc<BrowserInstance>> {
        let state = self.lock();
        state
            .current
            .as_ref()
            .map(|entry| Arc::clone(&entry.browser))
    }

    /// The number of browsers launched so far.
    pub(crate) fn launches(&self) -> u32 {
        self.lock().generation
    }

    pub(crate) fn leases(&self) -> usize {
        self.lock().in_flight()
    }
}
