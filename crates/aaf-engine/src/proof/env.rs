//! Classifies host proof-environment and device-policy failures without
//! matching arbitrary app stdout/stderr substrings.
//!
//! Pure classification primitives live in [`aaf_domain::proof`] so both `proof`
//! and `telemetry` share a single source of truth without cross-module edges.

pub use aaf_domain::proof::{
    PROOF_ENV_EXIT_CODE, PROOF_SLOT_BUSY_EXIT_CODE, ProofBlockKind, classify_proof_env_block,
    is_proof_slot_starvation_reason, proof_only_block_message,
};
