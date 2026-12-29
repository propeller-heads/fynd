//! The protocols Fynd signs exclusive swaps for.
//!
//! An [`ExclusiveProtocol`] recognises its own exclusive legs and signs them. Ekubo's exclusive
//! pools are exclusive only: Tycho flags their components, and public workers never route through
//! them. A [`DualPool`] protocol's pools are public too: public workers route through a dual pool
//! at its own price, and exclusive workers through its exclusive view, which prices the pool with
//! a grant Fynd signs. Curve is both.

mod curve;
mod ekubo;

use std::{sync::Arc, time::Duration};

use num_bigint::BigUint;
use thiserror::Error;
use tycho_simulation::tycho_common::{simulation::protocol_sim::ProtocolSim, Bytes};

#[cfg(test)]
pub(crate) use self::curve::test_curve;
use crate::{
    encoding::exclusive_swap::ExclusiveSwapSigner,
    feed::pyth_report::{LatestPythReport, PythReport},
    SolveError, Swap,
};

/// The oldest a Pyth report can be at the quote for a leg that delivers it. Pyth sends one a
/// second on the bank's channel, so an older one means the stream is behind.
const MAX_QUOTE_REPORT_AGE: Duration = Duration::from_secs(5);

/// What an exclusive leg's settlement can read beyond the leg's own state, taken once per order.
#[derive(Debug, Clone, Default)]
pub(crate) struct SettleContext {
    pyth_report: Option<Arc<PythReport>>,
}

impl SettleContext {
    /// The context with `pyth_report`, the report the order is quoted with.
    pub(crate) fn new(pyth_report: Option<Arc<PythReport>>) -> Self {
        Self { pyth_report }
    }

    /// The context with the newest report of `latest`, when it is at most
    /// [`MAX_QUOTE_REPORT_AGE`] old now.
    pub(crate) fn current(latest: &LatestPythReport) -> Self {
        let now_us = u64::try_from(chrono::Utc::now().timestamp_micros()).unwrap_or_default();
        Self::new(latest.fresh(now_us, MAX_QUOTE_REPORT_AGE))
    }

    /// The Pyth report the order is quoted with. `None` without a fresh one.
    pub(crate) fn pyth_report(&self) -> Option<&Arc<PythReport>> {
        self.pyth_report.as_ref()
    }
}

/// What an exclusive leg pays out on chain, given its committed output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LegSettlement {
    /// What the leg pays out: at most its committed output.
    pub(crate) amount_out: BigUint,
    /// The signed price report the leg's transaction delivers, when its protocol needs one.
    pub(crate) report: Option<Arc<PythReport>>,
}

/// Why an exclusive leg cannot be quoted.
#[derive(Debug, Error)]
pub(crate) enum LegRefusal {
    #[error("no Pyth report fresh enough to quote with")]
    NoReport,
    #[error("cannot price the leg: {0}")]
    Pricing(String),
}

impl LegRefusal {
    /// A short label for the metric that counts refusals.
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::NoReport => "no_report",
            Self::Pricing(_) => "pricing",
        }
    }
}

/// Fynd's controller address, which signs exclusive swaps, and the router that submits them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grantor {
    pub(crate) controller: Bytes,
    pub(crate) router: Bytes,
}

/// A protocol whose exclusive legs Fynd signs.
pub(crate) trait ExclusiveProtocol: Sync {
    /// Whether `swap` is an exclusive leg of this protocol.
    fn owns(&self, swap: &Swap) -> bool;

    /// Signs `swap`, an exclusive leg of this protocol, for `taker`. Returns the swap's
    /// `user_data`.
    fn sign(
        &self,
        signer: &ExclusiveSwapSigner,
        swap: &Swap,
        taker: &Bytes,
        slippage: f64,
    ) -> Result<Bytes, SolveError>;

    /// What `swap`, an exclusive leg of this protocol whose output is committed to `committed`,
    /// pays out on chain. The default pays out the committed amount and delivers no report: the
    /// leg's signature caps the output at the committed amount.
    ///
    /// # Errors
    /// Returns a [`LegRefusal`] when the leg cannot be quoted.
    fn settle(
        &self,
        _swap: &Swap,
        committed: &BigUint,
        _context: &SettleContext,
    ) -> Result<LegSettlement, LegRefusal> {
        Ok(LegSettlement { amount_out: committed.clone(), report: None })
    }
}

/// A protocol whose public pools Fynd can also price with a grant.
pub(crate) trait DualPool: Sync {
    /// Builds the exclusive view of `state`: the pool priced with a grant. `None` when `state` is
    /// not of this protocol, or when the protocol cannot price the pool with a grant.
    fn build_exclusive_view(&self, state: &dyn ProtocolSim) -> Option<Arc<dyn ProtocolSim>>;

    /// Whether `grantor` can sign a swap through the pool of `state`.
    fn can_grant(&self, state: &dyn ProtocolSim, grantor: &Grantor) -> bool;
}

/// Every protocol whose exclusive legs Fynd signs.
const EXCLUSIVE_PROTOCOLS: &[&dyn ExclusiveProtocol] = &[&ekubo::Ekubo, &curve::Curve];

/// Every protocol whose public pools Fynd can price with a grant.
const DUAL_POOLS: &[&dyn DualPool] = &[&curve::Curve];

/// The protocol `swap` is an exclusive leg of. `None` when `swap` is not an exclusive leg.
pub(crate) fn protocol_of(swap: &Swap) -> Option<&'static dyn ExclusiveProtocol> {
    EXCLUSIVE_PROTOCOLS
        .iter()
        .copied()
        .find(|protocol| protocol.owns(swap))
}

/// Builds the exclusive view of `state` if `grantor` can sign for its pool. `None` for any other
/// state.
pub(crate) fn build_exclusive_view(
    state: &dyn ProtocolSim,
    grantor: &Grantor,
) -> Option<Arc<dyn ProtocolSim>> {
    DUAL_POOLS
        .iter()
        .filter(|protocol| protocol.can_grant(state, grantor))
        .find_map(|protocol| protocol.build_exclusive_view(state))
}
