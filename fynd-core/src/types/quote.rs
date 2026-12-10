//! Public interfaces for the solve endpoint.
//!
//! This module defines all solution-related request and response types exposed to clients:
//!
//! ## Request Types
//! - [`QuoteRequest`] - Top-level request containing orders to solve
//! - [`Order`] - A single swap order with token pair and amount
//! - [`QuoteOptions`] - Optional parameters for solving behavior
//!
//! ## Response Types
//! - [`Quote`] - Top-level response with solutions for all orders
//! - [`SingleOrderQuote`] - Quote for a single order with timing information
//! - [`OrderQuote`] - Quote for a single order including route
//! - [`Route`] - Sequence of swaps to execute
//! - [`Swap`] - A single swap on a specific protocol

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use num_bigint::{BigInt, BigUint};
use num_traits::Zero;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_with::{serde_as, DisplayFromStr};
pub use tycho_execution::encoding::models::UserTransferType;
use tycho_simulation::tycho_common::{
    models::{protocol::ProtocolComponent, token::Token, Address, Chain, NativeAsset},
    simulation::protocol_sim::ProtocolSim,
    Bytes,
};
use uuid::Uuid;

use super::{internal::SolveError, primitives::ComponentId};
use crate::{
    algorithm::NoPathReason,
    encoding::{
        hooks::{CalldataHook, SolutionHook},
        router_fees::LEGACY_BPS_DENOMINATOR,
    },
    feed::market_data::StateLabel,
    price_guard::config::PriceGuardConfig,
    simulation::pamm_overrides::{SimulationOverrides, SwapOverrides},
    worker_pool_router::ExclusiveAccess,
    AlgorithmError,
};

// ============================================================================
// REQUEST TYPES
// ============================================================================

/// Request to solve one or more swap orders.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuoteRequest {
    /// Orders to solve.
    orders: Vec<Order>,
    /// Optional solving parameters that apply to all orders.
    #[serde(default)]
    options: QuoteOptions,
}

impl QuoteRequest {
    /// Creates a new solution request.
    pub fn new(orders: Vec<Order>, options: QuoteOptions) -> Self {
        Self { orders, options }
    }

    /// Returns the orders to solve.
    pub fn orders(&self) -> &[Order] {
        &self.orders
    }

    /// Returns the solving options.
    pub fn options(&self) -> &QuoteOptions {
        &self.options
    }

    /// Replaces the solving options, keeping the orders.
    #[must_use]
    pub fn with_options(mut self, options: QuoteOptions) -> Self {
        self.options = options;
        self
    }
}

/// What a caller names to keep out of a route (pools, protocol systems and tokens) and the tokens
/// every route must pass through.
///
/// This is the request's own words. A solve reads [`ResolvedRouteConstraints`] instead, which
/// [`crate::feed::market_data::MarketState::resolve_route_filter`] builds from this by replacing
/// each protocol system with the pools that system holds.
///
/// Empty by default, so nothing is excluded or required unless the request names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteConstraints {
    excluded_pools: FxHashSet<ComponentId>,
    excluded_protocols: FxHashSet<String>,
    excluded_tokens: FxHashSet<Address>,
    required_tokens: FxHashSet<Address>,
}

impl RouteConstraints {
    /// Excludes these pools, by component id.
    #[must_use]
    pub fn with_excluded_pools(mut self, pools: impl IntoIterator<Item = ComponentId>) -> Self {
        self.excluded_pools.extend(pools);
        self
    }

    /// Excludes every pool of these protocol systems.
    ///
    /// An entry matches a system exactly (`uniswap_v2`), or a family when it ends in `:`
    /// (`fallback:`). An entry matching no pools excludes nothing.
    #[must_use]
    pub fn with_excluded_protocols(mut self, protocols: impl IntoIterator<Item = String>) -> Self {
        self.excluded_protocols
            .extend(protocols);
        self
    }

    /// Keeps only the excluded protocol systems for which `keep` returns true.
    #[must_use]
    pub fn retain_excluded_protocols(mut self, keep: impl FnMut(&String) -> bool) -> Self {
        self.excluded_protocols.retain(keep);
        self
    }

    /// Excludes routes that pass through these tokens.
    #[must_use]
    pub fn with_excluded_tokens(mut self, tokens: impl IntoIterator<Item = Address>) -> Self {
        self.excluded_tokens.extend(tokens);
        self
    }

    /// Requires every route to pass through every one of these tokens.
    ///
    /// The order's input and output tokens count as passed, so listing either adds no constraint.
    /// A required token may be an intermediate even when a pool's connector tokens leave it out.
    #[must_use]
    pub fn with_required_tokens(mut self, tokens: impl IntoIterator<Item = Address>) -> Self {
        self.required_tokens.extend(tokens);
        self
    }

    /// Whether nothing is excluded or required, so a caller can skip the checks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.excluded_pools.is_empty() &&
            self.excluded_protocols.is_empty() &&
            self.excluded_tokens.is_empty() &&
            self.required_tokens.is_empty()
    }

    /// The pools excluded, by component id.
    #[must_use]
    pub fn excluded_pools(&self) -> &FxHashSet<ComponentId> {
        &self.excluded_pools
    }

    /// The protocol systems excluded.
    #[must_use]
    pub fn excluded_protocols(&self) -> &FxHashSet<String> {
        &self.excluded_protocols
    }

    /// The tokens excluded as intermediates.
    #[must_use]
    pub fn excluded_tokens(&self) -> &FxHashSet<Address> {
        &self.excluded_tokens
    }

    /// The tokens every route must pass through.
    #[must_use]
    pub fn required_tokens(&self) -> &FxHashSet<Address> {
        &self.required_tokens
    }

    /// Checks that no token is both required and excluded, which no route could satisfy.
    ///
    /// # Errors
    ///
    /// [`RouteConstraintsError::RequiredTokenExcluded`] when a token is both required and
    /// excluded.
    pub fn validate(&self) -> Result<(), RouteConstraintsError> {
        match self
            .required_tokens
            .intersection(&self.excluded_tokens)
            .next()
        {
            Some(token) => {
                Err(RouteConstraintsError::RequiredTokenExcluded { token: token.clone() })
            }
            None => Ok(()),
        }
    }
}

/// Why a [`RouteConstraints`] fails validation.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RouteConstraintsError {
    /// A token is in both the required and the excluded tokens.
    #[error("token {token} is both required and excluded")]
    RequiredTokenExcluded {
        /// The token named in both sets.
        token: Address,
    },
}

/// The resolved constraints of one solve: the pools and tokens it must not use, with every
/// protocol system already replaced by its pools, and the tokens every token path must visit.
///
/// A graph knows a pool by its component id, so a search reads this rather than the
/// [`RouteConstraints`] the caller wrote. An algorithm honours it while it searches and
/// simulates, and the worker checks the route it gets back.
///
/// The order's own two tokens are exempt from both sets, because every route touches them: an
/// excluded token is excluded as an intermediate only, and a required token counts as visited
/// when it is one of them.
///
/// Every solve also excludes the pools of protocols the market marks out of sync; see
/// [`MarketState::update_sync_status`](crate::feed::market_data::MarketState::update_sync_status).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedRouteConstraints {
    pub(crate) excluded_pools: FxHashSet<ComponentId>,
    pub(crate) excluded_tokens: FxHashSet<Address>,
    pub(crate) required_tokens: FxHashSet<Address>,
    pub(crate) unsynced_pools: Arc<FxHashSet<ComponentId>>,
}

impl ResolvedRouteConstraints {
    /// Excludes these pools, by component id.
    #[must_use]
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_excluded_pools(mut self, pools: impl IntoIterator<Item = ComponentId>) -> Self {
        self.excluded_pools.extend(pools);
        self
    }

    /// Excludes routes that pass through these tokens.
    #[must_use]
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_excluded_tokens(mut self, tokens: impl IntoIterator<Item = Address>) -> Self {
        self.excluded_tokens.extend(tokens);
        self
    }

    /// Requires routes to pass through every one of these tokens.
    #[must_use]
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_required_tokens(mut self, tokens: impl IntoIterator<Item = Address>) -> Self {
        self.required_tokens.extend(tokens);
        self
    }

    /// Whether a token is an endpoint or an allowed intermediate.
    #[must_use]
    pub fn allows_token(&self, token: &Address, endpoints: (&Address, &Address)) -> bool {
        token == endpoints.0 || token == endpoints.1 || !self.excludes_token(token)
    }

    /// Whether nothing is excluded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.excluded_pools.is_empty() &&
            self.excluded_tokens.is_empty() &&
            self.unsynced_pools.is_empty()
    }

    /// Whether this pool is excluded.
    #[must_use]
    pub fn excludes_pool(&self, component_id: &str) -> bool {
        self.excluded_pools
            .contains(component_id) ||
            self.is_unsynced_pool(component_id)
    }

    /// Whether this pool belongs to a protocol the market marks out of sync.
    #[must_use]
    pub(crate) fn is_unsynced_pool(&self, component_id: &str) -> bool {
        self.unsynced_pools
            .contains(component_id)
    }

    /// Whether routes through this token are excluded.
    #[must_use]
    pub fn excludes_token(&self, token: &Address) -> bool {
        self.excluded_tokens.contains(token)
    }

    /// The tokens every route must pass through.
    #[must_use]
    pub fn required_tokens(&self) -> &FxHashSet<Address> {
        &self.required_tokens
    }

    /// Whether a token path, endpoints included, visits every required token.
    ///
    /// Always true when no token is required.
    #[must_use]
    pub fn visits_all_required_tokens<'a>(
        &self,
        path: impl IntoIterator<Item = &'a Address>,
    ) -> bool {
        let visited: FxHashSet<&Address> = path.into_iter().collect();
        self.required_tokens
            .iter()
            .all(|token| visited.contains(token))
    }
}

/// Options to customize the solving behavior.
#[must_use]
#[serde_as]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuoteOptions {
    /// Timeout in milliseconds. If `None`, uses server default.
    timeout_ms: Option<u64>,
    /// Minimum number of solver responses to wait for before returning.
    /// If `None` or `0`, waits for all solvers to respond (or timeout).
    ///
    /// Use the `/health` endpoint to check `num_solver_pools` before setting this value.
    /// Values exceeding the number of active solver pools are clamped internally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_responses: Option<usize>,
    /// Maximum gas cost allowed for a solution. Quotes exceeding this are filtered out.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_gas: Option<BigUint>,
    /// Options for encoding the solution into an on-chain transaction.
    /// If `None`, the solution is returned without an encoded transaction.
    encoding_options: Option<EncodingOptions>,
    /// Solve against this named state overlay. `None` solves against the base Tycho state.
    /// Skipped during JSON serialization — only meaningful when calling Fynd as a Rust library.
    #[serde(skip)]
    state_label: Option<StateLabel>,
    /// Restrict solving to these named worker pools (as configured in `worker_pools.toml`).
    /// `None` uses every pool that serves the request. Library-only: never on the wire.
    #[serde(skip)]
    worker_pools: Option<Vec<String>>,
    /// Liquidity this request excludes from a route.
    /// Filled from `options.route_filter` on the wire. Skipped during JSON serialization — the
    /// wire type owns the request shape.
    #[serde(skip)]
    route_filter: RouteConstraints,
    /// Priority fee per gas, in wei, to solve at in place of the feed's. `None` solves at the
    /// feed's priority fee.
    #[serde_as(as = "Option<DisplayFromStr>")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority_fee: Option<BigUint>,
}

impl QuoteOptions {
    /// Sets the timeout in milliseconds.
    pub fn with_timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    /// Sets the minimum number of solver responses to wait for.
    pub fn with_min_responses(mut self, n: usize) -> Self {
        self.min_responses = Some(n);
        self
    }

    /// Sets the maximum gas cost allowed for a solution.
    pub fn with_max_gas(mut self, gas: BigUint) -> Self {
        self.max_gas = Some(gas);
        self
    }

    /// Sets the encoding options.
    pub fn with_encoding_options(mut self, opts: EncodingOptions) -> Self {
        self.encoding_options = Some(opts);
        self
    }

    /// Targets a named state overlay for this request.
    pub fn with_state_label(mut self, label: StateLabel) -> Self {
        self.state_label = Some(label);
        self
    }

    /// Restricts solving to the named worker pools. Unknown names fail the request.
    pub fn with_worker_pools(mut self, pools: Vec<String>) -> Self {
        self.worker_pools = Some(pools);
        self
    }

    /// Excludes the pools, protocol systems and tokens this filter names.
    pub fn with_route_filter(mut self, filter: RouteConstraints) -> Self {
        self.route_filter = filter;
        self
    }

    /// Sets the priority fee per gas, in wei, to solve at in place of the feed's.
    pub fn with_priority_fee(mut self, priority_fee: BigUint) -> Self {
        self.priority_fee = Some(priority_fee);
        self
    }

    /// Returns the timeout in milliseconds.
    #[must_use]
    pub fn timeout_ms(&self) -> Option<u64> {
        self.timeout_ms
    }

    /// Returns the minimum number of solver responses.
    #[must_use]
    pub fn min_responses(&self) -> Option<usize> {
        self.min_responses
    }

    /// Returns the maximum gas cost constraint.
    #[must_use]
    pub fn max_gas(&self) -> Option<&BigUint> {
        self.max_gas.as_ref()
    }

    /// Returns the encoding options.
    #[must_use]
    pub fn encoding_options(&self) -> Option<&EncodingOptions> {
        self.encoding_options.as_ref()
    }

    /// Returns the overlay label, if one was set.
    #[must_use]
    pub fn state_label(&self) -> Option<&StateLabel> {
        self.state_label.as_ref()
    }

    /// Returns the worker-pool allowlist, if one was set.
    #[must_use]
    pub fn worker_pools(&self) -> Option<&[String]> {
        self.worker_pools.as_deref()
    }

    /// Returns what this request excludes from a route. Empty unless one was set.
    #[must_use]
    pub fn route_filter(&self) -> &RouteConstraints {
        &self.route_filter
    }

    /// Returns the priority fee per gas to solve at, if one was set.
    #[must_use]
    pub fn priority_fee(&self) -> Option<&BigUint> {
        self.priority_fee.as_ref()
    }
}

type SharedConstraintCache = Arc<Mutex<Option<(u64, Arc<ResolvedRouteConstraints>)>>>;

/// Parameters for a single solve operation.
///
/// Constructed from [`QuoteOptions`] and passed through the task pipeline down to the worker.
/// Kept separate from [`QuoteOptions`] so solve-specific parameters can evolve independently
/// of the HTTP request surface.
#[must_use]
pub struct SolveParams {
    /// Solve against this labeled state overlay. `None` uses the base Tycho state.
    state_label: Option<StateLabel>,
    /// Liquidity the request will not route through. Resolved against the market by the worker,
    /// which is where the protocol systems it names become pools.
    route_filter: RouteConstraints,
    /// Whether the caller may use exclusive liquidity. Public-only pools hand it to their
    /// post-processors.
    exclusive_access: ExclusiveAccess,
    /// Priority fee per gas, in wei, to solve at. `None` uses the feed's priority fee.
    priority_fee: Option<BigUint>,
    /// Per-request resolved constraints shared by all cloned solve tasks.
    #[doc(hidden)]
    constraint_cache: SharedConstraintCache,
}

impl Clone for SolveParams {
    fn clone(&self) -> Self {
        Self {
            state_label: self.state_label.clone(),
            route_filter: self.route_filter.clone(),
            exclusive_access: self.exclusive_access,
            priority_fee: self.priority_fee.clone(),
            constraint_cache: self.constraint_cache.clone(),
        }
    }
}

