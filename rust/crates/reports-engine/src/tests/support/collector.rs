use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, LazyLock, Mutex},
};

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber::DefaultGuard,
};
use tracing_subscriber::{
    Layer, Registry,
    layer::{Context, SubscriberExt},
    registry::LookupSpan,
};

use crate::TELEMETRY_NAME;

/// Collects the engine's spans and events on the current thread, where a `#[tokio::test]` runs all
/// its tasks.
#[derive(Clone, Default)]
pub(crate) struct Collector(Arc<Mutex<Vec<Recorded>>>);

/// A span, or an event with its message as its name.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub(crate) name: String,
    pub(crate) target: &'static str,
    pub(crate) level: Level,
    pub(crate) fields: BTreeMap<&'static str, String>,
    /// The span's own ID; `None` for an event.
    pub(crate) id: Option<u64>,
    pub(crate) parent: Option<u64>,
    pub(crate) closed: bool,
}

impl Recorded {
    #[track_caller]
    pub(crate) fn field(&self, name: &str) -> &str {
        self.fields
            .get(name)
            .unwrap_or_else(|| panic!("{} has no {name}: {:?}", self.name, self.fields))
    }

    pub(crate) fn has_failed(&self) -> bool {
        self.fields.get("otel.status_code").map(String::as_str) == Some("ERROR")
    }
}

impl Collector {
    /// Starts collecting until the guard is dropped.
    pub(crate) fn install() -> (Self, DefaultGuard) {
        // With only one registered dispatcher, tracing caches the interest of the thread
        // that first uses a callsite. A test without a collector can then silence that
        // event for a concurrent test. Register its no-op subscriber too, without
        // changing the global default or sharing the events between tests.
        static UNOBSERVED: LazyLock<tracing::Dispatch> =
            LazyLock::new(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
        LazyLock::force(&UNOBSERVED);
        let collector = Self::default();
        let guard = tracing::subscriber::set_default(Registry::default().with(collector.clone()));
        (collector, guard)
    }

    pub(crate) fn all(&self) -> Vec<Recorded> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn spans(&self, name: &str) -> Vec<Recorded> {
        self.all()
            .into_iter()
            .filter(|span| span.id.is_some() && span.name == name)
            .collect()
    }

    #[track_caller]
    pub(crate) fn span(&self, name: &str) -> Recorded {
        let mut spans = self.spans(name);
        assert_eq!(spans.len(), 1, "{name}: {spans:?}");
        spans.remove(0)
    }

    pub(crate) fn children(&self, parent: &Recorded) -> Vec<String> {
        self.all()
            .into_iter()
            .filter(|span| span.id.is_some() && span.parent == parent.id)
            .map(|span| span.name)
            .collect()
    }

    /// The events recorded in `span`.
    pub(crate) fn events_in(&self, span: &Recorded) -> Vec<Recorded> {
        self.all()
            .into_iter()
            .filter(|event| event.id.is_none() && event.parent == span.id)
            .collect()
    }

    /// The log events with a .NET event ID.
    pub(crate) fn logs(&self, event_id: u32) -> Vec<Recorded> {
        self.all()
            .into_iter()
            .filter(|event| event.fields.get("event_id") == Some(&event_id.to_string()))
            .collect()
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Collector {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, context: Context<'_, S>) {
        let metadata = attributes.metadata();
        let mut span = Recorded {
            name: metadata.name().to_owned(),
            target: metadata.target(),
            level: *metadata.level(),
            fields: BTreeMap::new(),
            id: Some(id.into_u64()),
            parent: context
                .span(id)
                .and_then(|span| span.parent())
                .map(|parent| parent.id().into_u64()),
            closed: false,
        };
        attributes.record(&mut Fields(&mut span));
        self.0.lock().unwrap().push(span);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, _: Context<'_, S>) {
        self.update(id, |span| values.record(&mut Fields(span)));
    }

    fn on_event(&self, event: &Event<'_>, context: Context<'_, S>) {
        let metadata = event.metadata();
        let mut recorded = Recorded {
            name: String::new(),
            target: metadata.target(),
            level: *metadata.level(),
            fields: BTreeMap::new(),
            id: None,
            parent: context.event_span(event).map(|span| span.id().into_u64()),
            closed: true,
        };
        event.record(&mut Fields(&mut recorded));
        self.0.lock().unwrap().push(recorded);
    }

    fn on_close(&self, id: Id, _: Context<'_, S>) {
        self.update(&id, |span| span.closed = true);
    }
}

impl Collector {
    fn update(&self, id: &Id, change: impl FnOnce(&mut Recorded)) {
        let mut all = self.0.lock().unwrap();
        // The registry reuses the IDs of closed spans.
        if let Some(span) = all
            .iter_mut()
            .rfind(|span| span.id == Some(id.into_u64()) && !span.closed)
        {
            change(span);
        }
    }
}

struct Fields<'a>(&'a mut Recorded);

impl Visit for Fields<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0.name = format!("{value:?}");
        } else {
            self.0.fields.insert(field.name(), format!("{value:?}"));
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        assert_ne!(
            self.0.target, TELEMETRY_NAME,
            "{field} would be exported as text"
        );
        self.record_debug(field, &value);
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_debug(field, &format_args!("{value}"));
    }
}

#[test]
fn a_callsite_first_used_on_another_thread_still_records_local_events() {
    fn emit() {
        tracing::info!(event_id = 310, "recovered");
    }

    let (collector, _guard) = Collector::install();
    std::thread::spawn(emit).join().unwrap();
    emit();
    assert_eq!(collector.logs(310).len(), 1);
}
