//! The event → column mapping: which denormalised fields each payload
//! variant contributes to a projected row.
//!
//! Split out of `store.rs` — the match is one exhaustive arm per event
//! type and grows with the schema, while the store around it is
//! queries. Keeping them in one file made every new event type pay
//! that file's size budget.
//!
//! The tail arm is an explicit variant *list*, never `_`: a new event
//! type must be looked at and given columns, or deliberately given
//! none.

use serde::Serialize;

use crate::events::{Event, EventPayload};

/// Denormalised fields extracted from an event for indexing.
#[derive(Default)]
pub(super) struct Fields {
    pub(super) model: Option<String>,
    pub(super) input_tokens: Option<i64>,
    pub(super) output_tokens: Option<i64>,
    pub(super) cache_read_tokens: Option<i64>,
    pub(super) cache_write_tokens: Option<i64>,
    /// The thought-versus-spoken split, where the provider reported
    /// one. `None` projects as NULL — never as 0, which would be a
    /// report the provider did not make (#536).
    pub(super) reasoning_tokens: Option<i64>,
    pub(super) total_cost: Option<f64>,
    /// Which pricing table produced `total_cost` (#735). Projected
    /// beside the figure and not only onto the event, because the
    /// cost-retention principle keeps these rows after the log they were
    /// folded from has been swept — past retention this is the only copy
    /// of the spend, so it has to be the only copy of its provenance too.
    pub(super) pricing_table: Option<String>,
    pub(super) error_kind: Option<String>,
    pub(super) error_message: Option<String>,
    pub(super) duration_ms: Option<i64>,
}

fn serialized_name<T: Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .expect("failure kinds serialize")
        .as_str()
        .expect("failure kinds serialize as strings")
        .to_owned()
}