impl std::fmt::Debug for SolveParams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SolveParams")
            .field("state_label", &self.state_label)
            .field("route_filter", &self.route_filter)
            .field("exclusive_access", &self.exclusive_access)
            .field("priority_fee", &self.priority_fee)
            .finish()
    }
}

impl Default for SolveParams {
    fn default() -> Self {
        Self {
            state_label: None,
            route_filter: RouteConstraints::default(),
            exclusive_access: ExclusiveAccess::default(),
            priority_fee: None,
            constraint_cache: Arc::new(Mutex::new(None)),
        }
    }
}

impl SolveParams {
    /// Targets a named state overlay.
    pub fn with_state_label(mut self, label: StateLabel) -> Self {
        self.state_label = Some(label);
        self
    }

    /// Excludes the pools, protocol systems and tokens this filter names.
    pub fn with_route_filter(mut self, filter: RouteConstraints) -> Self {
        self.route_filter = filter;
        self.constraint_cache = Arc::new(Mutex::new(None));
        self
    }

    /// Sets whether the caller may use exclusive liquidity. [`ExclusiveAccess::Denied`] unless set.
    pub fn with_exclusive_access(mut self, access: ExclusiveAccess) -> Self {
        self.exclusive_access = access;
        self
    }

    /// Returns the overlay label, if one was set.
    pub fn state_label(&self) -> Option<&StateLabel> {
        self.state_label.as_ref()
    }

    /// Returns what the request excludes from a route. Empty unless one was set.
    pub fn route_filter(&self) -> &RouteConstraints {
        &self.route_filter
    }

    /// Sets the priority fee per gas, in wei, to solve at in place of the feed's.
    pub fn with_priority_fee(mut self, priority_fee: BigUint) -> Self {
        self.priority_fee = Some(priority_fee);
        self
    }

    /// Returns whether the caller may use exclusive liquidity.
    pub fn exclusive_access(&self) -> ExclusiveAccess {
        self.exclusive_access
    }

    /// Returns the priority fee per gas to solve at, if one was set.
    pub fn priority_fee(&self) -> Option<&BigUint> {
        self.priority_fee.as_ref()
    }

    pub(crate) fn cached_constraints(&self) -> &SharedConstraintCache {
        &self.constraint_cache
    }

    #[cfg(test)]
    pub(crate) fn cache_constraints_for_test(
        &self,
        generation: u64,
        constraints: ResolvedRouteConstraints,
    ) -> Arc<ResolvedRouteConstraints> {
        let constraints = Arc::new(constraints);
        *self.constraint_cache.lock().unwrap() = Some((generation, constraints.clone()));
        constraints
    }
}

#[cfg(test)]
mod solve_params_tests {
    use super::*;

    #[test]
    fn cloned_solve_params_share_constraint_cache() {
        let params = SolveParams::default();
        let clone = params.clone();
        let constraints = params.cache_constraints_for_test(
            7,
            ResolvedRouteConstraints::default().with_excluded_pools(["pool".to_string()]),
        );
        let cached = clone
            .cached_constraints()
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(cached.0, 7);
        assert!(Arc::ptr_eq(&constraints, &cached.1));
    }
}

/// Client fee configuration for the Tycho Router.
///
/// When present, the router charges a client fee in basis points on the swap output.
/// The `signature` must be an EIP-712 signature by the `receiver` over the
/// `ClientFee` typed data (see client libraries for helper methods).
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientFeeParams {
    /// Fee in basis points (0–10,000). 100 = 1%.
    bps: u16,
    /// Address that receives the fee (also the required EIP-712 signer).
    receiver: Bytes,
    /// Maximum subsidy from the client's vault balance (in token out denomination)
    #[serde_as(as = "DisplayFromStr")]
    max_contribution: BigUint,
    /// Unix timestamp after which the signature is invalid.
    deadline: u64,
    /// EIP-712 signature by `receiver`: a 65-byte ECDSA signature, or an ERC-1271 contract
    /// signature of any length.
    signature: Bytes,
}

impl ClientFeeParams {
    /// Creates new client fee params.
    pub fn new(
        bps: u16,
        receiver: Bytes,
        max_contribution: BigUint,
        deadline: u64,
        signature: Bytes,
    ) -> Self {
        Self { bps, receiver, max_contribution, deadline, signature }
    }

    /// Fee in basis points.
    pub fn bps(&self) -> u16 {
        self.bps
    }

    /// Address that receives the fee.
    pub fn receiver(&self) -> &Bytes {
        &self.receiver
    }

    /// Maximum subsidy from client vault.
    pub fn max_contribution(&self) -> &BigUint {
        &self.max_contribution
    }

    /// Signature deadline timestamp.
    pub fn deadline(&self) -> u64 {
        self.deadline
    }

    /// EIP-712 signature by the receiver.
    pub fn signature(&self) -> &Bytes {
        &self.signature
    }
}

/// Breakdown of fees applied to the swap output by the on-chain FeeCalculator.
///
/// All amounts are absolute values in output token units.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeeBreakdown {
    /// Router protocol fee (fee on output + router's share of client fee).
    #[serde_as(as = "DisplayFromStr")]
    router_fee: BigUint,
    /// Client's portion of the fee (after the router takes its share).
    #[serde_as(as = "DisplayFromStr")]
    client_fee: BigUint,
    /// Maximum slippage amount: (amount_out - router_fee - client_fee) * slippage. When a solution
    /// hook raises amount_out, this value is not recomputed, so it is at most that product.
    #[serde_as(as = "DisplayFromStr")]
    max_slippage: BigUint,
    /// Minimum amount the user receives on-chain.
    /// Equal to amount_out - router_fee - client_fee - max_slippage. When a solution hook raises
    /// amount_out, router_fee and client_fee are recomputed on the new amount and this value is
    /// not, so it is below that difference.
    /// This is the value encoded as min_amount_out in the transaction.
    #[serde_as(as = "DisplayFromStr")]
    min_amount_received: BigUint,
    /// keccak256 of the ABI-encoded swap bytes, present when client fee params were provided.
    /// Clients use this to compute the 11-field EIP-712 signing hash for the client fee.
    #[serde(skip)]
    swaps_hash: Option<[u8; 32]>,
}

impl FeeBreakdown {
    /// Creates a new fee breakdown.
    pub fn new(
        router_fee: BigUint,
        client_fee: BigUint,
        max_slippage: BigUint,
        min_amount_received: BigUint,
    ) -> Self {
        Self { router_fee, client_fee, max_slippage, min_amount_received, swaps_hash: None }
    }

    /// Attaches the keccak256 hash of the encoded swap bytes.
    pub fn with_swaps_hash(mut self, hash: [u8; 32]) -> Self {
        self.swaps_hash = Some(hash);
        self
    }

    /// Router protocol fee amount.
    pub fn router_fee(&self) -> &BigUint {
        &self.router_fee
    }

    /// Client fee amount.
    pub fn client_fee(&self) -> &BigUint {
        &self.client_fee
    }

    /// Maximum slippage amount.
    pub fn max_slippage(&self) -> &BigUint {
        &self.max_slippage
    }

    /// Minimum amount the user receives on-chain.
    pub fn min_amount_received(&self) -> &BigUint {
        &self.min_amount_received
    }

    /// keccak256 of the ABI-encoded swap bytes.
    /// Used by clients to construct the full 11-field EIP-712 `ClientFee` signing hash.
    pub fn swaps_hash(&self) -> Option<&[u8; 32]> {
        self.swaps_hash.as_ref()
    }
}

/// Options to customize the encoding behavior.
#[must_use]
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodingOptions {
    slippage: f64,
    /// Token transfer method. Defaults to `TransferFrom`.
    #[serde(default = "default_transfer_type")]
    transfer_type: UserTransferType,
    /// Permit2 single-token authorization. Required when using `TransferFromPermit2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permit: Option<PermitSingle>,
    /// Permit2 signature (65 bytes). Required when `permit` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permit2_signature: Option<Bytes>,
    /// Client fee configuration. When absent, no client fee is charged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_fee_params: Option<ClientFeeParams>,
    /// Per-request price guard configuration. Defaults to disabled.
    #[serde(default)]
    price_guard: PriceGuardConfig,
    /// Whether to simulate encoded transactions, by default on the latest block. Defaults to
    /// disabled.
    #[serde(default)]
    simulate: bool,
    /// Calldata watermark for this request, replacing the encoder's deployment-wide one. Set by
    /// the serving layer from request context (never by the caller), so it is not part of the
    /// wire format and is not captured for replay.
    #[serde(skip)]
    calldata_watermark: Option<Vec<u8>>,
    /// Send the transaction to the chain's `FyndJITRouter` instead of the Tycho router, with
    /// the same calldata, so a block builder can improve the route just in time. Set by the
    /// serving layer from request context (never by the caller), so it is not part of the
    /// wire format.
    #[serde(skip)]
    jit_router: bool,
    /// Adjusts each quote's `Solution` before encoding. Not serialized, so it is not in the
    /// request JSON, and a replayed request runs without it, so its amounts and calldata differ.
    #[serde(skip)]
    solution_hook: Option<Arc<dyn SolutionHook>>,
    /// Edits each quote's router calldata after encoding. Not serialized, so it is not in the
    /// request JSON, and a replayed request runs without it, so its calldata differs.
    #[serde(skip)]
    calldata_hook: Option<Arc<dyn CalldataHook>>,
}

impl EncodingOptions {
    /// Creates encoding options with the given slippage and default transfer type.
    pub fn new(slippage: f64) -> Self {
        Self {
            slippage,
            transfer_type: default_transfer_type(),
            permit: None,
            permit2_signature: None,
            client_fee_params: None,
            price_guard: PriceGuardConfig::default(),
            simulate: false,
            calldata_watermark: None,
            jit_router: false,
            solution_hook: None,
            calldata_hook: None,
        }
    }

    /// Sets the token transfer type.
    pub fn with_transfer_type(mut self, transfer_type: UserTransferType) -> Self {
        self.transfer_type = transfer_type;
        self
    }

    /// Sets the permit2 single-token authorization.
    pub fn with_permit(mut self, permit: PermitSingle) -> Self {
        self.permit = Some(permit);
        self
    }

    /// Sets the permit2 signature.
    pub fn with_signature(mut self, sig: Bytes) -> Self {
        self.permit2_signature = Some(sig);
        self
    }

    /// Returns these options with `slippage` as the slippage tolerance. The other options do not
    /// change.
    ///
    /// # Arguments
    ///
    /// * `slippage` - The slippage tolerance, as a fraction: `0.005` is 0.5%.
    pub fn with_slippage(mut self, slippage: f64) -> Self {
        self.slippage = slippage;
        self
    }

    /// Returns the slippage tolerance.
    pub fn slippage(&self) -> f64 {
        self.slippage
    }

    /// Returns the token transfer type.
    pub fn transfer_type(&self) -> &UserTransferType {
        &self.transfer_type
    }

    /// Enables simulation of the encoded transaction, by default on the latest block.
    pub fn with_simulation(mut self) -> Self {
        self.simulate = true;
        self
    }

    /// Returns whether simulation of the encoded transaction was requested.
    pub fn simulate(&self) -> bool {
        self.simulate
    }

    /// Stamps this request's calldata with `watermark` instead of the encoder's deployment-wide
    /// watermark. A hosted service uses it to attribute calldata to the client it serves.
    pub fn with_calldata_watermark(mut self, watermark: impl Into<Vec<u8>>) -> Self {
        self.calldata_watermark = Some(watermark.into());
        self
    }

    /// Returns the per-request calldata watermark, if set.
    pub fn calldata_watermark(&self) -> Option<&[u8]> {
        self.calldata_watermark.as_deref()
    }

    /// Sets whether the transaction is sent to the chain's `FyndJITRouter`. A deployment without
    /// one sends it to the router.
    pub fn with_jit_router(mut self, jit_router: bool) -> Self {
        self.jit_router = jit_router;
        self
    }

    /// Returns whether the transaction is sent to the chain's `FyndJITRouter`.
    pub fn jit_router(&self) -> bool {
        self.jit_router
    }

    /// Runs `hook` on each quote's `Solution` before it is encoded.
    pub fn with_solution_hook(mut self, hook: Arc<dyn SolutionHook>) -> Self {
        self.solution_hook = Some(hook);
        self
    }

    /// Returns the solution hook, if set.
    pub fn solution_hook(&self) -> Option<&dyn SolutionHook> {
        self.solution_hook.as_deref()
    }

    /// Runs `hook` on each quote's router calldata after encoding and before simulation.
    pub fn with_calldata_hook(mut self, hook: Arc<dyn CalldataHook>) -> Self {
        self.calldata_hook = Some(hook);
        self
    }

    /// Returns the calldata hook, if set.
    pub fn calldata_hook(&self) -> Option<&dyn CalldataHook> {
        self.calldata_hook.as_deref()
    }

    /// Returns the permit2 authorization, if set.
    pub fn permit(&self) -> Option<&PermitSingle> {
        self.permit.as_ref()
    }

    /// Returns the permit2 signature, if set.
    pub fn permit2_signature(&self) -> Option<&Bytes> {
        self.permit2_signature.as_ref()
    }

    /// Sets the client fee params.
    pub fn with_client_fee_params(mut self, params: ClientFeeParams) -> Self {
        self.client_fee_params = Some(params);
        self
    }

    /// Returns the client fee params, if set.
    pub fn client_fee_params(&self) -> Option<&ClientFeeParams> {
        self.client_fee_params.as_ref()
    }

    /// Validates the options a caller sets.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `slippage` is not a number from 0 to below 1
    /// - the client fee is above 10,000 bps (100%)
    pub fn validate(&self) -> Result<(), EncodingOptionsError> {
        if !(0.0..1.0).contains(&self.slippage) {
            return Err(EncodingOptionsError::InvalidSlippage(self.slippage));
        }
        if let Some(params) = &self.client_fee_params {
            if u64::from(params.bps()) > LEGACY_BPS_DENOMINATOR {
                return Err(EncodingOptionsError::ClientFeeTooHigh { bps: params.bps() });
            }
        }
        Ok(())
    }

    /// Sets per-request price guard configuration.
    pub fn with_price_guard(mut self, config: PriceGuardConfig) -> Self {
        self.price_guard = config;
        self
    }

    /// Returns the per-request price guard configuration.
    pub fn price_guard(&self) -> &PriceGuardConfig {
        &self.price_guard
    }
}

/// A single permit for permit2 token transfer authorization.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermitSingle {
    /// The permit details (token, amount, expiration, nonce).
    details: PermitDetails,
    /// Address authorized to spend the tokens (typically the router).
    spender: Bytes,
    /// Deadline timestamp for the permit signature.
    #[serde_as(as = "DisplayFromStr")]
    sig_deadline: BigUint,
}

impl PermitSingle {
    /// Creates a new permit.
    pub fn new(details: PermitDetails, spender: Bytes, sig_deadline: BigUint) -> Self {
        Self { details, spender, sig_deadline }
    }

    /// Returns the permit details.
    pub fn details(&self) -> &PermitDetails {
        &self.details
    }

    /// Returns the spender address.
    pub fn spender(&self) -> &Bytes {
        &self.spender
    }

    /// Returns the signature deadline.
    pub fn sig_deadline(&self) -> &BigUint {
        &self.sig_deadline
    }
}

/// Details for a permit2 single-token permit.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermitDetails {
    /// Token address for which the permit is granted.
    token: Bytes,
    /// Amount of tokens approved.
    #[serde_as(as = "DisplayFromStr")]
    amount: BigUint,
    /// Expiration timestamp for the permit.
    #[serde_as(as = "DisplayFromStr")]
    expiration: BigUint,
    /// Nonce to prevent replay attacks.
    #[serde_as(as = "DisplayFromStr")]
    nonce: BigUint,
}

