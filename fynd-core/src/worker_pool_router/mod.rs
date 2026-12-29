//! Orchestrates multiple solver pools to find the best quote per request.
//!
//! The WorkerPoolRouter sits between the API layer and multiple solver pools.
//! It fans out each order to all configured solvers, manages timeouts,
//! selects the best quote based on `amount_out_net_gas`, and optionally
//! encodes the winning solution into an on-chain transaction.

//! # Responsibilities
//!
//! 1. **Fan-out**: Distribute each order to solver pools. Its distribution algorithm can be
//!    customized, but initially it's set to relay to all solvers.
//! 2. **Timeout**: Cancel if solver response takes too long
//! 3. **Collection**: Wait for N responses OR timeout per order
//! 4. **Gas refinement**: Before ranking across worker pools, replace each candidate's naive
//!    `route.total_gas()` estimate (used internally by algorithms for ranking within a worker pool)
//!    with the more accurate `estimate_gas_usage` from tycho-execution, which accounts for token
//!    transfer costs and router overhead. The `amount_out_net_gas` values are rescaled
//!    proportionally so the final ranking reflects realistic execution cost.
//! 5. **Selection**: Choose best quote (max refined `amount_out_net_gas`)
//! 6. **Encoding**: If [`EncodingOptions`] are provided in the request, encode winning solutions
//!    into executable on-chain transactions via the [`encoding::encoder::Encoder`]

mod allocation;
pub mod config;
mod instrumentation;
#[cfg(test)]
mod log_capture;

use std::{
    borrow::Cow,
    sync::Arc,
    time::{Duration, Instant},
};

pub use allocation::ExclusiveAccess;
use allocation::{allocate, validate_pool_allowlist, Allocation, OrderClass};
use config::WorkerPoolRouterConfig;
use futures::stream::{FuturesUnordered, StreamExt};
use instrumentation::{record_quote_comparison, simulated_label, simulation_outcome};
use metrics::{counter, gauge, histogram};
use num_bigint::BigUint;
use num_traits::{CheckedSub, ToPrimitive, Zero};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use tycho_execution::encoding::{
    evm::gas_estimator::estimate_gas_usage,
    models::{Solution, Strategy},
};
use tycho_simulation::tycho_common::{
    models::{Chain, NativeAsset},
    Bytes,
};

use crate::{
    bps,
    derived::{types::mul_div_ceil, SharedDerivedDataRef, TokenGasPrices},
    encoding::encoder::Encoder,
    exclusive_protocol::SettleContext,
    exclusive_route::{
        attach_price_reports, exclusive_leg_captures, exclusive_legs, exclusive_route_shape,
        is_exclusive_leg, matched_commitment, pin_commitment, record_gas_token_amount,
        routes_through_exclusive, settle_commitment, to_gas_token_wei, ExclusiveRouteShape,
        RouteOutput, Settlement, USER_IMPROVEMENT_SHARE_BPS, WEI_PER_GAS_TOKEN,
    },
    feed::{protocol_registry::is_rfq_protocol, pyth_report::LatestPythReport},
    price_guard::guard::PriceGuard,
    simulation::{
        pamm_overrides,
        simulator::{QuoteSimulator, SimulationPurpose},
    },
    types::{ComponentId, RouteRejection, Swap},
    worker_pool::task_queue::TaskQueueHandle,
    BlockInfo, EncodingOptions, Order, OrderQuote, OrderSide, Quote, QuoteOptions, QuoteRequest,
    QuoteStatus, SolveError, SolveParams,
};

/// Reported when a request asks for simulation on a server started without `--enable-simulation`.
const SIMULATION_UNAVAILABLE: &str =
    "simulation requested but simulation is not enabled on this server";

/// The fee in basis points that the protocol takes from an exclusive leg. It applies when the
/// public worker pools find no route in the solve timeout.
///
/// Without a public quote there is no reference price. The protocol takes this fee and the user
/// gets the rest. The value is the fee of Ekubo's most used ETH/USDC pool. This keeps the quote
/// competitive with the other solvers.
const NO_PUBLIC_ROUTE_FEE_BPS: u32 = 5;

/// Which liquidity a solver pool (a group of workers) routes through, and therefore what its
/// candidates mean in a quote.
///
/// A `PublicOnly` worker pool routes only through public liquidity and provides the committed
/// (quoted) reference output; its workers filter exclusive components out of their graphs. An
/// `IncludeExclusive` worker pool applies no filtering — its workers ingest whatever the
/// deployment's stream delivers. In a deployment opted into exclusive components at the stream
/// filter, an `IncludeExclusive` worker pool may beat the public reference — in which case the
/// protocol captures the surplus. Without that opt-in, no exclusive components ever arrive and
/// the two scopes behave identically.
///
/// Serialized in snake_case (`"public_only"` / `"include_exclusive"`) in `worker_pools.toml` via
/// [`PoolConfig`].
///
/// [`PoolConfig`]: crate::PoolConfig
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiquidityScope {
    /// Routes through public liquidity only, establishing the committed reference output.
    #[default]
    PublicOnly,
    /// No filtering: routes through whatever the stream delivers, exclusive components
    /// included if the deployment opted into them. Candidates from this scope may capture
    /// surplus above the public reference.
    IncludeExclusive,
}

/// Handle to a solver pool for dispatching orders.
#[derive(Clone)]
pub struct SolverPoolHandle {
    /// Human-readable name for this worker pool (used in logging & metrics).
    name: String,
    /// Queue handle for this worker pool.
    queue: TaskQueueHandle,
    /// Which liquidity this worker pool routes through. Decides whether an order is dispatched
    /// to it ([`SolverPoolHandle::serves`]).
    liquidity_scope: LiquidityScope,
    /// Whether this worker pool's algorithm honours the route filter's required tokens. A
    /// request that requires tokens is not dispatched to a pool where this is `false`.
    supports_required_tokens: bool,
}

impl SolverPoolHandle {
    /// Creates a new solver pool handle with the default [`LiquidityScope`], not supporting
    /// required tokens.
    pub fn new(name: impl Into<String>, queue: TaskQueueHandle) -> Self {
        Self {
            name: name.into(),
            queue,
            liquidity_scope: LiquidityScope::default(),
            supports_required_tokens: false,
        }
    }

    /// Sets whether the worker pool's algorithm honours the route filter's required tokens.
    ///
    /// Take it from `WorkerPool::supports_required_tokens`. Left unset, the pool is never sent a
    /// request that requires tokens.
    pub fn with_supports_required_tokens(mut self, supports: bool) -> Self {
        self.supports_required_tokens = supports;
        self
    }

    /// Sets the worker pool's liquidity scope.
    pub fn with_liquidity_scope(mut self, scope: LiquidityScope) -> Self {
        self.liquidity_scope = scope;
        self
    }

    /// Returns the worker pool name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the task queue handle.
    pub fn queue(&self) -> &TaskQueueHandle {
        &self.queue
    }

    /// Returns the worker pool's liquidity scope.
    pub fn liquidity_scope(&self) -> LiquidityScope {
        self.liquidity_scope
    }

    /// Returns whether the worker pool's algorithm honours the route filter's required tokens.
    pub fn supports_required_tokens(&self) -> bool {
        self.supports_required_tokens
    }
}

/// One worker pool's answer for an order, with the time that pool took to produce it.
///
/// "Worker pool" throughout is the solver thread group named in `worker_pools.toml`, never a
/// liquidity pool.
#[derive(Debug, Clone)]
pub(crate) struct WorkerPoolQuote {
    /// Name of the worker pool that produced this quote.
    worker_pool: String,
    /// What that worker pool solved: route, amounts and gas.
    quote: OrderQuote,
    /// Wall time the worker spent on this order, in milliseconds.
    solve_time_ms: u64,
}

/// Collected responses for a single order from multiple solvers.
#[derive(Debug)]
pub(crate) struct OrderResponses {
    /// ID of the order these responses correspond to.
    order_id: String,
    /// Quotes received from each worker pool.
    quotes: Vec<WorkerPoolQuote>,
    /// Worker pools that failed with their respective errors (worker_pool_name, error).
    /// This captures all error types: timeouts, no routes, algorithm errors, etc.
    failed_solvers: Vec<(String, SolveError)>,
}

impl OrderResponses {
    /// Returns a copy keeping only candidates from public-scoped worker pools.
    ///
    /// These form the ranked fallback chain (ranked by `rank_quotes`, consumed by the price
    /// guard) and, through the quotes whose routes avoid exclusive swaps, the committed reference.
    /// A public-scoped pool can return a route through exclusive liquidity, so the scope alone
    /// does not make a quote a reference. Exclusive-access candidates are overlaid separately by
    /// `combine_with_surplus`. `failed_solvers` is retained so placeholder construction is
    /// unchanged.
    fn public_only(&self, pool_scopes: &FxHashMap<String, LiquidityScope>) -> OrderResponses {
        let quotes = self
            .quotes
            .iter()
            .filter(|wq| {
                pool_scopes.get(&wq.worker_pool) != Some(&LiquidityScope::IncludeExclusive)
            })
            .cloned()
            .collect();
        OrderResponses {
            order_id: self.order_id.clone(),
            quotes,
            failed_solvers: self.failed_solvers.clone(),
        }
    }
}

/// Orchestrates multiple solver pools to find the best quote.
pub struct WorkerPoolRouter {
    /// All registered solver pools.
    solver_pools: Vec<SolverPoolHandle>,
    /// Configuration for the worker router.
    config: WorkerPoolRouterConfig,
    /// Encoder for encoding solutions into on-chain transactions.
    encoder: Encoder,
    /// Validates solution outputs against external price sources.
    /// Present when the server has price guard enabled; `None` when disabled.
    price_guard: Option<PriceGuard>,
    /// Simulates encoded quotes when a request explicitly asks for it.
    simulator: Option<QuoteSimulator>,
    /// Token gas prices that restate output-token amounts in the gas token for metrics.
    derived_data: Option<SharedDerivedDataRef>,
    /// The newest signed Pyth report, which exclusive legs through a Curve pool whose policy
    /// checks one are quoted with. Empty when no report stream runs.
    pyth_report: LatestPythReport,
}

/// Ranked, unencoded candidates for every order of a request — the output of
/// [`WorkerPoolRouter::solve`].
///
/// One inner list per request order, in request order, best candidate first. An order with no
/// route yields a single `NoRouteFound`/`Timeout` placeholder, so every list is non-empty. When
/// the request enables the price guard, `PriceGuard::validate` has already dropped the candidates
/// that fail it; an order where none pass holds only its best candidate, as `PriceCheckFailed`.
#[must_use]
#[derive(Debug)]
pub struct RankedQuotes {
    per_order: Vec<Vec<OrderQuote>>,
    started: Instant,
    token_prices: Option<Arc<TokenGasPrices>>,
}

impl RankedQuotes {
    /// Wraps already-ranked candidates and starts the solve clock now.
    ///
    /// Every inner list must be non-empty — an order without a route is represented by a
    /// non-`Success` `OrderQuote` (e.g. `QuoteStatus::NoRouteFound`), not by an empty list, per
    /// the invariant documented on this struct. Carries no token gas prices.
    ///
    /// # Errors
    ///
    /// Returns `Err(SolveError::Internal)` if any inner list is empty.
    pub fn new(per_order: Vec<Vec<OrderQuote>>) -> Result<Self, SolveError> {
        Self::started_at(per_order, Instant::now(), None)
    }

    /// Wraps already-ranked candidates with an explicit start time, rejecting empty inner lists.
    ///
    /// Every `RankedQuotes` is built here, so the non-empty invariant holds for every instance
    /// and [`Self::into_best`] cannot hit an empty list. [`WorkerPoolRouter::solve`] feeds it
    /// `rank_quotes` output, which always yields at least a `NoRouteFound`/`Timeout` placeholder
    /// per order, so the error path is unreachable there but stays checked rather than assumed.
    fn started_at(
        per_order: Vec<Vec<OrderQuote>>,
        started: Instant,
        token_prices: Option<Arc<TokenGasPrices>>,
    ) -> Result<Self, SolveError> {
        for (index, candidates) in per_order.iter().enumerate() {
            if candidates.is_empty() {
                return Err(SolveError::Internal(format!(
                    "order {index} has no candidates: represent an order without a quote by a \
                     non-Success OrderQuote (e.g. QuoteStatus::NoRouteFound), which is how the \
                     response reports it"
                )));
            }
        }
        Ok(Self { per_order, started, token_prices })
    }

    /// Ranked candidates per order, best first.
    #[must_use]
    pub fn per_order(&self) -> &[Vec<OrderQuote>] {
        &self.per_order
    }

    /// Consumes the ranking, returning the candidates per order.
    #[must_use]
    pub fn into_per_order(self) -> Vec<Vec<OrderQuote>> {
        self.per_order
    }

    /// Consumes the ranking, keeping only the best candidate of every order.
    #[must_use]
    pub fn into_best(self) -> Vec<OrderQuote> {
        self.per_order
            .into_iter()
            // Cannot panic: `started_at` rejects empty lists, and it is the only constructor.
            .map(|mut candidates| candidates.swap_remove(0))
            .collect()
    }

    /// When solving started; pass its elapsed time to [`finalize_quote`] after encoding.
    #[must_use]
    pub fn started(&self) -> Instant {
        self.started
    }

    /// The token gas prices the ranking used; pass them to [`finalize_quote`].
    #[must_use]
    pub fn token_prices(&self) -> Option<Arc<TokenGasPrices>> {
        self.token_prices.clone()
    }
}

/// Encodes the best candidate of every order into router calldata and records
/// `encoding_duration_seconds`.
///
/// When an order's best candidate fails to encode, the next successful candidate in its ranking
/// without an RFQ leg is encoded instead, until one encodes or none remain. An order whose
/// candidates all fail keeps its best candidate with [`QuoteStatus::EncodingFailed`]. With the
/// price guard enabled, every order has one candidate, so no retry is possible.
///
/// Retried candidates exclude RFQ legs because encoding one waits on a network round trip for
/// the maker's signed quote, which the request would pay on top of the failed attempt.
///
/// Retrying stops `retry_budget` after the best candidates were encoded: no round starts later,
/// and a candidate still encoding then is given up. `Duration::ZERO` turns retrying off. The best
/// candidates have no such limit, so retrying adds at most `retry_budget` to a request. A round
/// takes tens of microseconds unless an encoder reaches the network, as an Angstrom swap does when
/// its attestation cache is cold: it fetches the attestation inline, for up to 3s, and the budget
/// gives up on it instead.
///
/// An error returned here fails the whole call, and `http_requests_total` counts it under its
/// error status. A quote that fails to encode is not an error here: [`Encoder::encode`] reports
/// it on the quote.
pub async fn encode_quotes(
    encoder: &Encoder,
    ranked: RankedQuotes,
    encoding_options: &EncodingOptions,
    retry_budget: Duration,
) -> Result<Vec<OrderQuote>, SolveError> {
    let encode_start = Instant::now();
    let encoded = encode_with_retries(encoder, ranked, encoding_options, retry_budget).await;
    histogram!("encoding_duration_seconds").record(encode_start.elapsed().as_secs_f64());
    encoded
}

async fn encode_with_retries(
    encoder: &Encoder,
    ranked: RankedQuotes,
    encoding_options: &EncodingOptions,
    retry_budget: Duration,
) -> Result<Vec<OrderQuote>, SolveError> {
    let mut best_candidate_per_order = Vec::new();
    let mut best_has_rfq_leg_per_order = Vec::new();
    let mut retry_candidates_per_order = Vec::new();
    for candidates in ranked.into_per_order() {
        let mut candidates = candidates.into_iter();
        // `RankedQuotes` rejects empty candidate lists, so every order has a best candidate.
        if let Some(best_candidate) = candidates.next() {
            best_has_rfq_leg_per_order.push(has_rfq_leg(&best_candidate));
            best_candidate_per_order.push(best_candidate);
        }
        retry_candidates_per_order.push(candidates.filter(|candidate| {
            candidate.status() == QuoteStatus::Success && !has_rfq_leg(candidate)
        }));
    }
    // One quote per order: encoded, or the best candidate marked `EncodingFailed` until a retry
    // replaces it.
    let mut quote_per_order = encoder
        .encode(best_candidate_per_order, encoding_options.clone())
        .await?;
    let retry_deadline = Instant::now() + retry_budget;

    loop {
        // Every order still without calldata retries with its next candidate.
        let mut retried_orders = Vec::new();
        let mut retry_batch = Vec::new();
        for (order_index, order_quote) in quote_per_order.iter().enumerate() {
            if order_quote.status() != QuoteStatus::EncodingFailed {
                continue;
            }
            if let Some(retry_candidate) = retry_candidates_per_order[order_index].next() {
                retried_orders.push(order_index);
                retry_batch.push(retry_candidate);
            }
        }
        if retry_batch.is_empty() {
            record_encoding_failures(&quote_per_order, &[]);
            return Ok(quote_per_order);
        }
        if Instant::now() >= retry_deadline {
            warn!(
                orders = retried_orders.len(),
                budget_ms = retry_budget.as_millis(),
                "encoding retry budget spent; the remaining candidates are not tried"
            );
            record_encoding_failures(&quote_per_order, &retried_orders);
            return Ok(quote_per_order);
        }
        let retried_quotes = encoder
            .encode_until(retry_batch, encoding_options.clone(), Some(retry_deadline))
            .await?;
        // A failed retry leaves the order on its best candidate's failure for the next round.
        for (order_index, retried_quote) in retried_orders
            .into_iter()
            .zip(retried_quotes)
        {
            if retried_quote.status() == QuoteStatus::Success {
                debug!(order_id = %retried_quote.order_id(), "encoded the next-best candidate");
                let best_route =
                    if best_has_rfq_leg_per_order[order_index] { "rfq" } else { "other" };
                counter!("encoding_retry_successes_total", "best_route" => best_route).increment(1);
                quote_per_order[order_index] = retried_quote;
            }
        }
    }
}

/// Whether `quote` has an RFQ leg, including one executed through an RFQ venue's fallback router
/// (`fallback:rfq:bebop`): both fetch the maker's signed quote when encoded.
fn has_rfq_leg(quote: &OrderQuote) -> bool {
    quote.route().is_some_and(|route| {
        route
            .swaps()
            .iter()
            .any(|swap| is_rfq_protocol(swap.protocol()))
    })
}

/// Counts `encoding_failures_total` once per order that is returned without a transaction.
///
/// `retry_budget_spent` is `true` for the orders in `cut_off_orders`, which still had untried
/// candidates when the retry budget ran out, and `false` for orders whose every candidate failed.
fn record_encoding_failures(quotes: &[OrderQuote], cut_off_orders: &[usize]) {
    for (order_index, quote) in quotes.iter().enumerate() {
        if quote.status() == QuoteStatus::EncodingFailed {
            let retry_budget_spent = cut_off_orders.contains(&order_index);
            warn!(
                order_id = %quote.order_id(),
                retry_budget_spent,
                "order failed to encode; it is returned without a transaction"
            );
            counter!(
                "encoding_failures_total",
                "retry_budget_spent" => if retry_budget_spent { "true" } else { "false" }
            )
            .increment(1);
        }
    }
}

/// Builds the final [`Quote`]: sums the per-order gas estimates and stamps the solve time.
///
/// Also credits each winning worker pool and algorithm. Attribution belongs here rather than at
/// ranking: the price guard can pick a lower-ranked fallback, the exclusive overlay replaces the
/// head of the list, and a failed encoding moves to the next candidate without an RFQ leg. These
/// are the quotes the caller receives. For the same reason, this is where the simulation overrides
/// of their pAMM swaps are counted, whichever pipeline served them. With the overrides off
/// (`--disable-pamm-simulation-overrides`), every pAMM swap counts as missing them.
///
/// `token_prices` are the derived token gas prices that restate each win's volume in the gas
/// token; without them the wins count as unpriced.
pub fn finalize_quote(
    order_quotes: Vec<OrderQuote>,
    solve_time_ms: u64,
    token_prices: Option<&TokenGasPrices>,
) -> Quote {
    for quote in &order_quotes {
        record_win(quote, token_prices);
        record_exclusive_win(quote, token_prices);
        instrumentation::record_winning_protocols(quote);
        if let Some(route) = quote.route() {
            let (_, report) = pamm_overrides::collect(route);
            report.record(quote.order_id());
        }
    }

    let total_gas_estimate = order_quotes
        .iter()
        .map(|o| o.gas_estimate())
        .fold(BigUint::ZERO, |acc, g| acc + g);
    Quote::new(order_quotes, total_gas_estimate, solve_time_ms)
}

impl WorkerPoolRouter {
    /// Creates a new WorkerPoolRouter with the given solver pools, config, and encoder.
    pub fn new(
        solver_pools: Vec<SolverPoolHandle>,
        config: WorkerPoolRouterConfig,
        encoder: Encoder,
    ) -> Self {
        Self {
            solver_pools,
            config,
            encoder,
            price_guard: None,
            simulator: None,
            derived_data: None,
            pyth_report: LatestPythReport::default(),
        }
    }

    /// Makes price guard validation available for this router.
    ///
    /// Providers are started and caches stay warm. Validation only runs for
    /// requests where the client sets `enabled: true` in `PriceGuardConfig`.
    pub fn with_price_guard(mut self, price_guard: PriceGuard) -> Self {
        self.price_guard = Some(price_guard);
        self
    }

    /// Makes encoded quote simulation available for this router.
    pub fn with_simulator(mut self, simulator: QuoteSimulator) -> Self {
        self.simulator = Some(simulator);
        self
    }

    /// Makes the derived token gas prices available for this router's gas-token metrics.
    pub fn with_derived_data(mut self, derived_data: SharedDerivedDataRef) -> Self {
        self.derived_data = Some(derived_data);
        self
    }

    /// Quotes exclusive legs that need a signed Pyth report with the newest report of
    /// `pyth_report`, which a report stream keeps current.
    #[must_use]
    pub(crate) fn with_pyth_report(mut self, pyth_report: LatestPythReport) -> Self {
        self.pyth_report = pyth_report;
        self
    }

    /// The current token gas prices, when the router was given derived data. The read lock is
    /// released before returning.
    async fn snapshot_token_prices(&self) -> Option<Arc<TokenGasPrices>> {
        let derived_data = self.derived_data.as_ref()?;
        derived_data
            .read()
            .await
            .token_prices_shared()
    }

    /// Returns the number of registered solver pools.
    pub fn num_pools(&self) -> usize {
        self.solver_pools.len()
    }

