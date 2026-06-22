//! Observability layer (SPEC §13).
//!
//! Structured logging is configured in [`crate::cli`] via `tracing` + `tracing_subscriber`
//! and emitted to stderr (honoring `RUST_LOG`; JSON via `SYMPHONY_LOG_JSON=1`). Issue- and
//! session-context fields (`issue_id`, `issue_identifier`, `session_id`) are attached at
//! the call sites in [`crate::orchestrator`].
//!
//! The runtime snapshot required by the OPTIONAL monitoring interface (SPEC §13.3) is the
//! serializable [`crate::domain::OrchestratorState`], exposed via
//! `crate::orchestrator::Orchestrator::state`. This is the seam a future HTTP
//! `/api/v1/state` endpoint (SPEC §13.7) would render; that extension is out of scope for
//! this core-conformance build.

#[doc(inline)]
pub use crate::domain::OrchestratorState as RuntimeSnapshot;