impl PermitDetails {
    /// Creates permit details.
    pub fn new(token: Bytes, amount: BigUint, expiration: BigUint, nonce: BigUint) -> Self {
        Self { token, amount, expiration, nonce }
    }

    /// Returns the token address.
    pub fn token(&self) -> &Bytes {
        &self.token
    }

    /// Returns the approved amount.
    pub fn amount(&self) -> &BigUint {
        &self.amount
    }

    /// Returns the expiration timestamp.
    pub fn expiration(&self) -> &BigUint {
        &self.expiration
    }

    /// Returns the nonce.
    pub fn nonce(&self) -> &BigUint {
        &self.nonce
    }
}

// ============================================================================
// RESPONSE TYPES
// ============================================================================

/// Complete solution for a [`QuoteRequest`].
///
/// Contains a solution for each order in the request, along with aggregate
/// gas estimates and timing information.
#[must_use]
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    /// Quotes for each order, in the same order as the request.
    orders: Vec<OrderQuote>,
    /// Total estimated gas for executing all swaps (as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    total_gas_estimate: BigUint,
    /// Time taken to compute this solution, in milliseconds.
    solve_time_ms: u64,
}

impl Quote {
    /// Assembles a quote from per-order results, a total gas estimate and the solve time.
    ///
    /// Crate-internal: [`finalize_quote`](crate::finalize_quote) is the public way to build a
    /// `Quote`; it keeps `total_gas_estimate` equal to the sum of the per-order gas estimates.
    pub(crate) fn new(
        orders: Vec<OrderQuote>,
        total_gas_estimate: BigUint,
        solve_time_ms: u64,
    ) -> Self {
        Self { orders, total_gas_estimate, solve_time_ms }
    }

    /// Returns the solutions for each order.
    pub fn orders(&self) -> &[OrderQuote] {
        &self.orders
    }

    /// Consumes this solution and returns the order solutions.
    pub fn into_orders(self) -> Vec<OrderQuote> {
        self.orders
    }

    /// Returns the total estimated gas for all swaps.
    pub fn total_gas_estimate(&self) -> &BigUint {
        &self.total_gas_estimate
    }

    /// Returns the time taken to compute this solution, in milliseconds.
    pub fn solve_time_ms(&self) -> u64 {
        self.solve_time_ms
    }
}

/// A single swap order to be solved.
///
/// An order specifies an intent to swap one token for another.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Order {
    /// Unique identifier for this order.
    ///
    /// Auto-generated by the API.
    #[serde(default = "generate_order_id", skip_deserializing)]
    id: String,
    /// Input token address (the token being sold).
    token_in: Address,
    /// Output token address (the token being bought).
    token_out: Address,
    /// Amount to swap, interpreted according to `side` (in token units, as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    amount: BigUint,
    /// Whether this is a sell (exact input) or buy (exact output) order.
    side: OrderSide,
    /// Address that will send the input tokens.
    sender: Address,
    /// Address that will receive the output tokens.
    ///
    /// Defaults to `sender` if not specified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receiver: Option<Address>,
}

impl Order {
    /// Creates a new order with an auto-generated ID.
    pub fn new(
        token_in: Address,
        token_out: Address,
        amount: BigUint,
        side: OrderSide,
        sender: Address,
    ) -> Self {
        Self { id: generate_order_id(), token_in, token_out, amount, side, sender, receiver: None }
    }

    /// Overrides the auto-generated order ID.
    pub fn with_id(mut self, id: String) -> Self {
        self.id = id;
        self
    }

    /// Sets the receiver address.
    pub fn with_receiver(mut self, receiver: Address) -> Self {
        self.receiver = Some(receiver);
        self
    }

    /// Returns the order ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the input token address.
    pub fn token_in(&self) -> &Address {
        &self.token_in
    }

    /// Returns the output token address.
    pub fn token_out(&self) -> &Address {
        &self.token_out
    }

    /// Returns the swap amount.
    pub fn amount(&self) -> &BigUint {
        &self.amount
    }

    /// Returns the order side.
    pub fn side(&self) -> OrderSide {
        self.side
    }

    /// Returns the sender address.
    pub fn sender(&self) -> &Address {
        &self.sender
    }

    /// Returns the receiver address, if set.
    pub fn receiver(&self) -> Option<&Address> {
        self.receiver.as_ref()
    }

    /// Returns `true` if this is a sell order (exact input amount).
    pub fn is_sell(&self) -> bool {
        matches!(self.side, OrderSide::Sell)
    }

    /// Returns the address that will receive the output tokens.
    ///
    /// Returns `receiver` if set, otherwise returns `sender`.
    pub fn effective_receiver(&self) -> Address {
        self.receiver
            .clone()
            .unwrap_or_else(|| self.sender.clone())
    }

    /// Validates the order structure.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `token_in` and `token_out` are the same address
    /// - `amount` is zero
    pub fn validate(&self) -> Result<(), OrderValidationError> {
        if self.token_in == self.token_out {
            return Err(OrderValidationError::SameTokens);
        }

        if self.amount.is_zero() {
            return Err(OrderValidationError::ZeroAmount);
        }

        Ok(())
    }

    /// Names the chain's routable token instead of its native token, on a chain where the two
    /// share one balance, such as Arc's native USDC and its ERC-20 at `0x3600…`.
    ///
    /// Pools trade the routable token, and the router pulls it with an approval, so the order is
    /// solved and encoded with it. A native sell amount is converted to the routable token's
    /// decimals, rounding down: the part below one routable unit stays with the sender. On every
    /// other chain the order comes back unchanged.
    ///
    /// # Errors
    ///
    /// [`OrderValidationError::SameAsset`] when the order swaps the native token for the routable
    /// token, or back: they are one balance, so there is nothing to swap.
    pub fn into_routable(self, chain: &Chain) -> Result<Self, OrderValidationError> {
        let Ok(NativeAsset::SharedBalance { native, routable }) = chain.try_native_asset() else {
            return Ok(self);
        };
        let is_asset = |token: &Address| *token == native.address || *token == routable.address;
        if self.token_in != self.token_out && is_asset(&self.token_in) && is_asset(&self.token_out)
        {
            return Err(OrderValidationError::SameAsset);
        }
        let mut order = self;
        if order.token_in == native.address {
            order.token_in = routable.address.clone();
            order.amount = match order.side {
                OrderSide::Sell => {
                    order.amount * BigUint::from(10u8).pow(routable.decimals) /
                        BigUint::from(10u8).pow(native.decimals)
                }
            };
        }
        if order.token_out == native.address {
            order.token_out = routable.address.clone();
        }
        Ok(order)
    }
}

/// Specifies the side of an order: sell (exact input) or buy (exact output).
///
/// Currently only `Sell` is supported. `Buy` will be added in a future version.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    /// Sell exactly the specified amount of the input token.
    Sell,
}

/// Errors that can occur when validating an [`Order`].
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum OrderValidationError {
    /// `token_in` and `token_out` are the same address.
    #[error("token_in and token_out must be different")]
    SameTokens,
    /// `token_in` and `token_out` are the native and the routable token of a chain where both
    /// share one balance, so the order would swap an asset for itself.
    #[error("token_in and token_out are one asset on this chain, so there is nothing to swap")]
    SameAsset,
    /// The requested swap amount is zero.
    #[error("amount must be non-zero")]
    ZeroAmount,
}

/// Errors that can occur when validating [`EncodingOptions`].
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum EncodingOptionsError {
    /// `slippage` is not a number from 0 to below 1.
    #[error("slippage must be a number from 0 to below 1, got {0}")]
    InvalidSlippage(f64),
    /// The client fee is above 100%.
    #[error(
        "client fee of {bps} bps is above the maximum of {max} bps",
        max = LEGACY_BPS_DENOMINATOR
    )]
    ClientFeeTooHigh {
        /// The fee the request asked for.
        bps: u16,
    },
}

/// Internal wrapper used by workers when returning a solution.
///
/// This wraps [`OrderQuote`] with per-worker timing information.
/// The `solve_time_ms` here is the time taken by an individual worker/algorithm,
/// not the total WorkerPoolRouter orchestration time (which is in [`Quote`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SingleOrderQuote {
    /// The solution for the order.
    order: OrderQuote,
    /// Time taken by this specific worker to compute the solution, in milliseconds.
    solve_time_ms: u64,
}

impl SingleOrderQuote {
    pub(crate) fn new(order: OrderQuote, solve_time_ms: u64) -> Self {
        Self { order, solve_time_ms }
    }

    /// Returns the order solution.
    pub fn order(&self) -> &OrderQuote {
        &self.order
    }

    /// Returns the time taken by this worker to compute the solution, in milliseconds.
    pub fn solve_time_ms(&self) -> u64 {
        self.solve_time_ms
    }
}

/// Order-level surplus summary for a quote routed through an exclusive component:
/// `surplus_amount` is what the protocol captures (realized output minus the committed output
/// the user is quoted), in the order's `token_out`.
///
/// The committed output is `max(public_amount_out, public_net + exclusive_gas)` — never below
/// the public market's displayed amount, and high enough that the user still nets the public
/// route's value after paying the exclusive route's gas.
///
/// Informational only (observability). The value the encoder acts on is the per-leg
/// [`Swap::committed_amount_out`], since surplus is captured per component on-chain.
#[derive(Debug, Clone)]
pub struct SurplusInfo {
    /// Surplus captured by the protocol: realized surplus-route output minus the committed
    /// output.
    surplus_amount: BigUint,
    /// The output the user is committed to (the quoted `amount_out`).
    committed_amount_out: BigUint,
}

impl SurplusInfo {
    /// Creates surplus info from the captured surplus and the committed output.
    pub fn new(surplus_amount: BigUint, committed_amount_out: BigUint) -> Self {
        Self { surplus_amount, committed_amount_out }
    }

    /// Returns the surplus amount captured by the protocol.
    pub fn surplus_amount(&self) -> &BigUint {
        &self.surplus_amount
    }

    /// Returns the committed output the user is quoted.
    pub fn committed_amount_out(&self) -> &BigUint {
        &self.committed_amount_out
    }
}

/// Quote for a single [`Order`].
///
/// Contains the route to execute (if found), along with expected amounts,
/// gas estimates, and status information.
#[must_use]
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrderQuote {
    /// ID of the order this solution corresponds to.
    order_id: String,
    /// Status indicating whether a route was found.
    status: QuoteStatus,
    /// The route to execute, if a valid route was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    route: Option<Route>,
    /// Amount of input token (in token units, as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    amount_in: BigUint,
    /// Amount of output token (in token units, as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    amount_out: BigUint,
    /// Estimated gas cost for executing this route (as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    gas_estimate: BigUint,
    /// Price impact in basis points (1 bip = 0.01%).
    #[serde(skip_serializing_if = "Option::is_none")]
    price_impact_bps: Option<i32>,
    /// Amount out minus gas cost in output token terms.
    /// Used by WorkerPoolRouter to compare solutions from different solvers.
    #[serde_as(as = "DisplayFromStr")]
    amount_out_net_gas: BigUint,
    /// Block at which this quote was computed.
    block: BlockInfo,
    /// Algorithm that found this solution.
    #[serde(skip)]
    algorithm: String,
    /// Worker pool that produced this solution (internal use only).
    ///
    /// Empty until the router receives the quote from a worker pool, and on a quote the router
    /// builds itself, such as the `NoRouteFound` placeholder.
    #[serde(skip)]
    worker_pool: String,
    /// Names of the post-processors that replaced the route of this solution (internal use only).
    ///
    /// Empty when no post-processor replaced the route, or when the replacement failed the worker
    /// checks.
    #[serde(skip)]
    post_processed_by: Vec<String>,
    /// Effective gas price (in wei) at the time the route was computed.
    #[serde_as(as = "Option<DisplayFromStr>")]
    gas_price: Option<BigUint>,
    /// An encoded EVM transaction ready to be submitted on-chain.
    transaction: Option<Transaction>,
    /// Fee breakdown (populated when encoding options are provided).
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_breakdown: Option<FeeBreakdown>,
    /// Result of an optional on-chain simulation.
    #[serde(skip_serializing_if = "Option::is_none")]
    simulation_result: Option<SimulationResult>,
    /// Address of the sender.
    sender: Bytes,
    /// Address of the receiver.
    receiver: Bytes,
    /// The state overlay this quote was computed against.
    /// When no overlay was requested this is the block number of the base state at solve time.
    solved_against: StateLabel,
    /// Why this order failed (internal use only; set by the router fallback,
    /// skipped during serialization).
    #[serde(skip)]
    no_route_cause: Option<SolveError>,
    /// Order-level surplus summary, populated when this quote executes through an exclusive
    /// component.
    ///
    /// Informational only (observability); the value the encoder acts on is the per-leg
    /// [`Swap::committed_amount_out`]. `None` for pure public quotes. `#[serde(skip)]` — internal
    /// reporting data, not part of the wire format.
    #[serde(skip)]
    surplus: Option<SurplusInfo>,
    /// The subsidy amount the encoded solution's signed terms carry. `None` when the quote is not
    /// encoded or carries no subsidy. Internal reporting data, not part of the wire format.
    #[serde(skip)]
    subsidy_amount: Option<BigUint>,
}