    /// `request` with its `max_gas` lowered to the config's `max_transaction_gas`, so a route
    /// estimated above the chain's limit is dropped like one above the request's own `max_gas`.
    /// A request with no `max_gas` gets the cap; one with a lower or equal `max_gas` keeps its
    /// own. Returns `Cow::Owned` exactly when it lowered `max_gas`.
    fn cap_max_gas<'a>(&self, request: &'a QuoteRequest) -> Cow<'a, QuoteRequest> {
        let Some(max_transaction_gas) = self.config.max_transaction_gas() else {
            return Cow::Borrowed(request);
        };
        let max_transaction_gas = BigUint::from(max_transaction_gas.get());
        if request
            .options()
            .max_gas()
            .is_some_and(|max_gas| *max_gas <= max_transaction_gas)
        {
            return Cow::Borrowed(request);
        }
        let options = request
            .options()
            .clone()
            .with_max_gas(max_transaction_gas);
        Cow::Owned(QuoteRequest::new(request.orders().to_vec(), options))
    }

    /// Fans the request out to its worker pools and returns every order's ranked candidates.
    ///
    /// Performs everything [`Self::quote`] does except encoding and final assembly: allocation,
    /// fan-out, gas refinement, pAMM floor check, ranking, exclusive-surplus overlay, comparison
    /// logging and price-guard validation. Callers that need more than the single best route per
    /// order — or want to encode with a different [`Encoder`] — build on this and finish with
    /// [`encode_quotes`] and [`finalize_quote`]. With the price guard enabled, every order's list
    /// in the returned [`RankedQuotes`] holds exactly one candidate — the guard has already picked
    /// the winner.
    pub async fn solve(
        &self,
        request: &QuoteRequest,
        access: ExclusiveAccess,
    ) -> Result<RankedQuotes, SolveError> {
        let request = self.cap_max_gas(request);
        let max_gas_capped = matches!(request, Cow::Owned(_));
        let request = request.as_ref();
        let start = Instant::now();
        let deadline = start + self.effective_timeout(request.options());
        let min_responses = request
            .options()
            .min_responses()
            .unwrap_or(self.config.min_responses());

        if self.solver_pools.is_empty() {
            return Err(SolveError::Internal("no solver pools configured".to_string()));
        }
        check_native_tokens(self.encoder.chain(), request.orders())?;

        let mut params = SolveParams::default()
            .with_route_filter(request.options().route_filter().clone())
            .with_exclusive_access(access);
        if let Some(label) = request.options().state_label().cloned() {
            params = params.with_state_label(label);
        }
        if let Some(priority_fee) = request
            .options()
            .priority_fee()
            .cloned()
        {
            params = params.with_priority_fee(priority_fee);
        }

        counter!(
            "worker_router_exclusive_access_total",
            "access" => match access {
                ExclusiveAccess::Granted => "granted",
                ExclusiveAccess::Denied => "denied",
            }
        )
        .increment(1);

        // One allocation per order: which worker pools serve an order is a property of the order,
        // not of the request. Today every order in a request classifies identically; once
        // trade size joins `OrderClass` they will differ.
        let class = OrderClass::new(
            access,
            !request
                .options()
                .route_filter()
                .required_tokens()
                .is_empty(),
        );
        let pool_allowlist = request.options().worker_pools();
        if let Some(allowlist) = pool_allowlist {
            validate_pool_allowlist(&self.solver_pools, allowlist)?;
        }
        let mut allocations: Vec<Allocation<'_>> = Vec::with_capacity(request.orders().len());
        for _order in request.orders() {
            allocations.push(allocate(&self.solver_pools, class, pool_allowlist));
        }

        if allocations
            .iter()
            .any(Allocation::is_empty)
        {
            let serves_without_required_tokens =
                !allocate(&self.solver_pools, class.without_required_tokens(), pool_allowlist)
                    .is_empty();
            if class.requires_tokens() && serves_without_required_tokens {
                return Err(SolveError::RequiredTokensNotSupported);
            }
            return Err(SolveError::Internal(format!(
                "no solver pool serves this request: {class:?}"
            )));
        }

        // Process each order independently in parallel
        let order_futures: Vec<_> = request
            .orders()
            .iter()
            .zip(&allocations)
            .map(|(order, allocation)| {
                self.solve_order(order.clone(), params.clone(), deadline, min_responses, allocation)
            })
            .collect();

        let mut order_responses = futures::future::join_all(order_futures).await;

        // Refine gas estimates for all candidates using estimate_gas_usage before ranking,
        // so ranking uses accurate gas costs rather than naive route.total_gas().
        if let Some(encoding_options) = request.options().encoding_options() {
            refine_gas_estimates(&mut order_responses, encoding_options)?;
            drop_pamm_quotes_below_min_amount_out(
                &self.encoder,
                &mut order_responses,
                encoding_options,
            )?;
        }

        // Rank quotes for each order (sorted by refined amount_out_net_gas descending).
        // `rank_quotes` produces the public ranking — the price-guard fallback chain, and the
        // source of the committed reference (its best quote without exclusive swaps). When the
        // allocation holds an exclusive-scope worker pool, the winning exclusive-access candidate
        // is inserted into that ranked list by net amount by `combine_with_surplus`, so the
        // fallbacks are preserved. If no public quote avoids exclusive swaps, the exclusive
        // candidate uses a default fee.
        let token_prices = self.snapshot_token_prices().await;
        let settle_context = SettleContext::current(&self.pyth_report);
        let ranked_quotes: Vec<Vec<OrderQuote>> = order_responses
            .iter()
            .zip(&allocations)
            .map(|(responses, allocation)| {
                if allocation.exclusive_routing_active() {
                    let public_ranked = self.rank_quotes(
                        &responses.public_only(allocation.scopes()),
                        request.options(),
                    );
                    combine_with_surplus(
                        responses,
                        allocation.scopes(),
                        request.options(),
                        public_ranked,
                        *USER_IMPROVEMENT_SHARE_BPS,
                        token_prices.as_deref(),
                        &settle_context,
                    )
                } else {
                    self.rank_quotes(responses, request.options())
                }
            })
            .map(|mut ranked| {
                if max_gas_capped {
                    blame_max_transaction_gas(&mut ranked);
                }
                ranked
            })
            .collect();

        // `join_all` preserves input order, so orders and responses line up one to one
        for (order, responses) in request
            .orders()
            .iter()
            .zip(&order_responses)
        {
            record_quote_comparison(order, responses, request.options());
        }

        // Validate against external prices when the client explicitly enables it.
        let price_guard_config = request
            .options()
            .encoding_options()
            .map(|e| e.price_guard())
            .filter(|c| c.enabled());

        let ranked_per_order: Vec<Vec<OrderQuote>> = match (&self.price_guard, price_guard_config) {
            (Some(guard), Some(config)) => guard
                .validate(ranked_quotes, config)
                .map_err(|e| {
                    warn!(error = %e, "price guard validation error");
                    SolveError::Internal(e.to_string())
                })?,
            (None, Some(_)) => {
                return Err(SolveError::Internal(
                    "price guard config provided but price guard is not enabled on this server"
                        .to_string(),
                ));
            }
            _ => ranked_quotes,
        };

        RankedQuotes::started_at(ranked_per_order, start, token_prices)
    }

    /// Returns a quote by fanning out to the worker pools that serve the request.
    ///
    /// For each order in the request:
    /// 1. Allocates the worker pools that serve it (see the `allocation` module)
    /// 2. Sends the order to those worker pools in parallel
    /// 3. Waits for responses with timeout
    /// 4. Selects the best quote based on `amount_out_net_gas`
    /// 5. If `encoding_options` are set on the request, encodes winning solutions into on-chain
    ///    transactions
    ///
    /// `access` is the caller's access to exclusive liquidity, resolved at the trust
    /// boundary. With [`ExclusiveAccess::Denied`] no exclusive-access worker pool is allocated, so
    /// such worker pools do no work for the request and the quote is built from public liquidity
    /// alone.
    pub async fn quote(
        &self,
        request: QuoteRequest,
        access: ExclusiveAccess,
    ) -> Result<Quote, SolveError> {
        let ranked = self.solve(&request, access).await?;
        let started = ranked.started();
        let token_prices = ranked.token_prices();
        let order_quotes = match request.options().encoding_options() {
            Some(encoding_options) => {
                let encoded = encode_quotes(
                    &self.encoder,
                    ranked,
                    encoding_options,
                    self.config.encoding_retry_budget(),
                )
                .await?;
                self.simulate_quotes(encoded, encoding_options)
                    .await?
            }
            None => ranked.into_best(),
        };
        Ok(finalize_quote(
            order_quotes,
            started.elapsed().as_millis() as u64,
            token_prices.as_deref(),
        ))
    }

    /// The encoder this router uses for [`Self::quote`].
    #[must_use]
    pub fn encoder(&self) -> &Encoder {
        &self.encoder
    }

    /// Simulates every successfully encoded quote and records the outcome on it, when
    /// `encoding_options` asks for simulation. Returns the quotes untouched when it does not.
    ///
    /// The fourth stage of the pipeline [`Self::quote`] runs, after [`Self::solve`],
    /// [`encode_quotes`] and before [`finalize_quote`]. A caller that composes those stages itself
    /// calls this one too, right after encoding, and passes the same `encoding_options`. Taking
    /// the options rather than a boolean is what keeps that call unconditional: a service that
    /// assembles its own pipeline cannot drop simulation by forgetting to test the flag, which is
    /// the one mistake that leaves a request asking for simulation with nothing to say why it got
    /// none.
    ///
    /// # Errors
    ///
    /// Returns [`SolveError::Internal`] when the request asks for simulation and the server was
    /// started without `--enable-simulation`.
    pub async fn simulate_quotes(
        &self,
        order_quotes: Vec<OrderQuote>,
        encoding_options: &EncodingOptions,
    ) -> Result<Vec<OrderQuote>, SolveError> {
        self.simulate_quotes_for(order_quotes, encoding_options, SimulationPurpose::QUOTE)
            .await
    }

    /// Simulates quotes like [`Self::simulate_quotes`], and records the metrics under `purpose`.
    ///
    /// # Arguments
    ///
    /// * `order_quotes` - The encoded quotes to simulate.
    /// * `encoding_options` - The encoding options of the request. Simulation runs only when they
    ///   ask for it.
    /// * `purpose` - Why the quotes are simulated.
    ///
    /// # Errors
    ///
    /// Returns [`SolveError::Internal`] when the options ask for simulation and the server was
    /// started without `--enable-simulation`.
    pub async fn simulate_quotes_for(
        &self,
        mut order_quotes: Vec<OrderQuote>,
        encoding_options: &EncodingOptions,
        purpose: SimulationPurpose,
    ) -> Result<Vec<OrderQuote>, SolveError> {
        if !encoding_options.simulate() {
            return Ok(order_quotes);
        }
        let Some(simulator) = self.simulator.as_ref() else {
            return Err(SolveError::Internal(SIMULATION_UNAVAILABLE.to_string()));
        };
        futures::future::join_all(
            order_quotes
                .iter_mut()
                .map(|quote| async move {
                    if quote.status() == QuoteStatus::Success {
                        let result = simulator
                            .simulate_attempt(quote, encoding_options.client_fee_params(), purpose)
                            .await
                            .into_result();
                        quote.set_simulation_result(result);
                    }
                }),
        )
        .await;
        Ok(order_quotes)
    }

    /// Solves a single order by fanning out to the worker pools allocated to it.
    async fn solve_order(
        &self,
        order: Order,
        params: SolveParams,
        deadline: Instant,
        min_responses: usize,
        allocation: &Allocation<'_>,
    ) -> OrderResponses {
        let start_time = Instant::now();
        let order_id = order.id().to_string();

        let allocated: Vec<(&str, LiquidityScope)> = allocation
            .worker_pools()
            .iter()
            .map(|worker_pool| (worker_pool.name(), worker_pool.liquidity_scope()))
            .collect();
        debug!(
            order_id = %order_id,
            worker_pools = ?allocated,
            "dispatching order to allocated worker pools"
        );

        // Fan-out: send order to the allocated worker pools. Worker pools that do not serve this
        // order were already dropped by `allocate`, so nothing here filters by access.
        let mut pending: FuturesUnordered<_> = allocation
            .worker_pools()
            .iter()
            .map(|worker_pool| {
                let order_clone = order.clone();
                let worker_pool_name = worker_pool.name().to_string();
                let queue = worker_pool.queue().clone();
                let task_params = params.clone();

                async move {
                    let result = queue
                        .enqueue(order_clone, task_params, deadline)
                        .await;
                    (worker_pool_name, result)
                }
            })
            .collect();

        let mut quotes = Vec::new();
        let mut failed_solvers: Vec<(String, SolveError)> = Vec::new();
        let mut remaining_worker_pools: FxHashSet<String> = allocation
            .worker_pools()
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        let mut has_public_response = false;
        let mut has_exclusive_access_response = false;

        // Collect responses with timeout
        loop {
            let deadline_instant = tokio::time::Instant::from_std(deadline);

            tokio::select! {
                // Always checks timeout first, ensuring we respect the deadline
                biased;

                // Timeout reached
                _ = tokio::time::sleep_until(deadline_instant) => {
                    // Mark all remaining worker pools as timed out. Measured forward from the
                    // request's start: `sleep_until` returns only once the deadline has passed,
                    // so a subtraction from the deadline saturates to zero every time.
                    let elapsed_ms = start_time.elapsed().as_millis() as u64;
                    for worker_pool_name in remaining_worker_pools.drain() {
                        failed_solvers.push((
                            worker_pool_name,
                            SolveError::Timeout { elapsed_ms },
                        ));
                    }
                    break;
                }

                // Response received
                result = pending.next() => {
                    match result {
                        Some((worker_pool_name, Ok(single_quote))) => {
                            // Remove from remaining
                            remaining_worker_pools.remove(&worker_pool_name);

                            if allocation.is_exclusive(&worker_pool_name) {
                                has_exclusive_access_response = true;
                            } else {
                                has_public_response = true;
                            }

                            let mut quote = single_quote.order().clone();
                            quote.set_worker_pool(worker_pool_name.clone());
                            quotes.push(WorkerPoolQuote {
                                worker_pool: worker_pool_name.clone(),
                                quote,
                                solve_time_ms: single_quote.solve_time_ms(),
                            });

                            // Scope-aware early return: when the allocation routes through
                            // exclusive liquidity, only fire once we have ≥1 public AND ≥1
                            // exclusive-access response (so the surplus overlay has both
                            // inputs). Otherwise, use pure count-based gating (original
                            // behaviour).
                            let scope_ready = if allocation.exclusive_routing_active() {
                                has_public_response && has_exclusive_access_response
                            } else {
                                true
                            };
                            if min_responses > 0
                                && quotes.len() >= min_responses
                                && scope_ready
                            {
                                debug!(
                                    order_id = %order_id,
                                    responses = quotes.len(),
                                    min_responses,
                                    "early return: min_responses reached"
                                );
                                counter!("worker_router_early_returns_total").increment(1);
                                break;
                            }
                        }
                        Some((worker_pool_name, Err(e))) => {
                            remaining_worker_pools.remove(&worker_pool_name);
                            // A failed exclusive-access worker pool still counts as "responded"
                            // for gating — we know it won't produce a surplus quote, so the
                            // public worker pools can early-return without waiting for a result
                            // that will never come.
                            if allocation.is_exclusive(&worker_pool_name) {
                                has_exclusive_access_response = true;
                            }
                            debug!(
                                pool = %worker_pool_name,
                                order_id = %order_id,
                                error = %e,
                                "solver pool failed"
                            );
                            failed_solvers.push((worker_pool_name, e));
                        }
                        None => {
                            // All futures completed
                            break;
                        }
                    }
                }
            }
        }

        // Record metrics
        let duration = start_time.elapsed().as_secs_f64();
        histogram!("worker_router_solve_duration_seconds").record(duration);
        histogram!("worker_router_solver_responses").record(quotes.len() as f64);

        // Record failures by worker pool and error type
        for (worker_pool_name, error) in &failed_solvers {
            let error_type = error.label();
            counter!("worker_router_solver_failures_total", "pool" => worker_pool_name.clone(), "error_type" => error_type).increment(1);
        }

        if !failed_solvers.is_empty() {
            let timeout_count = failed_solvers
                .iter()
                .filter(|(_, e)| matches!(e, SolveError::Timeout { .. }))
                .count();
            let other_count = failed_solvers.len() - timeout_count;
            warn!(
                order_id = %order_id,
                timeout_count,
                other_failures = other_count,
                "some solver pools failed"
            );
        }

        OrderResponses { order_id, quotes, failed_solvers }
    }

    /// Returns all valid quotes for an order, ranked by `amount_out_net_gas` descending.
    ///
    /// If no valid quotes exist, returns a single-element vec with a placeholder
    /// (`NoRouteFound` or `Timeout`) so that downstream always has at least one
    /// candidate per order.
    fn rank_quotes(&self, responses: &OrderResponses, options: &QuoteOptions) -> Vec<OrderQuote> {
        let mut valid_quotes: Vec<_> = responses
            .quotes
            .iter()
            .filter(|wq| is_rankable(&wq.quote, options))
            .collect();

        // Sort descending by amount_out_net_gas
        valid_quotes.sort_by(|a, b| {
            b.quote
                .amount_out_net_gas()
                .cmp(a.quote.amount_out_net_gas())
        });

        if !valid_quotes.is_empty() {
            counter!("worker_router_orders_total", "status" => "success").increment(1);
            let best = valid_quotes[0];
            debug!(
                order_id = %best.quote.order_id(),
                number_of_candidates = valid_quotes.len(),
                "ranked quotes"
            );
            return valid_quotes
                .into_iter()
                .map(|pq| pq.quote.clone())
                .collect();
        }

        // No valid quote found - return a NoRouteFound response
        // Try to get any response to extract block info, or create a placeholder
        let fallback = if let Some(WorkerPoolQuote { quote: any_q, .. }) = responses.quotes.first()
        {
            counter!("worker_router_orders_total", "status" => "no_route").increment(1);
            let mut fallback = OrderQuote::new(
                responses.order_id.clone(),
                QuoteStatus::NoRouteFound,
                any_q.amount_in().clone(),
                BigUint::ZERO,
                BigUint::ZERO,
                BigUint::ZERO,
                any_q.block().clone(),
                String::new(),
                any_q.sender().clone(),
                any_q.receiver().clone(),
                any_q.solved_against().clone(),
            );
            // Only label the gas cap when a quote is actually over the request's
            // max_gas, so a future filter or non-Success status cannot silently
            // get attributed to it.
            let over_max_gas = responses.quotes.iter().any(|pq| {
                options
                    .max_gas()
                    .is_some_and(|max| pq.quote.gas_estimate() > max)
            });
            let max_gas_cause = over_max_gas.then_some(SolveError::MaxGasExceeded);
            let causes = responses
                .quotes
                .iter()
                .filter_map(|pq| pq.quote.no_route_cause())
                .chain(
                    responses
                        .failed_solvers
                        .iter()
                        .map(|(_, error)| error),
                )
                .chain(&max_gas_cause);
            fallback.set_no_route_cause(lowest_tier_cause(causes));
            fallback
        } else {
            // No responses at all - determine status from failure types
            let status = if responses.failed_solvers.is_empty() {
                QuoteStatus::NoRouteFound
            } else {
                // If all failures are timeouts, report as Timeout
                // Otherwise report as NoRouteFound (more general failure)
                let all_timeouts = responses
                    .failed_solvers
                    .iter()
                    .all(|(_, e)| matches!(e, SolveError::Timeout { .. }));
                let all_not_ready = responses
                    .failed_solvers
                    .iter()
                    .all(|(_, e)| matches!(e, SolveError::NotReady(_)));
                if all_timeouts {
                    QuoteStatus::Timeout
                } else if all_not_ready {
                    QuoteStatus::NotReady
                } else {
                    QuoteStatus::NoRouteFound
                }
            };

            // Record status metric
            let status_label = match status {
                QuoteStatus::Timeout => "timeout",
                QuoteStatus::NotReady => "not_ready",
                _ => "no_route",
            };
            counter!("worker_router_orders_total", "status" => status_label).increment(1);

            // No worker responded — use the requested label if set, otherwise "0"
            // (we have no block context here since no worker completed).
            let label = options
                .state_label()
                .cloned()
                .unwrap_or_else(|| "0".to_string());
            let mut fallback = OrderQuote::new(
                responses.order_id.clone(),
                status,
                BigUint::ZERO,
                BigUint::ZERO,
                BigUint::ZERO,
                BigUint::ZERO,
                BlockInfo::new(0, String::new(), 0),
                String::new(),
                Bytes::default(),
                Bytes::default(),
                label,
            );
            fallback.set_no_route_cause(aggregate_no_route_cause(&responses.failed_solvers));
            fallback
        };
        vec![fallback]
    }

    /// Returns the effective timeout for a request.
    fn effective_timeout(&self, options: &QuoteOptions) -> Duration {
        options
            .timeout_ms()
            .map(Duration::from_millis)
            .unwrap_or(self.config.default_timeout())
    }
}

/// Prices the exclusive legs of `exclusive_candidate`, committed to `committed_amount_out`, as they
/// settle on chain. See [`settle_commitment`]. `None` when the candidate has no route, or when the
/// settlement drops it.
fn settle_candidate(
    exclusive_candidate: &OrderQuote,
    public_reference: Option<&OrderQuote>,
    committed_amount_out: BigUint,
    settle_context: &SettleContext,
) -> Option<Settlement> {
    let route = exclusive_candidate.route()?;
    settle_commitment(
        route.swaps(),
        &route.output_token()?,
        RouteOutput::from_quote(exclusive_candidate),
        public_reference.map(RouteOutput::from_quote),
        committed_amount_out,
        settle_context,
    )
}

/// Builds the final ranked quote list for one order by deciding whether an exclusive-access
/// route should execute instead of the best public route.
///
/// Inputs: `public_ranked` is the ranking of public-worker-pool quotes from `rank_quotes`; its
/// best successful quote whose route has no exclusive swap (see `find_public_reference`) is the
/// public reference from which the committed amount is derived. `responses`
/// additionally holds the candidates from `ExclusiveAccess`-scoped worker pools (routes that may
/// use exclusive components).
///
/// There are two ways to set the commitment:
/// - **Matched**: `public_ranked` holds a public reference, and the commitment follows that quote,
///   as shown below.
/// - **Default fee**: no public reference exists: no public quote succeeded in the solve timeout,
///   or every one routes through exclusive liquidity. The commitment is the route output minus
///   `NO_PUBLIC_ROUTE_FEE_BPS` of the exclusive leg. The candidate is skipped if the fee leaves the
///   user with nothing after gas.
///
/// In matched mode a candidate must at least match the public reference net of gas; what it
/// produces on top, `improvement = exclusive_net − public_net`, is then split. The user's net
/// target is `required_net = public_net + margin`, where `margin` is `user_share_bps` of
/// `improvement` — so the mark-up is only as large as the route can afford, and a route with more
/// to give quotes a better user price. Splitting the improvement rather than marking up the trade
/// also puts the mark-up below a basis point of the trade whenever the improvement is small.
///
/// The committed amount is the larger of two lower bounds:
/// `max(public_amount_out, required_net + exclusive_gas)`. The first guarantees the quoted
/// `amount_out` is never below the public market's; the second guarantees the user — who pays
/// the exclusive route's gas — nets at least `required_net`.
///
/// Which bound is larger depends on the gas comparison:
/// - `exclusive_gas > public_gas`: committed = `required_net + exclusive_gas`, which exceeds
///   `public_amount_out`. The user receives more tokens than the public quote and nets exactly
///   `required_net`.
/// - `exclusive_gas <= public_gas`: committed = `public_amount_out`. The user nets
///   `public_amount_out − exclusive_gas`, which exceeds `public_net` by the gas difference. A
///   commitment of `required_net + exclusive_gas` would still leave the user whole and capture
///   more, but it is below `public_amount_out` — quoting less than the public market is ruled out,
///   so the gas difference stays with the user.
///
/// If there is a commitment, this returns a new list holding the pinned surplus quote and the
/// entries of `public_ranked` as price-guard fallbacks, ordered by `amount_out_net_gas`. The pinned
/// quote goes before the first entry with an equal or lower net, so it is the head unless a
/// public-pool quote on exclusive liquidity already commits more to the user. The pinned quote is
/// the winning candidate with:
/// - `amount_out` set to the committed amount,
/// - `Swap::committed_amount_out` set on each exclusive leg, and
/// - an order-level `SurplusInfo`.
///
/// A quote whose exclusive leg goes through a pool of the public reference's route is dropped,
/// both an `IncludeExclusive` candidate and a public-pool quote the exclusive replacer built. The
/// pool already wins the trade at its public price, so a grant would only lower what its LPs earn.
/// `exclusive_route_competes_with_public_total` counts the orders that drop one.
///
/// If there is no commitment, this returns `public_ranked` unchanged. In default-fee mode the
/// placeholder is the only fallback, so the order answers "no route" if there is no commitment or
/// the price guard rejects the exclusive quote.
///
/// In matched mode the user is never worse off than the public market, in quoted `amount_out` and
/// net of gas. A candidate that equals the public reference is quoted with zero surplus, and
/// executes on exclusive liquidity at the public price.
///
/// Per-leg attribution: the route's surplus over the committed amount (`realized − committed`)
/// is deducted from the exclusive legs — each leg absorbs a part in proportion to the route output
/// it produces, capped at that output. Only exclusive legs can withhold output, so the whole
/// surplus must come out of them; public branches pay out in full. If the exclusive legs cannot
/// absorb all of it, the remainder is left with the user (who then receives more than the
/// committed amount).
///
/// Exact-in orders only: the commitment, both gates, and the surplus are all denominated in
/// `amount_out`. Exact-out support would invert the logic — fixed output, commitment and surplus
/// on the input side — and needs its own treatment here.
fn combine_with_surplus(
    responses: &OrderResponses,
    pool_scopes: &FxHashMap<String, LiquidityScope>,
    options: &QuoteOptions,
    public_ranked: Vec<OrderQuote>,
    user_share_bps: u32,
    token_prices: Option<&TokenGasPrices>,
    settle_context: &SettleContext,
) -> Vec<OrderQuote> {
    let public_pools = route_pools(find_public_reference(&public_ranked));
    if responses
        .quotes
        .iter()
        .any(|wq| competes_with_public(&wq.quote, &public_pools))
    {
        counter!("exclusive_route_competes_with_public_total").increment(1);
    }
    let public_ranked: Vec<OrderQuote> = public_ranked
        .into_iter()
        .filter(|quote| !competes_with_public(quote, &public_pools))
        .collect();
    let public_reference = find_public_reference(&public_ranked);

    let Some(exclusive_candidate) =
        best_exclusive_candidate(responses, pool_scopes, options, &public_pools)
    else {
        return public_ranked;
    };

    let commitment = match public_reference {
        Some(public_reference) => matched_commitment(
            RouteOutput::from_quote(public_reference),
            RouteOutput::from_quote(exclusive_candidate),
            user_share_bps,
        ),
        None => default_fee_commitment(exclusive_candidate),
    };
    let Some(committed_amount_out) = commitment else {
        return public_ranked;
    };
    let Some(settlement) = settle_candidate(
        exclusive_candidate,
        public_reference,
        committed_amount_out,
        settle_context,
    ) else {
        return public_ranked;
    };
    let Settlement { committed_amount_out, price_reports } = settlement;

    // Only meaningful against a public reference: the user's improvement over what a plain
    // public quote would have paid. The no-public-route fallback (default_fee_commitment) has
    // no public amount_out to diff against.
    if let Some(public_reference) = public_reference {
        let user_savings = &committed_amount_out - public_reference.amount_out();
        record_gas_token_amount(
            "exclusive_user_savings_amount",
            exclusive_candidate,
            &user_savings,
            token_prices,
        );
    }

    let mut pinned = pin_commitment(exclusive_candidate, committed_amount_out, token_prices);
    if let Some(route) = pinned.route_mut() {
        attach_price_reports(route.swaps_mut(), &price_reports);
    }
    let position = public_ranked
        .iter()
        .position(|q| q.amount_out_net_gas() <= pinned.amount_out_net_gas())
        .unwrap_or(public_ranked.len());
    let mut result = public_ranked;
    result.insert(position, pinned);
    result
}

/// Returns the best-ranked successful quote whose route has no exclusive swap.
///
/// A quote from a public-scoped pool can already use exclusive liquidity, with amounts pinned to
/// its own commitment, so it is not a public price.
fn find_public_reference(ranked: &[OrderQuote]) -> Option<&OrderQuote> {
    for quote in ranked {
        if quote.status() != QuoteStatus::Success {
            continue;
        }
        let Some(route) = quote.route() else {
            continue;
        };
        if !routes_through_exclusive(route.swaps()) {
            return Some(quote);
        }
    }
    None
}

