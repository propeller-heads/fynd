//! Internal types used for task management and worker communication.

use std::time::Instant;

use num_bigint::BigUint;
use tokio::sync::oneshot;
use tycho_simulation::tycho_common::models::Address;
use uuid::Uuid;

use super::{quote::SolveParams, Order, SingleOrderQuote};
use crate::algorithm::NoPathReason;

/// Unique identifier for a solve task.
pub type TaskId = Uuid;

/// Result type for solve operations.
pub type SolveResult = Result<SingleOrderQuote, SolveError>;

/// A task representing a order request in the queue.
pub struct SolveTask {
    /// Unique identifier for this task.
    id: TaskId,
    /// The order request to process.
    order: Order,
    /// Solve parameters (overlay label, etc.). Defaults to base state.
    params: SolveParams,
    /// Channel to send the result back.
    response_tx: oneshot::Sender<SolveResult>,
    /// When this task was created.
    created_at: Instant,
    /// When the router stops waiting for this task's answer.
    ///
    /// The router's clock starts when the request arrives, before the task is queued, so this
    /// bounds the queue wait and the solve together. A worker reads it to leave an answer nobody
    /// waits for unsolved, and to keep the solve inside what remains of it.
    deadline: Instant,
}

impl SolveTask {
    /// Creates a new solve task with default parameters (base Tycho state).
    pub fn new(
        id: TaskId,
        order: Order,
        response_tx: oneshot::Sender<SolveResult>,
        deadline: Instant,
    ) -> Self {
        Self {
            id,
            order,
            params: SolveParams::default(),
            response_tx,
            created_at: Instant::now(),
            deadline,
        }
    }

    /// Attaches solve parameters to this task.
    pub fn with_params(mut self, params: SolveParams) -> Self {
        self.params = params;
        self
    }

    /// Returns the task ID.
    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Returns the order to process.
    pub fn order(&self) -> &Order {
        &self.order
    }

    /// Returns the solve parameters for this task.
    pub fn params(&self) -> &SolveParams {
        &self.params
    }

    /// Returns how long this task has been waiting.
    pub fn wait_time(&self) -> std::time::Duration {
        self.created_at.elapsed()
    }

    /// Returns when the router stops waiting for this task's answer.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Sends the result back to the requester.
    /// Consumes self because oneshot::Sender can only be used once.
    pub fn respond(self, result: SolveResult) {
        // Ignore error if receiver was dropped
        let _ = self.response_tx.send(result);
    }
}

/// Why a route the algorithm found was rejected before it could be quoted.
///
/// Separate from [`NoPathReason`], which says what the graph search found. These are facts about
/// this deployment: the market held a route and the worker could not put a price on it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteRejection {
    /// The route has a `fallback:` leg whose pair has no fallback pool in this market, so the
    /// amount the leg would deliver on a fallback cannot be known.
    FallbackPoolMissing,
    /// The route has a `fallback:` leg whose fallback pool exists but could not be run: no
    /// candidate simulated, or none carried the data the router needs.
    FallbackNotSimulatable,
    /// The route has a `fallback:` leg whose every candidate fallback pool the request excludes,
    /// so no fallback may be selected for it.
    FallbackExcluded,
    /// The route has a `fallback:` leg whose fallback fill pays less than the user's
    /// `min_amount_out`, so the router would revert if the maker quote did not land.
    FallbackBelowMinAmountOut,
}

impl std::fmt::Display for RouteRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FallbackExcluded => {
                write!(f, "pAMM route dropped: request excludes every fallback pool for the pair")
            }
            Self::FallbackPoolMissing => {
                write!(f, "pAMM route dropped: no fallback pool for the pair")
            }
            Self::FallbackNotSimulatable => {
                write!(f, "pAMM route dropped: the fallback could not be run")
            }
            Self::FallbackBelowMinAmountOut => {
                write!(f, "pAMM route dropped: the fallback pays less than min_amount_out")
            }
        }
    }
}