impl OrderQuote {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        order_id: String,
        status: QuoteStatus,
        amount_in: BigUint,
        amount_out: BigUint,
        gas_estimate: BigUint,
        amount_out_net_gas: BigUint,
        block: BlockInfo,
        algorithm: String,
        sender: Bytes,
        receiver: Bytes,
        solved_against: StateLabel,
    ) -> Self {
        Self {
            order_id,
            status,
            route: None,
            amount_in,
            amount_out,
            gas_estimate,
            price_impact_bps: None,
            amount_out_net_gas,
            block,
            algorithm,
            worker_pool: String::new(),
            post_processed_by: Vec::new(),
            gas_price: None,
            transaction: None,
            fee_breakdown: None,
            simulation_result: None,
            sender,
            receiver,
            solved_against,
            no_route_cause: None,
            surplus: None,
            subsidy_amount: None,
        }
    }

    /// Attaches the order-level surplus summary (committed output + captured surplus).
    ///
    /// Set by the router when a surplus route is selected, for observability. The per-leg
    /// [`Swap::committed_amount_out`] (not this) is what the encoder acts on.
    pub(crate) fn with_surplus(mut self, surplus: SurplusInfo) -> Self {
        self.surplus = Some(surplus);
        self
    }

    /// Returns the captured surplus amount, if this quote routes through an exclusive component.
    pub fn surplus_amount(&self) -> Option<&BigUint> {
        self.surplus
            .as_ref()
            .map(SurplusInfo::surplus_amount)
    }

    /// Returns the committed public-market output, if this quote routes through an exclusive
    /// component.
    pub fn committed_amount_out(&self) -> Option<&BigUint> {
        self.surplus
            .as_ref()
            .map(SurplusInfo::committed_amount_out)
    }

    /// Sets the status of this quote.
    pub(crate) fn set_status(&mut self, status: QuoteStatus) {
        self.status = status;
    }

    /// Sets the route for this solution.
    pub(crate) fn with_route(mut self, route: Route) -> Self {
        self.route = Some(route);
        self
    }

    /// Sets the effective gas price.
    pub(crate) fn with_gas_price(mut self, gas_price: BigUint) -> Self {
        self.gas_price = Some(gas_price);
        self
    }

    /// Sets the price impact in basis points.
    pub(crate) fn with_price_impact_bps(mut self, bps: i32) -> Self {
        self.price_impact_bps = Some(bps);
        self
    }

    /// Sets the encoded EVM transaction in place.
    pub fn set_transaction(&mut self, transaction: Transaction) {
        self.transaction = Some(transaction);
    }

    /// Sets the gas_estimate in place
    pub fn set_gas_estimate(&mut self, gas_estimate: BigUint) {
        self.gas_estimate = gas_estimate;
    }

    /// Returns the subsidy amount the encoded solution's signed terms carry. The solution hook
    /// that attached the terms raised `amount_out` by it, and the gas estimate includes the
    /// subsidy's gas.
    pub fn subsidy_amount(&self) -> Option<&BigUint> {
        self.subsidy_amount.as_ref()
    }

    pub(crate) fn set_subsidy_amount(&mut self, subsidy_amount: Option<BigUint>) {
        self.subsidy_amount = subsidy_amount;
    }

    /// Sets the input amount.
    ///
    /// Clears the transaction, the fee breakdown, the simulation result and the subsidy amount,
    /// because they were built for the previous amount. Encode the quote again after this call.
    ///
    /// # Arguments
    ///
    /// * `value` - The new input amount, in the smallest unit of the input token.
    pub fn set_amount_in(&mut self, value: BigUint) {
        self.amount_in = value;
        self.transaction = None;
        self.fee_breakdown = None;
        self.simulation_result = None;
        self.subsidy_amount = None;
    }

    /// Sets the output amount, and changes `amount_out_net_gas` by the same difference.
    ///
    /// When `amount_out_net_gas` is zero, it stays zero. The transaction and the fee breakdown do
    /// not change, so the caller must keep them consistent with the new amount.
    ///
    /// # Arguments
    ///
    /// * `value` - The new output amount, in the smallest unit of the output token.
    pub fn set_amount_out(&mut self, value: BigUint) {
        if value >= self.amount_out {
            if self.amount_out_net_gas > BigUint::ZERO {
                self.amount_out_net_gas += &value - &self.amount_out;
            }
        } else {
            let lost = &self.amount_out - &value;
            self.amount_out_net_gas = if self.amount_out_net_gas > lost {
                &self.amount_out_net_gas - lost
            } else {
                BigUint::ZERO
            };
        }
        self.amount_out = value;
    }

    /// Changes a solved quote into a quote without a route.
    ///
    /// Sets the status to `status`. Clears the route, the transaction, the fee breakdown, the
    /// simulation result, the surplus and the subsidy amount, and sets the output amounts and the
    /// gas to zero. The input amount does not change.
    ///
    /// # Arguments
    ///
    /// * `status` - The status to report, for example [`QuoteStatus::NoRouteFound`].
    pub fn retract(&mut self, status: QuoteStatus) {
        self.status = status;
        self.route = None;
        self.transaction = None;
        self.fee_breakdown = None;
        self.simulation_result = None;
        self.surplus = None;
        self.subsidy_amount = None;
        self.price_impact_bps = None;
        self.amount_out = BigUint::ZERO;
        self.amount_out_net_gas = BigUint::ZERO;
        self.gas_estimate = BigUint::ZERO;
    }

    /// Overrides the gas-adjusted net output (used by gas refinement and surplus overlay).
    pub(crate) fn set_amount_out_net_gas(&mut self, value: BigUint) {
        self.amount_out_net_gas = value;
    }

    /// Returns the order ID.
    pub fn order_id(&self) -> &str {
        &self.order_id
    }

    /// Returns the solution status.
    pub fn status(&self) -> QuoteStatus {
        self.status
    }

    /// Returns the route, if a valid route was found.
    pub fn route(&self) -> Option<&Route> {
        self.route.as_ref()
    }

    /// Returns a mutable reference to the route.
    pub(crate) fn route_mut(&mut self) -> Option<&mut Route> {
        self.route.as_mut()
    }

    /// Consumes this solution and returns the route.
    pub fn into_route(self) -> Option<Route> {
        self.route
    }

    /// Returns the input amount.
    pub fn amount_in(&self) -> &BigUint {
        &self.amount_in
    }

    /// Returns the output amount.
    pub fn amount_out(&self) -> &BigUint {
        &self.amount_out
    }

    /// Returns the estimated gas cost.
    pub fn gas_estimate(&self) -> &BigUint {
        &self.gas_estimate
    }

    /// Returns the price impact in basis points, if available.
    pub fn price_impact_bps(&self) -> Option<i32> {
        self.price_impact_bps
    }

    /// Returns the output amount minus gas cost in output token terms.
    pub fn amount_out_net_gas(&self) -> &BigUint {
        &self.amount_out_net_gas
    }

    /// Returns the block at which this solution was computed.
    pub fn block(&self) -> &BlockInfo {
        &self.block
    }

    /// Returns the algorithm name that found this solution.
    pub fn algorithm(&self) -> &str {
        &self.algorithm
    }

    /// Returns the name of the worker pool that produced this solution.
    ///
    /// Empty on a quote the router builds itself, such as the `NoRouteFound` placeholder.
    pub fn worker_pool(&self) -> &str {
        &self.worker_pool
    }

    /// Names the worker pool that produced this solution.
    ///
    /// Set by the router when it receives the quote, so that attribution survives ranking, the
    /// price guard and encoding — the stages after which the winner is finally known.
    pub(crate) fn set_worker_pool(&mut self, worker_pool: String) {
        self.worker_pool = worker_pool;
    }

    /// Returns the names of the post-processors that replaced the route of this solution, in
    /// config order.
    pub fn post_processed_by(&self) -> &[String] {
        &self.post_processed_by
    }

    /// Names the post-processors that replaced the route of this solution.
    ///
    /// Set by the worker that builds the quote.
    pub(crate) fn set_post_processed_by(&mut self, post_processed_by: Vec<String>) {
        self.post_processed_by = post_processed_by;
    }

    /// Returns the effective gas price at the time the route was computed.
    pub fn gas_price(&self) -> Option<&BigUint> {
        self.gas_price.as_ref()
    }

    /// Returns the encoded EVM transaction, if available.
    pub fn transaction(&self) -> Option<&Transaction> {
        self.transaction.as_ref()
    }

    /// Returns the fee breakdown, if encoding was requested.
    pub fn fee_breakdown(&self) -> Option<&FeeBreakdown> {
        self.fee_breakdown.as_ref()
    }

    /// Returns the optional on-chain simulation result.
    pub fn simulation_result(&self) -> Option<&SimulationResult> {
        self.simulation_result.as_ref()
    }

    /// Sets the on-chain simulation result in place.
    pub fn set_simulation_result(&mut self, result: SimulationResult) {
        self.simulation_result = Some(result);
    }

    /// Sets the fee breakdown in place.
    pub fn set_fee_breakdown(&mut self, fb: FeeBreakdown) {
        self.fee_breakdown = Some(fb);
    }

    /// Returns the sender address.
    pub fn sender(&self) -> &Bytes {
        &self.sender
    }

    /// Returns the receiver address.
    pub fn receiver(&self) -> &Bytes {
        &self.receiver
    }

    /// Returns the state overlay this quote was computed against.
    pub fn solved_against(&self) -> &StateLabel {
        &self.solved_against
    }

    /// Records why this order failed. Internal; skipped during serialization.
    pub(crate) fn set_no_route_cause(&mut self, cause: Option<SolveError>) {
        self.no_route_cause = cause;
    }

    /// Returns the recorded failure cause, if any.
    pub fn no_route_cause(&self) -> Option<&SolveError> {
        self.no_route_cause.as_ref()
    }

    /// Returns the no-route path reason, when the failure cause was a
    /// route-finding failure that reported one.
    pub fn no_route_reason(&self) -> Option<NoPathReason> {
        match self.no_route_cause.as_ref() {
            Some(SolveError::NoRouteFound { reason, .. }) => *reason,
            _ => None,
        }
    }
}

/// One event log a simulated call emitted, undecoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLog {
    /// The contract that emitted the event.
    pub address: Bytes,
    /// The indexed topics, the event signature first.
    pub topics: Vec<Bytes>,
    /// The ABI-encoded non-indexed fields.
    pub data: Bytes,
}

/// Outcome of simulating an encoded quote.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SimulationResult {
    /// The simulated router call returned an amount and consumed gas.
    Success {
        /// Amount returned by the router call.
        #[serde_as(as = "DisplayFromStr")]
        amount_out: BigUint,
        /// Gas consumed by the simulated call.
        gas_used: u64,
        /// Every event the call emitted, in emission order. Not serialized.
        #[serde(skip)]
        logs: Vec<EventLog>,
    },
    /// The simulated router call ran and reverted.
    Reverted {
        /// Readable reason the simulated call reverted.
        reason: String,
    },
    /// The simulated router call could not be run: setup, transport or timeout.
    Failure {
        /// Readable reason the simulation did not run.
        reason: String,
    },
    /// The node did not have the block that the simulation runs on, even after the retries.
    BlockUnavailable {
        /// Readable reason the node gave.
        reason: String,
    },
}

/// Status of an order solution.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteStatus {
    /// A valid route was found.
    Success,
    /// No route exists between the specified tokens.
    NoRouteFound,
    /// A route exists but available liquidity is insufficient.
    InsufficientLiquidity,
    /// The solver timed out before finding a route.
    Timeout,
    /// No solver workers are ready (e.g., market data not yet initialized).
    NotReady,
    /// The solution failed external price validation.
    PriceCheckFailed,
    /// A route was found, but it could not be encoded into router calldata. The quote carries no
    /// transaction. Other orders in the same request keep theirs.
    EncodingFailed,
}

impl From<AlgorithmError> for QuoteStatus {
    fn from(err: crate::algorithm::AlgorithmError) -> Self {
        match err {
            AlgorithmError::NoPath { .. } => QuoteStatus::NoRouteFound,
            AlgorithmError::InsufficientLiquidity => QuoteStatus::InsufficientLiquidity,
            AlgorithmError::Timeout { .. } => QuoteStatus::Timeout,
            AlgorithmError::ExactOutNotSupported => QuoteStatus::NoRouteFound,
            AlgorithmError::Other(_) => QuoteStatus::NoRouteFound,
            AlgorithmError::InvalidConfiguration { .. } => QuoteStatus::NoRouteFound,
            AlgorithmError::SimulationFailed { .. } => QuoteStatus::NoRouteFound,
            AlgorithmError::DataNotFound { .. } => QuoteStatus::NoRouteFound,
        }
    }
}

/// Block information at which a quote was computed.
///
/// Quotes are only valid for the block at which they were computed. Market
/// conditions may change in subsequent blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockInfo {
    /// Block number.
    number: u64,
    /// Block hash as a hex string.
    hash: String,
    /// Block timestamp in Unix seconds.
    timestamp: u64,
}

impl BlockInfo {
    /// Creates new block info.
    pub fn new(number: u64, hash: String, timestamp: u64) -> Self {
        Self { number, hash, timestamp }
    }

    /// Returns the block number.
    pub fn number(&self) -> u64 {
        self.number
    }

    /// Returns the block hash.
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// Returns the block timestamp in Unix seconds.
    pub fn timestamp(&self) -> u64 {
        self.timestamp
    }
}

// ============================================================================
// ROUTE & SWAP TYPES
// ============================================================================

/// A route consisting of one or more swaps, either sequential or split.
///
/// A route describes the path through components (liquidity pools) to execute a swap.
/// For sequential (multi-hop) swaps, the output of each swap becomes the input
/// of the next. For split swaps, the input is divided across multiple parallel
/// paths (each swap carries a `split` fraction).
#[must_use]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    /// Ordered sequence of swaps to execute.
    swaps: Vec<Swap>,
    /// Full `Token` objects keyed by address.
    ///
    /// Built-in algorithms add every token referenced by the swaps. Price-impact calculation
    /// and in-process encoding use this map. Serialization omits it, so a deserialized route
    /// has an empty map.
    #[serde(skip, default)]
    tokens: FxHashMap<Bytes, Token>,
    /// Amount out this route delivers if its pAMM legs fall back to the pools stamped on them.
    ///
    /// Set by the worker for routes that contain a `fallback:` leg; `None` for every other
    /// route. The router drops the candidate when this amount cannot clear `min_amount_out`,
    /// which stays derived from the pAMM quote and the user's slippage. In-process only —
    /// `#[serde(skip)]`, so it never enters the wire format.
    #[serde(skip, default)]
    fallback_amount_out: Option<BigUint>,
}

impl Route {
    /// Creates a new route from an ordered sequence of swaps.
    ///
    /// `tokens` is anything that yields address/token pairs -- a map of either hasher, or a
    /// sequence -- so building a route does not commit the caller to ours.
    ///
    /// # Errors
    ///
    /// Returns [`RouteValidationError::EmptyRoute`] if `swaps` is empty.
    pub fn new(
        swaps: Vec<Swap>,
        tokens: impl IntoIterator<Item = (Bytes, Token)>,
    ) -> Result<Self, RouteValidationError> {
        if swaps.is_empty() {
            return Err(RouteValidationError::EmptyRoute);
        }
        Ok(Self { swaps, tokens: tokens.into_iter().collect(), fallback_amount_out: None })
    }

    /// Sets the amount out this route delivers if its pAMM legs fall back.
    pub(crate) fn set_fallback_amount_out(&mut self, amount_out: BigUint) {
        self.fallback_amount_out = Some(amount_out);
    }

    /// Amount out this route delivers if its pAMM legs fall back to the pools stamped on them.
    /// `None` unless the worker computed one, which it does only for routes with a
    /// `fallback:` leg.
    pub fn fallback_amount_out(&self) -> Option<&BigUint> {
        self.fallback_amount_out.as_ref()
    }

    /// Returns the swaps in this route.
    pub fn swaps(&self) -> &[Swap] {
        &self.swaps
    }

    /// Returns a mutable reference to the swaps in this route.
    pub(crate) fn swaps_mut(&mut self) -> &mut [Swap] {
        &mut self.swaps
    }

    /// Consumes the route and returns its swaps.
    pub fn into_swaps(self) -> Vec<Swap> {
        self.swaps
    }

    /// Returns the route's token map.
    ///
    /// Built-in algorithms add every token referenced by the swaps. Custom, deserialized,
    /// test, and replay routes can have missing entries.
    pub(crate) fn tokens(&self) -> &FxHashMap<Bytes, Token> {
        &self.tokens
    }

    /// Returns the symbol for `address` from this route's token map. Returns `None` when the
    /// map has no entry for the address.
    ///
    /// This lets an external caller render a human-readable route without a separate token table.
    pub fn token_symbol(&self, address: &Address) -> Option<&str> {
        self.tokens
            .get(address)
            .map(|token| token.symbol.as_str())
    }
}

/// The result of a route-finding algorithm: a route plus its gas-adjusted net output.
///
/// `net_amount_out` is the output amount after subtracting gas costs converted to output token
/// units. It can be negative if gas exceeds output (e.g., tiny swaps or inaccurate gas
/// estimation). Used by the worker to populate `amount_out_net_gas` on `OrderQuote`.
#[derive(Debug, Clone)]
pub struct RouteResult {
    /// The route (sequence of swaps) to execute.
    route: Route,
    /// Net amount out after accounting for gas costs in output token terms.
    net_amount_out: BigInt,
    /// Effective gas price (in wei) at the time the route was computed.
    gas_price: BigUint,
    /// The amount the route commits to pay, when it has an exclusive leg that no router
    /// comparison priced.
    commitment: Option<Commitment>,
    /// The block of the market state the route was priced against.
    block: Option<BlockInfo>,
}

/// The amount an exclusive route commits to pay the user, and the amount of the route it was
/// measured against.
///
/// The worker pins the committed amount on the exclusive legs of the route it quotes. The
/// exclusive components capture what the route pays above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commitment {
    committed_amount_out: BigUint,
    reference_amount_out: BigUint,
}