/// Records the win and the settled volume of one quote the router returns, by pool, algorithm and
/// post-processors.
///
/// Counting wins alone hides size: a solver can win few orders and still settle most of the flow,
/// or the reverse. Output-token base units do not add up across tokens, so the amount is converted
/// to the gas token first at the derived gas price of the output token, the same way
/// `record_gas_token_amount` does it. A quote the conversion cannot price counts under
/// `worker_router_unpriced_won_quotes_total` rather than recording zero volume, which would read
/// as a solver that won nothing.
///
/// The `post_processed_by` label joins the names of the post-processors that replaced the route
/// with `+`, in config order. It is `none` when no post-processor replaced the route.
///
/// A quote that found no route has no winner to credit. So has a quote the router built itself,
/// which is why an empty worker pool is skipped rather than counted under a placeholder label.
fn record_win(quote: &OrderQuote, token_prices: Option<&TokenGasPrices>) {
    if quote.status() != QuoteStatus::Success || quote.worker_pool().is_empty() {
        return;
    }
    let worker_pool = quote.worker_pool().to_string();
    let algorithm = quote.algorithm().to_string();
    let post_processed_by = match quote.post_processed_by() {
        [] => "none".to_string(),
        names => names.join("+"),
    };
    counter!(
        "worker_router_best_quote_pool",
        "pool" => worker_pool.clone(),
        "algorithm" => algorithm.clone(),
        "post_processed_by" => post_processed_by.clone()
    )
    .increment(1);

    let volume = to_gas_token_wei(quote, quote.amount_out(), token_prices)
        .and_then(|amount| amount.to_f64());
    let Some(volume) = volume else {
        counter!(
            "worker_router_unpriced_won_quotes_total",
            "pool" => worker_pool,
            "algorithm" => algorithm,
            "post_processed_by" => post_processed_by
        )
        .increment(1);
        return;
    };
    gauge!(
        "worker_router_won_volume_gas_token",
        "pool" => worker_pool,
        "algorithm" => algorithm,
        "post_processed_by" => post_processed_by
    )
    .increment(volume / WEI_PER_GAS_TOKEN);
}

/// Counts a served quote with exclusive legs once by its number of exclusive legs, and once under
/// each leg's protocol and pool, and adds the part of the fee each leg captures.
///
/// `winning_quote_swaps_total` counts a dual pool's swap whether or not it carries a grant, so it
/// cannot show that the pool executes as an exclusive leg. The `simulated` label takes the values
/// of `winning_quote_swaps_total`; a leg whose signed payload does not execute counts as
/// `reverted`.
///
/// `exclusive_won_routes_total` counts each quote once. `exclusive_won_quotes_total` counts a quote
/// under every pool it has an exclusive leg through, so its sum over pools counts a quote with
/// several legs more than once.
///
/// The fee gauges are in whole gas tokens, priced like `worker_router_won_volume_gas_token`. A
/// quote with no price adds nothing to them and is still counted.
fn record_exclusive_win(quote: &OrderQuote, token_prices: Option<&TokenGasPrices>) {
    if quote.status() != QuoteStatus::Success {
        return;
    }
    let legs = exclusive_leg_captures(quote);
    if legs.is_empty() {
        return;
    }
    let worker_pool = quote.worker_pool().to_string();
    let simulated = simulated_label(simulation_outcome(quote).0);
    record_exclusive_route_win(quote, &legs, &worker_pool, simulated, token_prices);
    for (leg, captured) in legs {
        let protocol = leg.protocol().to_string();
        let component = leg.component_id().to_string();
        counter!(
            "exclusive_won_quotes_total",
            "protocol" => protocol.clone(),
            "component" => component.clone(),
            "pool" => worker_pool.clone(),
            "simulated" => simulated
        )
        .increment(1);

        let fee = captured
            .and_then(|captured| to_gas_token_wei(quote, &captured, token_prices))
            .and_then(|fee_wei| fee_wei.to_f64());
        if let Some(fee) = fee {
            gauge!(
                "exclusive_won_fee_amount",
                "protocol" => protocol,
                "component" => component,
                "pool" => worker_pool.clone()
            )
            .increment(fee / WEI_PER_GAS_TOKEN);
        }
    }
}

/// Counts a served quote once in `exclusive_won_routes_total` and adds its whole fee to
/// `exclusive_won_routes_fee_amount`, both labelled by its number of exclusive `legs` and their
/// protocols.
///
/// The `protocols` label lists the protocol of each leg, sorted, joined with `+`: two Ekubo legs
/// give `ekubo_v3+ekubo_v3`, and an Ekubo and a Curve leg give `ekubo_v3+vm:curve` in either
/// order. A new exclusive protocol shows up as new values without a change here.
fn record_exclusive_route_win(
    quote: &OrderQuote,
    legs: &[(&Swap, Option<BigUint>)],
    worker_pool: &str,
    simulated: &'static str,
    token_prices: Option<&TokenGasPrices>,
) {
    let mut protocols: Vec<&str> = legs
        .iter()
        .map(|(leg, _)| leg.protocol())
        .collect();
    protocols.sort_unstable();
    let protocols = protocols.join("+");
    let exclusive_legs = legs.len().to_string();
    counter!(
        "exclusive_won_routes_total",
        "exclusive_legs" => exclusive_legs.clone(),
        "protocols" => protocols.clone(),
        "pool" => worker_pool.to_string(),
        "simulated" => simulated
    )
    .increment(1);

    let fee = quote
        .surplus_amount()
        .and_then(|surplus| to_gas_token_wei(quote, surplus, token_prices))
        .and_then(|fee_wei| fee_wei.to_f64());
    if let Some(fee) = fee {
        gauge!(
            "exclusive_won_routes_fee_amount",
            "exclusive_legs" => exclusive_legs,
            "protocols" => protocols,
            "pool" => worker_pool.to_string()
        )
        .increment(fee / WEI_PER_GAS_TOKEN);
    }
}

/// Whether a quote is eligible to be ranked against the others for this request.
fn is_rankable(quote: &OrderQuote, options: &QuoteOptions) -> bool {
    quote.status() == QuoteStatus::Success &&
        options
            .max_gas()
            .map(|max| quote.gas_estimate() <= max)
            .unwrap_or(true)
}

/// Returns the exclusive-access candidate with the highest output net of gas. The candidate must
/// obey the request `max_gas` and the route shape rules of `has_valid_exclusive_route`, and must
/// not compete with `public_reference` (see `competes_with_public`).
fn best_exclusive_candidate<'a>(
    responses: &'a OrderResponses,
    pool_scopes: &FxHashMap<String, LiquidityScope>,
    options: &QuoteOptions,
    public_pools: &FxHashSet<ComponentId>,
) -> Option<&'a OrderQuote> {
    responses
        .quotes
        .iter()
        .filter(|wq| pool_scopes.get(&wq.worker_pool) == Some(&LiquidityScope::IncludeExclusive))
        .filter(|wq| wq.quote.status() == QuoteStatus::Success)
        .filter(|wq| {
            options
                .max_gas()
                .map(|max| wq.quote.gas_estimate() <= max)
                .unwrap_or(true)
        })
        .filter(|wq| has_valid_exclusive_route(&wq.quote))
        .filter(|wq| !competes_with_public(&wq.quote, public_pools))
        .max_by(|a, b| {
            a.quote
                .amount_out_net_gas()
                .cmp(b.quote.amount_out_net_gas())
        })
        .map(|wq| &wq.quote)
}

/// The pools the route of `quote` goes through. Empty when there is no quote or it has no route.
fn route_pools(quote: Option<&OrderQuote>) -> FxHashSet<ComponentId> {
    let Some(route) = quote.and_then(OrderQuote::route) else {
        return FxHashSet::default();
    };
    route
        .swaps()
        .iter()
        .map(|swap| swap.component_id().to_string())
        .collect()
}

/// Whether an exclusive leg of `quote` goes through one of `public_pools`, the pools of the public
/// reference's route. A dual pool can be in both routes: at its public price in the public one and
/// with a grant in the exclusive one.
fn competes_with_public(quote: &OrderQuote, public_pools: &FxHashSet<ComponentId>) -> bool {
    let Some(route) = quote.route() else {
        return false;
    };
    route
        .swaps()
        .iter()
        .any(|swap| is_exclusive_leg(swap) && public_pools.contains(swap.component_id()))
}

/// Returns the amount to commit if the public worker pools find no route. The amount is the
/// candidate output minus `NO_PUBLIC_ROUTE_FEE_BPS` of the route output each exclusive leg
/// produces.
///
/// The fee applies to the exclusive legs only, not to the whole route. The public market prices
/// the public branches of a split route, so the protocol takes nothing from them.
///
/// Returns `None` if the commitment does not cover the route gas, or if the route has no exclusive
/// leg.
fn default_fee_commitment(exclusive_candidate: &OrderQuote) -> Option<BigUint> {
    let route = exclusive_candidate.route()?;
    let legs = exclusive_legs(route.swaps(), &route.output_token()?)?;
    if legs.is_empty() {
        return None;
    }
    let fee: BigUint = legs
        .iter()
        .map(|leg| bps::scale_truncating(&leg.rounded_route_output(), NO_PUBLIC_ROUTE_FEE_BPS))
        .sum();

    let realized_amount_out = exclusive_candidate.amount_out();
    let committed_amount_out = realized_amount_out.checked_sub(&fee)?;

    let gas_cost = realized_amount_out - exclusive_candidate.amount_out_net_gas();
    if committed_amount_out <= gas_cost {
        return None;
    }
    Some(committed_amount_out)
}

/// Whether the route of `quote` is [`ExclusiveRouteShape::Valid`]. Counts the rejection that has a
/// metric: `exclusive_route_does_not_reach_output_total`.
fn has_valid_exclusive_route(quote: &OrderQuote) -> bool {
    let Some(route) = quote.route() else {
        return false;
    };
    let Some(output_token) = route.output_token() else {
        return false;
    };
    match exclusive_route_shape(route.swaps(), &output_token) {
        ExclusiveRouteShape::Valid => true,
        ExclusiveRouteShape::NoExclusiveLeg => false,
        ExclusiveRouteShape::DoesNotReachOutput => {
            counter!("exclusive_route_does_not_reach_output_total").increment(1);
            false
        }
    }
}

/// Shared-graph facts beat path-specific reasons (most specific first: amount-too-small and a
/// rejected route, then no-scorable-paths, then no-graph-path), which beat liquidity, then data,
/// then algorithm faults, then infrastructure errors, then a pool's refusal of required tokens.
/// The first error wins within a tier.
fn aggregate_no_route_cause(failed_solvers: &[(String, SolveError)]) -> Option<SolveError> {
    lowest_tier_cause(
        failed_solvers
            .iter()
            .map(|(_, error)| error),
    )
}

/// Fails a request with an order that names a native token the Tycho router cannot settle yet:
/// one that shares its balance with a routable token, such as Arc's native USDC. The request
/// fails whole, like one whose worker pool allowlist is invalid, before any worker pool solves it.
fn check_native_tokens(chain: Chain, orders: &[Order]) -> Result<(), SolveError> {
    let Ok(NativeAsset::SharedBalance { native, routable }) = chain.try_native_asset() else {
        return Ok(());
    };
    let names_native =
        |order: &Order| *order.token_in() == native.address || *order.token_out() == native.address;
    if orders.iter().any(names_native) {
        return Err(SolveError::UnsupportedNativeToken {
            native: native.address,
            routable: routable.address,
        });
    }
    Ok(())
}

/// Blames the router's `max_transaction_gas`, not the request's own `max_gas`, for an order whose
/// every quote was over it. For a request whose `max_gas` the cap lowered.
fn blame_max_transaction_gas(quotes: &mut [OrderQuote]) {
    for quote in quotes {
        if matches!(quote.no_route_cause(), Some(SolveError::MaxGasExceeded)) {
            quote.set_no_route_cause(Some(SolveError::MaxTransactionGasExceeded));
        }
    }
}

fn lowest_tier_cause<'a>(causes: impl Iterator<Item = &'a SolveError>) -> Option<SolveError> {
    causes
        .min_by_key(|error| cause_tier(error))
        .cloned()
}

fn cause_tier(error: &SolveError) -> u8 {
    use crate::algorithm::NoPathReason;
    match error {
        SolveError::NoRouteFound { reason: Some(reason), .. } => match reason {
            NoPathReason::SourceTokenNotInGraph | NoPathReason::DestinationTokenNotInGraph => 0,
            NoPathReason::AmountTooSmall => 1,
            NoPathReason::NoScorablePaths => 2,
            NoPathReason::NoGraphPath => 3,
        },
        // A rejected route says the market had a route and this deployment could not price it,
        // which is more specific than "no path" and worth surfacing over it. A route over the gas
        // limit was found too, and dropped as unusable.
        SolveError::RouteRejected { .. } |
        SolveError::MaxGasExceeded |
        SolveError::MaxTransactionGasExceeded => 1,
        SolveError::InsufficientLiquidity { .. } => 2,
        SolveError::MissingData(_) |
        SolveError::MarketDataStale { .. } |
        SolveError::ComputationFailed(_) |
        SolveError::NotReady(_) => 3,
        SolveError::SimulationFailed(_) | SolveError::AlgorithmError(_) => 4,
        SolveError::Timeout { .. } |
        SolveError::QueueFull |
        SolveError::Internal(_) |
        SolveError::InvalidWorkerPools(_) |
        SolveError::InvalidOrder(_) |
        SolveError::UnsupportedNativeToken { .. } |
        SolveError::FailedEncoding(_) |
        SolveError::EncodingUnavailable(_) |
        SolveError::PriceCheckFailed { .. } => 5,
        SolveError::NoRouteFound { reason: None, .. } => 6,
        // A pool that cannot take the filter says nothing about the order once a pool that can
        // has failed for its own reason.
        SolveError::RequiredTokensNotSupported => 7,
    }
}

fn refine_gas_estimates(
    order_responses: &mut Vec<OrderResponses>,
    encoding_options: &EncodingOptions,
) -> Result<(), SolveError> {
    for responses in order_responses {
        for WorkerPoolQuote { quote, .. } in &mut responses.quotes {
            if quote.status() != QuoteStatus::Success {
                continue;
            }
            let solution = Solution::try_from(&*quote)?
                .with_user_transfer_type(encoding_options.transfer_type().clone());
            let refined_gas = estimate_gas_usage(&solution, derive_strategy(quote));
            let naive_gas = quote.gas_estimate().clone();
            if naive_gas > BigUint::ZERO {
                let new_net = refined_net_amount_out(
                    quote.amount_out(),
                    quote.amount_out_net_gas(),
                    &refined_gas,
                    &naive_gas,
                );
                quote.set_amount_out_net_gas(new_net);
                quote.set_gas_estimate(refined_gas);
            }
        }
    }
    Ok(())
}

/// Recomputes a quote's net output after gas refinement, scaling its gas cost by
/// `refined_gas / naive_gas` and rounding up. A quote whose signed algorithm result was clamped to
/// zero at the worker boundary stays at zero, and so does one whose refined gas cost exceeds its
/// output.
fn refined_net_amount_out(
    amount_out: &BigUint,
    naive_net: &BigUint,
    refined_gas: &BigUint,
    naive_gas: &BigUint,
) -> BigUint {
    if naive_net.is_zero() {
        return BigUint::ZERO;
    }
    let naive_gas_cost = amount_out - naive_net;
    let Some(refined_gas_cost) = mul_div_ceil(&naive_gas_cost, refined_gas, naive_gas) else {
        return BigUint::ZERO;
    };
    amount_out
        .checked_sub(&refined_gas_cost)
        .unwrap_or_default()
}

/// Marks every candidate whose pAMM legs fall back below the user's `min_amount_out` as
/// `NoRouteFound`, so ranking skips it and the next-best candidate is quoted instead.
///
/// This runs before ranking for two reasons: `min_amount_out` follows the slippage and fees in
/// `encoding_options`, which the workers solving the route do not have, and ranking collapses the
/// candidates to one quote per order. Dropping such a candidate any later leaves the order
/// answering "no route" while a route the user could have executed is still in the list.
fn drop_pamm_quotes_below_min_amount_out(
    encoder: &Encoder,
    order_responses: &mut [OrderResponses],
    encoding_options: &EncodingOptions,
) -> Result<(), SolveError> {
    for responses in order_responses {
        for WorkerPoolQuote { worker_pool, quote, .. } in &mut responses.quotes {
            if quote.status() != QuoteStatus::Success {
                continue;
            }
            let Some(fallback) = quote
                .route()
                .and_then(|route| route.fallback_amount_out())
                .cloned()
            else {
                continue;
            };
            if encoder.fallback_clears_min_amount_out(quote, encoding_options)? {
                counter!("propamm_fallback_quotes_total", "outcome" => "kept").increment(1);
                continue;
            }
            counter!("propamm_fallback_quotes_total", "outcome" => "dropped").increment(1);
            debug!(
                order_id = %quote.order_id(),
                worker_pool = worker_pool.as_str(),
                %fallback,
                slippage = encoding_options.slippage(),
                "dropping pAMM quote: the fallback pays less than the user's min_amount_out"
            );
            quote.set_status(QuoteStatus::NoRouteFound);
            let cause = SolveError::route_rejected(
                quote.order_id(),
                RouteRejection::FallbackBelowMinAmountOut,
            );
            quote.set_no_route_cause(Some(cause));
        }
    }
    Ok(())
}

