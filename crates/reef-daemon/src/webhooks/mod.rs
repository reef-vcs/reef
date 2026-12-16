//! Instruction webhooks (R3.46, ADR 0120): telling a runner the operator
//! controls that an instruction waits. This module holds the Standard
//! Webhooks signer in PR 1; delivery comes in the next release.

#[allow(
    dead_code,
    reason = "the signer is tested here and delivery uses it in the next release (R3.46 PR 2)"
)]
pub(crate) mod sign;