impl Commitment {
    /// The route `amount_out` that the user gets.
    #[must_use]
    pub fn committed_amount_out(&self) -> &BigUint {
        &self.committed_amount_out
    }

    /// The `amount_out` of the route that the committed amount improves on.
    #[must_use]
    pub fn reference_amount_out(&self) -> &BigUint {
        &self.reference_amount_out
    }
}

impl RouteResult {
    /// Creates a new route result.
    pub fn new(route: Route, net_amount_out: BigInt, gas_price: BigUint) -> Self {
        Self { route, net_amount_out, gas_price, commitment: None, block: None }
    }

    /// Records the block of the market state the route was priced against.
    ///
    /// The market can move on while a solve runs, so the worker quotes this block rather than the
    /// one it read before the solve. Without it, the worker falls back to that earlier block.
    #[must_use]
    pub fn with_block(mut self, block: BlockInfo) -> Self {
        self.block = Some(block);
        self
    }

    /// The block of the market state the route was priced against, if the algorithm recorded it.
    #[must_use]
    pub fn block(&self) -> Option<&BlockInfo> {
        self.block.as_ref()
    }

    /// Commits the route to pay `committed_amount_out`, measured against a route that paid
    /// `reference_amount_out`.
    #[must_use]
    pub fn with_commitment(
        mut self,
        committed_amount_out: BigUint,
        reference_amount_out: BigUint,
    ) -> Self {
        self.commitment = Some(Commitment { committed_amount_out, reference_amount_out });
        self
    }

    /// The commitment of the route, if it has one.
    #[must_use]
    pub fn commitment(&self) -> Option<&Commitment> {
        self.commitment.as_ref()
    }

    /// The route this result carries.
    pub fn route(&self) -> &Route {
        &self.route
    }

    pub(crate) fn into_route(self) -> Route {
        self.route
    }

    pub(crate) fn route_mut(&mut self) -> &mut Route {
        &mut self.route
    }

    /// Output less gas, priced in the output token.
    #[must_use]
    pub fn net_amount_out(&self) -> &BigInt {
        &self.net_amount_out
    }

    pub(crate) fn gas_price(&self) -> &BigUint {
        &self.gas_price
    }
}

impl Route {
    /// Returns the number of hops (swaps) in this route.
    pub fn hop_count(&self) -> usize {
        self.swaps.len()
    }

    /// Returns a human-readable path description (e.g., "WETH -> USDC -> DAI").
    ///
    /// Falls back to token address if token not found in the provided map.
    pub fn path_description(&self, tokens: &FxHashMap<Address, Arc<Token>>) -> String {
        let mut symbols = Vec::with_capacity(self.swaps.len() + 1);

        for (i, swap) in self.swaps.iter().enumerate() {
            if i == 0 {
                let symbol = tokens
                    .get(&swap.token_in)
                    .map(|t| t.symbol.clone())
                    .unwrap_or_else(|| format!("{:?}", swap.token_in));
                symbols.push(symbol);
            }
            let symbol = tokens
                .get(&swap.token_out)
                .map(|t| t.symbol.clone())
                .unwrap_or_else(|| format!("{:?}", swap.token_out));
            symbols.push(symbol);
        }

        symbols.join(" -> ")
    }

    /// Returns the input token of the route (first swap's input).
    pub fn input_token(&self) -> Option<Address> {
        self.swaps
            .first()
            .map(|s| s.token_in.clone())
    }

    /// Total raw input the route consumes: the `amount_in` of every swap in the first branch
    /// collection, the swaps that divide the input token's balance. `None` for an empty route.
    ///
    /// Exact for a validated route whose input and output tokens differ: `validate_cycles` then
    /// forbids any swap from producing the input token, so nothing but the order's input feeds
    /// that collection.
    pub(crate) fn input_amount(&self) -> Option<BigUint> {
        let (_, first_collection) = branch_collections(&self.swaps, |swap| &swap.token_in)
            .into_iter()
            .next()?;
        Some(
            first_collection
                .iter()
                .fold(BigUint::ZERO, |total, swap| total + &swap.amount_in),
        )
    }

    /// Returns the output token of the route (last swap's output).
    pub fn output_token(&self) -> Option<Address> {
        self.swaps
            .last()
            .map(|s| s.token_out.clone())
    }

    /// Returns intermediate tokens (excluding input and output).
    pub fn intermediate_tokens(&self) -> Vec<Address> {
        if self.swaps.len() <= 1 {
            return vec![];
        }

        self.swaps[..self.swaps.len() - 1]
            .iter()
            .map(|s| s.token_out.clone())
            .collect()
    }

    /// What the route delivers in `token_out`, summed over the swaps that end there so a split
    /// route reports its whole output rather than one leg's.
    pub fn amount_out(&self, token_out: &Address) -> BigUint {
        self.swaps
            .iter()
            .filter(|swap| &swap.token_out == token_out)
            .map(|swap| &swap.amount_out)
            .sum()
    }

    /// Returns the total gas estimate for all swaps in this route (naive approach).
    pub fn total_gas(&self) -> BigUint {
        self.swaps
            .iter()
            .map(|s| &s.gas_estimate)
            .fold(BigUint::ZERO, |acc, g| acc + g)
    }

    /// Whether any swap in this route carries a committed amount, which marks an exclusive leg.
    pub fn has_exclusive_leg(&self) -> bool {
        self.swaps
            .iter()
            .any(|swap| swap.committed_amount_out.is_some())
    }

    /// Validates that the route is well-formed.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The route has no swaps
    /// - Consecutive swaps are not connected (output token != next input token)
    /// - A token appears more than once in the path unless it is both the first and last token
    ///   (Tycho execution only supports this type of cycle)
    pub fn validate(&self) -> Result<(), RouteValidationError> {
        if self.swaps.is_empty() {
            return Err(RouteValidationError::EmptyRoute);
        }
        if self.is_split() {
            return self.validate_split_route();
        }
        self.validate_sequential_route()
    }

    /// Validates a sequential (non-split) route.
    ///
    /// Checks:
    /// - Consecutive swaps are connected (output token == next input token)
    /// - No token appears more than once unless it is both the first and last token (simple
    ///   round-trip cycle)
    fn validate_sequential_route(&self) -> Result<(), RouteValidationError> {
        for window in self.swaps.windows(2) {
            if window[0].token_out != window[1].token_in {
                return Err(RouteValidationError::DisconnectedSwaps {
                    first_out: window[0].token_out.clone(),
                    second_in: window[1].token_in.clone(),
                });
            }
        }

        // Collect every token in the path:
        // A token may only repeat if it is both the first and last in the path.
        let first_token = &self.swaps[0].token_in;
        let last_token = &self.swaps[self.swaps.len() - 1].token_out;

        let mut seen = FxHashSet::default();
        seen.insert(first_token.clone());
        let last_idx = self.swaps.len() - 1;
        for (i, swap) in self.swaps.iter().enumerate() {
            if !seen.insert(swap.token_out.clone()) {
                // Duplicate token — only allowed if it's the last token
                // matching the first (simple round-trip cycle).
                if !(i == last_idx && swap.token_out == *first_token) {
                    return Err(RouteValidationError::UnsupportedCycle {
                        token: swap.token_out.clone(),
                        first: first_token.clone(),
                        last: last_token.clone(),
                    });
                }
            }
        }

        Ok(())
    }

    /// Returns `true` if the route contains any swaps with non-zero split
    /// fractions.
    pub fn is_split(&self) -> bool {
        self.swaps.iter().any(|s| s.split > 0.0)
    }

    /// Validates a split route.
    ///
    /// Collects swaps into branch collections by `token_in`, then checks:
    /// - Single-swap branch collections: `split` must be `0.0`
    /// - Multi-swap branch collections: all but the last must have `0.0 < split < 1.0`, the last
    ///   must have `split == 0.0` (remainder), and the sum must be strictly less than `1.0`
    /// - BFS connectivity: outputs of each branch collection connect to inputs of the next
    fn validate_split_route(&self) -> Result<(), RouteValidationError> {
        let swaps_by_token_in = branch_collections(&self.swaps, |swap| &swap.token_in);
        let token_in_to_index: FxHashMap<Address, usize> = swaps_by_token_in
            .iter()
            .enumerate()
            .map(|(index, (token_in, _))| (token_in.clone(), index))
            .collect();

        validate_split_amounts(&swaps_by_token_in)?;
        validate_bfs_connectivity(&swaps_by_token_in, &token_in_to_index)?;

        validate_dead_ends(&swaps_by_token_in, &self.swaps)?;
        validate_cycles(&swaps_by_token_in, &self.swaps)?;

        Ok(())
    }
}