fn derive_strategy(quote: &OrderQuote) -> Strategy {
    let Some(route) = quote.route() else { return Strategy::Single };
    let swaps = route.swaps();
    if swaps.len() == 1 {
        Strategy::Single
    } else if swaps.iter().any(|s| *s.split() > 0.0) {
        Strategy::Split
    } else {
        Strategy::Sequential
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    use rstest::rstest;
    use tycho_execution::encoding::evm::swap_encoder::swap_encoder_registry::SwapEncoderRegistry;
    use tycho_simulation::{
        tycho_common::models::Chain,
        tycho_core::{
            models::{token::Token, Address, Chain as SimChain},
            simulation::protocol_sim::{Price, ProtocolSim},
            Bytes,
        },
    };

    use super::*;
    use crate::{
        algorithm::test_utils::{component, component_with_protocol, MockProtocolSim},
        derived::DerivedData,
        exclusive_protocol::test_curve,
        feed::exclusivity::{is_exclusive, mark_exclusive},
        simulation::pamm_overrides::fixtures as pamm_fixtures,
        solver::defaults,
        tests::metrics::recorded_metrics,
        types::internal::SolveTask,
        EncodingOptions, FeeBreakdown, NoPathReason, OrderSide, PermitDetails, PermitSingle, Route,
        RouteConstraints, SimulationResult, SingleOrderQuote, SurplusInfo, Swap, UserTransferType,
    };

    fn default_encoder() -> Encoder {
        let registry = SwapEncoderRegistry::new(Chain::Ethereum)
            .add_default_encoders(None)
            .expect("default encoders should always succeed");
        let encoder =
            Encoder::new(Chain::Ethereum, registry).expect("encoder creation should succeed");
        // Load fees so encoding can run; the fetcher supplies on-chain values in production.
        encoder
            .router_fees()
            .set(crate::encoding::router_fees::RouterFees::new(
                100_000_000,
                100_000,
                20_000_000,
                rustc_hash::FxHashMap::default(),
            ));
        encoder
    }

    /// Builds a worker pool response with no recorded solve time, for the ranking tests that do
    /// not exercise timing. Use [`timed_worker_quote`] where the solve time is the point.
    fn worker_quote((worker_pool, quote): (String, OrderQuote)) -> WorkerPoolQuote {
        timed_worker_quote(&worker_pool, quote, 0)
    }

    fn timed_worker_quote(
        worker_pool: &str,
        mut quote: OrderQuote,
        solve_time_ms: u64,
    ) -> WorkerPoolQuote {
        // Stamped the same way `solve_order` stamps a quote as it arrives, so the ranking and
        // overlay tests see the attribution production sees.
        quote.set_worker_pool(worker_pool.to_string());
        WorkerPoolQuote { worker_pool: worker_pool.to_string(), quote, solve_time_ms }
    }

    /// A minimal successful quote for tests that only care about the net-of-gas amount.
    fn success_quote(net: u64) -> OrderQuote {
        OrderQuote::new(
            "o1".to_string(),
            QuoteStatus::Success,
            BigUint::from(1_000u64),
            BigUint::from(net + 10),
            BigUint::from(10u64),
            BigUint::from(net),
            BlockInfo::new(42, "0xabc".to_string(), 0),
            "algo".to_string(),
            Bytes::default(),
            Bytes::default(),
            "1".to_string(),
        )
    }

    #[test]
    fn test_refined_net_amount_out() {
        let refine = |amount_out: u8, naive_net: u8, refined_gas: u8, naive_gas: u8| {
            refined_net_amount_out(
                &amount_out.into(),
                &naive_net.into(),
                &refined_gas.into(),
                &naive_gas.into(),
            )
        };

        // A naive cost of 10 scaled by 1/3 is 3.33..., charged as 4.
        assert_eq!(refine(100, 90, 1, 3), BigUint::from(96u8));
        // A naive cost of 10 scaled by 1/2 is exactly 5.
        assert_eq!(refine(100, 90, 1, 2), BigUint::from(95u8));
        // A refined cost of 200 exceeds the output.
        assert_eq!(refine(100, 90, 20, 1), BigUint::ZERO);
        // A quote clamped to zero is not resurrected by a lower refined estimate.
        assert_eq!(refine(100, 0, 140, 200), BigUint::ZERO);
        assert_eq!(refine(100, 90, 1, 0), BigUint::ZERO);
    }

    /// `public_only` must carry the order identity across, or the surplus path logs and ranks
    /// against a response set that has lost it.
    #[test]
    fn test_public_only_keeps_order_id_and_failures() {
        let responses = OrderResponses {
            order_id: "o1".to_string(),
            quotes: vec![
                timed_worker_quote("public", success_quote(1_000), 3),
                timed_worker_quote("excl", success_quote(900), 4),
            ],
            failed_solvers: vec![("c".to_string(), SolveError::QueueFull)],
        };
        let scopes = FxHashMap::from_iter([
            ("public".to_string(), LiquidityScope::PublicOnly),
            ("excl".to_string(), LiquidityScope::IncludeExclusive),
        ]);
        let public = responses.public_only(&scopes);

        assert_eq!(public.order_id, "o1");
        assert_eq!(public.quotes.len(), 1);
        assert_eq!(public.quotes[0].worker_pool, "public");
        assert_eq!(public.quotes[0].solve_time_ms, 3);
        assert_eq!(public.failed_solvers.len(), 1);
    }

    fn make_address(byte: u8) -> tycho_simulation::tycho_common::models::Address {
        Address::from([byte; 20])
    }

    fn make_order() -> Order {
        Order::new(
            make_address(0x01),
            make_address(0x02),
            BigUint::from(1000u64),
            OrderSide::Sell,
            make_address(0xAA),
        )
        .with_id("test-order".to_string())
    }

    fn make_single_quote(amount_out_net_gas: u64) -> SingleOrderQuote {
        make_single_quote_on("uniswap_v2", amount_out_net_gas)
    }

    fn make_single_quote_on(protocol: &str, amount_out_net_gas: u64) -> SingleOrderQuote {
        make_single_quote_with_gas(protocol, amount_out_net_gas, 100_000)
    }

    /// A one-swap quote on `protocol` netting `amount_out_net_gas`, estimated at `gas_estimate`.
    fn make_single_quote_with_gas(
        protocol: &str,
        amount_out_net_gas: u64,
        gas_estimate: u64,
    ) -> SingleOrderQuote {
        let make_token = |addr: Address| Token {
            address: addr,
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        };
        let tin = make_address(0x01);
        let tout = make_address(0x02);
        let tin_token = make_token(tin.clone());
        let tout_token = make_token(tout.clone());
        let swap = Swap::new(
            "pool-1".to_string(),
            protocol.to_string(),
            tin.clone(),
            tout.clone(),
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(50_000u64),
            component_with_protocol(
                "0x0000000000000000000000000000000000000001",
                protocol,
                &[tin_token.clone(), tout_token.clone()],
            ),
            Box::new(MockProtocolSim::default()),
        );
        let mut tokens = FxHashMap::default();
        tokens.insert(tin, tin_token);
        tokens.insert(tout, tout_token);
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(gas_estimate),
            BigUint::from(amount_out_net_gas),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(Route::new(vec![swap], tokens).expect("non-empty route"));
        SingleOrderQuote::new(quote, 5)
    }

    /// A candidate that quotes 990 out and falls back to `fallback_amount_out` — what a worker
    /// stamps on a route with a `fallback:` leg.
    fn pamm_quote(amount_out_net_gas: u64, fallback_amount_out: u64) -> OrderQuote {
        let mut quote = make_single_quote(amount_out_net_gas)
            .order()
            .clone();
        quote
            .route_mut()
            .expect("route")
            .set_fallback_amount_out(BigUint::from(fallback_amount_out));
        quote
    }

    /// The whole point of dropping before ranking: the order is answered with the next-best
    /// candidate, not with the route that misses `min_amount_out` and a `NoRouteFound` status.
    #[test]
    fn test_drop_pamm_quotes_below_min_amount_out_ranks_the_next_best() {
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let mut order_responses = vec![OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("pamm".to_string(), pamm_quote(980, 500))),
                worker_quote(("public".to_string(), make_single_quote(900).order().clone())),
            ],
            failed_solvers: vec![],
        }];

        drop_pamm_quotes_below_min_amount_out(
            &worker_router.encoder,
            &mut order_responses,
            &EncodingOptions::new(0.01),
        )
        .expect("floor check");

        assert_eq!(
            order_responses[0].quotes[0]
                .quote
                .status(),
            QuoteStatus::NoRouteFound
        );
        assert!(matches!(
            order_responses[0].quotes[0]
                .quote
                .no_route_cause(),
            Some(SolveError::RouteRejected {
                reason: RouteRejection::FallbackBelowMinAmountOut,
                ..
            })
        ));

        let ranked = worker_router.rank_quotes(&order_responses[0], &QuoteOptions::default());
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].status(), QuoteStatus::Success);
        assert_eq!(ranked[0].amount_out_net_gas(), &BigUint::from(900u64));
    }

    /// When every candidate is dropped, the placeholder keeps the drop as the order's cause. The
    /// rejection outranks the gas cap and a failed solver's path reason, whatever else was seen.
    #[rstest]
    #[case::alone(None, vec![])]
    #[case::over_max_gas(Some(1u64), vec![])]
    #[case::failed_solver(
        None,
        vec![("other".to_string(), SolveError::no_route_found_with_reason(
            "test-order",
            NoPathReason::NoGraphPath,
        ))]
    )]
    fn test_rank_quotes_after_dropping_every_pamm_quote_reports_the_drop(
        #[case] max_gas: Option<u64>,
        #[case] failed_solvers: Vec<(String, SolveError)>,
    ) {
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let mut order_responses = vec![OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![worker_quote(("pamm".to_string(), pamm_quote(980, 500)))],
            failed_solvers,
        }];
        drop_pamm_quotes_below_min_amount_out(
            &worker_router.encoder,
            &mut order_responses,
            &EncodingOptions::new(0.01),
        )
        .expect("floor check");
        let mut options = QuoteOptions::default();
        if let Some(max_gas) = max_gas {
            options = options.with_max_gas(BigUint::from(max_gas));
        }

        let ranked = worker_router.rank_quotes(&order_responses[0], &options);

        assert_eq!(ranked[0].status(), QuoteStatus::NoRouteFound);
        assert!(matches!(
            ranked[0].no_route_cause(),
            Some(SolveError::RouteRejected {
                reason: RouteRejection::FallbackBelowMinAmountOut,
                ..
            })
        ));
    }

    /// The stage a service composing its own pipeline calls. It runs unconditionally, so a quote
    /// that did not ask for simulation has to come back untouched rather than error on the
    /// missing simulator.
    #[tokio::test]
    async fn test_simulate_quotes_without_simulation_requested() {
        let router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let quote = make_single_quote(900).order().clone();

        let quotes = router
            .simulate_quotes(vec![quote], &EncodingOptions::new(0.01))
            .await
            .expect("a request that asks for no simulation needs no simulator");

        assert_eq!(quotes.len(), 1);
        assert!(quotes[0].simulation_result().is_none());
    }

    #[tokio::test]
    async fn test_simulate_quotes_without_a_simulator() {
        let router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let quote = make_single_quote(900).order().clone();

        let error = router
            .simulate_quotes(vec![quote], &EncodingOptions::new(0.01).with_simulation())
            .await
            .expect_err("simulation requires a configured simulator");

        assert_eq!(error.to_string(), format!("internal error: {SIMULATION_UNAVAILABLE}"));
    }

    #[tokio::test]
    async fn test_quote_rejects_requested_simulation_without_simulator() {
        let (pool, worker) = create_mock_worker_pool("pool", Ok(make_single_quote(900)), 0);
        let router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());
        let options = QuoteOptions::default()
            .with_encoding_options(EncodingOptions::new(0.01).with_simulation());
        let error = router
            .quote(QuoteRequest::new(vec![make_order()], options), ExclusiveAccess::Denied)
            .await
            .expect_err("simulation requires a configured simulator");
        worker.abort();
        assert_eq!(error.to_string(), format!("internal error: {SIMULATION_UNAVAILABLE}"));
    }

    /// Builds a simulator whose provider answers from `asserter`. Its native token is the mock
    /// quote's input token, so a simulation needs no ERC-20 slot probes and the queued responses
    /// answer the simulated calls alone.
    fn mocked_simulator(asserter: &alloy::transports::mock::Asserter) -> QuoteSimulator {
        QuoteSimulator::with_provider(
            alloy::providers::RootProvider::new(alloy::rpc::client::RpcClient::mocked(
                asserter.clone(),
            )),
            alloy::primitives::Address::repeat_byte(0x01),
            Duration::from_secs(1),
        )
    }

    fn simulated_response(
        amount_out: u64,
        succeeded: bool,
        gas_used: u64,
    ) -> Vec<alloy::rpc::types::simulate::SimulatedBlock> {
        vec![alloy::rpc::types::simulate::SimulatedBlock {
            inner: Default::default(),
            calls: vec![alloy::rpc::types::simulate::SimCallResult {
                return_data: alloy::primitives::Bytes::from(
                    alloy::primitives::U256::from(amount_out).to_be_bytes::<32>(),
                ),
                gas_used,
                status: succeeded,
                ..Default::default()
            }],
        }]
    }

    async fn quote_with_simulation(
        encoding_options: EncodingOptions,
        asserter: &alloy::transports::mock::Asserter,
        pool_response: Result<SingleOrderQuote, SolveError>,
    ) -> Quote {
        let (pool, worker) = create_mock_worker_pool("pool", pool_response, 0);
        let router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder())
                .with_simulator(mocked_simulator(asserter));
        let options = QuoteOptions::default().with_encoding_options(encoding_options);
        let quote = router
            .quote(QuoteRequest::new(vec![make_order()], options), ExclusiveAccess::Denied)
            .await
            .expect("the quote succeeds");
        worker.abort();
        quote
    }

    #[tokio::test]
    async fn test_quote_reports_the_simulated_amount_out_and_gas() {
        let asserter = alloy::transports::mock::Asserter::new();
        asserter.push_success(&simulated_response(4_242, true, 123_456));

        let quote = quote_with_simulation(
            EncodingOptions::new(0.01).with_simulation(),
            &asserter,
            Ok(make_single_quote(900)),
        )
        .await;

        let simulated = quote.orders()[0]
            .simulation_result()
            .expect("a successful quote carries a simulation result");
        assert!(matches!(simulated, SimulationResult::Success { amount_out, gas_used, .. }
                if amount_out == &BigUint::from(4_242u64) && *gas_used == 123_456));
    }

    #[tokio::test]
    async fn test_quote_leaves_an_unsuccessful_quote_unsimulated() {
        let asserter = alloy::transports::mock::Asserter::new();

        let quote = quote_with_simulation(
            EncodingOptions::new(0.01).with_simulation(),
            &asserter,
            Err(SolveError::no_route_found("test-order")),
        )
        .await;

        assert_ne!(quote.orders()[0].status(), QuoteStatus::Success);
        assert!(quote.orders()[0]
            .simulation_result()
            .is_none());
        assert!(asserter.read_q().is_empty(), "a quote without a route makes no RPC call");
    }

    #[tokio::test]
    async fn test_permit2_quote_simulates_the_caller_calldata() {
        let asserter = alloy::transports::mock::Asserter::new();
        asserter.push_success(&simulated_response(5_005, true, 88_000));

        let quote =
            quote_with_simulation(permit2_options(), &asserter, Ok(make_single_quote(900))).await;

        let simulated = quote.orders()[0]
            .simulation_result()
            .expect("the caller's own calldata produces a simulation result");
        assert!(matches!(simulated, SimulationResult::Success { amount_out, .. }
                if amount_out == &BigUint::from(5_005u64)));
        assert!(asserter.read_q().is_empty(), "one call simulates the quote");
    }

    #[tokio::test]
    async fn test_permit2_quote_reports_a_revert_without_re_encoding() {
        let asserter = alloy::transports::mock::Asserter::new();
        asserter.push_success(&simulated_response(0, false, 0));

        let quote =
            quote_with_simulation(permit2_options(), &asserter, Ok(make_single_quote(900))).await;

        let simulated = quote.orders()[0]
            .simulation_result()
            .expect("a reverted call still produces a simulation result");
        assert!(matches!(simulated, SimulationResult::Reverted { .. }));
        assert!(asserter.read_q().is_empty(), "the revert is reported from the single call");
    }

    fn permit2_options() -> EncodingOptions {
        EncodingOptions::new(0.01)
            .with_transfer_type(UserTransferType::TransferFromPermit2)
            .with_permit(permit_for_tests())
            .with_signature(Bytes::from(vec![0xaa; 65]))
            .with_simulation()
    }

    fn permit_for_tests() -> PermitSingle {
        PermitSingle::new(
            PermitDetails::new(
                make_address(0x01),
                BigUint::from(1_000u64),
                BigUint::from(1_900_000_000u64),
                BigUint::ZERO,
            ),
            make_address(0x0B),
            BigUint::from(1_900_000_000u64),
        )
    }

    /// A fallback that pays at least `min_amount_out` leaves the candidate rankable.
    #[test]
    fn test_drop_pamm_quotes_below_min_amount_out_keeps_a_fallback_above_it() {
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let mut order_responses = vec![OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![worker_quote(("pamm".to_string(), pamm_quote(980, 985)))],
            failed_solvers: vec![],
        }];

        drop_pamm_quotes_below_min_amount_out(
            &worker_router.encoder,
            &mut order_responses,
            &EncodingOptions::new(0.01),
        )
        .expect("floor check");

        assert_eq!(
            order_responses[0].quotes[0]
                .quote
                .status(),
            QuoteStatus::Success
        );
    }

    // Helper to create a mock worker pool that responds with a given solution
    fn create_mock_worker_pool(
        name: &str,
        response: Result<SingleOrderQuote, SolveError>,
        delay_ms: u64,
    ) -> (SolverPoolHandle, tokio::task::JoinHandle<()>) {
        let (pool, worker, _) = create_counting_mock_worker_pool(name, response, delay_ms);
        (pool, worker)
    }

    /// Mock worker pool that also counts the tasks it received, so a test can assert a worker pool
    /// was never dispatched to rather than only that its quote did not win.
    fn create_counting_mock_worker_pool(
        name: &str,
        response: Result<SingleOrderQuote, SolveError>,
        delay_ms: u64,
    ) -> (SolverPoolHandle, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        let (tx, rx) = async_channel::bounded::<SolveTask>(10);
        let handle = TaskQueueHandle::from_sender(tx);
        let received = Arc::new(AtomicUsize::new(0));

        let worker = {
            let received = Arc::clone(&received);
            tokio::spawn(async move {
                while let Ok(task) = rx.recv().await {
                    received.fetch_add(1, Ordering::SeqCst);
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    task.respond(response.clone());
                }
            })
        };

        (SolverPoolHandle::new(name, handle), worker, received)
    }

    #[test]
    fn test_config_default() {
        let config = WorkerPoolRouterConfig::default();
        assert_eq!(config.default_timeout(), Duration::from_secs(1));
        assert_eq!(config.min_responses(), 1);
    }

    #[test]
    fn test_config_builder() {
        let config = WorkerPoolRouterConfig::default()
            .with_timeout(Duration::from_millis(500))
            .with_min_responses(2);
        assert_eq!(config.default_timeout(), Duration::from_millis(500));
        assert_eq!(config.min_responses(), 2);
    }

    #[tokio::test]
    async fn test_router_no_pools() {
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        assert!(matches!(result, Err(SolveError::Internal(_))));
    }

    #[tokio::test]
    async fn test_router_single_pool_success() {
        let (pool, worker) = create_mock_worker_pool("pool_a", Ok(make_single_quote(900)), 0);

        let worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());
        let options = QuoteOptions::default().with_encoding_options(EncodingOptions::new(0.01));
        let request = QuoteRequest::new(vec![make_order()], options);

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        assert!(result.is_ok());

        let quote = result.unwrap();
        assert_eq!(quote.orders().len(), 1);
        assert_eq!(quote.orders()[0].status(), QuoteStatus::Success);
        // amount_out_net_gas is refined using estimate_gas_usage before ranking
        assert_eq!(*quote.orders()[0].amount_out_net_gas(), BigUint::from(873u64));
        assert!(!quote.orders()[0]
            .transaction()
            .unwrap()
            .data()
            .is_empty());

        drop(worker_router);
        worker.abort();
    }

    #[tokio::test]
    async fn test_router_selects_best_of_two() {
        // Pool A: worse quote (net gas = 800)
        let (pool_a, worker_a) = create_mock_worker_pool("pool_a", Ok(make_single_quote(800)), 0);
        // Pool B: better quote (net gas = 950)
        let (pool_b, worker_b) = create_mock_worker_pool("pool_b", Ok(make_single_quote(950)), 0);

        // Wait for both responses to test best selection logic
        let config = WorkerPoolRouterConfig::default().with_min_responses(2);
        let worker_router = WorkerPoolRouter::new(vec![pool_a, pool_b], config, default_encoder());
        let options = QuoteOptions::default().with_encoding_options(EncodingOptions::new(0.01));
        let request = QuoteRequest::new(vec![make_order()], options);

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        assert!(result.is_ok());

        let quote = result.unwrap();
        assert_eq!(quote.orders().len(), 1);
        // Pool B wins (higher refined amount_out_net_gas after estimate_gas_usage)
        assert_eq!(*quote.orders()[0].amount_out_net_gas(), BigUint::from(938u64));
        assert!(!quote.orders()[0]
            .transaction()
            .unwrap()
            .data()
            .is_empty());

        drop(worker_router);
        worker_a.abort();
        worker_b.abort();
    }

    /// `finalize_quote` counts the simulation overrides of the pAMM swaps it serves, so a server
    /// that composes the stages itself (solve, encode, simulate, finalize) counts them too, and
    /// serves each quote unchanged whether its pAMM swaps carry overrides or not.
    #[test]
    fn test_finalize_quote_counts_pamm_overrides() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let route = pamm_fixtures::route(vec![
            pamm_fixtures::pamm_swap(
                "with",
                Some(pamm_fixtures::overrides(
                    Some(10),
                    [(0xa1, pamm_fixtures::storage(&[(0, 1)]))],
                )),
            ),
            pamm_fixtures::pamm_swap("without", None),
        ]);
        let quote =
            crate::simulation::deviation::fixtures::quote_with_fees(1_000_000).with_route(route);
        let (status, amount_out) = (quote.status(), quote.amount_out().clone());

        let finalized =
            metrics::with_local_recorder(&recorder, || finalize_quote(vec![quote], 7, None));

        let served = &finalized.orders()[0];
        assert_eq!(served.status(), status);
        assert_eq!(*served.amount_out(), amount_out);
        let recorded = recorded_metrics(&snapshotter);
        let legs = |outcome: &str| {
            recorded
                .iter()
                .find(|(name, labels, _)| {
                    name == pamm_overrides::LEGS_TOTAL &&
                        labels.contains(&format!("outcome={outcome}"))
                })
                .map(|(.., value)| value)
        };
        use metrics_util::debugging::DebugValue::Counter;
        assert_eq!(legs("attached"), Some(&Counter(1)));
        assert_eq!(legs("missing"), Some(&Counter(1)));
    }

    #[tokio::test]
    async fn test_solve_then_finalize_quote_matches_quote() {
        let (pool_a, worker_a) = create_mock_worker_pool("pool_a", Ok(make_single_quote(800)), 0);
        let (pool_b, worker_b) = create_mock_worker_pool("pool_b", Ok(make_single_quote(950)), 0);
        // Wait for both responses so both candidates land in the ranking (default
        // `min_responses` of 1 would race and could drop whichever pool answers second).
        let config = WorkerPoolRouterConfig::default().with_min_responses(2);
        let worker_router = WorkerPoolRouter::new(vec![pool_a, pool_b], config, default_encoder());
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let ranked = worker_router
            .solve(&request, ExclusiveAccess::Denied)
            .await
            .expect("solve");
        assert_eq!(ranked.per_order().len(), 1);
        assert_eq!(ranked.per_order()[0].len(), 2, "both candidates are kept, best first");
        assert_eq!(*ranked.per_order()[0][0].amount_out_net_gas(), BigUint::from(950u64));
        assert_eq!(*ranked.per_order()[0][1].amount_out_net_gas(), BigUint::from(800u64));

        let staged = finalize_quote(ranked.into_best(), 7, None);
        let direct = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await
            .expect("quote");

        assert_eq!(staged.orders().len(), direct.orders().len());
        assert_eq!(
            staged.orders()[0].amount_out_net_gas(),
            direct.orders()[0].amount_out_net_gas()
        );
        assert_eq!(staged.total_gas_estimate(), direct.total_gas_estimate());
        assert_eq!(staged.solve_time_ms(), 7);
        worker_a.abort();
        worker_b.abort();
    }

    #[rstest]
    #[case::rfq_best("rfq:bebop", "best_route=rfq")]
    #[case::other_best("no_such_protocol", "best_route=other")]
    fn test_encode_quotes_counts_retry_successes(#[case] best_protocol: &str, #[case] label: &str) {
        let ranked = RankedQuotes::new(vec![vec![
            make_single_quote_on(best_protocol, 950)
                .order()
                .clone(),
            make_single_quote(800).order().clone(),
        ]])
        .expect("the order has candidates");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime builds");
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        let quotes = metrics::with_local_recorder(&recorder, || {
            runtime.block_on(encode_quotes(
                &default_encoder(),
                ranked,
                &EncodingOptions::new(0.01),
                Duration::from_millis(5),
            ))
        })
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes[0].status(), QuoteStatus::Success);
        let successes: Vec<_> = recorded_metrics(&snapshotter)
            .into_iter()
            .filter(|(metric, _, _)| metric == "encoding_retry_successes_total")
            .map(|(_, labels, value)| (labels, value))
            .collect();
        assert_eq!(
            successes,
            vec![(vec![label.to_string()], metrics_util::debugging::DebugValue::Counter(1))]
        );
    }

    #[tokio::test]
    async fn test_encode_quotes_best_candidate_fails_to_encode() {
        let ranked = RankedQuotes::new(vec![vec![
            make_single_quote_on("no_such_protocol", 950)
                .order()
                .clone(),
            make_single_quote(800).order().clone(),
        ]])
        .expect("the order has candidates");

        let quotes = encode_quotes(
            &default_encoder(),
            ranked,
            &EncodingOptions::new(0.01),
            defaults::ENCODING_RETRY_BUDGET,
        )
        .await
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].status(), QuoteStatus::Success);
        assert_eq!(*quotes[0].amount_out_net_gas(), BigUint::from(800u64));
        assert!(quotes[0].transaction().is_some());
    }

    #[tokio::test]
    async fn test_encode_quotes_every_candidate_fails_to_encode() {
        let ranked = RankedQuotes::new(vec![vec![
            make_single_quote_on("no_such_protocol", 950)
                .order()
                .clone(),
            make_single_quote_on("no_such_protocol", 800)
                .order()
                .clone(),
        ]])
        .expect("the order has candidates");

        let quotes = encode_quotes(
            &default_encoder(),
            ranked,
            &EncodingOptions::new(0.01),
            defaults::ENCODING_RETRY_BUDGET,
        )
        .await
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].status(), QuoteStatus::EncodingFailed);
        assert_eq!(*quotes[0].amount_out_net_gas(), BigUint::from(950u64));
        assert!(quotes[0].transaction().is_none());
    }

    #[tokio::test]
    async fn test_encode_quotes_one_of_two_orders_retries() {
        let ranked = RankedQuotes::new(vec![
            vec![make_single_quote(700).order().clone(), make_single_quote(600).order().clone()],
            vec![
                make_single_quote_on("no_such_protocol", 950)
                    .order()
                    .clone(),
                make_single_quote(800).order().clone(),
            ],
        ])
        .expect("both orders have candidates");

        let quotes = encode_quotes(
            &default_encoder(),
            ranked,
            &EncodingOptions::new(0.01),
            defaults::ENCODING_RETRY_BUDGET,
        )
        .await
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(*quotes[0].amount_out_net_gas(), BigUint::from(700u64));
        assert_eq!(*quotes[1].amount_out_net_gas(), BigUint::from(800u64));
        for quote in &quotes {
            assert_eq!(quote.status(), QuoteStatus::Success);
            assert!(quote.transaction().is_some());
        }
    }

    #[tokio::test]
    async fn test_encode_quotes_skips_rfq_retry_candidate() {
        let ranked = RankedQuotes::new(vec![vec![
            make_single_quote_on("no_such_protocol", 950)
                .order()
                .clone(),
            make_single_quote_on("rfq:bebop", 900)
                .order()
                .clone(),
            make_single_quote(800).order().clone(),
        ]])
        .expect("the order has candidates");

        let quotes = encode_quotes(
            &default_encoder(),
            ranked,
            &EncodingOptions::new(0.01),
            defaults::ENCODING_RETRY_BUDGET,
        )
        .await
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes[0].status(), QuoteStatus::Success);
        assert_eq!(*quotes[0].amount_out_net_gas(), BigUint::from(800u64));
    }

    #[test]
    fn test_encode_quotes_zero_retry_budget() {
        let ranked = RankedQuotes::new(vec![vec![
            make_single_quote_on("no_such_protocol", 950)
                .order()
                .clone(),
            make_single_quote(800).order().clone(),
        ]])
        .expect("the order has candidates");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime builds");
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        let quotes = metrics::with_local_recorder(&recorder, || {
            runtime.block_on(encode_quotes(
                &default_encoder(),
                ranked,
                &EncodingOptions::new(0.01),
                Duration::ZERO,
            ))
        })
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes[0].status(), QuoteStatus::EncodingFailed);
        assert_eq!(*quotes[0].amount_out_net_gas(), BigUint::from(950u64));
        let failures: Vec<_> = recorded_metrics(&snapshotter)
            .into_iter()
            .filter(|(metric, _, _)| metric == "encoding_failures_total")
            .map(|(_, labels, _)| labels)
            .collect();
        assert_eq!(failures, vec![vec!["retry_budget_spent=true".to_string()]]);
    }

    #[test]
    fn test_has_rfq_leg() {
        assert!(has_rfq_leg(make_single_quote_on("rfq:bebop", 900).order()));
        assert!(has_rfq_leg(make_single_quote_on("fallback:rfq:bebop", 900).order()));
        assert!(!has_rfq_leg(make_single_quote_on("fallback:fermiswap", 900).order()));
        assert!(!has_rfq_leg(make_single_quote(900).order()));
    }

    /// Four candidates fail to encode, but only one order comes back without a transaction.
    #[test]
    fn test_encode_quotes_counts_failures_per_order() {
        let ranked = RankedQuotes::new(vec![
            vec![
                make_single_quote_on("no_such_protocol", 950)
                    .order()
                    .clone(),
                make_single_quote_on("no_such_protocol", 800)
                    .order()
                    .clone(),
                make_single_quote_on("no_such_protocol", 700)
                    .order()
                    .clone(),
            ],
            vec![
                make_single_quote_on("no_such_protocol", 950)
                    .order()
                    .clone(),
                make_single_quote(800).order().clone(),
            ],
        ])
        .expect("both orders have candidates");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime builds");
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        // A current-thread runtime polls the router on this thread, where the local recorder is
        // installed.
        let quotes = metrics::with_local_recorder(&recorder, || {
            runtime.block_on(encode_quotes(
                &default_encoder(),
                ranked,
                &EncodingOptions::new(0.01),
                defaults::ENCODING_RETRY_BUDGET,
            ))
        })
        .expect("a failing candidate is reported on the order, not on the call");

        assert_eq!(quotes[0].status(), QuoteStatus::EncodingFailed);
        assert_eq!(quotes[1].status(), QuoteStatus::Success);
        let failures: Vec<_> = recorded_metrics(&snapshotter)
            .into_iter()
            .filter(|(metric, _, _)| metric == "encoding_failures_total")
            .map(|(_, labels, value)| (labels, value))
            .collect();
        assert_eq!(
            failures,
            vec![(
                vec!["retry_budget_spent=false".to_string()],
                metrics_util::debugging::DebugValue::Counter(1)
            )]
        );
    }

    #[test]
    fn test_ranked_quotes_into_best_takes_first_of_each_order() {
        let ranked = RankedQuotes::new(vec![
            vec![make_single_quote(950).order().clone(), make_single_quote(800).order().clone()],
            vec![make_single_quote(600).order().clone()],
        ])
        .expect("both orders have candidates");
        let best = ranked.into_best();
        assert_eq!(best.len(), 2);
        assert_eq!(*best[0].amount_out_net_gas(), BigUint::from(950u64));
        assert_eq!(*best[1].amount_out_net_gas(), BigUint::from(600u64));
    }

    #[test]
    fn test_ranked_quotes_new_rejects_empty_order() {
        let err = RankedQuotes::new(vec![vec![make_single_quote(950).order().clone()], vec![]])
            .expect_err("order 1 has no candidates");
        let SolveError::Internal(message) = err else {
            panic!("expected SolveError::Internal, got {err:?}")
        };
        assert!(message.contains("order 1 has no candidates"), "{message}");
    }

    #[tokio::test]
    async fn test_router_worker_pool_allowlist_skips_other_pools() {
        let (pool_a, worker_a, received_a) =
            create_counting_mock_worker_pool("pool_a", Ok(make_single_quote(950)), 0);
        let (pool_b, worker_b, received_b) =
            create_counting_mock_worker_pool("pool_b", Ok(make_single_quote(800)), 0);
        let worker_router = WorkerPoolRouter::new(
            vec![pool_a, pool_b],
            WorkerPoolRouterConfig::default(),
            default_encoder(),
        );
        let options = QuoteOptions::default().with_worker_pools(vec!["pool_b".to_string()]);
        let request = QuoteRequest::new(vec![make_order()], options);

        let quote = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await
            .expect("quote");

        assert_eq!(*quote.orders()[0].amount_out_net_gas(), BigUint::from(800u64));
        assert_eq!(received_a.load(Ordering::SeqCst), 0);
        assert_eq!(received_b.load(Ordering::SeqCst), 1);
        worker_a.abort();
        worker_b.abort();
    }

    #[tokio::test]
    async fn test_router_worker_pool_allowlist_unknown_name_fails() {
        let (pool, worker) = create_mock_worker_pool("pool_a", Ok(make_single_quote(950)), 0);
        let worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());
        let options = QuoteOptions::default().with_worker_pools(vec!["missing".to_string()]);
        let request = QuoteRequest::new(vec![make_order()], options);

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;

        assert!(matches!(result, Err(SolveError::InvalidWorkerPools(_))), "{result:?}");
        worker.abort();
    }

    #[tokio::test]
    async fn test_router_timeout() {
        // Pool that takes too long
        let (pool, worker) = create_mock_worker_pool("slow_pool", Ok(make_single_quote(900)), 500);

        let config = WorkerPoolRouterConfig::default().with_timeout(Duration::from_millis(50));
        let worker_router = WorkerPoolRouter::new(vec![pool], config, default_encoder());
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        assert!(result.is_ok());

        let quote = result.unwrap();
        // Should timeout and return NoRouteFound or Timeout status
        assert_eq!(quote.orders().len(), 1);
        assert!(matches!(
            quote.orders()[0].status(),
            QuoteStatus::Timeout | QuoteStatus::NoRouteFound
        ));
        // The cause reports how long the request ran, so it must be at least the router's own
        // deadline. Reading it as the distance left to the deadline gives zero every time.
        let Some(SolveError::Timeout { elapsed_ms }) = quote.orders()[0].no_route_cause() else {
            panic!("expected a timeout cause, got {:?}", quote.orders()[0].no_route_cause())
        };
        assert!(*elapsed_ms >= 50, "timeout reported after {elapsed_ms}ms");

        drop(worker_router);
        worker.abort();
    }

    #[tokio::test]
    async fn test_router_early_return_on_min_responses() {
        // Pool A: fast
        let (pool_a, worker_a) =
            create_mock_worker_pool("fast_pool", Ok(make_single_quote(800)), 0);
        // Pool B: slow (but we won't wait for it)
        let (pool_b, worker_b) =
            create_mock_worker_pool("slow_pool", Ok(make_single_quote(950)), 500);

        let config = WorkerPoolRouterConfig::default()
            .with_timeout(Duration::from_millis(1000))
            .with_min_responses(1);
        let worker_router = WorkerPoolRouter::new(vec![pool_a, pool_b], config, default_encoder());

        let start = Instant::now();
        let options = QuoteOptions::default().with_encoding_options(EncodingOptions::new(0.01));
        let request = QuoteRequest::new(vec![make_order()], options);

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        let elapsed = start.elapsed();

        assert!(result.is_ok());
        // Should return quickly (not waiting for pool_b)
        assert!(elapsed < Duration::from_millis(200));

        // Should have pool_a's quote
        let quote = result.unwrap();
        assert_eq!(quote.orders().len(), 1);
        assert_eq!(quote.orders()[0].status(), QuoteStatus::Success);
        // Should have encoding
        assert!(!quote.orders()[0]
            .transaction()
            .unwrap()
            .data()
            .is_empty());

        drop(worker_router);
        worker_a.abort();
        worker_b.abort();
    }

    /// The `denied_access` case sets `min_responses(2)`, which would hold a request with access
    /// until both pools answer; a denied request's allocation holds only the public pool, so it
    /// must return without waiting on the slow exclusive pool it will never use.
    #[rstest]
    #[case::pending_exclusive_pool(ExclusiveAccess::Granted, 0, Some(300), 1, true)]
    #[case::pending_public_pool(ExclusiveAccess::Granted, 300, Some(0), 1, true)]
    #[case::failed_exclusive_pool(ExclusiveAccess::Granted, 0, None, 1, false)]
    #[case::denied_access(ExclusiveAccess::Denied, 0, Some(500), 2, false)]
    #[tokio::test]
    async fn test_router_early_return_scope_gating(
        #[case] access: ExclusiveAccess,
        #[case] public_delay_ms: u64,
        #[case] exclusive_delay_ms: Option<u64>,
        #[case] min_responses: usize,
        #[case] expect_surplus: bool,
    ) {
        let (public_pool, public_worker) =
            create_mock_worker_pool("public_pool", Ok(make_single_quote(800)), public_delay_ms);
        let exclusive_response = match exclusive_delay_ms {
            Some(_) => Ok(make_exclusive_quote(1100)),
            None => {
                Err(SolveError::NoRouteFound { order_id: "test-order".to_string(), reason: None })
            }
        };
        let public_pool = public_pool.with_liquidity_scope(LiquidityScope::PublicOnly);
        let (exclusive_pool, exclusive_worker) = create_mock_worker_pool(
            "exclusive_pool",
            exclusive_response,
            exclusive_delay_ms.unwrap_or(0),
        );
        let exclusive_pool = exclusive_pool.with_liquidity_scope(LiquidityScope::IncludeExclusive);

        let config = WorkerPoolRouterConfig::default()
            .with_timeout(Duration::from_millis(2000))
            .with_min_responses(min_responses);
        let worker_router =
            WorkerPoolRouter::new(vec![public_pool, exclusive_pool], config, default_encoder());
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let start = Instant::now();
        let result = worker_router
            .quote(request, access)
            .await
            .expect("quote should succeed");
        let elapsed = start.elapsed();

        // Well under the 2s timeout: the gate releases as soon as every allocated scope has
        // responded.
        assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
        let order = &result.orders()[0];
        assert_eq!(order.status(), QuoteStatus::Success);
        assert_eq!(*order.amount_out(), BigUint::from(990u64));
        assert_eq!(order.surplus_amount().is_some(), expect_surplus);

        drop(worker_router);
        public_worker.abort();
        exclusive_worker.abort();
    }

    /// The exclusive pool offers a strictly better route (net 1100 vs 800), so it wins whenever it
    /// is allocated. A request without access must never reach it: not merely lose to the public
    /// leg in ranking, but cost the exclusive pool no work at all.
    #[rstest]
    #[case::denied(ExclusiveAccess::Denied, false)]
    #[case::granted(ExclusiveAccess::Granted, true)]
    #[tokio::test]
    async fn test_router_exclusive_access_allocation(
        #[case] access: ExclusiveAccess,
        #[case] expect_exclusive_leg: bool,
    ) {
        let (public_pool, public_worker) =
            create_mock_worker_pool("public_pool", Ok(make_single_quote(800)), 0);
        let (exclusive_pool, exclusive_worker, exclusive_tasks) =
            create_counting_mock_worker_pool("exclusive_pool", Ok(make_exclusive_quote(1100)), 0);
        let exclusive_pool = exclusive_pool.with_liquidity_scope(LiquidityScope::IncludeExclusive);

        let worker_router = WorkerPoolRouter::new(
            vec![public_pool, exclusive_pool],
            WorkerPoolRouterConfig::default().with_timeout(Duration::from_millis(2000)),
            default_encoder(),
        );
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let result = worker_router
            .quote(request, access)
            .await
            .expect("quote should succeed");

        // The gate is the dispatch, not the ranking: a denied request costs the exclusive pool no
        // CPU and no latency.
        assert_eq!(
            exclusive_tasks.load(Ordering::SeqCst) > 0,
            expect_exclusive_leg,
            "exclusive pool dispatch"
        );

        let order = &result.orders()[0];
        assert_eq!(order.status(), QuoteStatus::Success);

        let routes_through_exclusive = order
            .route()
            .expect("successful quote has a route")
            .swaps()
            .iter()
            .any(|swap| is_exclusive(swap.protocol_component()));
        assert_eq!(routes_through_exclusive, expect_exclusive_leg);
        assert_eq!(order.surplus_amount().is_some(), expect_exclusive_leg);

        // Either way the quoted output is the public reference, so denied access costs the
        // caller nothing they were promised.
        assert_eq!(*order.amount_out(), BigUint::from(990u64));

        drop(worker_router);
        public_worker.abort();
        exclusive_worker.abort();
    }

    #[rstest]
    #[case::under_limit(100, Some(200), true)]
    #[case::at_limit(200, Some(200), true)]
    #[case::over_limit(300, Some(200), false)]
    #[case::no_limit(500, None, true)]
    fn test_max_gas_constraint(
        #[case] gas_estimate: u64,
        #[case] max_gas: Option<u64>,
        #[case] should_pass: bool,
    ) {
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![worker_quote((
                "pool".to_string(),
                OrderQuote::new(
                    "test".to_string(),
                    QuoteStatus::Success,
                    BigUint::from(1000u64),
                    BigUint::from(990u64),
                    BigUint::from(gas_estimate),
                    BigUint::from(900u64),
                    BlockInfo::new(1, "0x123".to_string(), 1000),
                    "test".to_string(),
                    Bytes::from(make_address(0xAA).as_ref()),
                    Bytes::from(make_address(0xAA).as_ref()),
                    "1".to_string(),
                ),
            ))],
            failed_solvers: vec![],
        };

        let options = match max_gas {
            Some(gas) => QuoteOptions::default().with_max_gas(BigUint::from(gas)),
            None => QuoteOptions::default(),
        };

        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &options);

        if should_pass {
            assert_eq!(result[0].status(), QuoteStatus::Success);
        } else {
            assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
        }
    }

    /// The router's `max_transaction_gas` caps each request's `max_gas`: of a quote at 300k gas
    /// netting 950 and one at 100k netting 800, the cap decides which may win, and a lower request
    /// `max_gas` still applies. An order with every quote over the limit reports which limit it
    /// was: `MaxTransactionGasExceeded` for the cap, `MaxGasExceeded` for the request's own.
    #[rstest]
    #[case::no_cap(None, None, Ok(950))]
    #[case::cap_drops_the_heavier_route(Some(200_000), None, Ok(800))]
    #[case::route_at_the_cap(Some(300_000), None, Ok(950))]
    #[case::cap_below_request_max_gas(Some(200_000), Some(500_000), Ok(800))]
    #[case::request_max_gas_below_cap(Some(250_000), Some(150_000), Ok(800))]
    #[case::every_route_over_the_cap(Some(50_000), None, Err("max_transaction_gas_exceeded"))]
    #[case::every_route_over_the_cap_below_request_max_gas(
        Some(50_000),
        Some(500_000),
        Err("max_transaction_gas_exceeded")
    )]
    #[case::every_route_over_request_max_gas_below_cap(
        Some(250_000),
        Some(50_000),
        Err("max_gas_exceeded")
    )]
    #[case::every_route_over_request_max_gas_without_cap(
        None,
        Some(50_000),
        Err("max_gas_exceeded")
    )]
    #[case::every_route_over_request_max_gas_equal_to_cap(
        Some(50_000),
        Some(50_000),
        Err("max_gas_exceeded")
    )]
    #[tokio::test]
    async fn test_max_transaction_gas(
        #[case] max_transaction_gas: Option<u64>,
        #[case] request_max_gas: Option<u64>,
        #[case] expected: Result<u64, &str>,
    ) {
        let (heavy_pool, heavy_worker) = create_mock_worker_pool(
            "heavy",
            Ok(make_single_quote_with_gas("uniswap_v2", 950, 300_000)),
            0,
        );
        let (light_pool, light_worker) = create_mock_worker_pool(
            "light",
            Ok(make_single_quote_with_gas("uniswap_v2", 800, 100_000)),
            0,
        );
        let mut config = WorkerPoolRouterConfig::default().with_min_responses(2);
        if let Some(max_transaction_gas) = max_transaction_gas {
            let max_transaction_gas = NonZeroU64::new(max_transaction_gas)
                .expect("cases never pass a zero max_transaction_gas");
            config = config.with_max_transaction_gas(max_transaction_gas);
        }
        let worker_router =
            WorkerPoolRouter::new(vec![heavy_pool, light_pool], config, default_encoder());
        let mut options = QuoteOptions::default();
        if let Some(max_gas) = request_max_gas {
            options = options.with_max_gas(BigUint::from(max_gas));
        }

        let quote = worker_router
            .quote(QuoteRequest::new(vec![make_order()], options), ExclusiveAccess::Denied)
            .await
            .expect("quote");

        let order = &quote.orders()[0];
        match expected {
            Ok(amount_out_net_gas) => {
                assert_eq!(order.status(), QuoteStatus::Success);
                assert_eq!(*order.amount_out_net_gas(), BigUint::from(amount_out_net_gas));
            }
            Err(cause) => {
                assert_eq!(order.status(), QuoteStatus::NoRouteFound);
                assert_eq!(
                    order
                        .no_route_cause()
                        .map(SolveError::label),
                    Some(cause)
                );
            }
        }
        drop(worker_router);
        heavy_worker.abort();
        light_worker.abort();
    }

    #[tokio::test]
    async fn test_router_captures_solver_errors() {
        // Pool that returns an error
        let (pool, worker) =
            create_mock_worker_pool("error_pool", Err(SolveError::no_route_found("test-order")), 0);

        let worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let result = worker_router
            .quote(request, ExclusiveAccess::Denied)
            .await;
        assert!(result.is_ok());

        let quote = result.unwrap();
        assert_eq!(quote.orders().len(), 1);
        // Should be NoRouteFound since the only solver returned an error
        assert_eq!(quote.orders()[0].status(), QuoteStatus::NoRouteFound);

        drop(worker_router);
        worker.abort();
    }

    #[test]
    fn test_rank_quotes_keeps_the_worker_pool() {
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("slow_pool".to_string(), success_quote(900))),
                worker_quote(("fast_pool".to_string(), success_quote(1000))),
            ],
            failed_solvers: vec![],
        };

        let ranked = worker_router.rank_quotes(&responses, &QuoteOptions::default());

        assert_eq!(ranked[0].worker_pool(), "fast_pool");
        assert_eq!(ranked[1].worker_pool(), "slow_pool");
    }

    #[test]
    fn test_combine_with_surplus_credits_the_exclusive_worker_pool() {
        let responses = responses_with_gas(900, 900, 1000, 1000);
        let public_ranked = worker_quote((
            "public_pool".to_string(),
            make_public_quote_with_net(900, 900)
                .order()
                .clone(),
        ))
        .quote;

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![public_ranked],
            1_000,
            None,
            &SettleContext::default(),
        );

        // The head is what the caller receives, so it is what attribution must credit. The public
        // quote it displaced stays behind it as a price-guard fallback.
        assert_eq!(combined[0].worker_pool(), "exclusive_access_pool");
        assert_eq!(combined[1].worker_pool(), "public_pool");
    }

    #[test]
    fn test_rank_quotes_all_timeouts_returns_timeout_status() {
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![],
            failed_solvers: vec![
                ("pool_a".to_string(), SolveError::Timeout { elapsed_ms: 100 }),
                ("pool_b".to_string(), SolveError::Timeout { elapsed_ms: 100 }),
            ],
        };

        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status(), QuoteStatus::Timeout);
    }

    #[test]
    fn test_rank_quotes_mixed_failures_returns_no_route_found() {
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![],
            failed_solvers: vec![
                ("pool_a".to_string(), SolveError::Timeout { elapsed_ms: 100 }),
                ("pool_b".to_string(), SolveError::no_route_found("test")),
            ],
        };

        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
    }

    #[test]
    fn test_rank_quotes_no_failures_returns_no_route_found() {
        let responses =
            OrderResponses { order_id: "test".to_string(), quotes: vec![], failed_solvers: vec![] };

        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
        // The router built this quote, so there is no worker pool to credit a win to.
        assert!(result[0].worker_pool().is_empty());
    }

    #[test]
    fn rank_quotes_attaches_no_route_reason() {
        use crate::algorithm::NoPathReason;
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![],
            failed_solvers: vec![
                (
                    "pool_a".to_string(),
                    SolveError::no_route_found_with_reason("test", NoPathReason::NoGraphPath),
                ),
                (
                    "pool_b".to_string(),
                    SolveError::no_route_found_with_reason(
                        "test",
                        NoPathReason::DestinationTokenNotInGraph,
                    ),
                ),
            ],
        };
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
        // Token-not-in-graph wins over no_graph_path regardless of pool order.
        assert_eq!(result[0].no_route_reason(), Some(NoPathReason::DestinationTokenNotInGraph));
    }

    #[test]
    fn test_rank_quotes_no_route_reason_single_failure() {
        use crate::algorithm::NoPathReason;
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![],
            failed_solvers: vec![(
                "pool_a".to_string(),
                SolveError::no_route_found_with_reason("test", NoPathReason::NoGraphPath),
            )],
        };
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());
        assert_eq!(result[0].no_route_reason(), Some(NoPathReason::NoGraphPath));
    }

    #[test]
    fn test_aggregate_cause_surfaces_amount_too_small() {
        use crate::algorithm::NoPathReason;
        let failed = vec![(
            "bf".to_string(),
            SolveError::no_route_found_with_reason("o1", NoPathReason::AmountTooSmall),
        )];
        assert!(matches!(
            aggregate_no_route_cause(&failed),
            Some(SolveError::NoRouteFound { reason: Some(NoPathReason::AmountTooSmall), .. })
        ));
    }

    #[test]
    fn test_aggregate_no_route_cause_independent_of_pool_order() {
        use crate::algorithm::NoPathReason;
        let dust = || SolveError::no_route_found_with_reason("o1", NoPathReason::AmountTooSmall);
        let no_path = || SolveError::no_route_found_with_reason("o1", NoPathReason::NoGraphPath);
        let forward = vec![("bf1".to_string(), no_path()), ("bf3".to_string(), dust())];
        let reversed = vec![("bf3".to_string(), dust()), ("bf1".to_string(), no_path())];
        for failed in [forward, reversed] {
            assert!(matches!(
                aggregate_no_route_cause(&failed),
                Some(SolveError::NoRouteFound { reason: Some(NoPathReason::AmountTooSmall), .. })
            ));
        }
    }

    #[test]
    fn test_aggregate_token_not_in_graph_wins_over_amount_too_small() {
        use crate::algorithm::NoPathReason;
        let failed = vec![
            (
                "bf".to_string(),
                SolveError::no_route_found_with_reason("o1", NoPathReason::AmountTooSmall),
            ),
            (
                "ml".to_string(),
                SolveError::no_route_found_with_reason(
                    "o2",
                    NoPathReason::DestinationTokenNotInGraph,
                ),
            ),
        ];
        assert!(matches!(
            aggregate_no_route_cause(&failed),
            Some(SolveError::NoRouteFound {
                reason: Some(NoPathReason::DestinationTokenNotInGraph),
                ..
            })
        ));
    }

    #[test]
    fn test_aggregate_prefers_liquidity_over_infra() {
        let failed = vec![
            ("a".to_string(), SolveError::QueueFull),
            ("b".to_string(), SolveError::insufficient_liquidity(1u32.into(), 0u32.into())),
        ];
        assert!(matches!(
            aggregate_no_route_cause(&failed),
            Some(SolveError::InsufficientLiquidity { .. })
        ));
    }

    #[test]
    fn test_rank_quotes_max_gas_filtered_sets_max_gas_exceeded() {
        let responses = OrderResponses {
            order_id: "o1".to_string(),
            quotes: vec![worker_quote((
                "pool".to_string(),
                OrderQuote::new(
                    "o1".to_string(),
                    QuoteStatus::Success,
                    BigUint::from(1_000u64),
                    BigUint::from(990u64),
                    BigUint::from(100_000u64),
                    BigUint::from(990u64),
                    BlockInfo::new(1, "0xabc".to_string(), 0),
                    "test".to_string(),
                    Bytes::default(),
                    Bytes::default(),
                    "1".to_string(),
                ),
            ))],
            failed_solvers: vec![],
        };
        let options = QuoteOptions::default().with_max_gas(BigUint::from(1u64));
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &options);
        assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
        assert!(matches!(result[0].no_route_cause(), Some(SolveError::MaxGasExceeded)));
    }

    /// A route over `max_gas` was found and dropped, so it is reported over a pool's insufficient
    /// liquidity, which it ties with otherwise and loses to as the cause listed last.
    #[test]
    fn test_rank_quotes_max_gas_exceeded_outranks_insufficient_liquidity() {
        let responses = OrderResponses {
            order_id: "o1".to_string(),
            quotes: vec![worker_quote((
                "heavy".to_string(),
                make_single_quote_with_gas("uniswap_v2", 950, 300_000)
                    .order()
                    .clone(),
            ))],
            failed_solvers: vec![(
                "shallow".to_string(),
                SolveError::insufficient_liquidity(BigUint::from(1_000u64), BigUint::from(1u64)),
            )],
        };
        let options = QuoteOptions::default().with_max_gas(BigUint::from(100_000u64));
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());

        let result = worker_router.rank_quotes(&responses, &options);

        assert!(
            matches!(result[0].no_route_cause(), Some(SolveError::MaxGasExceeded)),
            "{:?}",
            result[0].no_route_cause()
        );
    }

    #[test]
    fn test_rank_quotes_no_cause_when_gas_within_max() {
        let responses = OrderResponses {
            order_id: "o1".to_string(),
            quotes: vec![worker_quote((
                "pool".to_string(),
                OrderQuote::new(
                    "o1".to_string(),
                    QuoteStatus::NoRouteFound,
                    BigUint::from(1_000u64),
                    BigUint::from(990u64),
                    BigUint::from(100u64),
                    BigUint::from(990u64),
                    BlockInfo::new(1, "0xabc".to_string(), 0),
                    "test".to_string(),
                    Bytes::default(),
                    Bytes::default(),
                    "1".to_string(),
                ),
            ))],
            failed_solvers: vec![],
        };
        let options = QuoteOptions::default().with_max_gas(BigUint::from(1_000u64));
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &options);
        assert_eq!(result[0].status(), QuoteStatus::NoRouteFound);
        assert!(
            result[0].no_route_cause().is_none(),
            "gas within max_gas must not be labelled MaxGasExceeded: {:?}",
            result[0].no_route_cause()
        );
    }

    #[test]
    fn test_all_timeout_fallback_carries_timeout_cause() {
        let responses = OrderResponses {
            order_id: "o1".to_string(),
            quotes: vec![],
            failed_solvers: vec![("pool".to_string(), SolveError::Timeout { elapsed_ms: 9 })],
        };
        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());
        assert_eq!(result[0].status(), QuoteStatus::Timeout);
        assert!(matches!(result[0].no_route_cause(), Some(SolveError::Timeout { .. })));
    }

    #[test]
    fn test_rank_quotes_returns_sorted_candidates() {
        let responses = OrderResponses {
            order_id: "test".to_string(),
            quotes: vec![
                worker_quote((
                    "pool_a".to_string(),
                    OrderQuote::new(
                        "test".to_string(),
                        QuoteStatus::Success,
                        BigUint::from(1000u64),
                        BigUint::from(800u64),
                        BigUint::from(100_000u64),
                        BigUint::from(800u64),
                        BlockInfo::new(1, "0x123".to_string(), 1000),
                        "test".to_string(),
                        Bytes::from(make_address(0xAA).as_ref()),
                        Bytes::from(make_address(0xAA).as_ref()),
                        "1".to_string(),
                    ),
                )),
                worker_quote((
                    "pool_b".to_string(),
                    OrderQuote::new(
                        "test".to_string(),
                        QuoteStatus::Success,
                        BigUint::from(1000u64),
                        BigUint::from(950u64),
                        BigUint::from(100_000u64),
                        BigUint::from(950u64),
                        BlockInfo::new(1, "0x123".to_string(), 1000),
                        "test".to_string(),
                        Bytes::from(make_address(0xAA).as_ref()),
                        Bytes::from(make_address(0xAA).as_ref()),
                        "1".to_string(),
                    ),
                )),
            ],
            failed_solvers: vec![],
        };

        let worker_router =
            WorkerPoolRouter::new(vec![], WorkerPoolRouterConfig::default(), default_encoder());
        let result = worker_router.rank_quotes(&responses, &QuoteOptions::default());

        assert_eq!(result.len(), 2);
        assert_eq!(*result[0].amount_out_net_gas(), BigUint::from(950u64));
        assert_eq!(*result[1].amount_out_net_gas(), BigUint::from(800u64));
    }

    /// Like `make_single_quote` but the swap uses an exclusive protocol component. The swap's own
    /// output is `leg_amount_out`, letting tests exercise per-leg attribution where the leg
    /// differs from the route total
    fn make_exclusive_quote_with_leg(
        amount_out: u64,
        amount_out_net_gas: u64,
        leg_amount_out: u64,
    ) -> SingleOrderQuote {
        let make_token = |addr: Address| Token {
            address: addr,
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        };
        let tin = make_address(0x01);
        let tout = make_address(0x02);
        let tin_token = make_token(tin.clone());
        let tout_token = make_token(tout.clone());
        let mut comp = component(
            "0x0000000000000000000000000000000000000002",
            &[tin_token.clone(), tout_token.clone()],
        );
        mark_exclusive(&mut comp);
        let swap = Swap::new(
            "pool-perm".to_string(),
            "vm:exclusive".to_string(),
            tin.clone(),
            tout.clone(),
            BigUint::from(1000u64),
            BigUint::from(leg_amount_out),
            BigUint::from(50_000u64),
            comp,
            Box::new(MockProtocolSim::default()),
        );
        let mut tokens = FxHashMap::default();
        tokens.insert(tin, tin_token);
        tokens.insert(tout, tout_token);
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(amount_out),
            BigUint::from(100_000u64),
            BigUint::from(amount_out_net_gas),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(Route::new(vec![swap], tokens).expect("non-empty route"));
        SingleOrderQuote::new(quote, 5)
    }

    fn make_exclusive_quote(amount_out: u64) -> SingleOrderQuote {
        make_exclusive_quote_with_leg(amount_out, amount_out, amount_out)
    }

    /// Split route with two parallel branches (same token pair): a public component producing
    /// `public_leg_out` and an exclusive component producing `exclusive_leg_out`. Route output is
    /// the sum of the branches; zero gas cost.
    fn make_exclusive_split_quote(public_leg_out: u64, exclusive_leg_out: u64) -> SingleOrderQuote {
        let make_token = |addr: Address| Token {
            address: addr,
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        };
        let tin = make_address(0x01);
        let tout = make_address(0x02);
        let tin_token = make_token(tin.clone());
        let tout_token = make_token(tout.clone());
        let public_swap = Swap::new(
            "pool-pub".to_string(),
            "uniswap_v2".to_string(),
            tin.clone(),
            tout.clone(),
            BigUint::from(500u64),
            BigUint::from(public_leg_out),
            BigUint::from(50_000u64),
            component(
                "0x0000000000000000000000000000000000000001",
                &[tin_token.clone(), tout_token.clone()],
            ),
            Box::new(MockProtocolSim::default()),
        );
        let mut exclusive_comp = component(
            "0x0000000000000000000000000000000000000002",
            &[tin_token.clone(), tout_token.clone()],
        );
        mark_exclusive(&mut exclusive_comp);
        let exclusive_swap = Swap::new(
            "pool-perm".to_string(),
            "vm:exclusive".to_string(),
            tin.clone(),
            tout.clone(),
            BigUint::from(500u64),
            BigUint::from(exclusive_leg_out),
            BigUint::from(50_000u64),
            exclusive_comp,
            Box::new(MockProtocolSim::default()),
        );
        let mut tokens = FxHashMap::default();
        tokens.insert(tin, tin_token);
        tokens.insert(tout, tout_token);
        let total = public_leg_out + exclusive_leg_out;
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(total),
            BigUint::from(100_000u64),
            BigUint::from(total),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(
            Route::new(vec![public_swap, exclusive_swap], tokens).expect("non-empty route"),
        );
        SingleOrderQuote::new(quote, 5)
    }

    /// Like `make_single_quote` but with a configurable `amount_out_net_gas` so tests can
    /// express non-zero gas cost.
    fn make_public_quote_with_net(amount_out: u64, amount_out_net_gas: u64) -> SingleOrderQuote {
        let make_token = |addr: Address| Token {
            address: addr,
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        };
        let tin = make_address(0x01);
        let tout = make_address(0x02);
        let tin_token = make_token(tin.clone());
        let tout_token = make_token(tout.clone());
        let swap = Swap::new(
            "pool-1".to_string(),
            "uniswap_v2".to_string(),
            tin.clone(),
            tout.clone(),
            BigUint::from(1000u64),
            BigUint::from(amount_out),
            BigUint::from(50_000u64),
            component(
                "0x0000000000000000000000000000000000000001",
                &[tin_token.clone(), tout_token.clone()],
            ),
            Box::new(MockProtocolSim::default()),
        );
        let mut tokens = FxHashMap::default();
        tokens.insert(tin, tin_token);
        tokens.insert(tout, tout_token);
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(amount_out),
            BigUint::from(100_000u64),
            BigUint::from(amount_out_net_gas),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(Route::new(vec![swap], tokens).expect("non-empty route"));
        SingleOrderQuote::new(quote, 5)
    }

    fn make_public_quote_zero_gas(amount_out: u64) -> SingleOrderQuote {
        make_public_quote_with_net(amount_out, amount_out)
    }

    /// Builds an `OrderResponses` with a public quote and an exclusive-access quote (zero gas
    /// cost).
    fn exclusive_access_responses(public_out: u64, exclusive_out: u64) -> OrderResponses {
        let public = make_public_quote_zero_gas(public_out)
            .order()
            .clone();
        let exclusive_access = make_exclusive_quote(exclusive_out)
            .order()
            .clone();
        OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("public_pool".to_string(), public)),
                worker_quote(("exclusive_access_pool".to_string(), exclusive_access)),
            ],
            failed_solvers: vec![],
        }
    }

    fn exclusive_access_pool_scopes() -> FxHashMap<String, LiquidityScope> {
        FxHashMap::from_iter([
            ("public_pool".to_string(), LiquidityScope::PublicOnly),
            ("exclusive_access_pool".to_string(), LiquidityScope::IncludeExclusive),
        ])
    }

    /// Head selection across the gate case matrix. Each route is given as `(gross, net)`, followed
    /// by the user's share of the improvement in bps; expected is
    /// `(head amount_out, head net, captured surplus)`. A surplus win prepends the pinned quote to
    /// the public fallbacks; otherwise the public ranking is returned unchanged.
    #[rstest]
    // A tenth of the 50 improvement goes to the user, the rest is captured.
    #[case::exclusive_beats_public((900, 900), (950, 950), 1_000, (905, 905, Some(45)))]
    #[case::exclusive_below_public((950, 950), (900, 900), 1_000, (950, 950, None))]
    // A tie is quoted at the public price, with nothing to capture.
    #[case::exclusive_ties_public_net((900, 900), (900, 900), 1_000, (900, 900, Some(0)))]
    // An improvement of 1 rounds the user's tenth up to the whole unit, leaving zero surplus.
    #[case::exclusive_marginally_better((999, 999), (1000, 1000), 1_000, (1000, 1000, Some(0)))]
    #[case::exclusive_cannot_cover_public_gross((1000, 950), (990, 980), 1_000, (1000, 950, None))]
    // Gas-heavier exclusive route: the committed amount rises to max(1000, 951 + 140) = 1091 so
    // the user nets the public 950 plus a tenth of the 10 improvement; the protocol captures 9.
    #[case::exclusive_with_higher_gas((1000, 950), (1100, 960), 1_000, (1091, 951, Some(9)))]
    // Gas-cheaper exclusive route: the improvement (110) includes the gas saving, so the user
    // nets 950 + 11 = 961 and the protocol captures 1100 - (961 + 40) = 99.
    #[case::exclusive_with_lower_gas((1000, 950), (1100, 1060), 1_000, (1001, 961, Some(99)))]
    // A 50 improvement on a 1_000_000 trade: the user's 5 is 0.05 bps of the trade, below what a
    // mark-up on the trade itself could express.
    #[case::sub_bps_markup((1_000_000, 1_000_000), (1_000_050, 1_000_050), 1_000,
        (1_000_005, 1_000_005, Some(45)))]
    // Zero share: the user is left at the public net and the protocol captures the improvement.
    #[case::zero_share((900, 900), (950, 950), 0, (900, 900, Some(50)))]
    // Full share: the whole improvement goes to the user and there is nothing left to capture.
    #[case::full_share((900, 900), (950, 950), 10_000, (950, 950, Some(0)))]
    fn test_combine_head_selection(
        #[case] public: (u64, u64),
        #[case] exclusive: (u64, u64),
        #[case] user_share_bps: u32,
        #[case] expected: (u64, u64, Option<u64>),
    ) {
        let (public_out, public_net) = public;
        let (exclusive_out, exclusive_net) = exclusive;
        let (expected_amount_out, expected_net, expected_surplus) = expected;

        let responses = responses_with_gas(public_out, public_net, exclusive_out, exclusive_net);
        let public_ranked = vec![make_public_quote_with_net(public_out, public_net)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            user_share_bps,
            None,
            &SettleContext::default(),
        );

        let expected_surplus = expected_surplus.map(BigUint::from);
        assert_eq!(combined.len(), if expected_surplus.is_some() { 2 } else { 1 });
        assert_eq!(*combined[0].amount_out(), BigUint::from(expected_amount_out));
        assert_eq!(*combined[0].amount_out_net_gas(), BigUint::from(expected_net));
        assert_eq!(combined[0].surplus_amount(), expected_surplus.as_ref());
        if expected_surplus.is_some() {
            assert_eq!(
                combined[0].committed_amount_out(),
                Some(&BigUint::from(expected_amount_out))
            );
        }
    }

    /// A quote from a public-only pool that already routes through exclusive liquidity is not a
    /// public reference. Each case gives the plain public output (if any), the replaced quote's
    /// output and the exclusive candidate's output; expected is the amounts of the combined list.
    #[rstest]
    // Commitment 1_000_000 + 10% of 200_000, not 1_010_000 + 10% of 190_000.
    #[case::plain_quote_is_the_reference(
        Some(1_000_000), 1_010_000, 1_200_000, vec![1_020_000, 1_010_000, 1_000_000]
    )]
    // Default fee: 1_200_000 minus 5 bps of the leg output.
    #[case::only_replaced_quote_uses_the_default_fee(
        None, 1_010_000, 1_200_000, vec![1_199_400, 1_010_000]
    )]
    // The replaced quote nets more than the commitment, so it stays ahead of the pinned quote.
    #[case::replaced_quote_ahead_of_the_commitment(
        Some(1_000_000), 1_300_000, 1_200_000, vec![1_300_000, 1_020_000, 1_000_000]
    )]
    fn test_combine_ignores_replaced_quote_as_reference(
        #[case] plain_out: Option<u64>,
        #[case] replaced_out: u64,
        #[case] exclusive_out: u64,
        #[case] expected_amounts: Vec<u64>,
    ) {
        let responses = exclusive_access_responses(1_000_000, exclusive_out);
        let mut public_ranked = vec![
            worker_quote((
                "replaced_pool".to_string(),
                make_exclusive_quote(replaced_out)
                    .order()
                    .clone(),
            ))
            .quote,
        ];
        if let Some(plain_out) = plain_out {
            public_ranked.push(
                make_public_quote_zero_gas(plain_out)
                    .order()
                    .clone(),
            );
        }

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            1_000,
            None,
            &SettleContext::default(),
        );

        let amounts: Vec<BigUint> = combined
            .iter()
            .map(|q| q.amount_out().clone())
            .collect();
        let expected: Vec<BigUint> = expected_amounts
            .into_iter()
            .map(BigUint::from)
            .collect();
        assert_eq!(amounts, expected);
    }

    #[rstest]
    #[case::over_max_gas(
        make_exclusive_quote(1100).order().clone(),
        Some(50_000)
    )]
    fn test_combine_filters_exclusive_candidate(
        #[case] exclusive_quote: OrderQuote,
        #[case] max_gas: Option<u64>,
    ) {
        let mut options = QuoteOptions::default();
        if let Some(max) = max_gas {
            options = options.with_max_gas(BigUint::from(max));
        }
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote((
                    "public_pool".to_string(),
                    make_public_quote_zero_gas(900)
                        .order()
                        .clone(),
                )),
                worker_quote(("exclusive_access_pool".to_string(), exclusive_quote)),
            ],
            failed_solvers: vec![],
        };
        let public_ranked = vec![make_public_quote_zero_gas(900)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &options,
            public_ranked,
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(combined.len(), 1);
        assert_eq!(*combined[0].amount_out(), BigUint::from(900u64));
        assert_eq!(combined[0].surplus_amount(), None);
    }

    /// A candidate whose exclusive leg goes through a pool of the public route is skipped
    /// (`same_pool`). One through another pool is kept (`other_pool`).
    #[rstest]
    #[case::same_pool(&[("uniswap_v2", 0x01, 0x02, 1000, 900)], 900)]
    #[case::other_pool(
        &[("uniswap_v2", 0x01, 0x03, 1000, 1000), ("uniswap_v2", 0x03, 0x02, 1000, 900)],
        905
    )]
    fn test_combine_competing_with_public(
        #[case] public_legs: &[(&str, u8, u8, u64, u64)],
        #[case] expected_head: u64,
    ) {
        let public = make_priced_route_quote(public_legs, 900);
        let exclusive = make_priced_route_quote(&[("vm:exclusive", 0x01, 0x02, 1000, 950)], 950);
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("public_pool".to_string(), public.clone())),
                worker_quote(("exclusive_access_pool".to_string(), exclusive)),
            ],
            failed_solvers: vec![],
        };

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![public],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(expected_head));
    }

    /// A public-pool quote the exclusive replacer built is dropped when its exclusive leg goes
    /// through a pool of the public reference's route.
    #[test]
    fn test_combine_replacer_quote_competing_with_public() {
        let public = make_priced_route_quote(&[("uniswap_v2", 0x01, 0x02, 1000, 900)], 900);
        let replaced = make_priced_route_quote(&[("vm:exclusive", 0x01, 0x02, 1000, 950)], 950);
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("public_pool".to_string(), replaced.clone())),
                worker_quote(("public_pool".to_string(), public.clone())),
            ],
            failed_solvers: vec![],
        };

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![replaced, public],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(combined.len(), 1);
        assert_eq!(*combined[0].amount_out(), BigUint::from(900u64));
    }

    /// Each exclusive leg captures a part of the 90 surplus (1000 out, 910 committed) in proportion
    /// to the route output it produces. Expected: the committed output of each exclusive leg.
    #[rstest]
    // Both legs produce the whole route output, so each captures 45.
    #[case::legs_in_sequence(
        &[("vm:exclusive", 0x01, 0x02, 1000, 1000), ("vm:exclusive", 0x02, 0x03, 1000, 1000)],
        vec![955, 955]
    )]
    // The legs produce 300 and 700 of the route output, so they capture 27 and 63.
    #[case::legs_on_parallel_branches(
        &[
            ("vm:exclusive", 0x01, 0x03, 300, 300),
            ("uniswap_v2", 0x01, 0x02, 700, 700),
            ("vm:exclusive", 0x02, 0x03, 700, 700),
        ],
        vec![273, 637]
    )]
    // The pool between the legs gives 0.5 of 0x03 per 0x02, so the first leg's 45 of the route
    // output is 90 of its own token. Weighting by each leg's own output (2000 and 1000) would
    // split the surplus 60 and 30 instead.
    #[case::legs_around_a_pool_at_half_price(
        &[
            ("vm:exclusive", 0x01, 0x02, 1000, 2000),
            ("uniswap_v2", 0x02, 0x03, 2000, 1000),
            ("vm:exclusive", 0x03, 0x04, 1000, 1000),
        ],
        vec![1910, 955]
    )]
    // The first leg's 1 of 0x02 makes up half of what 0x02 -> 0x03 takes in, so it produces half
    // a unit of the route output: it captures nothing and is still committed, so it gets signed.
    #[case::dust_leg_next_to_a_leg(
        &[
            ("vm:exclusive", 0x01, 0x02, 1, 1),
            ("uniswap_v2", 0x01, 0x02, 1, 1),
            ("uniswap_v2", 0x02, 0x03, 2, 1),
            ("vm:exclusive", 0x01, 0x03, 997, 999),
        ],
        vec![1, 909]
    )]
    // No leg produces a whole unit of the route output, so none captures anything.
    #[case::only_a_dust_leg(
        &[
            ("vm:exclusive", 0x01, 0x02, 1, 1),
            ("uniswap_v2", 0x01, 0x02, 1, 1),
            ("uniswap_v2", 0x02, 0x03, 2, 1),
        ],
        vec![1]
    )]
    fn test_combine_splits_surplus_between_exclusive_legs(
        #[case] legs: &[(&str, u8, u8, u64, u64)],
        #[case] expected_committed: Vec<u64>,
    ) {
        let exclusive = make_priced_route_quote(legs, 1000);
        let public = make_public_quote_zero_gas(900)
            .order()
            .clone();
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote(("public_pool".to_string(), public.clone())),
                worker_quote(("exclusive_access_pool".to_string(), exclusive)),
            ],
            failed_solvers: vec![],
        };

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![public],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(910u64));
        let expected: Vec<BigUint> = expected_committed
            .into_iter()
            .map(BigUint::from)
            .collect();
        assert_eq!(exclusive_leg_commitments(&combined[0]), expected);
    }

    /// The `NoRouteFound` placeholder `rank_quotes` returns when no public candidate succeeded.
    fn no_route_quote() -> OrderQuote {
        OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::NoRouteFound,
            BigUint::from(1000u64),
            BigUint::ZERO,
            BigUint::ZERO,
            BigUint::ZERO,
            BlockInfo::new(1, "0x123".to_string(), 1000),
            String::new(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
    }

    /// Builds an `OrderResponses` where the public worker pool failed and only the exclusive-access
    /// pool returned a quote.
    fn no_public_route_responses(exclusive: OrderQuote) -> OrderResponses {
        OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![worker_quote(("exclusive_access_pool".to_string(), exclusive))],
            failed_solvers: vec![(
                "public_pool".to_string(),
                SolveError::NoRouteFound { order_id: "test-order".to_string(), reason: None },
            )],
        }
    }

    #[test]
    fn test_combine_no_public_route_applies_default_fee() {
        // No public reference to match: 5 bps of the exclusive leg's 1_000_000 output is
        // withheld, so the user is committed 999_500 and the exclusive component captures 500.
        let responses = no_public_route_responses(
            make_exclusive_quote(1_000_000)
                .order()
                .clone(),
        );
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![no_route_quote()],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(combined.len(), 2);
        assert_eq!(combined[0].status(), QuoteStatus::Success);
        assert_eq!(*combined[0].amount_out(), BigUint::from(999_500u64));
        assert_eq!(*combined[0].amount_out_net_gas(), BigUint::from(999_500u64));
        assert_eq!(combined[0].surplus_amount(), Some(&BigUint::from(500u64)));

        let exclusive_leg = combined[0]
            .route()
            .expect("surplus quote should have a route")
            .swaps()
            .iter()
            .find(|s| is_exclusive(s.protocol_component()))
            .expect("should have an exclusive swap")
            .committed_amount_out()
            .cloned();
        assert_eq!(exclusive_leg, Some(BigUint::from(999_500u64)));

        // The placeholder stays on as the price-guard fallback, so a rejected exclusive quote
        // still answers "no route".
        assert_eq!(combined[1].status(), QuoteStatus::NoRouteFound);
    }

    #[test]
    fn test_combine_no_public_route_split_route_fee_on_exclusive_leg() {
        // Split route with no public reference: the 5 bps fee is charged on the exclusive leg's
        // 500_000 output only (250), not on the route's 1_100_000. The public branch pays out in
        // full, so the whole fee comes out of the exclusive leg: 500_000 − 250 = 499_750.
        let responses = no_public_route_responses(
            make_exclusive_split_quote(600_000, 500_000)
                .order()
                .clone(),
        );
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![no_route_quote()],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(1_099_750u64));
        assert_eq!(combined[0].surplus_amount(), Some(&BigUint::from(250u64)));

        let route = combined[0]
            .route()
            .expect("surplus quote should have a route");
        let public_leg = route
            .swaps()
            .iter()
            .find(|s| !is_exclusive(s.protocol_component()))
            .expect("should have a public swap");
        assert_eq!(public_leg.committed_amount_out(), None);

        let exclusive_leg = route
            .swaps()
            .iter()
            .find(|s| is_exclusive(s.protocol_component()))
            .expect("should have an exclusive swap");
        assert_eq!(exclusive_leg.committed_amount_out(), Some(&BigUint::from(499_750u64)));
    }

    /// With no public reference, each exclusive leg adds 5 bps of the route output it produces to
    /// the fee. Expected: the committed route output and the committed output of each leg.
    #[rstest]
    // Both legs produce the whole 1_000_000, so the fee is 500 + 500.
    #[case::legs_in_sequence(
        &[
            ("vm:exclusive", 0x01, 0x02, 1_000_000, 1_000_000),
            ("vm:exclusive", 0x02, 0x03, 1_000_000, 1_000_000),
        ],
        999_000,
        vec![999_500, 999_500]
    )]
    // The legs produce 300_000 and 700_000, so the fee is 150 + 350.
    #[case::legs_on_parallel_branches(
        &[
            ("vm:exclusive", 0x01, 0x03, 300_000, 300_000),
            ("uniswap_v2", 0x01, 0x02, 700_000, 700_000),
            ("vm:exclusive", 0x02, 0x03, 700_000, 700_000),
        ],
        999_500,
        vec![299_850, 699_650]
    )]
    fn test_combine_no_public_route_default_fee_per_exclusive_leg(
        #[case] legs: &[(&str, u8, u8, u64, u64)],
        #[case] expected_amount_out: u64,
        #[case] expected_committed: Vec<u64>,
    ) {
        let responses = no_public_route_responses(make_priced_route_quote(legs, 1_000_000));

        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![no_route_quote()],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(expected_amount_out));
        let expected: Vec<BigUint> = expected_committed
            .into_iter()
            .map(BigUint::from)
            .collect();
        assert_eq!(exclusive_leg_commitments(&combined[0]), expected);
    }

    #[test]
    fn test_combine_no_public_route_fee_below_gas() {
        // Gas leaves 3 of the 10_000 output, so the 5 fee would put the user under water: the
        // candidate is dropped and the order still reports no route.
        let responses = no_public_route_responses(
            make_exclusive_quote_with_leg(10_000, 3, 10_000)
                .order()
                .clone(),
        );
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![no_route_quote()],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].status(), QuoteStatus::NoRouteFound);
    }

    #[test]
    fn test_combine_stamps_per_leg_committed_amount_out() {
        let responses = exclusive_access_responses(900, 1000);
        let public_ranked = vec![make_public_quote_zero_gas(900)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            1_000,
            None,
            &SettleContext::default(),
        );

        let surplus_quote = &combined[0];
        let route = surplus_quote
            .route()
            .expect("surplus quote should have a route");
        let perm_swap = route
            .swaps()
            .iter()
            .find(|s| is_exclusive(s.protocol_component()))
            .expect("should have an exclusive swap");

        // committed_leg = leg.amount_out * committed_route_out / realized_route_out
        // = 1000 * 910 / 1000 = 910
        assert_eq!(perm_swap.committed_amount_out(), Some(&BigUint::from(910u64)),);
    }

    #[test]
    fn test_combine_committed_leg_deduction() {
        // leg = 995, committed = 910, realized = 1000: the route's surplus (90) is deducted from
        // the exclusive leg in full — committed_leg = 995 − 90 = 905, exactly, no rounding.
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote((
                    "public_pool".to_string(),
                    make_public_quote_zero_gas(900)
                        .order()
                        .clone(),
                )),
                worker_quote((
                    "exclusive_access_pool".to_string(),
                    make_exclusive_quote_with_leg(1000, 1000, 995)
                        .order()
                        .clone(),
                )),
            ],
            failed_solvers: vec![],
        };
        let public_ranked = vec![make_public_quote_zero_gas(900)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            1_000,
            None,
            &SettleContext::default(),
        );

        let route = combined[0]
            .route()
            .expect("surplus quote should have a route");
        let perm_swap = route
            .swaps()
            .iter()
            .find(|s| is_exclusive(s.protocol_component()))
            .expect("should have an exclusive swap");
        assert_eq!(perm_swap.committed_amount_out(), Some(&BigUint::from(905u64)));
    }

    #[test]
    fn test_combine_split_route_attribution() {
        // Split route: public branch 600 + exclusive branch 500 = 1100 realized vs 1010
        // committed (zero gas, a tenth of the 100 improvement to the user). Only the exclusive
        // leg is stamped; the public branch flows to the user untouched.
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote((
                    "public_pool".to_string(),
                    make_public_quote_zero_gas(1000)
                        .order()
                        .clone(),
                )),
                worker_quote((
                    "exclusive_access_pool".to_string(),
                    make_exclusive_split_quote(600, 500)
                        .order()
                        .clone(),
                )),
            ],
            failed_solvers: vec![],
        };
        let public_ranked = vec![make_public_quote_zero_gas(1000)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(1010u64));
        let route = combined[0]
            .route()
            .expect("surplus quote should have a route");
        let public_leg = route
            .swaps()
            .iter()
            .find(|s| !is_exclusive(s.protocol_component()))
            .expect("should have a public swap");
        assert_eq!(public_leg.committed_amount_out(), None);

        // The public branch (600) pays out in full, so the entire surplus
        // (1100 − 1010 = 90) is deducted from the exclusive leg: committed_leg = 500 − 90 =
        // 410. The user receives 600 + 410 = 1010 (exactly the committed amount) and the
        // exclusive component captures all 90.
        let exclusive_leg = route
            .swaps()
            .iter()
            .find(|s| is_exclusive(s.protocol_component()))
            .expect("should have an exclusive swap");
        assert_eq!(exclusive_leg.committed_amount_out(), Some(&BigUint::from(410u64)));
    }

    /// Committed amount of the route's exclusive leg.
    fn exclusive_leg_commitment(quote: &OrderQuote) -> Option<BigUint> {
        quote
            .route()
            .expect("surplus quote should have a route")
            .swaps()
            .iter()
            .find(|s| is_exclusive_leg(s))
            .expect("should have an exclusive swap")
            .committed_amount_out()
            .cloned()
    }

    /// The committed output of each exclusive leg of `quote`, in route order.
    fn exclusive_leg_commitments(quote: &OrderQuote) -> Vec<BigUint> {
        quote
            .route()
            .expect("surplus quote should have a route")
            .swaps()
            .iter()
            .filter_map(|swap| swap.committed_amount_out().cloned())
            .collect()
    }

    /// The exclusive leg (0x01 -> 0x02) outputs 1_000_000 of 0x02, which the pools after it turn
    /// into 900_000 of the output token 0x03: an average price of 0.9. Against a public 880_000
    /// with no user share, the 20_000 surplus converts to 20_000 / 0.9 = 22_222 of 0x02 (rounded
    /// down), so the leg commits 977_778.
    #[rstest]
    #[case::first_hop(
        &[("vm:exclusive", 0x01, 0x02, 1000, 1_000_000), ("uniswap_v2", 0x02, 0x03, 1_000_000, 900_000)],
        900_000,
    )]
    #[case::dual_pool_first_hop(
        &[(DUAL_CURVE, 0x01, 0x02, 1000, 1_000_000), ("uniswap_v2", 0x02, 0x03, 1_000_000, 900_000)],
        900_000,
    )]
    #[case::before_split(
        &[
            ("vm:exclusive", 0x01, 0x02, 1000, 1_000_000),
            ("uniswap_v2", 0x02, 0x03, 500_000, 450_000),
            ("curve", 0x02, 0x03, 500_000, 450_000),
        ],
        900_000,
    )]
    // 0x02 also arrives through 0x01 -> 0x04 -> 0x02. The leg supplies half of the 2_000_000 the
    // last pool takes, so it produces half of the pool's 1_800_000.
    #[case::feeding_merge(
        &[
            ("vm:exclusive", 0x01, 0x02, 500, 1_000_000),
            ("uniswap_v2", 0x01, 0x04, 500, 1_000_000),
            ("uniswap_v2", 0x04, 0x02, 1_000_000, 1_000_000),
            ("curve", 0x02, 0x03, 2_000_000, 1_800_000),
        ],
        1_800_000,
    )]
    fn test_combine_exclusive_leg_before_other_pools(
        #[case] legs: &[(&str, u8, u8, u64, u64)],
        #[case] route_amount_out: u64,
    ) {
        let public_amount_out = route_amount_out - 20_000;
        let responses = OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote((
                    "public_pool".to_string(),
                    make_public_quote_zero_gas(public_amount_out)
                        .order()
                        .clone(),
                )),
                worker_quote((
                    "exclusive_access_pool".to_string(),
                    make_priced_route_quote(legs, route_amount_out),
                )),
            ],
            failed_solvers: vec![],
        };
        let public_ranked = vec![make_public_quote_zero_gas(public_amount_out)
            .order()
            .clone()];
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            public_ranked,
            0,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(public_amount_out));
        assert_eq!(combined[0].surplus_amount(), Some(&BigUint::from(20_000u64)));
        assert_eq!(exclusive_leg_commitment(&combined[0]), Some(BigUint::from(977_778u64)));
    }

    /// A thin Uniswap V2 pool follows the exclusive leg, so a smaller input gets a better price.
    /// Re-running the pool on the leg's committed amount must give the user at least the
    /// committed route output.
    #[test]
    fn test_pin_commitment_thin_pool_after_exclusive_leg() {
        use alloy::primitives::aliases::U112;
        use tycho_simulation::{
            evm::protocol::uniswap_v2::state::UniswapV2State,
            tycho_common::simulation::protocol_sim::ProtocolSim,
        };

        use crate::algorithm::test_utils::token_with_decimals;

        let leg_token = token_with_decimals(0x02, "MID", 18);
        let output_token = token_with_decimals(0x03, "OUT", 18);
        let thin_pool = UniswapV2State::new(U112::from(2_000_000u64), U112::from(2_000_000u64));
        let leg_amount_out = BigUint::from(1_000_000u64);
        let route_amount_out = thin_pool
            .get_amount_out(leg_amount_out.clone(), &leg_token, &output_token)
            .expect("thin pool should quote the leg's output")
            .amount
            .to_u64()
            .expect("route output fits in u64");
        let quote = make_priced_route_quote(
            &[
                ("vm:exclusive", 0x01, 0x02, 1000, 1_000_000),
                ("uniswap_v2", 0x02, 0x03, 1_000_000, route_amount_out),
            ],
            route_amount_out,
        );
        let committed_amount_out = BigUint::from(route_amount_out - route_amount_out / 100);

        let pinned = pin_commitment(&quote, committed_amount_out.clone(), None);

        let committed_leg = exclusive_leg_commitment(&pinned).expect("leg should be committed");
        let user_amount_out = thin_pool
            .get_amount_out(committed_leg, &leg_token, &output_token)
            .expect("thin pool should quote the committed amount")
            .amount;
        assert!(
            user_amount_out >= committed_amount_out,
            "user gets {user_amount_out}, below the committed {committed_amount_out}",
        );
    }

    /// A thin Uniswap V2 pool sits between two exclusive legs, so the first leg's fee lowers the
    /// second leg's input. Re-running the route with each leg keeping its fee share must give the
    /// user at least the committed route output.
    #[test]
    fn test_pin_commitment_thin_pool_between_exclusive_legs() {
        use alloy::primitives::aliases::U112;
        use tycho_simulation::{
            evm::protocol::uniswap_v2::state::UniswapV2State,
            tycho_common::simulation::protocol_sim::ProtocolSim,
        };

        use crate::algorithm::test_utils::token_with_decimals;

        let first_leg_token = token_with_decimals(0x02, "MID", 18);
        let second_leg_token = token_with_decimals(0x03, "MID2", 18);
        let thin_pool = UniswapV2State::new(U112::from(2_000_000u64), U112::from(2_000_000u64));
        let first_leg_amount_out = 1_000_000u64;
        let pool_amount_out = thin_pool
            .get_amount_out(
                BigUint::from(first_leg_amount_out),
                &first_leg_token,
                &second_leg_token,
            )
            .expect("thin pool should quote the first leg's output")
            .amount
            .to_u64()
            .expect("pool output fits in u64");
        let quote = make_priced_route_quote(
            &[
                ("vm:exclusive", 0x01, 0x02, 1000, first_leg_amount_out),
                ("uniswap_v2", 0x02, 0x03, first_leg_amount_out, pool_amount_out),
                ("vm:exclusive", 0x03, 0x04, pool_amount_out, pool_amount_out),
            ],
            pool_amount_out,
        );
        let committed_amount_out = BigUint::from(pool_amount_out - pool_amount_out / 100);

        let pinned = pin_commitment(&quote, committed_amount_out.clone(), None);

        let [first_committed, second_committed] =
            <[BigUint; 2]>::try_from(exclusive_leg_commitments(&pinned))
                .expect("both legs should be committed");
        let second_leg_amount_in = thin_pool
            .get_amount_out(first_committed, &first_leg_token, &second_leg_token)
            .expect("thin pool should quote the first leg's committed amount")
            .amount;
        // The second leg prices 1:1 and keeps the same share of its output at any input.
        let user_amount_out = second_leg_amount_in * second_committed / pool_amount_out;
        assert!(
            user_amount_out >= committed_amount_out,
            "user gets {user_amount_out}, below the committed {committed_amount_out}",
        );
    }

    #[test]
    fn test_combine_no_public_route_first_hop_exclusive_leg() {
        // The fee is 5 bps of the 900_000 the leg produces in the output token (450), not of the
        // leg's own 1_000_000. In the leg's token that is 450 / 0.9 = 500.
        let responses = no_public_route_responses(make_priced_route_quote(
            &[
                ("vm:exclusive", 0x01, 0x02, 1000, 1_000_000),
                ("uniswap_v2", 0x02, 0x03, 1_000_000, 900_000),
            ],
            900_000,
        ));
        let combined = combine_with_surplus(
            &responses,
            &exclusive_access_pool_scopes(),
            &QuoteOptions::default(),
            vec![no_route_quote()],
            1_000,
            None,
            &SettleContext::default(),
        );

        assert_eq!(*combined[0].amount_out(), BigUint::from(899_550u64));
        assert_eq!(combined[0].surplus_amount(), Some(&BigUint::from(450u64)));
        assert_eq!(exclusive_leg_commitment(&combined[0]), Some(BigUint::from(999_500u64)));
    }

    mod curve_v2 {
        use alloy::primitives::U256;

        use super::*;
        use crate::{
            exclusive_protocol::test_curve::{
                report_policy, usdc, usdc_weth_swap, weth, USDC_WETH_PRICE,
            },
            feed::pyth_report::test_reports::eth_report,
        };

        /// The gas price of the quotes: 10 gwei, in WETH wei, the route's output token.
        const GAS_PRICE: u64 = 10_000_000_000;

        /// A quote of 10,000 USDC for WETH, with the swap and its gas, `amount_out` and the
        /// amount out net of that gas.
        fn quote(swap: Swap, amount_out: BigUint, gas: u64) -> OrderQuote {
            let gas_cost = BigUint::from(gas) * GAS_PRICE;
            let tokens = FxHashMap::from_iter([(usdc().address, usdc()), (weth().address, weth())]);
            OrderQuote::new(
                "test-order".to_string(),
                QuoteStatus::Success,
                swap.amount_in().clone(),
                amount_out.clone(),
                BigUint::from(gas),
                amount_out - gas_cost,
                BlockInfo::new(1, "0x123".to_string(), 1000),
                "test".to_string(),
                Bytes::from(make_address(0xAA).as_ref()),
                Bytes::from(make_address(0xAA).as_ref()),
                "1".to_string(),
            )
            .with_route(Route::new(vec![swap], tokens).expect("non-empty route"))
        }

        /// A quote through the exclusive view of a pool whose policy checks a Pyth report, at the
        /// output and gas the view quotes: the gas includes the grant and the report's delivery.
        fn reported_quote() -> OrderQuote {
            let swap = usdc_weth_swap(report_policy());
            let gas = swap
                .protocol_state()
                .get_amount_out(swap.amount_in().clone(), &usdc(), &weth())
                .expect("amount out")
                .gas
                .to_u64()
                .expect("gas fits in u64");
            let amount_out = swap.amount_out().clone();
            quote(swap, amount_out, gas)
        }

        /// A public quote of the same order that pays `amount_out`, 150,000 gas.
        fn public_quote(amount_out: BigUint) -> OrderQuote {
            let swap = Swap::new(
                "pool-public".to_string(),
                "uniswap_v2".to_string(),
                usdc().address,
                weth().address,
                BigUint::from(10_000_000_000u64),
                amount_out.clone(),
                BigUint::from(150_000u64),
                component("0x0000000000000000000000000000000000000001", &[usdc(), weth()]),
                Box::new(MockProtocolSim::default()),
            );
            quote(swap, amount_out, 150_000)
        }

        /// Combines the reported quote with a public quote that pays 99% of it, under `context`.
        fn combine(context: &SettleContext) -> (Vec<OrderQuote>, OrderQuote) {
            let exclusive = reported_quote();
            let public = public_quote(exclusive.amount_out() * 99u32 / 100u32);
            let responses = OrderResponses {
                order_id: "test-order".to_string(),
                quotes: vec![
                    worker_quote(("public_pool".to_string(), public.clone())),
                    worker_quote(("exclusive_access_pool".to_string(), exclusive)),
                ],
                failed_solvers: vec![],
            };
            let combined = combine_with_surplus(
                &responses,
                &exclusive_access_pool_scopes(),
                &QuoteOptions::default(),
                vec![worker_quote(("public_pool".to_string(), public.clone())).quote],
                1_000,
                None,
                context,
            );
            (combined, public)
        }

        fn context_at(price: u128) -> SettleContext {
            SettleContext::new(Some(eth_report(U256::from(price))))
        }

        #[test]
        fn test_combine_with_surplus_reported_leg() {
            let context = context_at(USDC_WETH_PRICE);

            let (combined, public) = combine(&context);

            let head = &combined[0];
            assert_eq!(head.worker_pool(), "exclusive_access_pool");
            // The commitment is net of the route's gas, delivery of the report included, and
            // still pays the public quote net of its gas.
            let gas_cost = head.amount_out() - head.amount_out_net_gas();
            assert_eq!(gas_cost, head.gas_estimate() * GAS_PRICE);
            assert!(head.amount_out_net_gas() >= public.amount_out_net_gas());
            let leg = &head.route().expect("route").swaps()[0];
            assert_eq!(leg.price_report(), context.pyth_report());
        }

        #[test]
        fn test_combine_with_surplus_toxic_leg() {
            // WETH is worth 5% more at the report than at the pool's price: the leg pays about
            // 95.5% of its output, below the public quote's 99%.
            let (combined, _) = combine(&context_at(USDC_WETH_PRICE / 100 * 105));

            assert_eq!(combined[0].worker_pool(), "public_pool");
            assert!(combined
                .iter()
                .all(|quote| quote.surplus_amount().is_none()));
        }

        #[test]
        fn test_combine_with_surplus_reported_leg_without_report() {
            let (combined, _) = combine(&SettleContext::default());

            assert_eq!(combined[0].worker_pool(), "public_pool");
            assert!(combined
                .iter()
                .all(|quote| quote.surplus_amount().is_none()));
        }
    }

    /// Builds an `OrderResponses` where both quotes carry explicit `amount_out_net_gas`.
    fn responses_with_gas(
        public_out: u64,
        public_net: u64,
        exclusive_out: u64,
        exclusive_net: u64,
    ) -> OrderResponses {
        OrderResponses {
            order_id: "test-order".to_string(),
            quotes: vec![
                worker_quote((
                    "public_pool".to_string(),
                    make_public_quote_with_net(public_out, public_net)
                        .order()
                        .clone(),
                )),
                worker_quote((
                    "exclusive_access_pool".to_string(),
                    make_exclusive_quote_with_leg(exclusive_out, exclusive_net, exclusive_out)
                        .order()
                        .clone(),
                )),
            ],
            failed_solvers: vec![],
        }
    }

    /// Builds a Success quote whose route has one swap per `(protocol_system, token_in, token_out)`
    /// leg, for exercising `has_valid_exclusive_route` on multi-leg and multi-path route shapes.
    /// The protocol system of a leg through a dual Curve pool priced with a grant.
    const DUAL_CURVE: &str = "vm:curve_dual";

    fn make_route_quote(legs: &[(&str, u8, u8)]) -> OrderQuote {
        let legs: Vec<(&str, u8, u8, u64, u64)> = legs
            .iter()
            .map(|(protocol_system, token_in, token_out)| {
                (*protocol_system, *token_in, *token_out, 1000, 1000)
            })
            .collect();
        make_priced_route_quote(&legs, 1000)
    }

    /// Builds a zero-gas Success quote whose route has one swap per
    /// `(protocol_system, token_in, token_out, amount_in, amount_out)` leg.
    fn make_priced_route_quote(legs: &[(&str, u8, u8, u64, u64)], amount_out: u64) -> OrderQuote {
        let legs: Vec<(&str, Address, Address, u64, u64)> = legs
            .iter()
            .map(|(protocol_system, token_in, token_out, leg_in, leg_out)| {
                (
                    *protocol_system,
                    make_address(*token_in),
                    make_address(*token_out),
                    *leg_in,
                    *leg_out,
                )
            })
            .collect();
        make_route_quote_for_tokens(&legs, amount_out)
    }

    fn make_route_quote_for_tokens(
        legs: &[(&str, Address, Address, u64, u64)],
        amount_out: u64,
    ) -> OrderQuote {
        let make_token = |addr: &Address| Token {
            address: addr.clone(),
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        };
        let mut tokens = FxHashMap::default();
        let mut swaps = Vec::new();
        for (protocol_system, tin, tout, leg_in, leg_out) in legs {
            let (tin, tout) = (tin.clone(), tout.clone());
            let tin_token = make_token(&tin);
            let tout_token = make_token(&tout);
            let mut comp = component(
                "0x0000000000000000000000000000000000000002",
                &[tin_token.clone(), tout_token.clone()],
            );
            comp.protocol_system = protocol_system.to_string();
            if *protocol_system == "vm:exclusive" {
                mark_exclusive(&mut comp);
            }
            // A dual Curve pool priced with a grant: its state is the pool's exclusive view.
            let state: Box<dyn ProtocolSim> = if *protocol_system == DUAL_CURVE {
                Box::new(
                    test_curve::dual_curve_state()
                        .exclusive_view()
                        .expect("supported policy"),
                )
            } else {
                Box::new(MockProtocolSim::default())
            };
            swaps.push(Swap::new(
                format!("pool-{tin}-{tout}"),
                protocol_system.to_string(),
                tin.clone(),
                tout.clone(),
                BigUint::from(*leg_in),
                BigUint::from(*leg_out),
                BigUint::from(50_000u64),
                comp,
                state,
            ));
            tokens.insert(tin, tin_token);
            tokens.insert(tout, tout_token);
        }
        OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(amount_out),
            BigUint::from(100_000u64),
            BigUint::from(amount_out),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(Route::new(swaps, tokens).expect("non-empty route"))
    }

    /// Route-shape validation: every exclusive leg's output reaches the output token.
    #[rstest]
    #[case::terminal_exclusive_leg(
        &[("uniswap_v2", 0x01, 0x02), ("vm:exclusive", 0x02, 0x03)], true)]
    #[case::first_hop_exclusive_leg(
        &[("vm:exclusive", 0x01, 0x02), ("uniswap_v2", 0x02, 0x03)], true)]
    #[case::exclusive_leg_before_split(
        &[("vm:exclusive", 0x01, 0x02), ("uniswap_v2", 0x02, 0x03), ("curve", 0x02, 0x03)],
        true)]
    // The leg's output 0x08 is not taken by any later swap.
    #[case::exclusive_leg_output_unused(
        &[("vm:exclusive", 0x01, 0x08), ("uniswap_v2", 0x01, 0x02)], false)]
    // 0x02 -> 0x03 -> 0x02 loops back to the leg's output token.
    #[case::loop_after_exclusive_leg(
        &[
            ("vm:exclusive", 0x01, 0x02),
            ("uniswap_v2", 0x02, 0x03),
            ("uniswap_v2", 0x03, 0x02),
            ("curve", 0x02, 0x04),
        ],
        false)]
    // Split route in sequential representation: path 1 is a single exclusive hop 0x01→0x02;
    // path 2 is 0x01→0x03→0x02. The exclusive leg is terminal for its path because the next
    // swap starts over from 0x01.
    #[case::exclusive_leg_ending_its_path(
        &[("vm:exclusive", 0x01, 0x02), ("uniswap_v2", 0x01, 0x03), ("uniswap_v2", 0x03, 0x02)],
        true)]
    #[case::no_exclusive_leg(
        &[("uniswap_v2", 0x01, 0x02), ("uniswap_v2", 0x02, 0x03)], false)]
    #[case::two_exclusive_legs_in_sequence(
        &[("vm:exclusive", 0x01, 0x02), ("vm:exclusive", 0x02, 0x03)], true)]
    // The second leg's output 0x08 is not taken by any later swap.
    #[case::second_exclusive_leg_output_unused(
        &[("vm:exclusive", 0x01, 0x02), ("uniswap_v2", 0x02, 0x03), ("vm:exclusive", 0x01, 0x08)],
        false)]
    #[case::dual_pool_leg(&[(DUAL_CURVE, 0x01, 0x02)], true)]
    #[case::two_dual_pool_legs(&[(DUAL_CURVE, 0x01, 0x03), (DUAL_CURVE, 0x03, 0x02)], true)]
    #[case::dual_pool_and_exclusive_legs(
        &[(DUAL_CURVE, 0x01, 0x03), ("vm:exclusive", 0x03, 0x02)], true)]
    // Diamond split: 0x01 splits into 0x01->0x02 (exclusive) and 0x01->0x03, both merging into
    // 0x02->0x04 and 0x03->0x04. The exclusive leg's output reaches 0x04 through 0x02->0x04,
    // which is not the next serialized swap.
    #[case::exclusive_leg_feeding_diamond_merge(
        &[
            ("vm:exclusive", 0x01, 0x02),
            ("uniswap_v2", 0x01, 0x03),
            ("uniswap_v2", 0x02, 0x04),
            ("uniswap_v2", 0x03, 0x04),
        ],
        true)]
    // Sibling branches sharing a prefix: 0x01->0x02->0x03->0x04 alongside
    // 0x01->0x02->0x05->0x04(exclusive). The exclusive leg is the terminal hop of its own branch
    // and produces the route's output token, so it's valid despite sharing 0x01->0x02 with the
    // other branch.
    #[case::exclusive_leg_on_sibling_branch(
        &[
            ("uniswap_v2", 0x01, 0x02),
            ("uniswap_v2", 0x02, 0x03),
            ("uniswap_v2", 0x03, 0x04),
            ("uniswap_v2", 0x02, 0x05),
            ("vm:exclusive", 0x05, 0x04),
        ],
        true)]
    fn test_exclusive_route_validation(#[case] legs: &[(&str, u8, u8)], #[case] expected: bool) {
        let quote = make_route_quote(legs);
        assert_eq!(has_valid_exclusive_route(&quote), expected);
    }

    #[rstest]
    #[case::loop_after_leg(
        &[
            ("vm:exclusive", 0x01, 0x02),
            ("uniswap_v2", 0x02, 0x03),
            ("uniswap_v2", 0x03, 0x02),
            ("curve", 0x02, 0x04),
        ],
        "exclusive_route_does_not_reach_output_total")]
    #[case::leg_output_unused(
        &[("vm:exclusive", 0x01, 0x08), ("uniswap_v2", 0x01, 0x02)],
        "exclusive_route_does_not_reach_output_total")]
    fn test_exclusive_route_validation_metrics(
        #[case] legs: &[(&str, u8, u8)],
        #[case] counter_name: &str,
    ) {
        let quote = make_route_quote(legs);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || has_valid_exclusive_route(&quote));

        assert_eq!(
            recorded_metrics(&snapshotter),
            vec![(
                counter_name.to_string(),
                vec![],
                metrics_util::debugging::DebugValue::Counter(1)
            )]
        );
    }

    /// Native token, its wrapped form, and an unrelated token.
    fn wrap_tokens() -> (Address, Address, Address) {
        (
            SimChain::Ethereum
                .native_token()
                .address,
            SimChain::Ethereum
                .wrapped_native_token()
                .expect("Ethereum has WETH")
                .address,
            make_address(0x07),
        )
    }

    #[test]
    fn test_exclusive_leg_wrapped_into_output() {
        let (native, wrapped, other) = wrap_tokens();
        let quote = make_route_quote_for_tokens(
            &[
                ("vm:exclusive", other, native.clone(), 1000, 1000),
                ("uniswap_v2", native, wrapped, 1000, 1000),
            ],
            1000,
        );

        assert!(has_valid_exclusive_route(&quote));
    }

    #[test]
    fn test_exclusive_leg_unwrapped_into_output() {
        let (native, wrapped, other) = wrap_tokens();
        let quote = make_route_quote_for_tokens(
            &[
                ("vm:exclusive", other, wrapped.clone(), 1000, 1000),
                ("uniswap_v2", wrapped, native, 1000, 1000),
            ],
            1000,
        );

        assert!(has_valid_exclusive_route(&quote));
    }

    /// A quote stating its gas cost twice, in output-token units and in wei.
    fn make_rate_quote(amount_out: u64, amount_out_net_gas: u64, gas_estimate: u64) -> OrderQuote {
        OrderQuote::new(
            "rate-order".to_string(),
            QuoteStatus::Success,
            BigUint::from(1_000u64),
            BigUint::from(amount_out),
            BigUint::from(gas_estimate),
            BigUint::from(amount_out_net_gas),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
    }

    /// A quote that settles into token `0x02`, with gas netted as `make_priced_route_quote` does.
    fn quote_out_of_token_two() -> OrderQuote {
        make_route_quote(&[("uniswap_v2", 0x01, 0x02)])
    }

    fn gas_prices(entries: &[(u8, u64, u64)]) -> TokenGasPrices {
        entries
            .iter()
            .map(|(token, numerator, denominator)| {
                (
                    make_address(*token),
                    Price {
                        numerator: BigUint::from(*numerator),
                        denominator: BigUint::from(*denominator),
                    },
                )
            })
            .collect()
    }

    #[rstest]
    #[case::with_prices(true)]
    #[case::without_derived_data(false)]
    #[tokio::test]
    async fn test_solve_snapshots_token_prices(#[case] has_derived_data: bool) {
        let (pool, worker) = create_mock_worker_pool("pool", Ok(make_single_quote(950)), 0);
        let mut worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());
        let prices = gas_prices(&[(0x02, 2_000_000, 1_000_000_000_000_000)]);
        if has_derived_data {
            let derived_data = DerivedData::new_shared();
            derived_data
                .write()
                .await
                .set_token_prices(prices.clone(), vec![], 1);
            worker_router = worker_router.with_derived_data(derived_data);
        }
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let ranked = worker_router
            .solve(&request, ExclusiveAccess::Denied)
            .await
            .expect("solve");

        let expected = has_derived_data.then_some(prices);
        assert_eq!(ranked.token_prices().as_deref(), expected.as_ref());
        worker.abort();
    }

    /// The zero address: every chain's native token.
    fn native() -> Address {
        make_address(0x00)
    }

    /// Arc's ERC-20 USDC, which shares its balance with Arc's native USDC.
    fn arc_usdc() -> Address {
        Address::from("0x3600000000000000000000000000000000000000")
    }

    /// Solves one order per token pair on `chain`, and counts the orders a worker pool received.
    async fn solve_token_pairs(
        chain: Chain,
        token_pairs: Vec<(Address, Address)>,
    ) -> (Result<RankedQuotes, SolveError>, usize) {
        let (pool, worker, received) =
            create_counting_mock_worker_pool("a", Ok(make_single_quote(950)), 0);
        let registry = SwapEncoderRegistry::new(chain)
            .add_default_encoders(None)
            .expect("default encoders should always succeed");
        let encoder = Encoder::new(chain, registry).expect("the chain has a router to encode for");
        let worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), encoder);
        let orders = token_pairs
            .into_iter()
            .map(|(token_in, token_out)| {
                Order::new(token_in, token_out, BigUint::from(1000u64), OrderSide::Sell, native())
            })
            .collect();

        let result = worker_router
            .solve(&QuoteRequest::new(orders, QuoteOptions::default()), ExclusiveAccess::Denied)
            .await;

        worker.abort();
        (result, received.load(Ordering::SeqCst))
    }

    /// Arc's native USDC shares its balance with the ERC-20 at `0x3600`, so a request with an
    /// order naming it on either side fails before any worker pool solves it.
    #[rstest]
    #[case::native_in(vec![(native(), make_address(0x02))])]
    #[case::native_out(vec![(make_address(0x02), native())])]
    #[case::native_to_erc20_usdc(vec![(native(), arc_usdc())])]
    #[case::one_native_order_in_a_batch(vec![
        (arc_usdc(), make_address(0x02)),
        (native(), make_address(0x02)),
    ])]
    #[tokio::test]
    async fn test_solve_arc_native_usdc(#[case] token_pairs: Vec<(Address, Address)>) {
        let (result, received) = solve_token_pairs(Chain::Arc, token_pairs).await;

        assert_eq!(
            result
                .as_ref()
                .err()
                .map(SolveError::label),
            Some("unsupported_native_token")
        );
        assert_eq!(received, 0);
    }

    /// Arc's ERC-20 USDC is solved as usual, and so is Ethereum's native ETH, which has a wrapper.
    #[rstest]
    #[case::arc_erc20_usdc(Chain::Arc, (arc_usdc(), make_address(0x02)))]
    #[case::ethereum_native_in(Chain::Ethereum, (native(), make_address(0x02)))]
    #[tokio::test]
    async fn test_solve_arc_erc20_usdc_and_ethereum_native(
        #[case] chain: Chain,
        #[case] token_pair: (Address, Address),
    ) {
        let (result, received) = solve_token_pairs(chain, vec![token_pair]).await;

        assert_eq!(
            result
                .as_ref()
                .err()
                .map(SolveError::label),
            None
        );
        assert_eq!(received, 1);
    }

    fn requiring_tokens_request(order_count: usize) -> QuoteRequest {
        let route_filter = RouteConstraints::default().with_required_tokens([make_address(0x03)]);
        let orders = (0..order_count)
            .map(|_| make_order())
            .collect();
        QuoteRequest::new(orders, QuoteOptions::default().with_route_filter(route_filter))
    }

    fn supporting(pool: SolverPoolHandle) -> SolverPoolHandle {
        pool.with_supports_required_tokens(true)
    }

    #[tokio::test]
    async fn test_solve_required_tokens_with_no_supporting_pool() {
        let (pool_a, worker_a, received_a) =
            create_counting_mock_worker_pool("a", Ok(make_single_quote(950)), 0);
        let (pool_b, worker_b, received_b) =
            create_counting_mock_worker_pool("b", Ok(make_single_quote(900)), 0);
        let worker_router = WorkerPoolRouter::new(
            vec![pool_a, pool_b],
            WorkerPoolRouterConfig::default(),
            default_encoder(),
        );

        let result = worker_router
            .solve(&requiring_tokens_request(1), ExclusiveAccess::Denied)
            .await;

        assert!(matches!(result, Err(SolveError::RequiredTokensNotSupported)), "{result:?}");
        assert_eq!(received_a.load(Ordering::SeqCst), 0);
        assert_eq!(received_b.load(Ordering::SeqCst), 0);
        worker_a.abort();
        worker_b.abort();
    }

    #[tokio::test]
    async fn test_solve_required_tokens_with_one_supporting_pool() {
        let (supporting_pool, worker_a, received_a) =
            create_counting_mock_worker_pool("supporting", Ok(make_single_quote(950)), 0);
        let (other_pool, worker_b, received_b) =
            create_counting_mock_worker_pool("other", Ok(make_single_quote(990)), 0);
        let worker_router = WorkerPoolRouter::new(
            vec![supporting(supporting_pool), other_pool],
            WorkerPoolRouterConfig::default(),
            default_encoder(),
        );

        let ranked = worker_router
            .solve(&requiring_tokens_request(1), ExclusiveAccess::Denied)
            .await
            .expect("solve");

        let best = &ranked.per_order()[0][0];
        assert_eq!(best.status(), QuoteStatus::Success);
        assert_eq!(best.amount_out_net_gas(), &BigUint::from(950u64));
        assert_eq!(received_a.load(Ordering::SeqCst), 1);
        assert_eq!(received_b.load(Ordering::SeqCst), 0);
        worker_a.abort();
        worker_b.abort();
    }

    #[tokio::test]
    async fn test_solve_required_tokens_with_supporting_pool_timeout() {
        let (supporting_pool, worker_a, _) = create_counting_mock_worker_pool(
            "supporting",
            Err(SolveError::Timeout { elapsed_ms: 10 }),
            0,
        );
        let (other_pool, worker_b, _) =
            create_counting_mock_worker_pool("other", Ok(make_single_quote(990)), 0);
        let worker_router = WorkerPoolRouter::new(
            vec![supporting(supporting_pool), other_pool],
            WorkerPoolRouterConfig::default(),
            default_encoder(),
        );

        let ranked = worker_router
            .solve(&requiring_tokens_request(1), ExclusiveAccess::Denied)
            .await
            .expect("solve");

        assert_eq!(ranked.per_order()[0][0].status(), QuoteStatus::Timeout);
        worker_a.abort();
        worker_b.abort();
    }

    #[tokio::test]
    async fn test_solve_required_tokens_with_two_orders_and_no_supporting_pool() {
        let (pool, worker, received) =
            create_counting_mock_worker_pool("a", Ok(make_single_quote(950)), 0);
        let worker_router =
            WorkerPoolRouter::new(vec![pool], WorkerPoolRouterConfig::default(), default_encoder());

        let result = worker_router
            .solve(&requiring_tokens_request(2), ExclusiveAccess::Denied)
            .await;

        assert!(matches!(result, Err(SolveError::RequiredTokensNotSupported)), "{result:?}");
        assert_eq!(received.load(Ordering::SeqCst), 0);
        worker.abort();
    }

    #[tokio::test]
    async fn test_solve_without_required_tokens_dispatches_to_every_pool() {
        let (pool_a, worker_a, received_a) =
            create_counting_mock_worker_pool("a", Ok(make_single_quote(950)), 0);
        let (pool_b, worker_b, received_b) =
            create_counting_mock_worker_pool("b", Ok(make_single_quote(900)), 0);
        let worker_router = WorkerPoolRouter::new(
            vec![supporting(pool_a), pool_b],
            WorkerPoolRouterConfig::default().with_min_responses(2),
            default_encoder(),
        );
        let request = QuoteRequest::new(vec![make_order()], QuoteOptions::default());

        let ranked = worker_router
            .solve(&request, ExclusiveAccess::Denied)
            .await
            .expect("solve");

        assert_eq!(ranked.per_order()[0].len(), 2);
        assert_eq!(received_a.load(Ordering::SeqCst), 1);
        assert_eq!(received_b.load(Ordering::SeqCst), 1);
        worker_a.abort();
        worker_b.abort();
    }

    /// 2_000_000 USDC units per 1e15 wei is 2000 USDC per ETH.
    #[rstest]
    #[case::priced(Some(vec![(0x02, 2_000_000, 1_000_000_000_000_000)]), 100_000_000, Some(50_000_000_000_000_000))]
    #[case::zero_amount(Some(vec![(0x02, 2_000_000, 1_000_000_000_000_000)]), 0, Some(0))]
    #[case::no_prices(None, 100_000_000, None)]
    #[case::token_missing(Some(vec![(0x03, 2_000_000, 1_000_000_000_000_000)]), 100_000_000, None)]
    #[case::zero_numerator(Some(vec![(0x02, 0, 1_000_000_000_000_000)]), 100_000_000, None)]
    #[case::zero_denominator(Some(vec![(0x02, 2_000_000, 0)]), 100_000_000, None)]
    fn test_to_gas_token_wei(
        #[case] entries: Option<Vec<(u8, u64, u64)>>,
        #[case] amount: u64,
        #[case] expected: Option<u64>,
    ) {
        let prices = entries.map(|entries| gas_prices(&entries));
        let quote = quote_out_of_token_two();
        // Gas netted at weight 0: the quote itself carries no rate.
        assert_eq!(quote.amount_out_net_gas(), quote.amount_out());

        let wei = to_gas_token_wei(&quote, &BigUint::from(amount), prices.as_ref());

        assert_eq!(wei, expected.map(BigUint::from));
    }

    #[test]
    fn test_to_gas_token_wei_without_route() {
        let quote = make_rate_quote(1_000, 1_000, 0);
        let prices = gas_prices(&[(0x02, 1, 1)]);

        assert_eq!(to_gas_token_wei(&quote, &BigUint::from(1_000u64), Some(&prices)), None);
    }

    /// Runs `record_winning_protocols` and returns the payload of each line it wrote.
    fn capture_winning_protocols(quote: &OrderQuote) -> Vec<String> {
        super::log_capture::capture_payloads("winning_protocols ", || {
            instrumentation::record_winning_protocols(quote)
        })
    }

    #[test]
    fn test_winning_protocols_counts_swaps_per_protocol() {
        let quote = make_route_quote(&[
            ("uniswap_v2", 0x01, 0x02),
            ("uniswap_v2", 0x02, 0x03),
            ("vm:balancer_v2", 0x03, 0x04),
        ]);

        let payloads = capture_winning_protocols(&quote);

        assert_eq!(payloads.len(), 1);
        assert!(
            payloads[0].contains(r#"protocols={"uniswap_v2":2,"vm:balancer_v2":1}"#),
            "{}",
            payloads[0]
        );
        assert!(payloads[0].contains("swaps=3"), "{}", payloads[0]);
    }

    fn counter_value(
        recorded: &[crate::tests::metrics::Recorded],
        name: &str,
        label: &str,
    ) -> Option<u64> {
        recorded
            .iter()
            .find(|(metric, labels, _)| metric == name && labels.contains(&label.to_string()))
            .and_then(|(_, _, value)| match value {
                metrics_util::debugging::DebugValue::Counter(count) => Some(*count),
                _ => None,
            })
    }

    /// The log is off outside dev, so the counters have to be recorded whatever the level. This is
    /// the whole reason the metrics moved out from behind the `enabled!` gate.
    #[test]
    fn test_winning_protocols_counts_swaps_with_the_log_disabled() {
        let quote = make_route_quote(&[
            ("uniswap_v2", 0x01, 0x02),
            ("uniswap_v2", 0x02, 0x03),
            ("vm:balancer_v2", 0x03, 0x04),
        ]);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        // No subscriber, so `tracing::enabled!` is false and nothing is logged.
        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        let recorded = recorded_metrics(&snapshotter);
        assert_eq!(
            counter_value(&recorded, "winning_quote_swaps_total", "protocol=uniswap_v2"),
            Some(2),
            "a route crossing two pools of one protocol counts both"
        );
        assert_eq!(
            counter_value(&recorded, "winning_quote_swaps_total", "protocol=vm:balancer_v2"),
            Some(1)
        );
    }

    /// A quote that asked for no simulation still counts, under its own label, so the three
    /// outcome shares add up to the protocol's total swaps.
    #[test]
    fn test_winning_protocols_labels_an_unsimulated_quote() {
        let quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        assert_eq!(
            counter_value(
                &recorded_metrics(&snapshotter),
                "winning_quote_swaps_total",
                "simulated=none"
            ),
            Some(1)
        );
    }

    /// The shortfall is accumulated in hundredths of a basis point, because a counter takes whole
    /// numbers and most routes fall short by less than one.
    #[test]
    fn test_winning_protocols_totals_the_shortfall_per_protocol() {
        let mut quote = make_route_quote(&[("ekubo_v3", 0x01, 0x02), ("uniswap_v3", 0x02, 0x03)]);
        quote.set_fee_breakdown(FeeBreakdown::new(
            BigUint::ZERO,
            BigUint::ZERO,
            BigUint::from(100u64),
            BigUint::from(900u64),
        ));
        // 999 against a post-fee 1000 is a shortfall of 10 bps, or 1000 hundredths.
        quote.set_simulation_result(SimulationResult::Success {
            amount_out: BigUint::from(999u64),
            gas_used: 120_000,
            logs: Vec::new(),
        });
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        let recorded = recorded_metrics(&snapshotter);
        for protocol in ["protocol=ekubo_v3", "protocol=uniswap_v3"] {
            assert_eq!(
                counter_value(&recorded, "winning_quote_shortfall_centibps_total", protocol),
                Some(1_000),
                "{protocol} carries the whole route's shortfall"
            );
            assert_eq!(
                counter_value(&recorded, "winning_quote_shortfall_routes_total", protocol),
                Some(1)
            );
        }
        assert_eq!(
            counter_value(&recorded, "winning_quote_swaps_total", "simulated=success"),
            Some(1)
        );
    }

    /// A simulation that never returned an amount has no shortfall to add, so the mean is taken
    /// over the routes that actually simulated rather than being dragged towards zero.
    #[test]
    fn test_winning_protocols_without_a_shortfall_to_record() {
        let mut quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);
        quote.set_simulation_result(SimulationResult::Failure {
            reason: "simulation reverted".to_string(),
        });
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        let recorded = recorded_metrics(&snapshotter);
        assert_eq!(
            counter_value(&recorded, "winning_quote_swaps_total", "simulated=failed"),
            Some(1)
        );
        assert!(!recorded
            .iter()
            .any(|(metric, _, _)| metric == "winning_quote_shortfall_routes_total"));
    }

    /// A simulation that came back above the quote is not a shortfall. Counting it as a zero
    /// would pull every crossed protocol's mean towards zero and read as an improvement.
    #[test]
    fn test_winning_protocols_leaves_out_a_favourable_simulation() {
        let mut quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);
        quote.set_fee_breakdown(FeeBreakdown::new(
            BigUint::from(70u64),
            BigUint::from(30u64),
            BigUint::from(100u64),
            BigUint::from(900u64),
        ));
        // 1001 against a post-fee 1000: the simulated call returned more than promised.
        quote.set_simulation_result(SimulationResult::Success {
            amount_out: BigUint::from(1001u64),
            gas_used: 120_000,
            logs: Vec::new(),
        });
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        let recorded = recorded_metrics(&snapshotter);
        assert!(
            !recorded
                .iter()
                .any(|(metric, _, _)| metric.starts_with("winning_quote_shortfall")),
            "{recorded:?}"
        );
        assert_eq!(
            counter_value(&recorded, "winning_quote_swaps_total", "simulated=success"),
            Some(1),
            "the quote is still counted as a successful simulation"
        );
    }

    /// A solution hook raised `amount_out` by 50 and the raise was not paid. The route filled as
    /// quoted, so no protocol it crosses is charged a shortfall.
    #[test]
    fn test_winning_protocols_unpaid_raise() {
        let mut quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);
        quote.set_amount_out(BigUint::from(1_150u64));
        quote.set_fee_breakdown(FeeBreakdown::new(
            BigUint::from(70u64),
            BigUint::from(30u64),
            BigUint::from(100u64),
            BigUint::from(900u64),
        ));
        quote.set_simulation_result(SimulationResult::Success {
            amount_out: BigUint::from(1_000u64),
            gas_used: 120_000,
            logs: Vec::new(),
        });
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            instrumentation::record_winning_protocols(&quote);
        });

        assert!(!recorded_metrics(&snapshotter)
            .iter()
            .any(|(metric, _, _)| metric == "winning_quote_shortfall_routes_total"));
    }

    /// The reviewer's question: what did a route containing a given protocol simulate at. Both
    /// values ride on the line that names the protocols, so one record answers it.
    #[test]
    fn test_winning_protocols_carries_the_simulated_deviation() {
        let mut quote = make_route_quote(&[("ekubo_v3", 0x01, 0x02), ("uniswap_v3", 0x02, 0x03)]);
        quote.set_fee_breakdown(FeeBreakdown::new(
            BigUint::ZERO,
            BigUint::ZERO,
            BigUint::from(100u64),
            BigUint::from(900u64),
        ));
        // The quote promises 1000 after fees; the simulated call returns 999, a 10 bps shortfall.
        quote.set_simulation_result(SimulationResult::Success {
            amount_out: BigUint::from(999u64),
            gas_used: 120_000,
            logs: Vec::new(),
        });

        let payloads = capture_winning_protocols(&quote);

        assert_eq!(payloads.len(), 1);
        assert!(payloads[0].contains("simulated=success"), "{}", payloads[0]);
        assert!(payloads[0].contains("deviation_bps=-10.0000"), "{}", payloads[0]);
        assert!(
            payloads[0].contains(r#"protocols={"ekubo_v3":1,"uniswap_v3":1}"#),
            "{}",
            payloads[0]
        );
    }

    #[test]
    fn test_winning_protocols_with_a_failed_simulation() {
        let mut quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);
        quote.set_simulation_result(SimulationResult::Failure {
            reason: "simulation reverted".to_string(),
        });

        let payloads = capture_winning_protocols(&quote);

        assert_eq!(payloads.len(), 1);
        assert!(payloads[0].contains("simulated=failed"), "{}", payloads[0]);
        assert!(payloads[0].contains("deviation_bps= "), "{}", payloads[0]);
    }

    /// A quote that asked for no simulation keeps both keys, so every line has the same shape.
    #[test]
    fn test_winning_protocols_without_simulation() {
        let quote = make_route_quote(&[("uniswap_v3", 0x01, 0x02)]);

        let payloads = capture_winning_protocols(&quote);

        assert_eq!(payloads.len(), 1);
        assert!(payloads[0].contains("simulated= "), "{}", payloads[0]);
        assert!(payloads[0].contains("deviation_bps= "), "{}", payloads[0]);
    }

    #[test]
    fn test_winning_protocols_payload_has_no_ansi_escapes() {
        let quote = make_route_quote(&[("uniswap_v2", 0x01, 0x02)]);

        let payloads = capture_winning_protocols(&quote);

        assert_eq!(payloads.len(), 1);
        assert!(!payloads[0].contains('\u{1b}'), "escape sequence in payload: {}", payloads[0]);
    }

    #[test]
    fn test_winning_protocols_skips_a_quote_without_a_route() {
        let quote = make_rate_quote(1_000, 900, 0);

        assert!(capture_winning_protocols(&quote).is_empty());
    }

    /// The labels of each metric `record_exclusive_win` records for `quote`, sorted, with the
    /// recorded value as text.
    fn record_exclusive_win_metrics(
        quote: &OrderQuote,
        token_prices: Option<&TokenGasPrices>,
    ) -> Vec<(String, Vec<String>, String)> {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || record_exclusive_win(quote, token_prices));
        let mut recorded: Vec<_> = recorded_metrics(&snapshotter)
            .into_iter()
            .map(|(name, mut labels, value)| {
                labels.sort();
                let value = match value {
                    metrics_util::debugging::DebugValue::Counter(count) => count.to_string(),
                    metrics_util::debugging::DebugValue::Gauge(amount) => amount.0.to_string(),
                    metrics_util::debugging::DebugValue::Histogram(_) => "histogram".to_string(),
                };
                (name, labels, value)
            })
            .collect();
        recorded.sort();
        recorded
    }

    /// A served quote through `legs` from pool `pool`, each leg producing 1_000, capturing a
    /// surplus of 1_000: one gas token at [`one_gas_token_per_thousand`].
    fn exclusive_win_quote(legs: &[(&str, u8, u8)]) -> OrderQuote {
        let mut quote = make_route_quote(legs)
            .with_surplus(SurplusInfo::new(BigUint::from(1_000u64), BigUint::from(1_000u64)));
        quote.set_worker_pool("pool".to_string());
        quote
    }

    fn leg_component(quote: &OrderQuote, index: usize) -> String {
        let route = quote.route().expect("route");
        format!("component={}", route.swaps()[index].component_id())
    }

    /// Prices token 0x02 so that 1_000 of it is one gas token.
    fn one_gas_token_per_thousand() -> TokenGasPrices {
        gas_prices(&[(0x02, 1, 10u64.pow(15))])
    }

    #[rstest]
    #[case::exclusive_component("vm:exclusive")]
    #[case::dual_pool(DUAL_CURVE)]
    fn test_record_exclusive_win(#[case] protocol: &str) {
        let quote = exclusive_win_quote(&[("uniswap_v2", 0x01, 0x03), (protocol, 0x03, 0x02)]);
        let prices = one_gas_token_per_thousand();
        let component = leg_component(&quote, 1);
        let protocols = format!("protocols={protocol}");
        let protocol = format!("protocol={protocol}");

        let recorded = record_exclusive_win_metrics(&quote, Some(&prices));

        assert_eq!(
            recorded,
            vec![
                (
                    "exclusive_won_fee_amount".to_string(),
                    vec![component.clone(), "pool=pool".to_string(), protocol.clone()],
                    "1".to_string()
                ),
                (
                    "exclusive_won_quotes_total".to_string(),
                    vec![
                        component,
                        "pool=pool".to_string(),
                        protocol,
                        "simulated=none".to_string()
                    ],
                    "1".to_string()
                ),
                (
                    "exclusive_won_routes_fee_amount".to_string(),
                    vec![
                        "exclusive_legs=1".to_string(),
                        "pool=pool".to_string(),
                        protocols.clone()
                    ],
                    "1".to_string()
                ),
                (
                    "exclusive_won_routes_total".to_string(),
                    vec![
                        "exclusive_legs=1".to_string(),
                        "pool=pool".to_string(),
                        protocols,
                        "simulated=none".to_string()
                    ],
                    "1".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_record_exclusive_win_unpriced() {
        let quote = exclusive_win_quote(&[("vm:exclusive", 0x01, 0x02)]);

        let recorded = record_exclusive_win_metrics(&quote, None);

        let names: Vec<&str> = recorded
            .iter()
            .map(|(name, _, _)| name.as_str())
            .collect();
        assert_eq!(names, vec!["exclusive_won_quotes_total", "exclusive_won_routes_total"]);
    }

    /// Two exclusive legs in sequence each produce the whole route output, so each captures half
    /// the surplus. The quote counts once by its number of legs and once under each leg.
    #[test]
    fn test_record_exclusive_win_two_legs() {
        let quote = exclusive_win_quote(&[("vm:exclusive", 0x01, 0x03), (DUAL_CURVE, 0x03, 0x02)]);
        let prices = one_gas_token_per_thousand();
        let components = [leg_component(&quote, 0), leg_component(&quote, 1)];

        let recorded = record_exclusive_win_metrics(&quote, Some(&prices));

        let of = |metric: &str| -> Vec<(Vec<String>, String)> {
            recorded
                .iter()
                .filter(|(name, _, _)| name == metric)
                .map(|(_, labels, value)| (labels.clone(), value.clone()))
                .collect()
        };
        assert_eq!(
            of("exclusive_won_routes_total"),
            vec![(
                vec![
                    "exclusive_legs=2".to_string(),
                    "pool=pool".to_string(),
                    format!("protocols={DUAL_CURVE}+vm:exclusive"),
                    "simulated=none".to_string()
                ],
                "1".to_string()
            )]
        );
        for component in &components {
            let quotes = of("exclusive_won_quotes_total");
            let fees = of("exclusive_won_fee_amount");
            assert!(quotes
                .iter()
                .any(|(labels, value)| labels.contains(component) && value == "1"));
            assert!(fees
                .iter()
                .any(|(labels, value)| labels.contains(component) && value == "0.5"));
        }
        assert_eq!(of("exclusive_won_quotes_total").len(), 2);
        assert_eq!(of("exclusive_won_fee_amount").len(), 2);
    }

    /// A served route is labelled by its legs' protocols, sorted and joined with `+`, and adds its
    /// whole fee once, whatever the order of its legs.
    #[rstest]
    #[case::same_protocol_twice(
        &[("vm:exclusive", 0x01, 0x03), ("vm:exclusive", 0x03, 0x02)],
        "vm:exclusive+vm:exclusive"
    )]
    #[case::curve_then_exclusive(
        &[(DUAL_CURVE, 0x01, 0x03), ("vm:exclusive", 0x03, 0x02)],
        "vm:curve_dual+vm:exclusive"
    )]
    #[case::exclusive_then_curve(
        &[("vm:exclusive", 0x01, 0x03), (DUAL_CURVE, 0x03, 0x02)],
        "vm:curve_dual+vm:exclusive"
    )]
    fn test_record_exclusive_route_protocols(
        #[case] legs: &[(&str, u8, u8)],
        #[case] protocols: &str,
    ) {
        let quote = exclusive_win_quote(legs);
        let prices = one_gas_token_per_thousand();

        let recorded = record_exclusive_win_metrics(&quote, Some(&prices));

        let route_fees: Vec<_> = recorded
            .iter()
            .filter(|(name, _, _)| name == "exclusive_won_routes_fee_amount")
            .cloned()
            .collect();
        assert_eq!(
            route_fees,
            vec![(
                "exclusive_won_routes_fee_amount".to_string(),
                vec![
                    "exclusive_legs=2".to_string(),
                    "pool=pool".to_string(),
                    format!("protocols={protocols}")
                ],
                "1".to_string()
            )]
        );
    }

    /// The part of the surplus each leg captures in the metrics is the part `pin_commitment` took
    /// from it. Both legs output the route's token, so a leg's part is its output minus its
    /// committed amount.
    #[test]
    fn test_exclusive_leg_captures_match_pin_commitment() {
        let quote = make_priced_route_quote(
            &[
                ("vm:exclusive", 0x01, 0x03, 300, 300),
                ("uniswap_v2", 0x01, 0x02, 700, 700),
                ("vm:exclusive", 0x02, 0x03, 700, 700),
            ],
            1000,
        );

        let pinned = pin_commitment(&quote, BigUint::from(910u64), None);
        let captures = exclusive_leg_captures(&pinned);

        let parts: Vec<BigUint> = captures
            .iter()
            .map(|(_, part)| {
                part.clone()
                    .expect("pinned quote carries a surplus")
            })
            .collect();
        assert_eq!(parts, vec![BigUint::from(27u64), BigUint::from(63u64)]);
        for (leg, part) in captures {
            let committed = leg
                .committed_amount_out()
                .expect("pinned leg is committed");
            assert_eq!(leg.amount_out() - committed, part.expect("part"));
        }
    }

    #[rstest]
    #[case::reverted(SimulationResult::Reverted { reason: "grant".to_string() }, "reverted")]
    #[case::success(
        SimulationResult::Success { amount_out: BigUint::from(1_000u64), gas_used: 1, logs: vec![] },
        "success"
    )]
    fn test_record_exclusive_win_simulated(
        #[case] simulation: SimulationResult,
        #[case] expected: &str,
    ) {
        let mut quote = exclusive_win_quote(&[("vm:exclusive", 0x01, 0x02)]);
        quote.set_simulation_result(simulation);

        let recorded = record_exclusive_win_metrics(&quote, None);

        assert!(recorded[0]
            .1
            .contains(&format!("simulated={expected}")));
    }

    #[rstest]
    #[case::public_route(QuoteStatus::Success, "uniswap_v2")]
    #[case::not_served(QuoteStatus::EncodingFailed, "vm:exclusive")]
    fn test_record_exclusive_win_skipped(#[case] status: QuoteStatus, #[case] protocol: &str) {
        let mut quote = exclusive_win_quote(&[(protocol, 0x01, 0x02)]);
        quote.set_status(status);

        assert!(record_exclusive_win_metrics(&quote, None).is_empty());
    }

    /// The post-processor label reaches the win counter and whichever volume metric the quote
    /// prices into.
    #[rstest]
    #[case::none(&[], false, "post_processed_by=none")]
    #[case::two(&["a", "b"], false, "post_processed_by=a+b")]
    #[case::two_priced(&["a", "b"], true, "post_processed_by=a+b")]
    fn test_record_win_post_processed_by_label(
        #[case] names: &[&str],
        #[case] priced: bool,
        #[case] expected: &str,
    ) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let mut quote = quote_out_of_token_two();
        let prices = priced.then(|| gas_prices(&[(0x02, 1, 1)]));
        quote.set_worker_pool("pool".to_string());
        quote.set_post_processed_by(
            names
                .iter()
                .map(ToString::to_string)
                .collect(),
        );

        record_win(&quote, prices.as_ref());

        let recorded = crate::tests::metrics::recorded_metrics(&snapshotter);
        let labels_of = |metric: &str| -> Vec<Vec<String>> {
            recorded
                .iter()
                .filter(|(name, _, _)| name == metric)
                .map(|(_, labels, _)| {
                    let mut labels = labels.clone();
                    labels.sort();
                    labels
                })
                .collect()
        };
        let (volume_metric, absent_metric) = if priced {
            ("worker_router_won_volume_gas_token", "worker_router_unpriced_won_quotes_total")
        } else {
            ("worker_router_unpriced_won_quotes_total", "worker_router_won_volume_gas_token")
        };
        let expected_labels =
            vec![vec!["algorithm=test".to_string(), "pool=pool".to_string(), expected.to_string()]];
        assert_eq!(labels_of("worker_router_best_quote_pool"), expected_labels);
        assert_eq!(labels_of(volume_metric), expected_labels);
        assert!(labels_of(absent_metric).is_empty());
    }
}
