use std::{collections::HashMap, fmt, sync::Arc};

use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

use super::{ChromeTraceRecorder, TraceValue, cpu_tid, lock};

#[derive(Default)]
pub(super) struct SpanState {
    next_id: u64,
    spans: HashMap<u64, Span>,
}

struct Span {
    metadata: &'static Metadata<'static>,
    references: usize,
    fields: Arc<Fields>,
    // An installed system span can be entered repeatedly and from different threads.
    entries: Vec<(u32, u64)>,
}

#[derive(Default, Clone)]
struct Fields(Vec<(&'static str, SpanValue)>);

#[derive(Clone)]
enum SpanValue {
    Text(String),
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Number(f64),
}

impl SpanValue {
    fn as_trace(&self) -> TraceValue<'_> {
        match self {
            Self::Text(value) => TraceValue::Text(value),
            Self::Bool(value) => TraceValue::Bool(*value),
            Self::Signed(value) => TraceValue::Signed(*value),
            Self::Unsigned(value) => TraceValue::Unsigned(*value),
            Self::Number(value) => TraceValue::Number(*value),
        }
    }
}

impl Fields {
    fn set(&mut self, name: &'static str, value: SpanValue) {
        if let Some((_, previous)) = self.0.iter_mut().find(|(key, _)| *key == name) {
            *previous = value;
        } else {
            self.0.push((name, value));
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.set(field.name(), SpanValue::Text(format!("{value:?}")));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.set(field.name(), SpanValue::Text(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.set(field.name(), SpanValue::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.set(field.name(), SpanValue::Signed(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.set(field.name(), SpanValue::Unsigned(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.set(field.name(), SpanValue::Number(value));
    }
}

/// Install a clone with `tracing::subscriber` before adding systems. The recorder measures each
/// span entry independently and also accepts explicit CPU samples, GPU spans and counters.
impl Subscriber for ChromeTraceRecorder {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span()
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        let mut fields = Fields::default();
        attributes.record(&mut fields);
        let mut state = lock(&self.0.spans);
        state.next_id += 1;
        let id = state.next_id;
        state.spans.insert(
            id,
            Span {
                metadata: attributes.metadata(),
                references: 1,
                fields: Arc::new(fields),
                entries: Vec::new(),
            },
        );
        Id::from_u64(id)
    }

    fn record(&self, id: &Id, values: &Record<'_>) {
        let mut recorded = Fields::default();
        values.record(&mut recorded);
        if let Some(span) = lock(&self.0.spans).spans.get_mut(&id.into_u64()) {
            for (key, value) in recorded.0 {
                Arc::make_mut(&mut span.fields).set(key, value);
            }
        }
    }

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, _: &Event<'_>) {}

    fn enter(&self, id: &Id) {
        let start = self.now_us();
        if let Some(span) = lock(&self.0.spans).spans.get_mut(&id.into_u64()) {
            span.entries.push((cpu_tid(), start));
        }
    }

    fn exit(&self, id: &Id) {
        let end = self.now_us();
        let tid = cpu_tid();
        let mut state = lock(&self.0.spans);
        if let Some(span) = state.spans.get_mut(&id.into_u64())
            && let Some(index) = span.entries.iter().rposition(|(thread, _)| *thread == tid)
        {
            let (_, start) = span.entries.remove(index);
            let metadata = span.metadata;
            let fields = Arc::clone(&span.fields);
            drop(state);
            let args = fields
                .0
                .iter()
                .map(|(key, value)| (*key, value.as_trace()))
                .collect::<Vec<_>>();
            self.record_cpu_span(
                metadata.name(),
                metadata.target(),
                start,
                end.saturating_sub(start),
                &args,
            );
        }
    }

    fn clone_span(&self, id: &Id) -> Id {
        if let Some(span) = lock(&self.0.spans).spans.get_mut(&id.into_u64()) {
            span.references += 1;
        }
        id.clone()
    }

    fn try_close(&self, id: Id) -> bool {
        let mut state = lock(&self.0.spans);
        let id = id.into_u64();
        let Some(span) = state.spans.get_mut(&id) else {
            return false;
        };
        span.references -= 1;
        if span.references != 0 {
            return false;
        }
        let removed = state.spans.remove(&id);
        drop(state);
        removed.is_some()
    }
}