/// Errors that can occur during solving.
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum SolveError {
    /// No route found between the tokens.
    #[non_exhaustive]
    #[error("no route found for order {order_id}")]
    NoRouteFound {
        /// ID of the order for which no route was found.
        order_id: String,
        /// Why no route was found, when the algorithm reported it.
        reason: Option<NoPathReason>,
    },

    /// A route was found and then rejected before it could be quoted.
    #[non_exhaustive]
    #[error("route rejected for order {order_id}: {reason}")]
    RouteRejected {
        /// ID of the order whose route was rejected.
        order_id: String,
        /// Why the route was rejected.
        reason: RouteRejection,
    },

    /// Insufficient liquidity for the requested amount.
    #[non_exhaustive]
    #[error("insufficient liquidity: need {required}, have {available}")]
    InsufficientLiquidity {
        /// Amount the user requested.
        required: BigUint,
        /// Maximum amount available in the component.
        available: BigUint,
    },

    /// Solving timed out.
    #[non_exhaustive]
    #[error("solve timeout after {elapsed_ms}ms")]
    Timeout {
        /// Wall-clock time elapsed before the timeout fired, in milliseconds.
        elapsed_ms: u64,
    },

    /// Algorithm-specific error.
    #[error("algorithm error: {0}")]
    AlgorithmError(String),

    /// Market data is too old.
    #[non_exhaustive]
    #[error("market data stale: last update {age_ms}ms ago")]
    MarketDataStale {
        /// Milliseconds since the last successful market-data update.
        age_ms: u64,
    },

    /// Task queue is full.
    #[error("task queue full")]
    QueueFull,

    /// Order validation failed.
    #[error("invalid order: {0}")]
    InvalidOrder(String),

    /// Internal error.
    #[error("internal error: {0}")]
    Internal(String),

    /// The request's worker pool allowlist is invalid: empty, or names an unknown worker pool.
    #[error("invalid worker pool allowlist: {0}")]
    InvalidWorkerPools(String),

    /// No workers are ready to solve.
    #[error("no workers ready: {0}")]
    NotReady(String),

    /// A required derived data computation failed for the current block.
    ///
    /// Unlike `NotReady` (data hasn't arrived yet), this is a permanent failure for
    /// this block — the data will never arrive. Workers should not be retried until
    /// the next block.
    #[error("computation failed: {0}")]
    ComputationFailed(String),

    /// Error when encoding
    #[error("failed to encode: {0}")]
    FailedEncoding(String),

    /// Encoding is unavailable on this chain because no Tycho router is deployed (quote-only).
    #[error("encoding unavailable: {0}")]
    EncodingUnavailable(String),

    /// Price check against external source failed.
    #[error("price check failed for order {order_id}")]
    PriceCheckFailed {
        /// Identifier of the order that failed the price check.
        order_id: String,
    },

    /// Routes were found but every quote exceeded the request's `max_gas`.
    #[error("all routes exceed the requested max_gas")]
    MaxGasExceeded,

    /// Routes were found but every quote exceeded the router's `max_transaction_gas`, the most gas
    /// the server lets one transaction use, which was below the request's own `max_gas`.
    #[error("all routes exceed the server's max_transaction_gas")]
    MaxTransactionGasExceeded,

    /// The request requires tokens, and no worker pool serving it supports that.
    ///
    /// The router fails the request with it when every pool serving it lacks support; a worker
    /// returns it for its own pool.
    #[error("no solver pool serving this request supports route_filter.require_tokens")]
    RequiredTokensNotSupported,

    /// An order names the chain's native token where it shares one balance with a routable
    /// token, such as Arc's native USDC and its ERC-20 at `0x3600…`. The Tycho router cannot
    /// settle the native side yet, so the order has to name the routable token, which holds
    /// the same funds.
    #[error(
        "native token {native} is not supported on this chain yet: use {routable}, which shares \
         its balance"
    )]
    UnsupportedNativeToken {
        /// The native token the order named.
        native: Address,
        /// The routable token to name instead.
        routable: Address,
    },

    /// Data required for solving was not available (e.g. gas price, token prices).
    #[error("required data missing: {0}")]
    MissingData(String),

    /// Component simulation failed while evaluating a route.
    #[error("simulation failed: {0}")]
    SimulationFailed(String),
}

