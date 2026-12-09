//! Configuration for the WorkerPoolRouter.

use std::{num::NonZeroU64, time::Duration};

use crate::solver::defaults;

/// Configuration for the WorkerPoolRouter.
#[must_use]
#[derive(Debug, Clone)]
pub struct WorkerPoolRouterConfig {
    /// Default timeout per order (can be overridden per-request).
    default_timeout: Duration,
    /// Minimum number of solver responses to wait for before returning early.
    ///
    /// **Behavior:**
    /// - If `0`: Wait for ALL solvers to respond (or hit the timeout).
    /// - If `> 0`: Return as soon as we have `min_responses` solutions, even if the timeout hasn't
    ///   been reached. This enables fast-path responses when some solvers are slower than others.
    ///
    /// The best solution among received responses is still selected.
    min_responses: usize,
    /// How long encoding retries may take, counted from when the best candidates were encoded.
    /// `Duration::ZERO` turns retrying off.
    encoding_retry_budget: Duration,
    /// The largest gas estimate a quote may be served with, applied as each request's `max_gas`
    /// when the request sets none or a higher one. `None` caps nothing.
    max_transaction_gas: Option<NonZeroU64>,
}

impl Default for WorkerPoolRouterConfig {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_millis(1000),
            min_responses: 1, // Return as soon as one solver responds
            encoding_retry_budget: defaults::ENCODING_RETRY_BUDGET,
            max_transaction_gas: None,
        }
    }
}

impl WorkerPoolRouterConfig {
    /// Returns the default timeout per order.
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// Returns the minimum number of solver responses to wait for.
    pub fn min_responses(&self) -> usize {
        self.min_responses
    }

    /// Returns how long encoding retries may take.
    pub fn encoding_retry_budget(&self) -> Duration {
        self.encoding_retry_budget
    }

    /// Returns the largest gas estimate a quote may be served with, if any.
    pub fn max_transaction_gas(&self) -> Option<NonZeroU64> {
        self.max_transaction_gas
    }

    /// Creates a new config with the specified timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    /// Sets the minimum number of responses to wait for.
    pub fn with_min_responses(mut self, min: usize) -> Self {
        self.min_responses = min;
        self
    }

    /// Sets how long encoding retries may take.
    pub fn with_encoding_retry_budget(mut self, budget: Duration) -> Self {
        self.encoding_retry_budget = budget;
        self
    }

    /// Caps every request's `max_gas` at `max_transaction_gas`, so no quote is served with a gas
    /// estimate above it: the chain's per-transaction gas limit plus a margin, since gas estimates
    /// are rough. A request with a lower `max_gas` keeps its own.
    pub fn with_max_transaction_gas(mut self, max_transaction_gas: NonZeroU64) -> Self {
        self.max_transaction_gas = Some(max_transaction_gas);
        self
    }
}
