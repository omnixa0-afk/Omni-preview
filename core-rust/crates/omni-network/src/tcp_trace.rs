//! Diagnostic trace helpers shared by the TCP hop and the mesh.
//!
//! [`tcp_trace`] appends a line to the shared `OMNI_TRACE_FILE` sink, so TCP-hop link state shows up
//! in traceA.log alongside mesh events. `pub` (not just crate) so omni-mesh-runtime's pumps can
//! share it (re-exported as `omni_network::diag_trace`).
//!
//! This used to be a local copy of the append-one-line logic, one of three in the workspace. The
//! implementation lives in `omni_net_primitives::trace`; this stays as the name the mesh code
//! already calls.

/// Append a diagnostic line to the shared `OMNI_TRACE_FILE` sink.
pub fn tcp_trace(category: &str, message: &str) {
    omni_net_primitives::trace_line(category, message);
}

/// Whether the `OMNI_TRACE_FILE` sink is active — lets callers skip spawning monitor tasks whose
/// only output is [`tcp_trace`].
pub(crate) fn trace_enabled() -> bool {
    omni_net_primitives::trace_enabled()
}
