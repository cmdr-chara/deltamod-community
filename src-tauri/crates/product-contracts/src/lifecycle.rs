use crate::{
    ContractDocument, ContractKind, ContractPayload, LifecycleOperationKind, OperationLease,
    OperationPhase, OperationRecord, OperationState, ProviderRef, SchemaError, ValidatedContract,
    ValidatedRelativePath, PRODUCT_SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

pub(crate) fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn valid_id(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_identity_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 8192
        && !value.chars().any(char::is_control)
        && !value.contains(['\\', ':'])
}

fn recovery_chain_sha256(previous: &str, next_lease_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"deltamod:lifecycle-recovery-chain:v1\0");
    hasher.update(previous.to_ascii_lowercase().as_bytes());
    hasher.update([0]);
    hasher.update(next_lease_id.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

mod claim_planning;
mod claims;
mod journal;
mod mutation;
mod reporting;

use journal::journal_record_state_is_consistent;

pub use claim_planning::*;
pub use claims::*;
pub use journal::*;
pub use mutation::*;
pub use reporting::*;

#[cfg(test)]
mod tests;