/// Groups `items` by the token each consumes, in order of first appearance.
///
/// Each group is one branch collection: the swaps that divide the balance standing at a token,
/// whether one swap takes it all or several split it. The route validator checks a split route
/// collection by collection, and `spot_reference_output` visits them in the same order. The helper
/// itself only preserves first-seen order; that every producer of a token comes before its
/// consumers is a property of a validated route, guaranteed by `validate_cycles`.
pub(crate) fn branch_collections<'a, T>(
    items: &'a [T],
    token_in: impl Fn(&'a T) -> &'a Address,
) -> Vec<(Address, Vec<&'a T>)> {
    let mut index_by_token: FxHashMap<&'a Address, usize> = FxHashMap::default();
    let mut collections: Vec<(Address, Vec<&'a T>)> = Vec::new();
    for item in items {
        let token = token_in(item);
        match index_by_token.get(token) {
            Some(&index) => collections[index].1.push(item),
            None => {
                index_by_token.insert(token, collections.len());
                collections.push((token.clone(), vec![item]));
            }
        }
    }
    collections
}

fn validate_split_amounts(
    swaps_by_token_in: &[(Address, Vec<&Swap>)],
) -> Result<(), RouteValidationError> {
    for (token_in, branch_collection) in swaps_by_token_in {
        if branch_collection.len() == 1 {
            if branch_collection[0].split != 0.0 {
                return Err(RouteValidationError::InvalidSplit {
                    reason: format!(
                        "single swap for token_in {token_in} \
                         must have split == 0.0, got {}",
                        branch_collection[0].split
                    ),
                });
            }
            continue;
        }

        let mut sum = 0.0_f64;
        let last_idx = branch_collection.len() - 1;
        for (i, swap) in branch_collection.iter().enumerate() {
            if i < last_idx {
                if swap.split <= 0.0 || swap.split >= 1.0 {
                    return Err(RouteValidationError::InvalidSplit {
                        reason: format!(
                            "swap {} for token_in {token_in} \
                             must have 0.0 < split < 1.0, got {}",
                            i, swap.split
                        ),
                    });
                }
                sum += swap.split;
            } else if swap.split != 0.0 {
                return Err(RouteValidationError::InvalidSplit {
                    reason: format!(
                        "last branch in collection for token_in {token_in} \
                         must have split == 0.0 (remainder), got {}",
                        swap.split
                    ),
                });
            }
        }

        if sum >= 1.0 {
            return Err(RouteValidationError::InvalidSplit {
                reason: format!(
                    "split sum for token_in {token_in} must be \
                     < 1.0, got {sum}"
                ),
            });
        }
    }
    Ok(())
}

/// BFS connectivity: starting from the first branch collection's token_in,
/// expand through swap outputs to verify all branch collection inputs are
/// reachable.
fn validate_bfs_connectivity(
    swaps_by_token_in: &[(Address, Vec<&Swap>)],
    token_in_to_index: &FxHashMap<Address, usize>,
) -> Result<(), RouteValidationError> {
    let first_token = &swaps_by_token_in[0].0;
    let mut reachable: FxHashSet<&Address> = FxHashSet::default();
    reachable.insert(first_token);
    let mut tokens_to_visit: VecDeque<&Address> = VecDeque::new();
    tokens_to_visit.push_back(first_token);
    while let Some(token) = tokens_to_visit.pop_front() {
        if let Some(&idx) = token_in_to_index.get(token) {
            for swap in &swaps_by_token_in[idx].1 {
                if reachable.insert(&swap.token_out) {
                    tokens_to_visit.push_back(&swap.token_out);
                }
            }
        }
    }
    for (token_in, _) in swaps_by_token_in {
        if !reachable.contains(token_in) {
            return Err(RouteValidationError::DisconnectedSplitStart {
                token_in: token_in.clone(),
                start_token: first_token.clone(),
            });
        }
    }
    Ok(())
}

/// Dead-end detection: every swap output must either feed a later branch
/// collection or be the terminal output token.
fn validate_dead_ends(
    swaps_by_token_in: &[(Address, Vec<&Swap>)],
    swaps: &[Swap],
) -> Result<(), RouteValidationError> {
    let terminal_token = &swaps
        .last()
        .ok_or(RouteValidationError::EmptyRoute)?
        .token_out;
    let non_first_input_tokens: FxHashSet<&Address> = swaps_by_token_in
        .iter()
        .skip(1)
        .map(|(token_in, _)| token_in)
        .collect();
    for swap in swaps_by_token_in
        .iter()
        .flat_map(|(_, swaps)| swaps)
    {
        if !non_first_input_tokens.contains(&swap.token_out) && &swap.token_out != terminal_token {
            return Err(RouteValidationError::DisconnectedSplitEnd {
                token_out: swap.token_out.clone(),
                terminal_token: terminal_token.clone(),
            });
        }
    }
    Ok(())
}

/// Cycle detection: no swap output may match an earlier branch collection's
/// input. Exception: in a round-trip (first == terminal) outputs equal to
/// `first_token` are allowed, provided the route has more than one branch
/// collection — a single-collection round-trip is always rejected.
fn validate_cycles(
    swaps_by_token_in: &[(Address, Vec<&Swap>)],
    swaps: &[Swap],
) -> Result<(), RouteValidationError> {
    let terminal_token = &swaps
        .last()
        .ok_or(RouteValidationError::EmptyRoute)?
        .token_out;
    let first_token = &swaps_by_token_in[0].0;
    let is_round_trip = first_token == terminal_token;
    if is_round_trip && swaps_by_token_in.len() <= 1 {
        return Err(RouteValidationError::UnsupportedCycle {
            token: first_token.clone(),
            first: first_token.clone(),
            last: terminal_token.clone(),
        });
    }
    let mut earlier_inputs: FxHashSet<&Address> = FxHashSet::default();
    for (token_in, branch_collection) in swaps_by_token_in {
        earlier_inputs.insert(token_in);
        for swap in branch_collection {
            if !earlier_inputs.contains(&swap.token_out) {
                continue;
            }
            if !(is_round_trip && &swap.token_out == first_token) {
                return Err(RouteValidationError::UnsupportedCycle {
                    token: swap.token_out.clone(),
                    first: first_token.clone(),
                    last: terminal_token.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Errors that can occur when validating a [`Route`].
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum RouteValidationError {
    /// Route contains no swaps.
    #[error("route must contain at least one swap")]
    EmptyRoute,
    /// Adjacent swaps in the route do not share a token.
    #[non_exhaustive]
    #[error("swaps are not connected: {first_out} != {second_in}")]
    DisconnectedSwaps {
        /// Output token of the first swap.
        first_out: Address,
        /// Input token of the second swap.
        second_in: Address,
    },
    /// Route contains a cycle involving a token that is not start == end.
    #[non_exhaustive]
    #[error(
        "unsupported cycle: token {token} appears more than once in route \
         {first} -> ... -> {last} (only first == last cycles are supported)"
    )]
    UnsupportedCycle {
        /// Token that appears more than once.
        token: Address,
        /// First token in the route.
        first: Address,
        /// Last token in the route.
        last: Address,
    },
    /// A split route has invalid split fractions.
    #[non_exhaustive]
    #[error("invalid split route: {reason}")]
    InvalidSplit {
        /// Human-readable description of the violation.
        reason: String,
    },
    /// A swap output token is a dead end — not consumed by any later step
    /// in the route and not the terminal token.
    #[non_exhaustive]
    #[error(
        "disconnected split end: {token_out} is not consumed by any later step \
         in the route and is not the terminal token {terminal_token}"
    )]
    DisconnectedSplitEnd {
        /// The output token that leads nowhere.
        token_out: Address,
        /// The route's terminal token.
        terminal_token: Address,
    },
    /// A split's input token is not reachable from the route's start token.
    #[non_exhaustive]
    #[error(
        "disconnected split start: input {token_in} is not reachable \
         from start token {start_token}"
    )]
    DisconnectedSplitStart {
        /// Input token of the unreachable split.
        token_in: Address,
        /// The route's start token.
        start_token: Address,
    },
}

/// A single swap within a route.
///
/// Represents an atomic swap on a specific component (liquidity pool).
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Swap {
    /// Identifier of the component (liquidity pool).
    component_id: ComponentId,
    /// Protocol system identifier (e.g., "uniswap_v2", "uniswap_v3", "vm:balancer").
    protocol: String,
    /// Input token address.
    token_in: Address,
    /// Output token address.
    token_out: Address,
    /// Amount of input token (in token units, as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    amount_in: BigUint,
    /// Amount of output token (in token units, as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    amount_out: BigUint,
    /// Estimated gas cost for this swap (as decimal string).
    #[serde_as(as = "DisplayFromStr")]
    gas_estimate: BigUint,
    /// Protocol component to perform the swap.
    protocol_component: ProtocolComponent,
    /// Protocol state used to perform the swap.
    protocol_state: Box<dyn ProtocolSim>,
    /// Decimal of the amount to be swapped in this operation (for example, 0.5 means 50%)
    #[serde_as(as = "DisplayFromStr")]
    split: f64,
    /// Per-leg committed output for an exclusive swap.
    ///
    /// Set only on the exclusive legs of a surplus route. The encoding layer turns it into
    /// the protocol's exclusive-swap payload, which limits the taker's output to the committed
    /// amount; the component then captures `amount_out - committed_amount_out` as surplus,
    /// denominated in this swap's `token_out`. `None` for ordinary public swaps. In-process only —
    /// consumed by the encoder; `#[serde(skip)]` so it never enters the wire format.
    #[serde(skip)]
    committed_amount_out: Option<BigUint>,
    /// The pool this leg falls back to if it is a pAMM leg and the pAMM swap fails.
    ///
    /// Set by the worker on every `fallback:` leg (see
    /// `fallback::price_through_fallbacks`); `None` for every other swap. In-process only
    /// — consumed by the encoder; `#[serde(skip)]` so it never enters the wire format.
    #[serde(skip)]
    fallback: Option<FallbackLeg>,
}

/// The leg a pAMM swap becomes when the maker's quote fails on chain: the fallback pool, its state
/// at selection, and what it pays.
///
/// Chosen by the worker among the pools the market holds for the leg's pair, by best simulated
/// amount out for the leg's `amount_in`. `TychoFallbackRouter` runs it in place of the pAMM swap.
/// The component and state let the route be replayed through it and let the encoder read the
/// protocol data the router needs. In-process only: it never enters the wire format.
#[derive(Debug, Clone)]
pub struct FallbackLeg {
    /// The fallback pool's component, which carries its id and the data the encoder reads.
    protocol_component: ProtocolComponent,
    /// The fallback pool's state at selection time, so the route can be replayed through it.
    protocol_state: Box<dyn ProtocolSim>,
    /// What the fallback pool pays for the leg's `amount_in`, from the selection simulation.
    amount_out: BigUint,
}

impl FallbackLeg {
    /// Creates a fallback leg on `protocol_component`, priced at `amount_out` for the leg's input.
    pub fn new(
        protocol_component: ProtocolComponent,
        protocol_state: Box<dyn ProtocolSim>,
        amount_out: BigUint,
    ) -> Self {
        Self { protocol_component, protocol_state, amount_out }
    }

    /// Returns the fallback pool's component ID.
    pub fn component_id(&self) -> &str {
        &self.protocol_component.id
    }

    /// Returns the fallback pool's component.
    pub fn protocol_component(&self) -> &ProtocolComponent {
        &self.protocol_component
    }

    /// Returns the fallback pool's state at selection time.
    pub fn protocol_state(&self) -> &dyn ProtocolSim {
        self.protocol_state.as_ref()
    }

    /// Returns what the fallback pool pays for the leg's `amount_in`.
    pub fn amount_out(&self) -> &BigUint {
        &self.amount_out
    }
}

impl Swap {
    /// Creates a new swap.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        component_id: ComponentId,
        protocol: String,
        token_in: Address,
        token_out: Address,
        amount_in: BigUint,
        amount_out: BigUint,
        gas_estimate: BigUint,
        protocol_component: ProtocolComponent,
        protocol_state: Box<dyn ProtocolSim>,
    ) -> Self {
        Self {
            component_id,
            protocol,
            token_in,
            token_out,
            amount_in,
            amount_out,
            gas_estimate,
            protocol_component,
            protocol_state,
            split: 0.0,
            committed_amount_out: None,
            fallback: None,
        }
    }
    /// Sets the split fraction for this swap (e.g. 0.5 means 50% of a split route).
    pub fn with_split(mut self, split: f64) -> Self {
        self.split = split;
        self
    }

    /// Sets the token pair and the split of this swap, in place. The amounts, pool, and state
    /// remain unchanged.
    pub(crate) fn retarget(&mut self, token_in: Address, token_out: Address, split: f64) {
        self.token_in = token_in;
        self.token_out = token_out;
        self.split = split;
    }

    /// Attaches the pool this pAMM leg falls back to, in place.
    pub(crate) fn set_fallback(&mut self, fallback: FallbackLeg) {
        self.fallback = Some(fallback);
    }

    /// Sets the per-leg committed output for an exclusive swap.
    ///
    /// The router stamps this onto each exclusive leg of a surplus route so the encoding
    /// layer can build the leg's exclusive-swap payload. See [`Swap::committed_amount_out`].
    pub(crate) fn set_committed_amount_out(&mut self, committed_amount_out: BigUint) {
        self.committed_amount_out = Some(committed_amount_out);
    }

    /// Returns the component ID (liquidity pool) of the swap.
    pub fn component_id(&self) -> &str {
        &self.component_id
    }

    /// Returns the protocol identifier.
    pub fn protocol(&self) -> &str {
        &self.protocol
    }

    /// Returns the input token address.
    pub fn token_in(&self) -> &Address {
        &self.token_in
    }

    /// Returns the output token address.
    pub fn token_out(&self) -> &Address {
        &self.token_out
    }

    /// Returns the input amount.
    pub fn amount_in(&self) -> &BigUint {
        &self.amount_in
    }

    /// Returns the output amount.
    pub fn amount_out(&self) -> &BigUint {
        &self.amount_out
    }

    /// Returns the estimated gas cost for this swap.
    pub fn gas_estimate(&self) -> &BigUint {
        &self.gas_estimate
    }

    /// Returns the protocol component.
    pub fn protocol_component(&self) -> &ProtocolComponent {
        &self.protocol_component
    }

    /// Returns the protocol state.
    pub fn protocol_state(&self) -> &dyn ProtocolSim {
        self.protocol_state.as_ref()
    }

    /// Returns the split of this swap.
    pub fn split(&self) -> &f64 {
        &self.split
    }

    /// Returns the per-leg committed output, if this is the exclusive leg of a surplus route.
    ///
    /// `None` for ordinary public swaps. When `Some`, the encoding layer derives the leg's
    /// exclusive-swap payload from this and the leg's `amount_out`.
    pub fn committed_amount_out(&self) -> Option<&BigUint> {
        self.committed_amount_out.as_ref()
    }

    /// Returns the pool this leg falls back to, if it is a pAMM leg the worker stamped.
    ///
    /// `None` for every non-pAMM swap, and for a pAMM swap before the worker has selected one.
    pub fn fallback(&self) -> Option<&FallbackLeg> {
        self.fallback.as_ref()
    }

    /// Returns the account state Titan priced this swap's venue on, when this is a pAMM swap
    /// whose state carries it.
    ///
    /// `None` for every other swap, for a pAMM swap whose state carries none, and for overrides
    /// that do not convert to alloy's types. Quoting never reads them.
    pub fn simulation_overrides(&self) -> Option<SimulationOverrides> {
        match SwapOverrides::of(self) {
            SwapOverrides::Attached(overrides) => Some(overrides),
            SwapOverrides::NotPamm |
            SwapOverrides::Missing |
            SwapOverrides::ConversionFailed(_) => None,
        }
    }
}

/// An encoded EVM transaction ready to be submitted on-chain.
#[serde_as]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transaction {
    /// Contract address to call.
    to: Bytes,
    /// Native token value to send with the transaction.
    #[serde_as(as = "DisplayFromStr")]
    value: num_bigint::BigUint,
    /// ABI-encoded calldata.
    data: Vec<u8>,
    /// Byte offset of the client fee signature within `data`.
    /// Clients use this to patch the 65-byte EIP-712 signature into the calldata.
    #[serde(skip)]
    client_fee_signature_offset: Option<usize>,
}

impl Transaction {
    /// Creates a new transaction.
    pub fn new(to: Bytes, value: BigUint, data: Vec<u8>) -> Self {
        Self { to, value, data, client_fee_signature_offset: None }
    }

    /// Attaches the byte offset of the client fee signature within the calldata.
    pub fn with_client_fee_signature_offset(mut self, offset: usize) -> Self {
        self.client_fee_signature_offset = Some(offset);
        self
    }

    /// Returns the contract address to call.
    pub fn to(&self) -> &Bytes {
        &self.to
    }

    /// Returns the native token value to send.
    pub fn value(&self) -> &num_bigint::BigUint {
        &self.value
    }

    /// Returns the ABI-encoded calldata.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns the calldata for in-place edits.
    pub(crate) fn data_mut(&mut self) -> &mut Vec<u8> {
        &mut self.data
    }

    /// Byte offset of the client fee signature within `data`.
    pub fn client_fee_signature_offset(&self) -> Option<usize> {
        self.client_fee_signature_offset
    }
}

// ============================================================================
// PRIVATE HELPERS
// ============================================================================

