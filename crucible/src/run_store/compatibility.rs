//! Legacy report imports and compatibility projections over canonical ledger state.
//!
//! Dependencies point from this facade to [`super::ledger`], never back from the
//! canonical ledger into compatibility code.

use super::*;

mod harbor;
mod legacy_report;
mod metadata;
mod runner_exchange;

#[cfg(test)]
pub(super) use harbor::harbor_receipt_config_id;
pub(crate) use harbor::{
    finalize_and_project_harbor, prevalidate_harbor_trial, HarborTrialProjection,
};
pub use legacy_report::persist_report;
pub(crate) use legacy_report::persist_report_with_registration;
#[cfg(test)]
pub(super) use metadata::{merge_spec_metadata, pass_k_config_id, EvidenceMetadata};
#[cfg(test)]
pub(super) use runner_exchange::persist_runner_exchange_projection_tx;
pub(crate) use runner_exchange::{begin_runner_exchange, finalize_and_project_runner_exchange};