pub(super) fn extract_fields(event: &Event) -> Fields {
    match &event.payload {
        EventPayload::Triggered(p) => Fields {
            model: Some(p.config_snapshot.model.clone()),
            ..Default::default()
        },
        EventPayload::LlmRequest(p) => Fields {
            model: Some(p.model.clone()),
            ..Default::default()
        },
        // Cost now rides on the envelope (envelope-refactor plan
        // step 3); pull from envelope.cost when present so the
        // existing total_cost / input_tokens / output_tokens
        // columns stay populated.
        EventPayload::LlmResponse(p) => {
            let mut f = Fields {
                input_tokens: Some(p.usage.input_tokens as i64),
                output_tokens: Some(p.usage.output_tokens as i64),
                cache_read_tokens: Some(p.usage.cache_read_tokens as i64),
                cache_write_tokens: Some(p.usage.cache_write_tokens as i64),
                reasoning_tokens: p.usage.reasoning_tokens.map(i64::from),
                ..Default::default()
            };
            if let Some(cost) = &event.envelope.cost {
                f.model = Some(cost.model.clone());
                f.total_cost = Some(cost.total_cost);
                f.pricing_table = cost.pricing_table.clone();
            }
            f
        }
        // A call that produced no response (#447). Everything maps
        // onto columns that already exist — `error_kind` and
        // `error_message` as for `failed`, tokens as for
        // `llm_response`. `total_cost` comes from the envelope and is
        // NULL unless the provider's usage was recoverable: a zeroed
        // cost here would be exempted from the retention sweep and
        // kept forever as a fake cost record. A failure the broker
        // refused whole went out without its message, and the column
        // says why (#1202).
        EventPayload::LlmFailure(p) => {
            let mut f = Fields {
                model: Some(p.model.clone()),
                error_kind: Some(serialized_name(p.error_kind)),
                error_message: Some(p.error_text()),
                duration_ms: Some(p.duration_ms as i64),
                total_cost: event.envelope.cost.as_ref().map(|c| c.total_cost),
                pricing_table: event
                    .envelope
                    .cost
                    .as_ref()
                    .and_then(|c| c.pricing_table.clone()),
                ..Default::default()
            };
            if let Some(usage) = p.usage {
                f.input_tokens = Some(usage.input_tokens as i64);
                f.output_tokens = Some(usage.output_tokens as i64);
                f.cache_read_tokens = Some(usage.cache_read_tokens as i64);
                f.cache_write_tokens = Some(usage.cache_write_tokens as i64);
                f.reasoning_tokens = usage.reasoning_tokens.map(i64::from);
            }
            f
        }
        // The summariser's own spend (#216): everything lives on
        // envelope.cost (the llm_response pattern), emitted under the
        // reserved `summary` agent id — `fq costs` reports it as its
        // own row with no changes to the cost queries.
        EventPayload::InvocationSummary(_) => {
            let mut f = Fields::default();
            if let Some(cost) = &event.envelope.cost {
                f.model = Some(cost.model.clone());
                f.input_tokens = Some(cost.input_tokens as i64);
                f.output_tokens = Some(cost.output_tokens as i64);
                f.cache_read_tokens = Some(cost.cache_read_tokens as i64);
                f.cache_write_tokens = Some(cost.cache_write_tokens as i64);
                f.reasoning_tokens = cost.reasoning_tokens.map(i64::from);
                f.total_cost = Some(cost.total_cost);
                f.pricing_table = cost.pricing_table.clone();
            }
            f
        }
        EventPayload::ToolCall(_) => Fields::default(),
        EventPayload::ToolDispatched(_) => Fields::default(),
        EventPayload::LlmDispatched(_) => Fields::default(),
        EventPayload::HostNotice(_) => Fields::default(),
        EventPayload::InvocationAmbiguous(_) => Fields::default(),
        EventPayload::InvocationStuck(_) => Fields::default(),
        EventPayload::InvocationDeferred(_) => Fields::default(),
        EventPayload::InvocationArchived(_) => Fields::default(),
        // No cost, no duration: its totals are a recomputed run-level
        // copy, and a column here could be summed beside the calls'.
        EventPayload::InvocationEndingHeld(_) => Fields::default(),
        EventPayload::InvocationArchiveAcked(_) => Fields::default(),
        EventPayload::ToolResult(p) => Fields {
            error_kind: p.error_kind.map(serialized_name),
            duration_ms: Some(p.duration_ms as i64),
            ..Default::default()
        },
        EventPayload::Completed(p) => Fields {
            total_cost: Some(p.total_cost),
            duration_ms: Some(p.total_duration_ms as i64),
            ..Default::default()
        },
        EventPayload::Failed(p) => Fields {
            error_kind: Some(serialized_name(p.error_kind)),
            error_message: Some(p.error_message.clone()),
            duration_ms: Some(p.partial_totals.total_duration_ms as i64),
            total_cost: Some(p.partial_totals.total_cost),
            ..Default::default()
        },
        // System events carry no agent metadata. The projection
        // still records them for visibility (useful for "when did
        // the daemon restart" queries), but every denormalised
        // column is NULL. WorkerHeartbeat never reaches this point —
        // `insert_event` drops it (operational signal, not data).
        EventPayload::SystemStartup(_)
        | EventPayload::SystemShutdown(_)
        | EventPayload::SystemTaskFailed(_)
        | EventPayload::SystemRecovery(_)
        | EventPayload::WorkerHeartbeat(_)
        | EventPayload::WorkerOrphaned(_)
        | EventPayload::McpServerLog(_)
        | EventPayload::MaintenanceRun(_)
        // An operator signal has no model, no tokens and no cost, and
        // its severity/kind/source are not columns here: `error_kind`
        // and `error_message` mean "this invocation failed, and how",
        // and filling them with a signal's kind and summary would put
        // notifications into every failure count in the tree. The pane's
        // own index — severity, source, and the alert table that outlives
        // the log — is the projection work in
        // <https://github.com/bricef/factor-q/issues/736>; until then the
        // envelope columns record that the signal happened and the
        // payload is read from the log.
        | EventPayload::OperatorSignal(_)
        // A drop's `totals`, when it carries them, are a recomputed
        // run-level copy, as a held ending's are: no cost column, so they
        // cannot be summed beside the calls' (issue 1169).
        | EventPayload::InvocationOperatorRecovered(_)
        | EventPayload::InvocationOperatorResumed(_)
        // A type this binary cannot read: the envelope columns still
        // project, so the row records that something happened here.
        | EventPayload::Unknown => Fields::default(),
    }
}

pub(super) fn summary_kind_name(kind: crate::events::SummaryKind) -> &'static str {
    match kind {
        crate::events::SummaryKind::Start => "start",
        crate::events::SummaryKind::Progress => "progress",
        crate::events::SummaryKind::Outcome => "outcome",
    }
}