/// Generates a default UserTransferType value.
fn default_transfer_type() -> UserTransferType {
    UserTransferType::TransferFrom
}
/// Generates a unique order ID using UUID v4.
fn generate_order_id() -> String {
    Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::algorithm::test_utils::{component, token, MockProtocolSim};

    #[test]
    fn test_no_route_reason_shim_extracts_nested_path_reason() {
        let mut quote = OrderQuote::new(
            "o1".to_string(),
            QuoteStatus::NoRouteFound,
            BigUint::ZERO,
            BigUint::ZERO,
            BigUint::ZERO,
            BigUint::ZERO,
            BlockInfo::new(0, String::new(), 0),
            String::new(),
            Bytes::default(),
            Bytes::default(),
            "0".to_string(),
        );
        assert_eq!(quote.no_route_reason(), None);

        quote.set_no_route_cause(Some(SolveError::no_route_found_with_reason(
            "o1",
            NoPathReason::NoGraphPath,
        )));
        assert_eq!(quote.no_route_reason(), Some(NoPathReason::NoGraphPath));

        quote.set_no_route_cause(Some(SolveError::QueueFull));
        assert_eq!(quote.no_route_reason(), None);
        assert!(matches!(quote.no_route_cause(), Some(SolveError::QueueFull)));
    }

    fn make_address(byte: u8) -> Address {
        Address::from([byte; 20])
    }

    fn make_order(token_in_byte: u8, token_out_byte: u8, amount: u64) -> Order {
        Order::new(
            make_address(token_in_byte),
            make_address(token_out_byte),
            BigUint::from(amount),
            OrderSide::Sell,
            make_address(0xAA),
        )
    }

    fn make_swap(token_in_byte: u8, token_out_byte: u8, amount_in: u64, amount_out: u64) -> Swap {
        let token_in = token(token_in_byte, "TIN");
        let token_out = token(token_out_byte, "TOUT");
        Swap::new(
            "component-1".to_string(),
            "uniswap_v2".to_string(),
            make_address(token_in_byte),
            make_address(token_out_byte),
            BigUint::from(amount_in),
            BigUint::from(amount_out),
            BigUint::from(100_000u64),
            component("test-component", &[token_in, token_out]),
            Box::new(MockProtocolSim::default()),
        )
    }

    #[rstest]
    #[case::none_required(&[], &[0x01, 0x02], true)]
    #[case::through_required(&[0x09], &[0x01, 0x09, 0x02], true)]
    #[case::every_one_visited(&[0x08, 0x09], &[0x01, 0x08, 0x09, 0x02], true)]
    #[case::one_of_two_missing(&[0x08, 0x09], &[0x01, 0x09, 0x02], false)]
    #[case::endpoint_and_intermediate(&[0x01, 0x09], &[0x01, 0x09, 0x02], true)]
    #[case::endpoint_and_missing(&[0x01, 0x09], &[0x01, 0x03, 0x02], false)]
    #[case::avoids_required(&[0x09], &[0x01, 0x03, 0x02], false)]
    #[case::input_is_required(&[0x01], &[0x01, 0x03, 0x02], true)]
    #[case::output_is_required(&[0x02], &[0x01, 0x03, 0x02], true)]
    fn test_visits_all_required_tokens(
        #[case] required: &[u8],
        #[case] path: &[u8],
        #[case] expected: bool,
    ) {
        let constraints = ResolvedRouteConstraints::default().with_required_tokens(
            required
                .iter()
                .map(|&byte| token(byte, "T").address),
        );
        let path: Vec<Address> = path
            .iter()
            .map(|&byte| token(byte, "T").address)
            .collect();

        assert_eq!(constraints.visits_all_required_tokens(&path), expected);
    }

    #[test]
    fn test_route_filter_with_only_required_tokens() {
        let filter = RouteConstraints::default().with_required_tokens([token(0x09, "X").address]);

        assert!(!filter.is_empty());
    }

    #[test]
    fn test_exclusions_with_only_required_tokens_exclude_nothing() {
        let constraints =
            ResolvedRouteConstraints::default().with_required_tokens([token(0x09, "X").address]);

        assert!(constraints.is_empty());
    }

    #[test]
    fn test_retain_excluded_protocols_keeps_the_rest_of_the_filter() {
        let pool = "pool".to_string();
        let tokens = [token(0x08, "E").address, token(0x09, "X").address];
        let filter = RouteConstraints::default()
            .with_excluded_pools([pool.clone()])
            .with_excluded_tokens([tokens[0].clone()])
            .with_required_tokens([tokens[1].clone()])
            .with_excluded_protocols(["uniswap_v2".to_string(), "bebop".to_string()]);

        let retained = filter.retain_excluded_protocols(|protocol| protocol != "bebop");

        let expected = RouteConstraints::default()
            .with_excluded_pools([pool])
            .with_excluded_tokens([tokens[0].clone()])
            .with_required_tokens([tokens[1].clone()])
            .with_excluded_protocols(["uniswap_v2".to_string()]);
        assert_eq!(retained, expected);
    }

    #[rstest]
    #[case::no_overlap(&[0x08], &[0x09], None)]
    #[case::overlap(&[0x08, 0x09], &[0x09], Some(0x09))]
    #[case::nothing_required(&[], &[0x09], None)]
    #[case::nothing_excluded(&[0x09], &[], None)]
    fn test_route_filter_validate(
        #[case] required: &[u8],
        #[case] excluded: &[u8],
        #[case] overlap: Option<u8>,
    ) {
        let addresses = |bytes: &[u8]| -> Vec<Address> {
            bytes
                .iter()
                .map(|&byte| token(byte, "T").address)
                .collect()
        };
        let filter = RouteConstraints::default()
            .with_required_tokens(addresses(required))
            .with_excluded_tokens(addresses(excluded));

        let result = filter.validate();

        match (overlap, result) {
            (None, Ok(())) => {}
            (Some(byte), Err(RouteConstraintsError::RequiredTokenExcluded { token })) => {
                assert_eq!(token, make_address(byte));
            }
            (expected, result) => panic!("expected overlap {expected:?}, got {result:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // Order Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_order_is_sell() {
        let order = make_order(0x01, 0x02, 1000);
        assert!(order.is_sell());
    }

    #[rstest]
    #[case::with_receiver(Some(0xBB), 0xBB)]
    #[case::without_receiver(None, 0xAA)]
    fn test_order_effective_receiver(#[case] receiver: Option<u8>, #[case] expected: u8) {
        let order = make_order(0x01, 0x02, 1000);
        let order = match receiver {
            Some(b) => order.with_receiver(make_address(b)),
            None => order,
        };
        assert_eq!(order.effective_receiver(), make_address(expected));
    }

    #[rstest]
    #[case::valid(0x01, 0x02, 1000, true, None)]
    #[case::same_tokens(0x01, 0x01, 1000, false, Some("SameTokens"))]
    #[case::zero_amount(0x01, 0x02, 0, false, Some("ZeroAmount"))]
    fn test_order_validation(
        #[case] token_in: u8,
        #[case] token_out: u8,
        #[case] amount: u64,
        #[case] should_pass: bool,
        #[case] error_type: Option<&str>,
    ) {
        let order = make_order(token_in, token_out, amount);
        let result = order.validate();

        assert_eq!(result.is_ok(), should_pass);
        if let Some(err_name) = error_type {
            let err = result.unwrap_err();
            match err_name {
                "SameTokens" => assert!(matches!(err, OrderValidationError::SameTokens)),
                "ZeroAmount" => assert!(matches!(err, OrderValidationError::ZeroAmount)),
                _ => panic!("Unknown error type"),
            }
        }
    }

    #[test]
    fn test_order_id_auto_generated() {
        let id = generate_order_id();
        assert!(!id.is_empty());
        assert!(id.contains('-')); // UUIDs contain dashes
    }

    fn make_quote(amount_out: u64) -> OrderQuote {
        OrderQuote::new(
            "order-1".to_string(),
            QuoteStatus::Success,
            BigUint::from(1_000u64),
            BigUint::from(amount_out),
            BigUint::from(100_000u64),
            BigUint::from(amount_out),
            BlockInfo::new(1, "0x1".to_string(), 1),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
    }

    #[test]
    fn test_surplus_round_trips_through_getters() {
        let committed = BigUint::from(990u64);
        let surplus = BigUint::from(15u64);
        let quote =
            make_quote(990).with_surplus(SurplusInfo::new(surplus.clone(), committed.clone()));

        assert_eq!(quote.surplus_amount(), Some(&surplus));
        assert_eq!(quote.committed_amount_out(), Some(&committed));
    }

    fn make_executable_quote() -> OrderQuote {
        let mut quote = make_quote(990)
            .with_route(make_route(vec![(0x01, 0x02)]))
            .with_price_impact_bps(5)
            .with_surplus(SurplusInfo::new(BigUint::from(15u64), BigUint::from(975u64)));
        quote.set_transaction(Transaction::new(Bytes::default(), BigUint::ZERO, vec![1, 2, 3]));
        quote.set_simulation_result(SimulationResult::Failure { reason: "test".to_string() });
        quote
    }

    #[test]
    fn test_retract_leaves_only_the_status_and_the_input() {
        let mut quote = make_executable_quote();
        let amount_in = quote.amount_in().clone();

        quote.retract(QuoteStatus::NoRouteFound);

        assert_eq!(quote.status(), QuoteStatus::NoRouteFound);
        assert!(quote.route().is_none());
        assert!(quote.transaction().is_none());
        assert!(quote.fee_breakdown().is_none());
        assert!(quote.simulation_result().is_none());
        assert!(quote.surplus_amount().is_none());
        assert!(quote.price_impact_bps().is_none());
        assert_eq!(*quote.amount_out(), BigUint::ZERO);
        assert_eq!(*quote.amount_out_net_gas(), BigUint::ZERO);
        assert_eq!(*quote.gas_estimate(), BigUint::ZERO);
        assert_eq!(*quote.amount_in(), amount_in);
    }

    #[test]
    fn test_set_amount_in_drops_what_was_encoded_for_the_old_amount() {
        let mut quote = make_executable_quote();

        quote.set_amount_in(BigUint::from(1_053u64));

        assert_eq!(*quote.amount_in(), BigUint::from(1_053u64));
        assert!(quote.transaction().is_none(), "the calldata pulled the old amount");
        assert!(quote.simulation_result().is_none());
        assert!(quote.route().is_some(), "the route still holds");
    }

    #[test]
    fn test_set_amount_out_moves_the_net_output_with_it() {
        // 990 out, 40 of it spent on gas.
        let mut quote = make_executable_quote();
        quote.set_amount_out_net_gas(BigUint::from(950u64));

        quote.set_amount_out(BigUint::from(970u64));
        assert_eq!(*quote.amount_out(), BigUint::from(970u64));
        assert_eq!(*quote.amount_out_net_gas(), BigUint::from(930u64));
        assert!(quote.transaction().is_some(), "the calldata is the caller's to keep");

        quote.set_amount_out(BigUint::from(990u64));
        assert_eq!(*quote.amount_out_net_gas(), BigUint::from(950u64));

        quote.set_amount_out(BigUint::from(10u64));
        assert_eq!(*quote.amount_out_net_gas(), BigUint::ZERO, "gas exceeds the output");
        quote.set_amount_out(BigUint::from(20u64));
        assert_eq!(*quote.amount_out_net_gas(), BigUint::ZERO, "by an amount no longer known");
    }

    #[test]
    fn test_with_slippage_keeps_the_other_options() {
        let options = EncodingOptions::new(0.005)
            .with_simulation()
            .with_calldata_watermark(b"fee".to_vec())
            .with_slippage(0.02);

        assert_eq!(options.slippage(), 0.02);
        assert!(options.simulate());
        assert_eq!(options.calldata_watermark(), Some(&b"fee"[..]));
    }

    #[test]
    fn public_quote_has_no_surplus() {
        let quote = make_quote(990);
        assert_eq!(quote.surplus_amount(), None);
        assert_eq!(quote.committed_amount_out(), None);
    }

    // -------------------------------------------------------------------------
    // Route Tests
    // -------------------------------------------------------------------------
    fn make_route(swaps: Vec<(u8, u8)>) -> Route {
        let swaps: Vec<Swap> = swaps
            .into_iter()
            .map(|(a, b)| make_swap(a, b, 1000, 990))
            .collect();
        Route::new(swaps, FxHashMap::default()).unwrap()
    }

    #[test]
    fn test_route_token_symbol_resolves_from_own_map() {
        let token_in = token(0x01, "TIN");
        let token_out = token(0x02, "TOUT");
        let tokens = FxHashMap::from_iter([
            (token_in.address.clone(), token_in.clone()),
            (token_out.address.clone(), token_out.clone()),
        ]);
        let route = Route::new(vec![make_swap(0x01, 0x02, 1000, 990)], tokens).unwrap();
        assert_eq!(route.token_symbol(&make_address(0x01)), Some("TIN"));
        assert_eq!(route.token_symbol(&make_address(0x02)), Some("TOUT"));
    }

    #[test]
    fn test_route_token_symbol_missing_returns_none() {
        // `make_route` builds with an empty token map: any address is unresolved.
        let route = make_route(vec![(0x01, 0x02)]);
        assert_eq!(route.token_symbol(&make_address(0x01)), None);
    }

    #[rstest]
    #[case::single(vec![(0x01, 0x02)], 1)]
    #[case::two_hops(vec![(0x01, 0x02), (0x02, 0x03)], 2)]
    #[case::three_hops(vec![(0x01, 0x02), (0x02, 0x03), (0x03, 0x04)], 3)]
    fn test_route_hop_count(#[case] swaps: Vec<(u8, u8)>, #[case] expected: usize) {
        let route = make_route(swaps);
        assert_eq!(route.hop_count(), expected);
    }

    #[rstest]
    #[case::single(vec![(0x01, 0x02)], Some(0x01))]
    #[case::multi(vec![(0x01, 0x02), (0x02, 0x03)], Some(0x01))]
    fn test_route_input_token(#[case] swaps: Vec<(u8, u8)>, #[case] expected: Option<u8>) {
        let route = make_route(swaps);
        assert_eq!(route.input_token(), expected.map(make_address));
    }

    #[rstest]
    #[case::single(vec![(0x01, 0x02)], Some(0x02))]
    #[case::multi(vec![(0x01, 0x02), (0x02, 0x03)], Some(0x03))]
    fn test_route_output_token(#[case] swaps: Vec<(u8, u8)>, #[case] expected: Option<u8>) {
        let route = make_route(swaps);
        assert_eq!(route.output_token(), expected.map(make_address));
    }

    #[rstest]
    #[case::single(vec![(0x01, 0x02)], vec![])]
    #[case::two_hops(vec![(0x01, 0x02), (0x02, 0x03)], vec![0x02])]
    #[case::three_hops(vec![(0x01, 0x02), (0x02, 0x03), (0x03, 0x04)], vec![0x02, 0x03])]
    fn test_route_intermediate_tokens(#[case] swaps: Vec<(u8, u8)>, #[case] expected: Vec<u8>) {
        let route = make_route(swaps);
        let intermediates = route.intermediate_tokens();
        assert_eq!(
            intermediates,
            expected
                .into_iter()
                .map(make_address)
                .collect::<Vec<_>>()
        );
    }

    #[rstest]
    #[case::single(1, 100_000u64)]
    #[case::two_swaps(2, 200_000u64)]
    #[case::three_swaps(3, 300_000u64)]
    fn test_route_total_gas(#[case] num_swaps: usize, #[case] expected_gas: u64) {
        let swaps: Vec<Swap> = (0..num_swaps)
            .map(|i| make_swap(i as u8, (i + 1) as u8, 1000, 990))
            .collect();
        let route = Route { swaps, tokens: FxHashMap::default(), fallback_amount_out: None };
        assert_eq!(route.total_gas(), BigUint::from(expected_gas));
    }

    #[test]
    fn test_route_new_rejects_empty() {
        let result = Route::new(vec![], FxHashMap::default());
        assert!(matches!(result, Err(RouteValidationError::EmptyRoute)));
    }

    #[rstest]
    #[case::valid_single(vec![(0x01, 0x02)], true, None)]
    #[case::valid_connected(vec![(0x01, 0x02), (0x02, 0x03)], true, None)]
    #[case::valid_first_last_cycle(vec![(0x01, 0x02), (0x02, 0x01)], true, None)]
    #[case::disconnected(vec![(0x01, 0x02), (0x03, 0x04)], false, Some("DisconnectedSwaps"))]
    #[case::unsupported_intermediate_cycle(
        vec![(0x01, 0x02), (0x02, 0x03), (0x03, 0x02)],
        false,
        Some("UnsupportedCycle")
    )]
    #[case::unsupported_mid_path_cycle(
        vec![(0x01, 0x02), (0x02, 0x01), (0x01, 0x03)],
        false,
        Some("UnsupportedCycle")
    )]
    fn test_route_validation(
        #[case] swaps: Vec<(u8, u8)>,
        #[case] should_pass: bool,
        #[case] error_type: Option<&str>,
    ) {
        let route = make_route(swaps);
        let result = route.validate();

        assert_eq!(result.is_ok(), should_pass);
        if let Some(err_name) = error_type {
            let err = result.unwrap_err();
            match err_name {
                "DisconnectedSwaps" => {
                    assert!(matches!(err, RouteValidationError::DisconnectedSwaps { .. }))
                }
                "UnsupportedCycle" => {
                    assert!(matches!(err, RouteValidationError::UnsupportedCycle { .. }))
                }
                _ => panic!("Unknown error type"),
            }
        }
    }

    // -------------------------------------------------------------------------
    // Split Route Validation Tests
    // -------------------------------------------------------------------------

    fn make_split_swap(token_in: u8, token_out: u8, split: f64) -> Swap {
        make_swap(token_in, token_out, 1000, 990).with_split(split)
    }

    #[test]
    fn test_input_amount_sums_first_branch_collection() {
        //        ┌──[60%: 600]──┐
        //   A ───┤              ├─── B ───[rem: 980]─── C
        //        └──[rem: 400]──┘
        // The A collection consumes 1000 in total; the downstream B swap does not count.
        let swaps = vec![
            make_swap(0x01, 0x02, 600, 590).with_split(0.6),
            make_swap(0x01, 0x02, 400, 390),
            make_swap(0x02, 0x03, 980, 970),
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(route.validate().is_ok());
        assert_eq!(route.input_amount(), Some(BigUint::from(1000u64)));
    }

    #[test]
    fn test_validate_interior_split_valid() {
        //     ┌──[50%]──┐
        // A → B         C
        //     └──[rem]──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.0),
            make_split_swap(0x02, 0x03, 0.5),
            make_split_swap(0x02, 0x03, 0.0),
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(route.validate().is_ok());
    }

    #[test]
    fn test_validate_interior_split_no_remainder() {
        //     ┌──[50%]──┐
        // A → B         C   ERROR: last swap has split=0.3, not 0.0
        //     └──[30%]──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.0),
            make_split_swap(0x02, 0x03, 0.5),
            make_split_swap(0x02, 0x03, 0.3),
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::InvalidSplit { .. }));
    }

    #[test]
    fn test_validate_interior_split_sum_exceeds_one() {
        //     ┌──[60%]──┐
        // A → B──[50%]──C   ERROR: 0.6 + 0.5 ≥ 1.0
        //     └──[rem]──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.0),
            make_split_swap(0x02, 0x03, 0.6),
            make_split_swap(0x02, 0x03, 0.5),
            make_split_swap(0x02, 0x03, 0.0),
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::InvalidSplit { .. }));
    }

    #[test]
    fn test_validate_source_split_valid() {
        //   ┌──[50%]── B ──┐
        // A │               D
        //   └──[rem]── C ──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.5),
            make_split_swap(0x01, 0x03, 0.0),
            make_swap(0x02, 0x04, 490, 480),
            make_swap(0x03, 0x04, 490, 480),
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(route.validate().is_ok());
    }

    #[test]
    fn test_validate_split_single_swap_nonzero_split() {
        // A ──[50%]── B   ERROR: single swap must have split=0.0
        let swaps = vec![make_split_swap(0x01, 0x02, 0.5)];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::InvalidSplit { .. }));
    }

    #[test]
    fn test_validate_split_unreachable_branch_collection() {
        //   ┌──[50%]──┐
        // A │          B    C → D   ERROR: C unreachable from A
        //   └──[rem]──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.5), // A→B
            make_split_swap(0x01, 0x02, 0.0), // A→B (remainder)
            make_swap(0x03, 0x04, 490, 480),  // C→D (unreachable)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::DisconnectedSplitStart { .. }));
    }

    #[test]
    fn test_validate_split_dead_end() {
        //   ┌──[50%]── B → D   ERROR: dead end, D not consumed
        // A │
        //   └──[rem]── C → E   (terminal)
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.5), // A→B
            make_split_swap(0x01, 0x03, 0.0), // A→C
            make_swap(0x02, 0x04, 490, 480),  // B→D (dead end)
            make_swap(0x03, 0x05, 490, 480),  // C→E (terminal)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::DisconnectedSplitEnd { .. }));
    }

    #[test]
    fn test_validate_split_cycle() {
        //     ┌──[50%]── C ──┐
        // A → B               → B   ERROR: C→B and D→B cycle back
        //     └──[rem]── D ──┘
        let swaps = vec![
            make_swap(0x01, 0x02, 1000, 990),                // A→B
            make_swap(0x02, 0x03, 990, 980).with_split(0.5), // B→C
            make_swap(0x02, 0x04, 490, 480).with_split(0.0), // B→D remainder
            make_swap(0x03, 0x02, 980, 970),                 // C→B (cycle)
            make_swap(0x04, 0x02, 480, 470),                 // D→B (cycle)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::UnsupportedCycle { .. }));
    }

    #[test]
    fn test_validate_split_round_trip_valid() {
        //   ┌──[50%]── B ──┐
        // A │               D → A   (round-trip back to start)
        //   └──[rem]── C ──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.5), // A→B
            make_split_swap(0x01, 0x03, 0.0), // A→C
            make_swap(0x02, 0x04, 490, 480),  // B→D
            make_swap(0x03, 0x04, 490, 480),  // C→D
            make_swap(0x04, 0x01, 960, 950),  // D→A (round-trip)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(route.validate().is_ok());
    }

    #[test]
    fn test_validate_split_round_trip_valid_from_multiple_branch_collections() {
        //       ┌──[40%]── C ──┐
        // A → B │               → A   (round-trip back to start)
        //       └──[rem]── D ──┘
        let swaps = vec![
            make_swap(0x01, 0x02, 960, 950),  // A→B
            make_split_swap(0x02, 0x03, 0.4), // B→C
            make_split_swap(0x02, 0x04, 0.0), // B→D
            make_swap(0x03, 0x01, 960, 950),  // C→A (round-trip)
            make_swap(0x04, 0x01, 960, 950),  // D→A (round-trip)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(route.validate().is_ok());
    }

    #[test]
    fn test_validate_split_single_branch_collection_round_trip() {
        //   ┌──[50%]──┐
        // A │         │ A   ERROR: single branch collection cycling back to start
        //   └──[rem]──┘
        let swaps = vec![
            make_split_swap(0x01, 0x01, 0.5), // A→A
            make_split_swap(0x01, 0x01, 0.0), // A→A (remainder)
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        let err = route.validate().unwrap_err();
        assert!(matches!(err, RouteValidationError::UnsupportedCycle { .. }));
    }

    // -------------------------------------------------------------------------
    // Serialization Tests - BigUint as String
    // -------------------------------------------------------------------------

    #[test]
    fn test_order_serializes_amount_as_string() {
        let order = make_order(0x01, 0x02, 1_000_000_000_000_000_000);
        let json = serde_json::to_string(&order).unwrap();

        assert!(json.contains(r#""amount":"1000000000000000000""#));
        assert!(!json.contains(r#""amount":1000000000000000000"#));
    }

    #[test]
    fn test_order_deserializes_amount_from_string() {
        let json = r#"{
            "token_in": "0x0101010101010101010101010101010101010101",
            "token_out": "0x0202020202020202020202020202020202020202",
            "amount": "1000000000000000000",
            "side": "sell",
            "sender": "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }"#;

        let order: Order = serde_json::from_str(json).unwrap();
        assert_eq!(order.amount, BigUint::from(1_000_000_000_000_000_000u64));
    }

    #[test]
    fn test_swap_serializes_amounts_as_strings() {
        let swap = make_swap(0x01, 0x02, 1_000_000_000, 999_000_000);
        let json = serde_json::to_string(&swap).unwrap();

        assert!(json.contains(r#""amount_in":"1000000000""#));
        assert!(json.contains(r#""amount_out":"999000000""#));
        assert!(json.contains(r#""gas_estimate":"100000""#));
    }

    #[test]
    fn test_swap_deserializes_amounts_from_strings() {
        let json = r#"{
            "component_id": "component-1",
            "protocol": "uniswap_v2",
            "token_in": "0x0101010101010101010101010101010101010101",
            "token_out": "0x0202020202020202020202020202020202020202",
            "amount_in": "1000000000000000000",
            "amount_out": "999000000000000000",
            "gas_estimate": "150000",
            "split": "0",
            "protocol_component": {
                "id": "test-component",
                "protocol_system": "uniswap_v2",
                "protocol_type_name": "swap",
                "chain": "ethereum",
                "tokens": [
                    "0x0101010101010101010101010101010101010101",
                    "0x0202020202020202020202020202020202020202"
                ],
                "contract_addresses": [],
                "static_attributes": {},
                "change": "Update",
                "creation_tx": "0x",
                "created_at": "1970-01-01T00:00:00"
            },
            "protocol_state": {
                "protocol": "MockProtocolSim",
                "state": {
                    "spot_price": 2,
                    "gas": 50000,
                    "liquidity": 340282366920938463463374607431768211455,
                    "fee": 0.0
                }
            }
        }"#;

        let swap: Swap = serde_json::from_str(json).unwrap();
        assert_eq!(swap.amount_in, BigUint::from(1_000_000_000_000_000_000u64));
        assert_eq!(swap.amount_out, BigUint::from(999_000_000_000_000_000u64));
        assert_eq!(swap.gas_estimate, BigUint::from(150_000u64));
    }

    #[test]
    fn test_large_amounts_serialize_correctly() {
        // 2^256 - 1, larger than JS safe integer (2^53 - 1)
        let large_amount = BigUint::parse_bytes(
            b"115792089237316195423570985008687907853269984665640564039457584007913129639935",
            10,
        )
        .unwrap();

        let order = Order::new(
            make_address(0x01),
            make_address(0x02),
            large_amount.clone(),
            OrderSide::Sell,
            make_address(0xAA),
        );

        let json = serde_json::to_string(&order).unwrap();
        assert!(json.contains(
            r#""amount":"115792089237316195423570985008687907853269984665640564039457584007913129639935""#
        ));

        // Round-trip preserves value
        let deserialized: Order = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.amount, large_amount);
    }

    #[test]
    fn test_solution_serializes_amounts_as_strings() {
        let solution = Quote::new(vec![], BigUint::from(500_000u64), 10);

        let json = serde_json::to_string(&solution).unwrap();
        assert!(json.contains(r#""total_gas_estimate":"500000""#));
    }

    // -------------------------------------------------------------------------
    // path_description Tests
    // -------------------------------------------------------------------------

    fn make_token(byte: u8, symbol: &str) -> Token {
        use tycho_simulation::evm::tycho_models::Chain;
        Token {
            address: make_address(byte),
            symbol: symbol.to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: Chain::Ethereum,
            quality: 100,
        }
    }

    #[rstest]
    #[case::single_hop(vec![(0x01, 0x02)], vec![(0x01, "WETH"), (0x02, "USDC")], "WETH -> USDC")]
    #[case::multi_hop(
        vec![(0x01, 0x02), (0x02, 0x03)],
        vec![(0x01, "WETH"), (0x02, "USDC"), (0x03, "DAI")],
        "WETH -> USDC -> DAI"
    )]
    #[case::cyclic(
        vec![(0x01, 0x02), (0x02, 0x01)],
        vec![(0x01, "WETH"), (0x02, "USDC")],
        "WETH -> USDC -> WETH"
    )]
    #[case::unknown_tokens(
        vec![(0x01, 0x02)],
        vec![],
        "Bytes(0x0101010101010101010101010101010101010101) -> Bytes(0x0202020202020202020202020202020202020202)"
    )]
    fn test_path_description(
        #[case] swaps: Vec<(u8, u8)>,
        #[case] token_data: Vec<(u8, &str)>,
        #[case] expected: &str,
    ) {
        let route = make_route(swaps);
        let tokens: FxHashMap<Address, Arc<Token>> = token_data
            .into_iter()
            .map(|(byte, symbol)| {
                let t = make_token(byte, symbol);
                (t.address.clone(), Arc::new(t))
            })
            .collect();

        assert_eq!(route.path_description(&tokens), expected);
    }

    // -------------------------------------------------------------------------
    // ClientFeeParams & EncodingOptions Tests
    // -------------------------------------------------------------------------

    fn make_client_fee_params() -> ClientFeeParams {
        ClientFeeParams::new(
            100,
            Bytes::from(make_address(0xBB).as_ref()),
            BigUint::from(500_000u64),
            1_893_456_000u64,
            Bytes::from(vec![0xAB; 65]),
        )
    }

    #[test]
    fn test_client_fee_params_serde_roundtrip() {
        let fee = make_client_fee_params();
        let json = serde_json::to_string(&fee).unwrap();

        assert!(json.contains(r#""max_contribution":"500000""#));
        assert!(json.contains(r#""deadline":1893456000"#));

        let deserialized: ClientFeeParams = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.bps(), fee.bps());
        assert_eq!(*deserialized.max_contribution(), *fee.max_contribution());
        assert_eq!(deserialized.deadline(), fee.deadline());
    }

    #[test]
    fn test_encoding_options_serde_with_client_fee() {
        let fee = make_client_fee_params();
        let opts = EncodingOptions::new(0.005).with_client_fee_params(fee);
        let json = serde_json::to_string(&opts).unwrap();

        let deserialized: EncodingOptions = serde_json::from_str(&json).unwrap();
        assert!(deserialized
            .client_fee_params()
            .is_some());
        assert_eq!(
            deserialized
                .client_fee_params()
                .unwrap()
                .bps(),
            100
        );
        assert!((deserialized.slippage() - 0.005).abs() < f64::EPSILON);
    }

    #[test]
    fn test_encoding_options_jit_router_not_serialized() {
        let opts = EncodingOptions::new(0.005).with_jit_router(true);
        assert!(opts.jit_router());

        let json = serde_json::to_string(&opts).unwrap();
        assert!(!json.contains("jit_router"), "jit_router leaked onto the wire: {json}");
        let deserialized: EncodingOptions = serde_json::from_str(&json).unwrap();
        assert!(!deserialized.jit_router());
    }

    #[test]
    fn test_encoding_options_calldata_watermark_not_serialized() {
        let opts = EncodingOptions::new(0.005).with_calldata_watermark("propeller/acme");
        assert_eq!(opts.calldata_watermark(), Some(&b"propeller/acme"[..]));

        let json = serde_json::to_string(&opts).unwrap();
        assert!(!json.contains("watermark"), "watermark leaked onto the wire: {json}");
        let deserialized: EncodingOptions = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.calldata_watermark(), None);
    }

    #[test]
    fn test_validate_split_topology_with_all_zero_splits() {
        // Diamond topology but all split fractions are 0.0.
        // is_split() returns false, so validate_sequential_route() runs
        // and rejects the route (connectivity breaks at the second A→ swap).
        //   ┌──[0.0]── B ──┐
        // A │               D
        //   └──[0.0]── C ──┘
        let swaps = vec![
            make_split_swap(0x01, 0x02, 0.0), // A→B
            make_split_swap(0x01, 0x03, 0.0), // A→C
            make_swap(0x02, 0x04, 490, 480),  // B→D
            make_swap(0x03, 0x04, 490, 480),  // C→D
        ];
        let route = Route::new(swaps, FxHashMap::default()).expect("non-empty route");
        assert!(matches!(route.validate(), Err(RouteValidationError::DisconnectedSwaps { .. })));
    }

    #[test]
    fn test_is_split_detection() {
        // A → B                     (no split)
        let route_single = make_route(vec![(0x01, 0x02)]);
        assert!(!route_single.is_split());

        // A → B → C                 (no split)
        let route_multi = make_route(vec![(0x01, 0x02), (0x02, 0x03)]);
        assert!(!route_multi.is_split());

        //     ┌──[60%]──┐
        // A → B         C           (interior split)
        //     └──[rem]──┘
        let swaps_interior = vec![
            make_swap(0x01, 0x02, 1000, 990),                // A→B, no split
            make_swap(0x02, 0x03, 594, 580).with_split(0.6), // B→C via P2, 60%
            make_swap(0x02, 0x03, 396, 385),                 // B→C via P3, remainder
        ];
        let route_interior =
            Route::new(swaps_interior, FxHashMap::default()).expect("non-empty route");
        assert!(route_interior.is_split());

        //   ┌──[60%]── B ──┐
        // A │               C       (source-level split)
        //   └──[rem]── D ──┘
        let swaps_source = vec![
            make_swap(0x01, 0x02, 600, 590).with_split(0.6), // A→B, 60%
            make_swap(0x02, 0x03, 590, 580),                 // B→C
            make_swap(0x01, 0x04, 400, 390),                 // A→D, remainder
            make_swap(0x04, 0x03, 390, 380),                 // D→C
        ];
        let route_source = Route::new(swaps_source, FxHashMap::default()).expect("non-empty route");
        assert!(route_source.is_split());
    }

    #[test]
    fn test_encoding_options_serde_without_client_fee() {
        let opts = EncodingOptions::new(0.01);
        let json = serde_json::to_string(&opts).unwrap();

        assert!(!json.contains("client_fee_params"));

        let deserialized: EncodingOptions = serde_json::from_str(&json).unwrap();
        assert!(deserialized
            .client_fee_params()
            .is_none());
    }

    #[test]
    fn test_encoding_options_simulation_defaults_to_disabled() {
        assert!(!EncodingOptions::new(0.01).simulate());
    }

    #[test]
    fn test_encoding_options_with_simulation_enables_simulation() {
        assert!(EncodingOptions::new(0.01)
            .with_simulation()
            .simulate());
    }

    #[rstest]
    #[case::nan(f64::NAN)]
    #[case::negative(-0.01)]
    #[case::one(1.0)]
    #[case::above_one(1.01)]
    #[case::infinite(f64::INFINITY)]
    fn test_encoding_options_validate_rejects_slippage(#[case] slippage: f64) {
        let err = EncodingOptions::new(slippage)
            .validate()
            .expect_err("slippage outside [0, 1) is rejected");

        assert!(matches!(err, EncodingOptionsError::InvalidSlippage(_)), "{err:?}");
    }

    #[rstest]
    #[case::zero(0.0)]
    #[case::typical(0.005)]
    #[case::just_below_one(0.999)]
    fn test_encoding_options_validate_accepts_slippage(#[case] slippage: f64) {
        EncodingOptions::new(slippage)
            .validate()
            .expect("slippage in [0, 1) is accepted");
    }

    fn client_fee_params_with_bps(bps: u16) -> ClientFeeParams {
        ClientFeeParams::new(bps, Bytes::from([0xAAu8; 20]), BigUint::ZERO, 1, Bytes::default())
    }

    #[rstest]
    #[case::zero(0)]
    #[case::whole_output(10_000)]
    fn test_encoding_options_validate_accepts_client_fee(#[case] bps: u16) {
        EncodingOptions::new(0.005)
            .with_client_fee_params(client_fee_params_with_bps(bps))
            .validate()
            .expect("a fee up to 100% is accepted");
    }

    #[rstest]
    #[case::just_above(10_001)]
    #[case::max(u16::MAX)]
    fn test_encoding_options_validate_rejects_client_fee(#[case] bps: u16) {
        let err = EncodingOptions::new(0.005)
            .with_client_fee_params(client_fee_params_with_bps(bps))
            .validate()
            .expect_err("a fee above 100% is rejected");

        let EncodingOptionsError::ClientFeeTooHigh { bps: rejected } = err else {
            panic!("expected ClientFeeTooHigh, got {err:?}");
        };
        assert_eq!(rejected, bps);
    }
}