impl SolveError {
    /// Returns true if this error should be retried.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            SolveError::Timeout { .. } | SolveError::MarketDataStale { .. } | SolveError::QueueFull
        )
    }

    /// Creates a [`SolveError::NoRouteFound`] for the given order ID.
    pub fn no_route_found(order_id: impl Into<String>) -> Self {
        Self::NoRouteFound { order_id: order_id.into(), reason: None }
    }

    /// Creates a [`SolveError::RouteRejected`] for a route this deployment could not price.
    pub fn route_rejected(order_id: impl Into<String>, reason: RouteRejection) -> Self {
        Self::RouteRejected { order_id: order_id.into(), reason }
    }

    /// Creates a [`SolveError::NoRouteFound`] carrying the algorithm's [`NoPathReason`].
    pub fn no_route_found_with_reason(order_id: impl Into<String>, reason: NoPathReason) -> Self {
        Self::NoRouteFound { order_id: order_id.into(), reason: Some(reason) }
    }

    /// Creates a [`SolveError::InsufficientLiquidity`] with the required and available amounts.
    pub fn insufficient_liquidity(required: BigUint, available: BigUint) -> Self {
        Self::InsufficientLiquidity { required, available }
    }

    /// Creates a [`SolveError::Timeout`] with the elapsed time in milliseconds.
    pub fn timeout(elapsed_ms: u64) -> Self {
        Self::Timeout { elapsed_ms }
    }

    /// Creates a [`SolveError::MarketDataStale`] with the data age in milliseconds.
    pub fn market_data_stale(age_ms: u64) -> Self {
        Self::MarketDataStale { age_ms }
    }

    /// Short, stable label for this failure, used as a metric label and in the comparison log.
    ///
    /// Lives on the error rather than beside one of its callers because both the router and the
    /// worker pool label the same failures, and the two are sibling modules.
    ///
    /// Matched exhaustively even though [`SolveError`] is `#[non_exhaustive]`: that attribute only
    /// forces a wildcard outside the defining crate, so listing every variant here means a new one
    /// fails to compile rather than silently joining a catch-all.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            SolveError::Timeout { .. } => "timeout",
            SolveError::NoRouteFound { .. } => "no_route",
            SolveError::RouteRejected { .. } => "route_rejected",
            SolveError::InsufficientLiquidity { .. } => "insufficient_liquidity",
            SolveError::QueueFull => "queue_full",
            SolveError::Internal(_) => "internal",
            SolveError::InvalidWorkerPools(_) => "invalid_worker_pools",
            SolveError::PriceCheckFailed { .. } => "price_check_failed",
            SolveError::AlgorithmError(_) => "algorithm_error",
            SolveError::MarketDataStale { .. } => "market_data_stale",
            SolveError::InvalidOrder(_) => "invalid_order",
            SolveError::NotReady(_) => "not_ready",
            SolveError::ComputationFailed(_) => "computation_failed",
            SolveError::FailedEncoding(_) => "encoding_failed",
            SolveError::EncodingUnavailable(_) => "encoding_unavailable",
            SolveError::MaxGasExceeded => "max_gas_exceeded",
            SolveError::MaxTransactionGasExceeded => "max_transaction_gas_exceeded",
            SolveError::RequiredTokensNotSupported => "required_tokens_not_supported",
            SolveError::UnsupportedNativeToken { .. } => "unsupported_native_token",
            SolveError::MissingData(_) => "missing_data",
            SolveError::SimulationFailed(_) => "simulation_failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(SolveError::Timeout { elapsed_ms: 7 }, "timeout")]
    #[case(SolveError::NoRouteFound { order_id: "o1".to_string(), reason: None }, "no_route")]
    #[case(SolveError::QueueFull, "queue_full")]
    #[case(SolveError::MaxGasExceeded, "max_gas_exceeded")]
    #[case(SolveError::MaxTransactionGasExceeded, "max_transaction_gas_exceeded")]
    #[case(SolveError::RequiredTokensNotSupported, "required_tokens_not_supported")]
    #[case(
        SolveError::UnsupportedNativeToken {
            native: Address::from([0u8; 20]),
            routable: Address::from([0x36u8; 20]),
        },
        "unsupported_native_token"
    )]
    #[case(SolveError::AlgorithmError("boom".to_string()), "algorithm_error")]
    #[case(SolveError::MissingData("gas".to_string()), "missing_data")]
    #[case(SolveError::SimulationFailed("revert".to_string()), "simulation_failed")]
    #[case(SolveError::NotReady("derived".to_string()), "not_ready")]
    fn test_solve_error_label(#[case] error: SolveError, #[case] expected: &str) {
        assert_eq!(error.label(), expected);
    }

    #[test]
    fn test_new_solve_error_variants_display() {
        assert_eq!(
            SolveError::MaxGasExceeded.to_string(),
            "all routes exceed the requested max_gas"
        );
        assert_eq!(
            SolveError::MissingData("gas price".to_string()).to_string(),
            "required data missing: gas price"
        );
        assert_eq!(
            SolveError::SimulationFailed("pool-1: revert".to_string()).to_string(),
            "simulation failed: pool-1: revert"
        );
    }
}
