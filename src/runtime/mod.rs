//! Unified execution target, typed resource flags, placement resolver, and run receipts.
//!
//! One algebraic model shared across `hanzo model`, `hanzo science`, `hanzo memory`,
//! and `hanzo run` — zero duplicated flag definitions and zero leaked internal IDs.

pub mod target;

pub use target::{
    emit_plan, emit_receipt, extract_exec_flags, fetch_fleet_workers, has_exec_flags,
    probe_local_capabilities, receipt_from_dispatch, resolve_placement, resolve_placement_live,
    ExecFlags, ExecTarget, PlacementMode,
};
