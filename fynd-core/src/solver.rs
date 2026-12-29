//! High-level solver setup via [`FyndBuilder`].
//!
//! [`FyndBuilder`] assembles the full Tycho feed + gas fetcher + computation
//! manager + one or more worker pools + encoder + router pipeline with sensible
//! defaults. For simple cases a single call chain is all that's needed:
//!
//! ```ignore
//! let solver = FyndBuilder::new(chain, tycho_url, rpc_url, protocols, min_tvl)
//!     .tycho_api_key(key)
//!     .algorithm("most_liquid")
//!     .build()?;
//! ```
use std::{future::Future, num::NonZeroU64, str::FromStr, sync::Arc, time::Duration};

use num_cpus;
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{broadcast, oneshot, RwLock},
    task::JoinHandle,
};
use tycho_execution::encoding::evm::swap_encoder::swap_encoder_registry::SwapEncoderRegistry;
#[cfg(feature = "experimental")]
use tycho_simulation::evm::stream::BlockStepController;
#[cfg(feature = "test-utils")]
use tycho_simulation::tycho_ethereum::gas::{BlockGasPrice, GasPrice};
use tycho_simulation::{
    evm::pending::PendingBlockProcessor,
    snapshot_feed::{errors::FeedError, SnapshotFeed},
    tycho_common::{models::Chain, traits::TxDeltaIndexer, Bytes},
    tycho_core::models::Address,
    tycho_ethereum::rpc::EthereumRpcClient,
};

use crate::{
    algorithm::{AlgorithmConfig, AlgorithmError, AlgorithmRegistry},
    derived::{
        events::DerivedDataEvent, registry::ErasedComputation, ComputationManager,
        ComputationManagerConfig, DerivedComputation, SharedDerivedDataRef,
    },
    encoding::{encoder::Encoder, fee_fetcher::RouterFeeFetcher, router_fees::SharedRouterFees},
    exclusive_protocol::Grantor,
    feed::{
        book_stream::ExternalLiquidity,
        events::{MarketEvent, MarketEventHandler},
        external_liquidity::{ExternalLiquidityConfig, LiquiditySnapshot},
        gas::GasPriceFetcher,
        market_data::{MarketData, MarketState},
        metrics_sampler::MetricsSampler,
        pyth_report::{LatestPythReport, PythReportFeed},
        tycho_feed::{PendingFeedSetup, TychoFeed},
        DataFeedError, TychoFeedConfig,
    },
    graph::EdgeWeightUpdaterWithDerived,
    nexus::client::NexusClient,
    post_process::{
        registry::check_post_processor_order, PostProcessorOrderError, PostProcessorRegistry,
        UnknownPostProcessorError,
    },
    price_guard::{
        guard::PriceGuard, provider::PriceProvider, provider_registry::PriceProviderRegistry,
    },
    simulation::simulator::{QuoteSimulator, SimulationBlock},
    worker_pool::{
        pool::{WorkerPool, WorkerPoolBuilder},
        registry::UnknownAlgorithmError,
    },
    worker_pool_router::{
        config::WorkerPoolRouterConfig, ExclusiveAccess, LiquidityScope, SolverPoolHandle,
        WorkerPoolRouter,
    },
    Algorithm, Quote, QuoteRequest, SolveError,
};

/// Default values for [`FyndBuilder`] configuration and [`PoolConfig`] deserialization.
///
/// These are the single source of truth for all tunable defaults. Downstream
/// crates (e.g. `fynd-rpc`) should re-export or reference these rather than
/// redeclaring their own copies.
pub mod defaults {
    use std::time::Duration;

    /// Minimum token quality score required for a token to be included in routing.
    pub const MIN_TOKEN_QUALITY: i32 = 100;
    /// Maximum age (in days) of trading history required for a token to be considered liquid.
    pub const TRADED_N_DAYS_AGO: u64 = 3;
    /// Multiplier applied to a component's (liquidity pool's) TVL when estimating available
    /// liquidity.
    pub const TVL_BUFFER_RATIO: f64 = 1.1;
    /// Default maximum lag for a protocol Tycho reports as `Delayed`. Once its latest block's
    /// timestamp is more than this far behind the last updated block's, its pools are excluded
    /// from routing. `Stale` and `Ended` protocols are excluded regardless.
    pub const MAX_SYNC_LAG: Duration = Duration::from_secs(15);
    /// How often the gas price is refreshed from the RPC node.
    pub const GAS_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
    /// How often per-protocol market metrics are sampled and exported.
    pub const METRICS_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
    /// How often router fees are refreshed from the on-chain FeeCalculator contract.
    pub const ROUTER_FEE_REFRESH_INTERVAL: Duration = Duration::from_secs(300);
    /// Delay before reconnecting to the Tycho feed after a disconnect.
    pub const RECONNECT_DELAY: Duration = Duration::from_secs(5);
    /// Minimum number of solver pool responses required before returning a quote (`0` = wait for
    /// all).
    pub const ROUTER_MIN_RESPONSES: usize = 0;
    /// How long encoding retries may take, counted from when the best candidates were encoded
    /// (`0` = no retries).
    pub const ENCODING_RETRY_BUDGET: Duration = Duration::from_millis(5);
    /// Capacity of the task queue for each worker pool.
    pub const POOL_TASK_QUEUE_CAPACITY: usize = 1000;
    /// Minimum number of hops allowed in a route.
    pub const POOL_MIN_HOPS: usize = 1;
    /// Maximum number of hops allowed in a route.
    pub const POOL_MAX_HOPS: usize = 3;
    /// Hop limit of the token pricing pass: how far from the gas token a token may sit and still
    /// get a price. Independent of any pool's `max_hops`; a token a pool can route to but pricing
    /// cannot reach is quoted gas-blind.
    pub const PRICING_MAX_HOPS: usize = 2;
    /// Per-worker-pool solve timeout in milliseconds.
    pub const POOL_TIMEOUT_MS: u64 = 100;
    /// Limits each simulation RPC request so optional quote simulation cannot delay quotes.
    pub const SIMULATION_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
    /// Limits layout discovery independently, leaving a full request budget for the simulation
    /// call.
    ///
    /// Discovery costs a prestate trace plus a probe per candidate slot, twice over, and a token
    /// whose read spans several accounts sits at the top of that. The budget covers that work
    /// rather than the single round trip the sentinel probe it replaced needed.
    pub const SIMULATION_LAYOUT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
}

// Internal-only defaults not shared with downstream crates.
const DEFAULT_TYCHO_USE_TLS: bool = true;
/// Generous router timeout for standalone (non-server) use. HTTP services should
/// override this to a tighter value appropriate for their SLA.
const DEFAULT_ROUTER_TIMEOUT: Duration = Duration::from_secs(10);

// serde requires free functions for `#[serde(default = "...")]` — these delegate to the
// defaults module so both deserialization and the builder stay in sync.
fn default_task_queue_capacity() -> usize {
    defaults::POOL_TASK_QUEUE_CAPACITY
}

fn default_min_hops() -> usize {
    defaults::POOL_MIN_HOPS
}

fn default_max_hops() -> usize {
    defaults::POOL_MAX_HOPS
}

fn default_algo_timeout_ms() -> u64 {
    defaults::POOL_TIMEOUT_MS
}

fn parse_connector_tokens(
    raw: Option<&[String]>,
) -> Result<Option<FxHashSet<Address>>, SolverBuildError> {
    let Some(strings) = raw else {
        return Ok(None);
    };
    let mut set = FxHashSet::with_capacity_and_hasher(strings.len(), Default::default());
    for s in strings {
        let addr = Address::from_str(s).map_err(|e| AlgorithmError::InvalidConfiguration {
            reason: format!("connector_tokens: invalid address {s:?}: {e}"),
        })?;
        set.insert(addr);
    }
    Ok(Some(set))
}

/// Configuration for one worker pool, used by [`FyndBuilder::add_pool`].
#[must_use]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolConfig {
    /// Algorithm name for this worker pool (e.g., `"most_liquid"`).
    algorithm: String,
    /// Number of worker threads for this worker pool.
    #[serde(default = "num_cpus::get")]
    num_workers: usize,
    /// Task queue capacity for this worker pool.
    #[serde(default = "default_task_queue_capacity")]
    task_queue_capacity: usize,
    /// Minimum hops to search (must be >= 1).
    #[serde(default = "default_min_hops")]
    min_hops: usize,
    /// Maximum hops to search.
    #[serde(default = "default_max_hops")]
    max_hops: usize,
    /// Timeout for solving in milliseconds.
    #[serde(default = "default_algo_timeout_ms")]
    timeout_ms: u64,
    /// Maximum number of paths to simulate per solve. `None` simulates all scored paths.
    #[serde(default)]
    max_routes: Option<usize>,
    /// Lowercase hex addresses (e.g. `"0xc02aaa…"`) allowed as intermediate routing hops.
    /// Absent = no restriction. Typically 3–10 entries (e.g. WETH, USDC, USDT, DAI).
    #[serde(default)]
    connector_tokens: Option<Vec<String>>,
    /// Which liquidity this worker pool routes through.
    #[serde(default)]
    liquidity_scope: Option<LiquidityScope>,
    /// Protocol systems this worker pool's workers never route through, e.g.
    /// `["fallback:"]`. Absent = no restriction.
    #[serde(default)]
    exclude_protocols: Option<Vec<String>>,
    /// Protocol systems this worker pool's algorithm never routes through, e.g.
    /// `["rfq:bebop"]`. Its post-processors still see them. This key differs from
    /// `exclude_protocols` only when the pool lists `post_processors`. Absent = no restriction.
    #[serde(default)]
    algorithm_exclude_protocols: Option<Vec<String>>,
    /// Names of the post-processors every worker in this pool runs, in order, on the route its
    /// algorithm returned. Absent = none. Each name is either built in
    /// (`rfq_swap_replacer`) or registered in the
    /// [`PostProcessorRegistry`](crate::PostProcessorRegistry) given to the builder.
    #[serde(default)]
    post_processors: Vec<String>,
}

impl PoolConfig {
    /// Creates a new worker pool config with the given algorithm name and defaults for all other
    /// fields.
    pub fn new(algorithm: impl Into<String>) -> Self {
        Self {
            algorithm: algorithm.into(),
            num_workers: num_cpus::get(),
            task_queue_capacity: defaults::POOL_TASK_QUEUE_CAPACITY,
            min_hops: defaults::POOL_MIN_HOPS,
            max_hops: defaults::POOL_MAX_HOPS,
            timeout_ms: defaults::POOL_TIMEOUT_MS,
            max_routes: None,
            connector_tokens: None,
            liquidity_scope: None,
            exclude_protocols: None,
            algorithm_exclude_protocols: None,
            post_processors: Vec::new(),
        }
    }

    /// Returns the algorithm name.
    pub fn algorithm(&self) -> &str {
        &self.algorithm
    }

    /// Returns the worker pool's liquidity scope.
    pub fn liquidity_scope(&self) -> Option<LiquidityScope> {
        self.liquidity_scope
    }

    /// Sets the worker pool's liquidity scope.
    pub fn with_liquidity_scope(mut self, scope: LiquidityScope) -> Self {
        self.liquidity_scope = Some(scope);
        self
    }

    /// Returns the protocol systems this worker pool never routes through.
    pub fn exclude_protocols(&self) -> Option<&[String]> {
        self.exclude_protocols.as_deref()
    }

    /// Sets the protocol systems this worker pool never routes through. An entry names a protocol
    /// system exactly (`"uniswap_v2"`), or the whole family under a prefix when it ends with `:`
    /// (`"fallback:"` covers every `fallback:` venue: pAMMs and `fallback:rfq:` RFQ venues).
    pub fn with_exclude_protocols(mut self, exclude_protocols: Vec<String>) -> Self {
        self.exclude_protocols = Some(exclude_protocols);
        self
    }

    /// Returns the protocol systems this worker pool's algorithm never routes through.
    pub fn algorithm_exclude_protocols(&self) -> Option<&[String]> {
        self.algorithm_exclude_protocols
            .as_deref()
    }

    /// Sets the protocol systems this worker pool's algorithm never routes through. Entries match
    /// as in [`with_exclude_protocols`](Self::with_exclude_protocols). Post-processors still see
    /// these protocols, so a post-processor can add a swap through one.
    pub fn with_algorithm_exclude_protocols(
        mut self,
        algorithm_exclude_protocols: Vec<String>,
    ) -> Self {
        self.algorithm_exclude_protocols = Some(algorithm_exclude_protocols);
        self
    }

    /// Returns the names of the post-processors this worker pool runs, in order.
    pub fn post_processors(&self) -> &[String] {
        &self.post_processors
    }

    /// Sets the names of the post-processors this worker pool runs on each route, in order.
    pub fn with_post_processors(mut self, post_processors: Vec<String>) -> Self {
        self.post_processors = post_processors;
        self
    }

    /// Returns the number of worker threads.
    pub fn num_workers(&self) -> usize {
        self.num_workers
    }

    /// Sets the number of worker threads.
    pub fn with_num_workers(mut self, num_workers: usize) -> Self {
        self.num_workers = num_workers;
        self
    }

    /// Sets the task queue capacity.
    pub fn with_task_queue_capacity(mut self, task_queue_capacity: usize) -> Self {
        self.task_queue_capacity = task_queue_capacity;
        self
    }

    /// Sets the minimum hops.
    pub fn with_min_hops(mut self, min_hops: usize) -> Self {
        self.min_hops = min_hops;
        self
    }

    /// Sets the maximum hops.
    pub fn with_max_hops(mut self, max_hops: usize) -> Self {
        self.max_hops = max_hops;
        self
    }

    /// Sets the timeout in milliseconds.
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Sets the maximum number of routes to simulate.
    pub fn with_max_routes(mut self, max_routes: Option<usize>) -> Self {
        self.max_routes = max_routes;
        self
    }

    /// Returns the task queue capacity.
    pub fn task_queue_capacity(&self) -> usize {
        self.task_queue_capacity
    }

    /// Returns the minimum hops.
    pub fn min_hops(&self) -> usize {
        self.min_hops
    }

    /// Returns the maximum hops.
    pub fn max_hops(&self) -> usize {
        self.max_hops
    }

    /// Returns the timeout in milliseconds.
    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    /// Returns the maximum number of routes to simulate.
    pub fn max_routes(&self) -> Option<usize> {
        self.max_routes
    }

    /// Restricts intermediate hops to the given token addresses (hex strings with or without `0x`
    /// prefix). Absent = no restriction.
    pub fn with_connector_tokens(mut self, tokens: Vec<String>) -> Self {
        self.connector_tokens = Some(tokens);
        self
    }

    /// Returns the raw connector token address strings, or `None` if unrestricted.
    pub fn connector_tokens(&self) -> Option<&[String]> {
        self.connector_tokens.as_deref()
    }
}

/// Error returned by [`Solver::wait_until_ready`].
#[derive(Debug, thiserror::Error)]
#[error("timed out after {timeout_ms}ms waiting for market data and derived computations")]
pub struct WaitReadyError {
    timeout_ms: u64,
}

/// Error returned by [`FyndBuilder::build`] and [`FyndBuilder::build_with_pending`].
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum SolverBuildError {
    /// The Ethereum RPC client could not be created (e.g. malformed URL).
    #[error("failed to create ethereum RPC client: {0}")]
    RpcClient(String),
    /// An invalid algorithm configuration was supplied.
    #[error(transparent)]
    AlgorithmConfig(#[from] AlgorithmError),
    /// The [`ComputationManager`] failed to initialise.
    #[error("failed to create computation manager: {0}")]
    ComputationManager(String),
    /// The swap encoder could not be created for the target chain.
    #[error("failed to create encoder: {0}")]
    Encoder(String),
    /// The router fee fetcher could not be created (e.g. malformed RPC URL).
    #[error("failed to create router fee fetcher: {0}")]
    RouterFeeFetcher(String),
    /// The quote simulator could not be created (e.g. malformed RPC URL).
    #[error("failed to create quote simulator: {0}")]
    QuoteSimulator(String),
    /// A worker pool referenced an algorithm name that is not registered.
    #[error(transparent)]
    UnknownAlgorithm(#[from] UnknownAlgorithmError),
    /// A worker pool listed a post-processor that is neither built in nor registered.
    #[error(transparent)]
    UnknownPostProcessor(#[from] UnknownPostProcessorError),
    /// A worker pool listed `exclusive_swap_replacer` before another post-processor.
    #[error(transparent)]
    PostProcessorOrder(#[from] PostProcessorOrderError),
    /// The requested chain has no routable gas token: its native asset has no wrapper or
    /// shared-balance ERC-20 to price gas against (Starknet), or the custom chain is not
    /// registered.
    #[error("gas token not configured for chain")]
    GasToken,
    /// [`FyndBuilder::build`] was called without configuring any worker pools.
    #[error("no worker pools configured")]
    NoPools,
    /// Every worker pool is `liquidity_scope = "include_exclusive"`, so a request without the
    /// exclusive access would be served by no worker pool at all. At least one worker
    /// pool must route public liquidity.
    #[error(
        "every worker pool sets liquidity_scope = \"include_exclusive\"; requests without \
         exclusive access would be served by no pool. Configure at least one public_only pool"
    )]
    NoPublicPool,
    /// A recorded update failed to replay through the feed.
    #[cfg(feature = "test-utils")]
    #[error("replay failed: {0}")]
    Replay(String),
    /// The feed task failed before delivering the [`PendingBlockProcessor`].
    ///
    /// The inner string is the `DataFeedError` message from `TychoFeed::run_with_pending`
    /// (e.g. "failed to load tokens: connection refused").
    #[error("feed setup failed before delivering pending processor: {0}")]
    FeedSetup(String),
    /// The pending-processor oneshot closed without delivering a value, meaning the feed task
    /// panicked rather than returning an error through the channel.
    #[error("pending processor channel closed before processor was delivered")]
    PendingChannelClosed,
    /// The step-controller oneshot closed without delivering a value, meaning the feed task
    /// panicked rather than returning an error through the channel.
    #[cfg(feature = "experimental")]
    #[error("step controller channel closed before controller was delivered")]
    StepControllerChannelClosed,
}

/// Internal worker pool entry — either a built-in algorithm (by name) or a custom one.
enum PoolEntry {
    BuiltIn {
        name: String,
        algorithm: String,
        num_workers: usize,
        task_queue_capacity: usize,
        min_hops: usize,
        max_hops: usize,
        timeout_ms: u64,
        max_routes: Option<usize>,
        connector_tokens: Option<FxHashSet<Address>>,
        liquidity_scope: Option<LiquidityScope>,
        exclude_protocols: Vec<String>,
        algorithm_exclude_protocols: Vec<String>,
        post_processors: Vec<String>,
    },
    Custom(CustomPoolEntry),
}

/// Names the worker pools whose solve budget the router deadline will cut short.
///
/// The router starts its deadline when the request arrives and stops waiting when it expires, so
/// a pool budget above it is only reachable for a request that raises its own `timeout_ms`. A
/// budget equal to the deadline is honoured in full and is not reported.
///
/// Separated from the warning it feeds so the rule can be tested without building a solver.
fn pools_over_router_timeout<'a>(
    pools: impl IntoIterator<Item = (&'a str, Duration)>,
    router_timeout: Duration,
) -> Vec<(&'a str, Duration)> {
    pools
        .into_iter()
        .filter(|(_, timeout)| *timeout > router_timeout)
        .collect()
}

impl PoolEntry {
    /// Returns the name this worker pool is configured under.
    fn name(&self) -> &str {
        match self {
            PoolEntry::BuiltIn { name, .. } => name,
            PoolEntry::Custom(custom) => &custom.name,
        }
    }

    /// Returns the solve budget configured for this worker pool.
    fn timeout(&self) -> Duration {
        match self {
            PoolEntry::BuiltIn { timeout_ms, .. } => Duration::from_millis(*timeout_ms),
            PoolEntry::Custom(custom) => Duration::from_millis(custom.timeout_ms),
        }
    }

    /// Returns the configured liquidity scope for this worker pool.
    fn liquidity_scope(&self) -> Option<LiquidityScope> {
        match self {
            PoolEntry::BuiltIn { liquidity_scope, .. } => *liquidity_scope,
            PoolEntry::Custom(custom) => custom.liquidity_scope,
        }
    }
}

/// Worker pool entry backed by a custom [`Algorithm`] implementation.
struct CustomPoolEntry {
    name: String,
    num_workers: usize,
    task_queue_capacity: usize,
    min_hops: usize,
    max_hops: usize,
    timeout_ms: u64,
    max_routes: Option<usize>,
    liquidity_scope: Option<LiquidityScope>,
    /// Applies the custom algorithm to a `WorkerPoolBuilder`.
    configure: Box<dyn FnOnce(WorkerPoolBuilder) -> WorkerPoolBuilder + Send>,
}

/// The shared market state that readers use, with the senders that hand out its event receivers.
struct MarketStores {
    market_data: MarketData,
    derived_data: SharedDerivedDataRef,
    market_event_tx: broadcast::Sender<MarketEvent>,
    derived_event_tx: broadcast::Sender<DerivedDataEvent>,
    /// The newest signed Pyth report, which the market state also holds, for the router.
    pyth_report: LatestPythReport,
}

/// The market tasks that are built but not yet started.
///
/// They keep [`MarketStores`] current: the Tycho feed fills the market data, the gas price
/// fetcher and the metrics sampler read it, and the computation manager derives data from the
/// market events. [`start`](Self::start) spawns them.
struct MarketServices {
    tycho_feed: TychoFeed,
    gas_price_fetcher: GasPriceFetcher<EthereumRpcClient>,
    computation_manager: ComputationManager,
    computation_event_rx: broadcast::Receiver<MarketEvent>,
    metrics_sampler: MetricsSampler,
    /// The Pyth report stream, when the deployment signs grants and has a Pyth Pro key.
    pyth_report_feed: Option<PythReportFeed>,
}

/// All components produced by [`FyndBuilder::assemble_components`], consumed by
/// [`FyndBuilder::build`] and [`FyndBuilder::build_with_pending`].
struct BuiltComponents {
    stores: MarketStores,
    services: MarketServices,
    router_fee_fetcher: Option<RouterFeeFetcher>,
    router: WorkerPoolRouter,
    worker_pools: Vec<WorkerPool>,
    router_fees: SharedRouterFees,
    chain: Chain,
    router_address: Option<Bytes>,
    pending_indexers: Vec<(String, Box<dyn TxDeltaIndexer>)>,
}

/// Builder for assembling the full solver pipeline.
///
/// Configures the Tycho market-data feed, gas price fetcher, derived-data
/// computation manager, one or more worker pools, encoder, and router.
#[must_use = "a builder does nothing until .build() is called"]
pub struct FyndBuilder {
    /// Algorithms the caller brought, served when a pool names one.
    algorithms: AlgorithmRegistry,
    /// Post-processors the caller brought, served when a pool lists one.
    post_processors: PostProcessorRegistry,
    chain: Chain,
    tycho_url: String,
    rpc_url: String,
    protocols: Vec<String>,
    min_tvl: f64,
    tycho_api_key: Option<String>,
    tycho_use_tls: bool,
    min_token_quality: i32,
    traded_n_days_ago: u64,
    tvl_buffer_ratio: f64,
    gas_refresh_interval: Duration,
    reconnect_delay: Duration,
    blocklisted_components: FxHashSet<String>,
    partial_blocks: bool,
    pamm_simulation_overrides: bool,
    tycho_subscription_buffer_size: Option<usize>,
    max_sync_lag: Duration,
    aggregate_rfqs: bool,
    external_liquidity: Vec<ExternalLiquidity>,
    nexus_url: Option<String>,
    pricing_max_hops: usize,
    /// Shortest time between two full token-pricing passes; `None` keeps the computation's
    /// default.
    pricing_max_tokens_per_pass: Option<usize>,
    pricing_min_pass_interval: Option<Duration>,
    router_timeout: Duration,
    router_min_responses: usize,
    encoding_retry_budget: Duration,
    max_transaction_gas: Option<NonZeroU64>,
    encoder: Option<Encoder>,
    calldata_watermark: Option<Vec<u8>>,
    jit_router_address: Option<Bytes>,
    pools: Vec<PoolEntry>,
    price_guard_enabled: bool,
    simulation_enabled: bool,
    simulation_block: SimulationBlock,
    price_providers: Vec<Box<dyn PriceProvider>>,
    pending_indexers: Vec<(String, Box<dyn TxDeltaIndexer>)>,
    computations: Vec<Box<dyn ErasedComputation>>,
}

impl FyndBuilder {
    /// Creates a new builder with the required parameters.
    pub fn new(
        chain: Chain,
        tycho_url: impl Into<String>,
        rpc_url: impl Into<String>,
        protocols: Vec<String>,
        min_tvl: f64,
    ) -> Self {
        Self {
            algorithms: AlgorithmRegistry::new(),
            post_processors: PostProcessorRegistry::new(),
            chain,
            tycho_url: tycho_url.into(),
            rpc_url: rpc_url.into(),
            protocols,
            min_tvl,
            tycho_api_key: None,
            tycho_use_tls: DEFAULT_TYCHO_USE_TLS,
            min_token_quality: defaults::MIN_TOKEN_QUALITY,
            traded_n_days_ago: defaults::TRADED_N_DAYS_AGO,
            tvl_buffer_ratio: defaults::TVL_BUFFER_RATIO,
            gas_refresh_interval: defaults::GAS_REFRESH_INTERVAL,
            reconnect_delay: defaults::RECONNECT_DELAY,
            blocklisted_components: FxHashSet::default(),
            partial_blocks: false,
            pamm_simulation_overrides: true,
            tycho_subscription_buffer_size: None,
            max_sync_lag: defaults::MAX_SYNC_LAG,
            aggregate_rfqs: false,
            external_liquidity: Vec::new(),
            nexus_url: None,
            pricing_max_hops: defaults::PRICING_MAX_HOPS,
            pricing_max_tokens_per_pass: None,
            pricing_min_pass_interval: None,
            router_timeout: DEFAULT_ROUTER_TIMEOUT,
            router_min_responses: defaults::ROUTER_MIN_RESPONSES,
            encoding_retry_budget: defaults::ENCODING_RETRY_BUDGET,
            max_transaction_gas: None,
            encoder: None,
            calldata_watermark: None,
            jit_router_address: None,
            pools: Vec::new(),
            price_guard_enabled: false,
            simulation_enabled: false,
            simulation_block: SimulationBlock::Latest,
            price_providers: Vec::new(),
            pending_indexers: Vec::new(),
            computations: Vec::new(),
        }
    }

    /// The blockchain this builder is configured for.
    pub fn chain(&self) -> Chain {
        self.chain
    }

    /// Sets the Tycho API key.
    pub fn tycho_api_key(mut self, key: impl Into<String>) -> Self {
        self.tycho_api_key = Some(key.into());
        self
    }

    /// Overrides the minimum TVL filter set in [`FyndBuilder::new`].
    pub fn min_tvl(mut self, min_tvl: f64) -> Self {
        self.min_tvl = min_tvl;
        self
    }

    /// Enables or disables TLS for the Tycho WebSocket connection (default: `true`).
    pub fn tycho_use_tls(mut self, use_tls: bool) -> Self {
        self.tycho_use_tls = use_tls;
        self
    }

    /// Sets the minimum token quality score; tokens below this threshold are excluded (default:
    /// 100).
    pub fn min_token_quality(mut self, quality: i32) -> Self {
        self.min_token_quality = quality;
        self
    }

    /// Filters out components whose last trade is older than `days` days (default: 3).
    pub fn traded_n_days_ago(mut self, days: u64) -> Self {
        self.traded_n_days_ago = days;
        self
    }

    /// Multiplies reported TVL by `ratio` before applying the `min_tvl` filter (default: 1.1).
    pub fn tvl_buffer_ratio(mut self, ratio: f64) -> Self {
        self.tvl_buffer_ratio = ratio;
        self
    }

    /// Sets how often the gas price is refreshed from the RPC node (default: 30 s).
    pub fn gas_refresh_interval(mut self, interval: Duration) -> Self {
        self.gas_refresh_interval = interval;
        self
    }

    /// Sets the delay before reconnecting to Tycho after a disconnection (default: 5 s).
    pub fn reconnect_delay(mut self, delay: Duration) -> Self {
        self.reconnect_delay = delay;
        self
    }

    /// Sets component IDs to exclude from the Tycho stream.
    pub fn blocklisted_components(mut self, components: impl IntoIterator<Item = String>) -> Self {
        self.blocklisted_components = components.into_iter().collect();
        self
    }

    /// Enables partial block updates from the Tycho stream, on chains that have them
    /// (default: `false`).
    ///
    /// When enabled, the stream delivers component state updates mid-block rather than only at
    /// finalization, reducing latency. Only supported for on-chain protocols; book feeds are
    /// unaffected.
    pub fn partial_blocks(mut self, enabled: bool) -> Self {
        self.partial_blocks = enabled;
        self
    }

    /// Whether the pAMM price level stream also reads Titan's quote stream (default: `true`).
    ///
    /// The quote stream is a second websocket that carries the account state Titan priced each
    /// pAMM state on. Each pAMM swap then carries those simulation overrides, and simulation runs
    /// its route on them. Quoting never reads them, so turning them off only drops the websocket,
    /// its buffer and the overrides. Has no effect without a `pricelevelstream:` protocol.
    pub fn pamm_simulation_overrides(mut self, enabled: bool) -> Self {
        self.pamm_simulation_overrides = enabled;
        self
    }

    /// Sets the number of delta messages buffered for each Tycho subscription. Leaving this
    /// unset preserves Tycho's native default.
    pub fn tycho_subscription_buffer_size(mut self, size: usize) -> Self {
        self.tycho_subscription_buffer_size = Some(size);
        self
    }

    /// Sets how far, in block time, a protocol Tycho reports `Delayed` may lag the last updated
    /// block before its pools are excluded from routing (default: [`defaults::MAX_SYNC_LAG`]). A
    /// `Stale` or `Ended` protocol is excluded regardless.
    pub fn max_sync_lag(mut self, lag: Duration) -> Self {
        self.max_sync_lag = lag;
        self
    }

    /// Streams each Bebop and Hashflow venue as one component instead of one per token pair
    /// (default: `false`). Metric, Native and Liquorice always stream per pair.
    pub fn aggregate_rfqs(mut self, enabled: bool) -> Self {
        self.aggregate_rfqs = enabled;
        self
    }

    /// Adds external liquidity: components from a source outside Tycho and `--protocols`, such
    /// as a venue the caller integrates itself.
    ///
    /// `protocol_system` names the source and is the protocol system of every component it
    /// publishes, as `rfq:bebop` is for the built-in Bebop venue. `make_feed` receives an
    /// [`ExternalLiquidityConfig`] with the same chain, token universe and TVL floor as the
    /// built-in RFQ venues. The feed it returns publishes [`LiquiditySnapshot`]s: each one is
    /// every component the source serves, with its state; the state can be any
    /// [`ProtocolSim`](tycho_simulation::tycho_common::simulation::protocol_sim::ProtocolSim)
    /// that quotes without chain state. Fynd adds, refreshes and removes components to match each
    /// published set. Every component must be executable: its protocol system needs an executor
    /// on the configured chain.
    ///
    /// The prefix of `protocol_system` decides how Fynd treats the components:
    /// - `fallback:` makes them pAMMs. A graph leaves one out when no fallback candidate pool
    ///   exists for its swap directions, and token gas pricing ignores them.
    /// - `rfq:` puts them under the RFQ swap replacer and the RFQ encoding-failure handling, and
    ///   token gas pricing ignores them. `fallback:rfq:` gets both treatments.
    ///
    /// Fynd drops, with a warning, each component whose protocol system differs from
    /// `protocol_system` or that has a token outside the token universe. It also drops one whose
    /// id the market already holds under another protocol system.
    ///
    /// The market feed fails at startup, with a configuration error, if `make_feed` returns an
    /// error, if two sources share a `protocol_system`, or if a `--protocols` entry has the same
    /// name as the source.
    ///
    /// `make_feed` runs each time the market feed opens its book feeds, so again after every
    /// restart of the market feed. A feed that panics ends the whole market feed, the Tycho
    /// stream included.
    pub fn with_external_liquidity<M, F>(
        mut self,
        protocol_system: impl Into<String>,
        make_feed: M,
    ) -> Self
    where
        M: Fn(ExternalLiquidityConfig) -> Result<F, FeedError> + Send + Sync + 'static,
        F: SnapshotFeed<Snapshot = LiquiditySnapshot, Error = FeedError>,
    {
        self.external_liquidity
            .push(ExternalLiquidity::new(protocol_system.into(), make_feed));
        self
    }

    /// Reads Bebop, Hashflow and Metric prices, and the spot prices, pool depths and token
    /// prices of the market, from the `fynd-nexus` service at `url`, such as
    /// `http://fynd-nexus:3000`, instead of connecting to those venues and computing them
    /// (default: connect and compute). Native and Liquorice always connect directly. The
    /// books are still built here, and firm quotes still go straight to the venue.
    ///
    /// While the service's snapshots are out of sync (none yet, or too many blocks old) the pod
    /// computes the spot prices, pool depths and token prices itself, and is not kept from becoming
    /// ready. It goes back to the service after its snapshots have been in sync for a few blocks.
    ///
    /// The service must run the market, which it does with `--tycho-url`. Computations added
    /// with [`with_computation`](Self::with_computation) still run here.
    pub fn nexus_url(mut self, url: impl Into<String>) -> Self {
        self.nexus_url = Some(url.into());
        self
    }

    /// Sets how far from the gas token the token pricing pass reaches.
    ///
    /// A token within this many hops of the gas token gets a price; one beyond it is quoted
    /// gas-blind even when a pool's `max_hops` can route to it. Each extra hop widens the walk
    /// every pass makes, so this is set on its own rather than following the deepest pool
    /// (default: [`defaults::PRICING_MAX_HOPS`]).
    pub fn set_pricing_max_hops(mut self, max_hops: usize) -> Self {
        self.pricing_max_hops = max_hops;
        self
    }

    /// Sets how many tokens one token-pricing pass may attempt.
    ///
    /// A pass ranks its candidates and attempts this many. Tokens it leaves out keep their
    /// previous price and rank first in the next pass, so a cap smaller than the candidate set
    /// rotates over it rather than starving part of it.
    pub fn set_pricing_max_tokens_per_pass(mut self, max_tokens: usize) -> Self {
        self.pricing_max_tokens_per_pass = Some(max_tokens);
        self
    }

    /// Sets how long after a token-pricing pass starts the next one may start.
    ///
    /// The cap bounds what one pass costs; this bounds how often one runs. A block inside the
    /// interval serves the stored prices, unless an added component brings a token with no price.
    pub fn set_pricing_min_pass_interval(mut self, interval: Duration) -> Self {
        self.pricing_min_pass_interval = Some(interval);
        self
    }

    /// Sets the worker router timeout (default: 10s).
    pub fn worker_router_timeout(mut self, timeout: Duration) -> Self {
        self.router_timeout = timeout;
        self
    }

    /// Sets the minimum number of solver responses before early return (default: 0).
    pub fn worker_router_min_responses(mut self, min: usize) -> Self {
        self.router_min_responses = min;
        self
    }

    /// Sets how long encoding retries may take, counted from when the best candidates were
    /// encoded (default: 5ms). `Duration::ZERO` turns retrying off.
    pub fn encoding_retry_budget(mut self, budget: Duration) -> Self {
        self.encoding_retry_budget = budget;
        self
    }

    /// Caps every request's `max_gas` at `max_transaction_gas`, so no quote is served with a gas
    /// estimate above it. Set it to the chain's per-transaction gas limit plus a margin, since gas
    /// estimates are rough. No cap by default.
    pub fn max_transaction_gas(mut self, max_transaction_gas: NonZeroU64) -> Self {
        self.max_transaction_gas = Some(max_transaction_gas);
        self
    }

    /// Overrides the default encoder.
    pub fn encoder(mut self, encoder: Encoder) -> Self {
        self.encoder = Some(encoder);
        self
    }

    /// Sets a watermark appended to every encoded transaction's calldata (e.g. `"fynd"`), so
    /// on-chain observers can attribute router calls to this deployment. Applied to the encoder
    /// at build time, whether default or overridden. Default: no watermark.
    pub fn calldata_watermark(mut self, watermark: impl Into<Vec<u8>>) -> Self {
        self.calldata_watermark = Some(watermark.into());
        self
    }

    /// Sets the chain's `FyndJITRouter`, so a quote request asking for it is encoded to be sent
    /// there instead of to the Tycho router. Applied to the encoder at build time, whether
    /// default or overridden. Default: none, and such requests go to the Tycho router.
    pub fn jit_router_address(mut self, jit_router_address: Bytes) -> Self {
        self.jit_router_address = Some(jit_router_address);
        self
    }

    /// Shorthand: adds a single worker pool named `"default"` using a built-in algorithm by name.
    pub fn algorithm(mut self, algorithm: impl Into<String>) -> Self {
        self.pools.push(PoolEntry::BuiltIn {
            name: "default".to_string(),
            algorithm: algorithm.into(),
            num_workers: num_cpus::get(),
            task_queue_capacity: defaults::POOL_TASK_QUEUE_CAPACITY,
            min_hops: defaults::POOL_MIN_HOPS,
            max_hops: defaults::POOL_MAX_HOPS,
            timeout_ms: defaults::POOL_TIMEOUT_MS,
            max_routes: None,
            connector_tokens: None,
            liquidity_scope: None,
            exclude_protocols: Vec::new(),
            algorithm_exclude_protocols: Vec::new(),
            post_processors: Vec::new(),
        });
        self
    }

    /// Shorthand: adds a single worker pool with a custom [`Algorithm`] implementation.
    ///
    /// The `factory` closure is called once per worker thread.
    #[deprecated(
        since = "0.99.23",
        note = "register the algorithm in an `AlgorithmRegistry` and pass it to \
                `with_algorithms`, which also serves pools that name it in a configuration \
                file; this shorthand only ever added one pool"
    )]
    pub fn with_algorithm<A, F>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        A: Algorithm + 'static,
        A::GraphManager: MarketEventHandler + EdgeWeightUpdaterWithDerived + 'static,
        F: Fn(AlgorithmConfig) -> A + Clone + Send + Sync + 'static,
    {
        let name = name.into();
        let algo_name = name.clone();
        let configure =
            Box::new(move |builder: WorkerPoolBuilder| builder.with_algorithm(algo_name, factory));
        self.pools
            .push(PoolEntry::Custom(CustomPoolEntry {
                name,
                num_workers: num_cpus::get(),
                task_queue_capacity: defaults::POOL_TASK_QUEUE_CAPACITY,
                min_hops: defaults::POOL_MIN_HOPS,
                max_hops: defaults::POOL_MAX_HOPS,
                timeout_ms: defaults::POOL_TIMEOUT_MS,
                max_routes: None,
                liquidity_scope: None,
                configure,
            }));
        self
    }

    /// Serves any pool whose configured algorithm name `algorithms` holds.
    ///
    /// A pool configuration names an algorithm; only the built-ins are known by name here. This
    /// hands the builder the ones the caller brought, so a deployment can run an algorithm that
    /// lives outside this crate without changing how its pools are configured.
    pub fn with_algorithms(mut self, algorithms: AlgorithmRegistry) -> Self {
        self.algorithms = algorithms;
        self
    }

    /// Runs `computation` on each market update, together with the built-in derived computations.
    ///
    /// The computation reads the market and the derived data store, and its output goes into the
    /// store under its [`ID`](DerivedComputation::ID). A deployment can keep its own view of the
    /// market current this way.
    ///
    /// The build fails when a built-in computation or an earlier call already uses the same ID.
    pub fn with_computation<C: DerivedComputation>(mut self, computation: C) -> Self {
        self.computations
            .push(Box::new(computation));
        self
    }

    /// Serves the post-processors a pool lists by name.
    ///
    /// A pool lists post-processor names; this hands the builder the ones the caller registered.
    /// The built-in names need no registration. A name that is neither built in nor in
    /// `post_processors` fails [`build`](Self::build) with
    /// [`SolverBuildError::UnknownPostProcessor`]. A pool that lists `exclusive_swap_replacer`
    /// before another post-processor fails it with [`SolverBuildError::PostProcessorOrder`].
    pub fn with_post_processors(mut self, post_processors: PostProcessorRegistry) -> Self {
        self.post_processors = post_processors;
        self
    }

    /// Registers the built-in price providers (Hyperliquid + Binance).
    ///
    /// Called automatically during [`build`](Self::build) if no providers have been
    /// registered and the price guard is not disabled. To use only custom
    /// providers, call [`register_price_provider`](Self::register_price_provider)
    /// before `build()` and the defaults will be skipped.
    pub fn add_default_price_providers(self) -> Self {
        self.register_price_provider(Box::new(
            crate::price_guard::hyperliquid::HyperliquidProvider::default(),
        ))
        .register_price_provider(Box::new(
            crate::price_guard::binance_ws::BinanceWsProvider::default(),
        ))
    }

    /// Registers a custom price provider for the price guard.
    ///
    /// The provider's [`start`](PriceProvider::start) method is called during
    /// [`build`](Self::build) with the shared market data.
    pub fn register_price_provider(mut self, provider: Box<dyn PriceProvider>) -> Self {
        self.price_providers.push(provider);
        self
    }

    /// Registers a [`TxDeltaIndexer`] for ephemeral pending-block simulation.
    ///
    /// `extractor` is the protocol synchronizer name (e.g. `"uniswap_v3"`). Only has effect
    /// when calling [`build_with_pending`](Self::build_with_pending). VM protocols (prefix
    /// `"vm:"`) are rejected by the underlying stream builder at build time.
    pub fn with_pending_indexer(
        mut self,
        extractor: impl Into<String>,
        indexer: Box<dyn TxDeltaIndexer>,
    ) -> Self {
        self.pending_indexers
            .push((extractor.into(), indexer));
        self
    }

    /// Enables or disables the price guard.
    ///
    /// When enabled, providers are started and caches stay warm. Validation
    /// only runs for requests where the client sets `enabled: true` in
    /// `PriceGuardConfig`. When disabled, no providers are started and
    /// per-request attempts to use the guard return an error.
    pub fn price_guard_enabled(mut self, enabled: bool) -> Self {
        self.price_guard_enabled = enabled;
        self
    }

    /// Enables or disables on-chain simulation of encoded quotes.
    ///
    /// When disabled, requests that ask for simulation return an error without making RPC calls.
    pub fn simulation_enabled(mut self, enabled: bool) -> Self {
        self.simulation_enabled = enabled;
        self
    }

    /// Sets the block that a quote simulation runs on. Defaults to [`SimulationBlock::Latest`].
    pub fn simulation_block(mut self, block: SimulationBlock) -> Self {
        self.simulation_block = block;
        self
    }

    /// Adds a named worker pool using the given [`PoolConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`SolverBuildError::AlgorithmConfig`] if any address in `connector_tokens` is not
    /// valid hex.
    pub fn add_pool(
        mut self,
        name: impl Into<String>,
        config: &PoolConfig,
    ) -> Result<Self, SolverBuildError> {
        let connector_tokens = parse_connector_tokens(config.connector_tokens())?;
        self.pools.push(PoolEntry::BuiltIn {
            name: name.into(),
            algorithm: config.algorithm().to_string(),
            num_workers: config.num_workers(),
            task_queue_capacity: config.task_queue_capacity(),
            min_hops: config.min_hops(),
            max_hops: config.max_hops(),
            timeout_ms: config.timeout_ms(),
            max_routes: config.max_routes(),
            connector_tokens,
            liquidity_scope: config.liquidity_scope(),
            exclude_protocols: config
                .exclude_protocols()
                .map(<[String]>::to_vec)
                .unwrap_or_default(),
            algorithm_exclude_protocols: config
                .algorithm_exclude_protocols()
                .map(<[String]>::to_vec)
                .unwrap_or_default(),
            post_processors: config.post_processors().to_vec(),
        });
        Ok(self)
    }

    /// Builds the market stores and the services that keep them current, without starting them.
    ///
    /// Takes the settings it consumes out of the builder, which the caller no longer reads.
    fn assemble_market(
        &mut self,
        grantor: Option<Grantor>,
    ) -> Result<(MarketStores, MarketServices), SolverBuildError> {
        let pyth_report = LatestPythReport::default();
        // Only a deployment that signs grants quotes the pools whose policy needs a report.
        let pyth_report_feed = grantor
            .as_ref()
            .and_then(|_| PythReportFeed::from_env(pyth_report.clone()));
        let market_data = MarketData::new(Arc::new(RwLock::new(
            MarketState::new()
                .with_grantor(grantor)
                .with_pyth_report(pyth_report.clone()),
        )));

        let tycho_feed_config = TychoFeedConfig::new(
            std::mem::take(&mut self.tycho_url),
            self.chain,
            self.tycho_api_key.take(),
            self.tycho_use_tls,
            std::mem::take(&mut self.protocols),
            self.min_tvl,
        )
        .tvl_buffer_ratio(self.tvl_buffer_ratio)
        .reconnect_delay(self.reconnect_delay)
        .min_token_quality(self.min_token_quality)
        .traded_n_days_ago(self.traded_n_days_ago)
        .blocklisted_components(std::mem::take(&mut self.blocklisted_components))
        .partial_blocks(self.partial_blocks)
        .pamm_simulation_overrides(self.pamm_simulation_overrides)
        .max_sync_lag(self.max_sync_lag)
        .aggregate_rfqs(self.aggregate_rfqs)
        .external_liquidity(std::mem::take(&mut self.external_liquidity));

        let nexus_url = self.nexus_url.take();
        let tycho_feed_config = match &nexus_url {
            Some(url) => tycho_feed_config.nexus_url(url.clone()),
            None => tycho_feed_config,
        };
        let tycho_feed_config = match self.tycho_subscription_buffer_size {
            Some(size) => tycho_feed_config.subscription_buffer_size(size),
            None => tycho_feed_config,
        };

        let ethereum_client = EthereumRpcClient::new(self.rpc_url.as_str())
            .map_err(|e| SolverBuildError::RpcClient(e.to_string()))?;

        let gas_price_fetcher =
            GasPriceFetcher::new(ethereum_client, market_data.clone(), self.gas_refresh_interval);

        let tycho_feed = TychoFeed::new(tycho_feed_config, market_data.clone());
        let market_event_tx = tycho_feed.event_sender();

        let mut computation_config = ComputationManagerConfig::new()
            .with_chain_gas_token(&self.chain)
            .map_err(|_| SolverBuildError::GasToken)?
            .with_max_hop(self.pricing_max_hops);
        if let Some(max_tokens) = self.pricing_max_tokens_per_pass {
            computation_config = computation_config.with_pricing_max_tokens_per_pass(max_tokens);
        }
        if let Some(interval) = self.pricing_min_pass_interval {
            computation_config = computation_config.with_pricing_min_pass_interval(interval);
        }
        if let Some(url) = &nexus_url {
            let client = NexusClient::new(url)
                .map_err(|e| SolverBuildError::ComputationManager(e.to_string()))?;
            computation_config = computation_config
                .with_nexus_client(client, &self.chain)
                .map_err(|e| SolverBuildError::ComputationManager(e.to_string()))?;
        }
        // ComputationManager::new returns a broadcast receiver that we don't need here —
        // workers subscribe via computation_manager.event_sender() below.
        let (mut computation_manager, _) =
            ComputationManager::new(computation_config, market_data.clone())
                .map_err(|e| SolverBuildError::ComputationManager(e.to_string()))?;
        for computation in std::mem::take(&mut self.computations) {
            computation_manager
                .register_boxed(computation)
                .map_err(|e| SolverBuildError::ComputationManager(e.to_string()))?;
        }

        let derived_data: SharedDerivedDataRef = computation_manager.store();
        let derived_event_tx = computation_manager.event_sender();

        // Subscribe event channels before spawning (one for the computation manager + one per
        // worker pool)
        let computation_event_rx = tycho_feed.subscribe();
        let metrics_sampler =
            MetricsSampler::new(market_data.clone(), defaults::METRICS_SAMPLE_INTERVAL);

        let stores = MarketStores {
            market_data,
            derived_data,
            market_event_tx,
            derived_event_tx,
            pyth_report,
        };
        let services = MarketServices {
            tycho_feed,
            gas_price_fetcher,
            computation_manager,
            computation_event_rx,
            metrics_sampler,
            pyth_report_feed,
        };
        Ok((stores, services))
    }

    /// Constructs all components shared between [`build`](Self::build) and
    /// [`build_with_pending`](Self::build_with_pending).
    fn assemble_components(mut self) -> Result<BuiltComponents, SolverBuildError> {
        if self.pools.is_empty() {
            return Err(SolverBuildError::NoPools);
        }

        // Exclusive-access worker pools only serve requests granted access, so a deployment made
        // entirely of them would allocate no worker pool at all to everyone else. Caught here
        // rather than per request: it is a configuration mistake, not a runtime condition.
        if self
            .pools
            .iter()
            .all(|p| p.liquidity_scope() == Some(LiquidityScope::IncludeExclusive))
        {
            return Err(SolverBuildError::NoPublicPool);
        }

        // Warned rather than refused: the shipped worker_pools.toml carries a budget above the
        // service's router default, so refusing here would stop a deployment that works today.
        for (name, timeout) in pools_over_router_timeout(
            self.pools
                .iter()
                .map(|pool| (pool.name(), pool.timeout())),
            self.router_timeout,
        ) {
            tracing::warn!(
                pool = name,
                pool_timeout_ms = timeout.as_millis() as u64,
                router_timeout_ms = self.router_timeout.as_millis() as u64,
                "worker pool solve budget is longer than the router deadline; the router stops \
                 waiting first, so the extra budget is only reachable for a request that raises \
                 its own timeout_ms"
            );
        }

        // Add built-in providers if none were explicitly registered.
        if self.price_providers.is_empty() {
            self = self.add_default_price_providers();
        }

        let encoder = match self.encoder.take() {
            Some(enc) => enc,
            None => {
                let registry = SwapEncoderRegistry::new(self.chain)
                    .add_default_encoders(None)
                    .map_err(|e| SolverBuildError::Encoder(e.to_string()))?;
                Encoder::new(self.chain, registry)
                    .map_err(|e| SolverBuildError::Encoder(e.to_string()))?
            }
        };
        let encoder = match self.calldata_watermark.take() {
            Some(watermark) => encoder.with_calldata_watermark(watermark),
            None => encoder,
        };
        let encoder = match self.jit_router_address.take() {
            Some(jit_router) => encoder
                .with_jit_router(jit_router)
                .map_err(|e| SolverBuildError::Encoder(e.to_string()))?,
            None => encoder,
        };

        // The market builds a dual pool's exclusive view only when this encoder can sign for it.
        let (stores, services) = self.assemble_market(encoder.grantor())?;

        let mut solver_pool_handles: Vec<SolverPoolHandle> = Vec::new();
        let mut worker_pools: Vec<WorkerPool> = Vec::new();

        let pools = std::mem::take(&mut self.pools);

        for pool_entry in pools {
            let pool_event_rx = stores.market_event_tx.subscribe();
            let derived_rx = stores.derived_event_tx.subscribe();

            let pool_scope = pool_entry
                .liquidity_scope()
                .unwrap_or_default();

            let (worker_pool, task_handle) = match pool_entry {
                PoolEntry::BuiltIn {
                    name,
                    algorithm,
                    num_workers,
                    task_queue_capacity,
                    min_hops,
                    max_hops,
                    timeout_ms,
                    max_routes,
                    connector_tokens,
                    liquidity_scope: _,
                    exclude_protocols,
                    algorithm_exclude_protocols,
                    post_processors,
                } => {
                    let mut algo_cfg = AlgorithmConfig::new(
                        min_hops,
                        max_hops,
                        Duration::from_millis(timeout_ms),
                        max_routes,
                    )?;
                    if let Some(tokens) = connector_tokens {
                        algo_cfg = algo_cfg.with_connector_tokens(tokens);
                    }
                    let factories = self
                        .post_processors
                        .resolve(&name, &post_processors)?;
                    check_post_processor_order(&name, &post_processors)?;
                    let named = WorkerPoolBuilder::new()
                        .name(name)
                        .algorithm_config(algo_cfg)
                        .num_workers(num_workers)
                        .task_queue_capacity(task_queue_capacity)
                        .liquidity_scope(pool_scope)
                        .exclude_protocols(exclude_protocols)
                        .algorithm_exclude_protocols(algorithm_exclude_protocols)
                        .post_processor_factories(factories);
                    let builder = self
                        .algorithms
                        .configure(&algorithm, named)?;
                    builder.build(
                        stores.market_data.clone(),
                        Arc::clone(&stores.derived_data),
                        pool_event_rx,
                        derived_rx,
                    )?
                }
                PoolEntry::Custom(custom) => {
                    let algo_cfg = AlgorithmConfig::new(
                        custom.min_hops,
                        custom.max_hops,
                        Duration::from_millis(custom.timeout_ms),
                        custom.max_routes,
                    )?;
                    let builder = WorkerPoolBuilder::new()
                        .name(custom.name)
                        .algorithm_config(algo_cfg)
                        .num_workers(custom.num_workers)
                        .task_queue_capacity(custom.task_queue_capacity)
                        .liquidity_scope(pool_scope);
                    let builder = (custom.configure)(builder);
                    builder.build(
                        stores.market_data.clone(),
                        Arc::clone(&stores.derived_data),
                        pool_event_rx,
                        derived_rx,
                    )?
                }
            };

            solver_pool_handles.push(
                SolverPoolHandle::new(worker_pool.name(), task_handle)
                    .with_liquidity_scope(pool_scope)
                    .with_supports_required_tokens(worker_pool.supports_required_tokens()),
            );
            worker_pools.push(worker_pool);
        }

        let chain = self.chain;
        let router_address = encoder.router_address().cloned();
        let router_fees = encoder.router_fees();

        let router_fee_fetcher = match &router_address {
            Some(addr) => Some(
                RouterFeeFetcher::new(
                    self.rpc_url.as_str(),
                    addr,
                    router_fees.clone(),
                    defaults::ROUTER_FEE_REFRESH_INTERVAL,
                )
                .map_err(|e| SolverBuildError::RouterFeeFetcher(e.to_string()))?,
            ),
            None => {
                tracing::warn!(
                    %chain,
                    "no Tycho router for this chain; running quote-only (encoding disabled)"
                );
                None
            }
        };

        let quote_simulator = if self.simulation_enabled {
            Some(
                QuoteSimulator::new(
                    self.rpc_url.as_str(),
                    chain,
                    defaults::SIMULATION_REQUEST_TIMEOUT,
                    self.simulation_block,
                )
                .map_err(|error| SolverBuildError::QuoteSimulator(error.to_string()))?,
            )
        } else {
            None
        };

        // Only start price providers when the guard is enabled.
        // When disabled, per-request attempts to enable the guard return an error.
        let mut router_config = WorkerPoolRouterConfig::default()
            .with_timeout(self.router_timeout)
            .with_min_responses(self.router_min_responses)
            .with_encoding_retry_budget(self.encoding_retry_budget);
        if let Some(max_transaction_gas) = self.max_transaction_gas {
            router_config = router_config.with_max_transaction_gas(max_transaction_gas);
        }
        let mut router = WorkerPoolRouter::new(solver_pool_handles, router_config, encoder)
            .with_derived_data(Arc::clone(&stores.derived_data))
            .with_pyth_report(stores.pyth_report.clone());
        if let Some(simulator) = quote_simulator {
            router = router.with_simulator(simulator);
        }

        if self.price_guard_enabled {
            let mut registry = PriceProviderRegistry::new();
            let mut worker_handles = Vec::new();
            for mut provider in self.price_providers {
                worker_handles.push(provider.start(stores.market_data.clone()));
                registry = registry.register(provider);
            }
            let price_guard = PriceGuard::new(registry, worker_handles);
            router = router.with_price_guard(price_guard);
        }

        Ok(BuiltComponents {
            stores,
            services,
            router_fee_fetcher,
            router,
            worker_pools,
            router_fees,
            chain,
            router_address,
            pending_indexers: self.pending_indexers,
        })
    }

    /// Assembles and starts all solver components.
    ///
    /// # Errors
    ///
    /// Returns [`SolverBuildError`] if any component fails to initialize.
    pub fn build(self) -> Result<Solver, SolverBuildError> {
        let components = self.assemble_components()?;
        Ok(Self::spawn_tasks(components, |tycho_feed, _pending_indexers| tycho_feed.run()))
    }

    /// Starts only the market: the Tycho feed, the gas price fetcher and the derived-data
    /// computations, with no worker pools, encoder or router.
    ///
    /// It uses the same settings as [`build`](Self::build): the Tycho connection, protocols, TVL
    /// floor, blocklist, the nexus URL for shared price levels, the pricing limits and the
    /// registered computations. Worker pool, encoder, simulation and price guard
    /// settings have no effect. Call it inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns [`SolverBuildError`] if the RPC client, the computation manager or the gas token
    /// cannot be set up.
    pub fn build_market(mut self) -> Result<MarketFeed, SolverBuildError> {
        let (stores, services) = self.assemble_market(None)?;
        let MarketStores {
            market_data,
            derived_data,
            market_event_tx,
            derived_event_tx,
            pyth_report: _,
        } = stores;
        let tasks = services.start(TychoFeed::run);
        Ok(MarketFeed {
            market_data,
            derived_data,
            market_event_tx,
            derived_event_tx,
            tasks,
            chain: self.chain,
        })
    }

    /// Assembles and starts all solver components, also returning a [`PendingBlockProcessor`]
    /// for ephemeral bundle simulation against the live Tycho market state.
    ///
    /// Identical to [`build`](Self::build) except the feed task runs via
    /// `TychoFeed::run_with_pending`. The `PendingBlockProcessor` is delivered after
    /// token loading, before the first block is processed.
    ///
    /// # Errors
    ///
    /// Returns [`SolverBuildError`] if any component fails to initialize or the pending
    /// channel closes before delivering the processor (e.g. token loading failed).
    pub async fn build_with_pending(
        self,
    ) -> Result<(Solver, PendingBlockProcessor), SolverBuildError> {
        let (pending_tx, pending_rx) = oneshot::channel::<Result<PendingBlockProcessor, String>>();
        let solver = self.build_with_feed_setup(PendingFeedSetup::new(pending_tx))?;
        let pending = pending_rx
            .await
            .map_err(|_| SolverBuildError::PendingChannelClosed)?
            .map_err(SolverBuildError::FeedSetup)?;
        Ok((solver, pending))
    }

    /// Assembles and starts all solver components, returning the [`PendingBlockProcessor`] of
    /// [`build_with_pending`](Self::build_with_pending) together with a [`BlockStepController`]
    /// that decides when each buffered block is released for processing.
    ///
    /// Intended for deterministic testing against pending state: hold the feed one block behind
    /// the chain with [`BlockStepController::peek_next_block`], overlay the block that really
    /// came next through the processor, then call [`BlockStepController::trigger_next_block`]
    /// to advance. Dropping the controller lets blocks flow freely until the stream ends.
    ///
    /// Only valid when at least one Tycho-streamed protocol is configured.
    ///
    /// # Errors
    ///
    /// Returns [`SolverBuildError`] if any component fails to initialize, no protocol is
    /// Tycho-streamed, or either handshake channel closes before its handle is delivered.
    #[cfg(feature = "experimental")]
    pub async fn build_with_pending_and_step_controller(
        self,
    ) -> Result<(Solver, PendingBlockProcessor, BlockStepController), SolverBuildError> {
        let (pending_tx, pending_rx) = oneshot::channel::<Result<PendingBlockProcessor, String>>();
        let (controller_tx, controller_rx) =
            oneshot::channel::<Result<BlockStepController, String>>();
        let solver = self.build_with_feed_setup(PendingFeedSetup::new_with_step_controller(
            pending_tx,
            controller_tx,
        ))?;
        let pending = pending_rx
            .await
            .map_err(|_| SolverBuildError::PendingChannelClosed)?
            .map_err(SolverBuildError::FeedSetup)?;
        let controller = controller_rx
            .await
            .map_err(|_| SolverBuildError::StepControllerChannelClosed)?
            .map_err(SolverBuildError::FeedSetup)?;
        Ok((solver, pending, controller))
    }

    /// [`build_with_pending_and_step_controller`](Self::build_with_pending_and_step_controller)
    /// for a caller that steps blocks but never overlays pending state; the processor is
    /// dropped.
    ///
    /// # Errors
    ///
    /// As [`build_with_pending_and_step_controller`](Self::build_with_pending_and_step_controller).
    #[cfg(feature = "experimental")]
    pub async fn build_with_step_controller(
        self,
    ) -> Result<(Solver, BlockStepController), SolverBuildError> {
        let (solver, _pending, controller) = self
            .build_with_pending_and_step_controller()
            .await?;
        Ok((solver, controller))
    }

    fn build_with_feed_setup(self, setup: PendingFeedSetup) -> Result<Solver, SolverBuildError> {
        let components = self.assemble_components()?;
        Ok(Self::spawn_tasks(components, move |tycho_feed, pending_indexers| {
            tycho_feed.run_with_pending(setup, pending_indexers)
        }))
    }

    /// Spawns every background task and hands back the running [`Solver`].
    ///
    /// `run_feed` chooses how the Tycho feed runs; everything else is the same for every build
    /// path.
    fn spawn_tasks<F, Fut>(components: BuiltComponents, run_feed: F) -> Solver
    where
        F: FnOnce(TychoFeed, Vec<(String, Box<dyn TxDeltaIndexer>)>) -> Fut,
        Fut: Future<Output = Result<(), DataFeedError>> + Send + 'static,
    {
        let BuiltComponents {
            stores:
                MarketStores {
                    market_data,
                    derived_data,
                    market_event_tx,
                    derived_event_tx: _,
                    pyth_report: _,
                },
            services,
            router_fee_fetcher,
            router,
            worker_pools,
            router_fees,
            chain,
            router_address,
            pending_indexers,
        } = components;

        let MarketTasks {
            feed_handle,
            gas_price_handle,
            metrics_sampler_handle,
            pyth_report_handle,
            computation_handle,
            computation_shutdown_tx,
        } = services.start(|tycho_feed| run_feed(tycho_feed, pending_indexers));
        let router_fee_handle = match router_fee_fetcher {
            Some(fetcher) => tokio::spawn(async move { fetcher.run().await }),
            None => tokio::spawn(async {}),
        };

        Solver {
            router,
            worker_pools,
            market_data,
            derived_data,
            router_fees,
            feed_handle,
            gas_price_handle,
            metrics_sampler_handle,
            pyth_report_handle,
            router_fee_handle,
            computation_handle,
            computation_shutdown_tx,
            chain,
            router_address,
            market_event_tx,
        }
    }
} // impl FyndBuilder

/// The running market tasks, and the channel that stops the computation manager.
struct MarketTasks {
    feed_handle: JoinHandle<()>,
    gas_price_handle: JoinHandle<()>,
    metrics_sampler_handle: JoinHandle<()>,
    pyth_report_handle: JoinHandle<()>,
    computation_handle: JoinHandle<()>,
    computation_shutdown_tx: broadcast::Sender<()>,
}

impl MarketTasks {
    /// Signals the computation manager to stop, then aborts the other tasks.
    fn shutdown(self) {
        let _ = self.computation_shutdown_tx.send(());
        self.feed_handle.abort();
        self.gas_price_handle.abort();
        self.metrics_sampler_handle.abort();
        self.pyth_report_handle.abort();
    }
}

impl MarketServices {
    /// Spawns the Tycho feed, the gas price fetcher, the metrics sampler and the computation
    /// manager.
    ///
    /// `run_feed` chooses how the Tycho feed runs.
    fn start<F, Fut>(self, run_feed: F) -> MarketTasks
    where
        F: FnOnce(TychoFeed) -> Fut,
        Fut: Future<Output = Result<(), DataFeedError>> + Send + 'static,
    {
        let Self {
            tycho_feed,
            mut gas_price_fetcher,
            computation_manager,
            computation_event_rx,
            metrics_sampler,
            pyth_report_feed,
        } = self;
        let (computation_shutdown_tx, computation_shutdown_rx) = broadcast::channel(1);

        let feed = run_feed(tycho_feed);
        let feed_handle = tokio::spawn(async move {
            if let Err(e) = feed.await {
                metrics::counter!("tycho_feed_failures_total").increment(1);
                tracing::error!(error = %e, "tycho feed error");
            }
        });
        let gas_price_handle = tokio::spawn(async move {
            gas_price_fetcher.run().await;
        });
        let metrics_sampler_handle = tokio::spawn(async move { metrics_sampler.run().await });
        let pyth_report_handle = tokio::spawn(async move {
            if let Some(feed) = pyth_report_feed {
                feed.run().await;
            }
        });
        let computation_handle = tokio::spawn(async move {
            computation_manager
                .run(computation_event_rx, computation_shutdown_rx)
                .await;
        });
        MarketTasks {
            feed_handle,
            gas_price_handle,
            metrics_sampler_handle,
            pyth_report_handle,
            computation_handle,
            computation_shutdown_tx,
        }
    }
}

/// Waits until `market_data` holds a block and `derived_data` has completed a cycle, polling
/// every 500 ms.
async fn wait_for_market(
    market_data: &MarketData,
    derived_data: &SharedDerivedDataRef,
    timeout: Duration,
) -> Result<(), WaitReadyError> {
    const POLL_INTERVAL: Duration = Duration::from_millis(500);

    let deadline = tokio::time::Instant::now() + timeout;

    loop {
        let market_ready = market_data
            .read()
            .await
            .last_updated()
            .is_some();
        let derived_ready = derived_data
            .read()
            .await
            .derived_data_ready();

        if market_ready && derived_ready {
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            return Err(WaitReadyError { timeout_ms: timeout.as_millis() as u64 });
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// A running market with no solver on top, started by [`FyndBuilder::build_market`].
///
/// It holds the live Tycho market, the derived data computed from it (spot prices, depths, token
/// gas prices) and the tasks that keep both current. Dropping it leaves the tasks running; call
/// [`shutdown`](Self::shutdown) to stop them.
pub struct MarketFeed {
    market_data: MarketData,
    derived_data: SharedDerivedDataRef,
    market_event_tx: broadcast::Sender<MarketEvent>,
    derived_event_tx: broadcast::Sender<DerivedDataEvent>,
    tasks: MarketTasks,
    chain: Chain,
}

impl MarketFeed {
    /// Returns the chain this market is on.
    pub fn chain(&self) -> Chain {
        self.chain
    }

    /// Returns a clone of the shared market data reference.
    pub fn market_data(&self) -> MarketData {
        self.market_data.clone()
    }

    /// Returns a clone of the shared derived data reference.
    pub fn derived_data(&self) -> SharedDerivedDataRef {
        Arc::clone(&self.derived_data)
    }

    /// Returns a new receiver for the [`MarketEvent`]s of the Tycho feed.
    ///
    /// Each call returns an independent receiver. Receivers created after a block has been
    /// processed miss that block's event.
    pub fn subscribe_market_events(&self) -> broadcast::Receiver<MarketEvent> {
        self.market_event_tx.subscribe()
    }

    /// Returns a new receiver for the [`DerivedDataEvent`]s of the derived data computations.
    ///
    /// Each call returns an independent receiver. Receivers created after an event was sent miss
    /// it.
    pub fn subscribe_derived_events(&self) -> broadcast::Receiver<DerivedDataEvent> {
        self.derived_event_tx.subscribe()
    }

    /// Waits until the market holds a block and the derived data has completed one cycle.
    ///
    /// Polls every 500 ms.
    ///
    /// # Errors
    ///
    /// Returns [`WaitReadyError`] if `timeout` elapses first.
    pub async fn wait_until_ready(&self, timeout: Duration) -> Result<(), WaitReadyError> {
        wait_for_market(&self.market_data, &self.derived_data, timeout).await
    }

    /// Whether the Tycho feed task has ended, so that the market no longer updates.
    ///
    /// The feed ends when its connection fails for good. It logs the error and counts it in
    /// `tycho_feed_failures_total`.
    pub fn feed_has_ended(&self) -> bool {
        self.tasks.feed_handle.is_finished()
    }

    /// Signals the computation manager to stop, then aborts the background tasks.
    pub fn shutdown(self) {
        self.tasks.shutdown();
    }
}

/// A running solver assembled by [`FyndBuilder`].
pub struct Solver {
    router: WorkerPoolRouter,
    worker_pools: Vec<WorkerPool>,
    market_data: MarketData,
    derived_data: SharedDerivedDataRef,
    router_fees: SharedRouterFees,
    feed_handle: JoinHandle<()>,
    gas_price_handle: JoinHandle<()>,
    metrics_sampler_handle: JoinHandle<()>,
    pyth_report_handle: JoinHandle<()>,
    router_fee_handle: JoinHandle<()>,
    computation_handle: JoinHandle<()>,
    computation_shutdown_tx: broadcast::Sender<()>,
    chain: Chain,
    router_address: Option<Bytes>,
    market_event_tx: broadcast::Sender<MarketEvent>,
}

impl Solver {
    /// Returns a clone of the shared market data reference.
    pub fn market_data(&self) -> MarketData {
        self.market_data.clone()
    }

    /// Returns the Tycho Router contract address, or `None` on a quote-only chain.
    pub fn router_address(&self) -> Option<&Bytes> {
        self.router_address.as_ref()
    }

    /// Returns a clone of the shared derived data reference.
    pub fn derived_data(&self) -> SharedDerivedDataRef {
        Arc::clone(&self.derived_data)
    }

    /// Returns a new receiver for [`MarketEvent`]s broadcast by the Tycho feed.
    ///
    /// Each call returns an independent receiver. Events are broadcast on every block update.
    /// Receivers created after a block has been processed will miss that block's event.
    pub fn subscribe_market_events(&self) -> broadcast::Receiver<crate::feed::events::MarketEvent> {
        self.market_event_tx.subscribe()
    }

    /// Submits a [`QuoteRequest`] to the worker pools and returns the best [`Quote`].
    ///
    /// Grants `ExclusiveAccess::Granted`: a library embedder configures its own pools, so there
    /// is no untrusted caller to gate here. Access is decided at the HTTP boundary, where
    /// requests do come from untrusted callers.
    ///
    /// # Errors
    ///
    /// Returns [`SolveError`] if all worker pools fail or the router timeout elapses.
    pub async fn quote(&self, request: QuoteRequest) -> Result<Quote, SolveError> {
        self.router
            .quote(request, ExclusiveAccess::Granted)
            .await
    }

    /// Waits until the solver is ready to answer quotes.
    ///
    /// Ready means:
    /// - The Tycho feed has delivered at least one market snapshot.
    /// - The computation manager has completed at least one derived-data cycle (spot prices,
    ///   component depths, token gas prices).
    /// - Router fees have been loaded from the on-chain FeeCalculator at least once.
    ///
    /// The method polls every 500 ms and returns as soon as all conditions are
    /// met, or returns [`WaitReadyError`] if `timeout` elapses first.
    ///
    /// # Example
    ///
    /// ```ignore
    /// solver.wait_until_ready(Duration::from_secs(180)).await?;
    /// ```
    pub async fn wait_until_ready(&self, timeout: Duration) -> Result<(), WaitReadyError> {
        wait_for_market(&self.market_data, &self.derived_data, timeout).await
    }

    /// Build a Solver by replaying recorded market updates.
    ///
    /// Creates the full pipeline (feed -> derived data -> worker pools -> router)
    /// from pre-recorded data instead of a live Tycho connection. The returned
    /// Solver behaves identically to a live one — call [`wait_until_ready`](Self::wait_until_ready)
    /// then [`quote`](Self::quote).
    ///
    /// The solver registers components whose state failed to decode, but does not route through
    /// them.
    ///
    /// Requires the `test-utils` feature.
    #[cfg(feature = "test-utils")]
    pub async fn from_recording(
        chain: Chain,
        updates: Vec<tycho_simulation::protocol::models::Update>,
        pools: std::collections::HashMap<String, PoolConfig>,
        gas_price_wei: Option<num_bigint::BigUint>,
    ) -> Result<Self, SolverBuildError> {
        Self::from_recording_with(chain, updates, pools, gas_price_wei, &AlgorithmRegistry::new())
            .await
    }

    /// [`from_recording`](Self::from_recording), with algorithms the caller brought.
    ///
    /// A pool naming an algorithm in `algorithms` is served by it; every other pool falls back to
    /// the built-in of that name. This is what lets a benchmark or a profiler run an algorithm
    /// that lives outside this crate.
    ///
    /// # Errors
    ///
    /// The same as [`from_recording`](Self::from_recording).
    ///
    /// Requires the `test-utils` feature.
    #[cfg(feature = "test-utils")]
    pub async fn from_recording_with(
        chain: Chain,
        updates: Vec<tycho_simulation::protocol::models::Update>,
        pools: std::collections::HashMap<String, PoolConfig>,
        gas_price_wei: Option<num_bigint::BigUint>,
        algorithms: &AlgorithmRegistry,
    ) -> Result<Self, SolverBuildError> {
        if pools.is_empty() {
            return Err(SolverBuildError::NoPools);
        }
        if pools
            .values()
            .all(|pool| pool.liquidity_scope() == Some(LiquidityScope::IncludeExclusive))
        {
            return Err(SolverBuildError::NoPublicPool);
        }

        let market_data = MarketData::new_shared();

        // Replay updates through TychoFeed (stays pub(crate))
        let feed_config =
            TychoFeedConfig::new("ws://replay".to_string(), chain, None, false, vec![], 0.0);
        let feed = TychoFeed::new(feed_config, market_data.clone());
        let market_event_tx = feed.event_sender();
        let _feed_rx = feed.subscribe();

        for update in updates {
            feed.handle_tycho_message(update)
                .await
                .map_err(|e| SolverBuildError::Replay(e.to_string()))?;
        }

        // Inject gas price (recorded value or default 10 gwei)
        let gas_price = match gas_price_wei {
            Some(price) => price,
            None => {
                tracing::warn!("no recorded gas price, defaulting to 10 gwei");
                num_bigint::BigUint::from(10_000_000_000u64)
            }
        };
        let block_number = match market_data.read().await.last_updated() {
            Some(block) => block.number(),
            None => {
                tracing::warn!("no block number from replayed updates, defaulting to 0");
                0
            }
        };
        {
            let mut market = market_data.write().await;
            market.update_gas_price(BlockGasPrice {
                block_number,
                block_hash: Default::default(),
                block_timestamp: 0,
                pricing: GasPrice::Legacy { gas_price },
            });
        }

        let computation_config = ComputationManagerConfig::new()
            .with_chain_gas_token(&chain)
            .map_err(|_| SolverBuildError::GasToken)?
            .with_max_hop(defaults::PRICING_MAX_HOPS)
            // Replay tests assert exact priced-token counts against a deterministic recording, so
            // no bound on a pricing pass may apply: an effectively unbounded budget keeps a
            // starved CI machine from cutting a pass short, and unbounded token and sell-solve
            // caps keep a pass from deferring tokens to a later one that the replay never runs.
            .with_pricing_pass_budget(Duration::from_secs(24 * 60 * 60))
            .with_pricing_max_tokens_per_pass(usize::MAX)
            .with_pricing_max_sell_solves_per_pass(usize::MAX)
            .with_pricing_min_pass_interval(Duration::ZERO);
        let (computation_manager, _) =
            ComputationManager::new(computation_config, market_data.clone())
                .map_err(|e| SolverBuildError::ComputationManager(e.to_string()))?;

        let derived_data: SharedDerivedDataRef = computation_manager.store();
        let derived_event_tx = computation_manager.event_sender();

        let computation_event_rx = feed.subscribe();
        let (computation_shutdown_tx, computation_shutdown_rx) = broadcast::channel(1);

        let computation_handle = tokio::spawn(async move {
            computation_manager
                .run(computation_event_rx, computation_shutdown_rx)
                .await;
        });

        // Build worker pools BEFORE sending MarketUpdated
        let mut solver_pool_handles: Vec<SolverPoolHandle> = Vec::new();
        let mut worker_pools: Vec<WorkerPool> = Vec::new();
        let mut max_timeout_ms = 0u64;

        for (name, pool_cfg) in &pools {
            let mut algo_cfg = AlgorithmConfig::new(
                pool_cfg.min_hops(),
                pool_cfg.max_hops(),
                Duration::from_millis(pool_cfg.timeout_ms()),
                pool_cfg.max_routes(),
            )?;
            if let Some(tokens) = parse_connector_tokens(pool_cfg.connector_tokens())? {
                algo_cfg = algo_cfg.with_connector_tokens(tokens);
            }

            let pool_event_rx = feed.subscribe();
            let derived_rx = derived_event_tx.subscribe();

            let named = WorkerPoolBuilder::new()
                .name(name.clone())
                .algorithm_config(algo_cfg)
                .num_workers(pool_cfg.num_workers())
                .task_queue_capacity(pool_cfg.task_queue_capacity())
                .liquidity_scope(
                    pool_cfg
                        .liquidity_scope()
                        .unwrap_or_default(),
                );
            let (worker_pool, task_handle) = algorithms
                .configure(pool_cfg.algorithm(), named)?
                .build(market_data.clone(), Arc::clone(&derived_data), pool_event_rx, derived_rx)?;

            solver_pool_handles.push(
                SolverPoolHandle::new(worker_pool.name(), task_handle)
                    .with_supports_required_tokens(worker_pool.supports_required_tokens()),
            );
            max_timeout_ms = max_timeout_ms.max(pool_cfg.timeout_ms());
            worker_pools.push(worker_pool);
        }

        // Encoder + router
        let encoder = {
            let registry = SwapEncoderRegistry::new(chain)
                .add_default_encoders(None)
                .map_err(|e| SolverBuildError::Encoder(e.to_string()))?;
            Encoder::new(chain, registry).map_err(|e| SolverBuildError::Encoder(e.to_string()))?
        };

        let router_address = encoder.router_address().cloned();
        // Replay mode has no FeeCalculator to read; seed a zero-fee config at the standard
        // 8-decimal scale so the recording-based solver reports ready (integration tests do
        // not exercise encoding).
        let router_fees = encoder.router_fees();
        router_fees.set(crate::encoding::router_fees::RouterFees::new(
            100_000_000,
            0,
            0,
            rustc_hash::FxHashMap::default(),
        ));
        let router_config = WorkerPoolRouterConfig::default()
            .with_timeout(Duration::from_millis(max_timeout_ms.max(5000)))
            .with_min_responses(defaults::ROUTER_MIN_RESPONSES);
        let router = WorkerPoolRouter::new(solver_pool_handles, router_config, encoder)
            .with_derived_data(Arc::clone(&derived_data));

        // Trigger derived data computation
        let market_read = market_data.read().await;
        let added = market_read.component_topology();
        drop(market_read);

        if market_event_tx
            .send(MarketEvent::MarketUpdated {
                added_components: added,
                removed_components: vec![],
                updated_components: vec![],
            })
            .is_err()
        {
            tracing::warn!("no receivers for initial MarketUpdated broadcast");
        }

        // Dummy handles for feed/gas/metrics/router-fees (not running in replay mode). The market
        // event channel stays alive through the `market_event_tx` field on `Solver`.
        let feed_handle = tokio::spawn(futures::future::pending::<()>());
        let gas_price_handle = tokio::spawn(async { /* no-op */ });
        let metrics_sampler_handle = tokio::spawn(async { /* no-op */ });
        let pyth_report_handle = tokio::spawn(async { /* no-op */ });
        let router_fee_handle = tokio::spawn(async { /* no-op */ });

        Ok(Solver {
            router,
            worker_pools,
            market_data,
            derived_data,
            router_fees,
            feed_handle,
            gas_price_handle,
            metrics_sampler_handle,
            pyth_report_handle,
            router_fee_handle,
            computation_handle,
            computation_shutdown_tx,
            chain,
            router_address,
            market_event_tx,
        })
    }

    /// Signals all worker pools and the computation manager to stop, then aborts background tasks.
    pub fn shutdown(self) {
        let _ = self.computation_shutdown_tx.send(());
        for pool in self.worker_pools {
            pool.shutdown();
        }
        self.feed_handle.abort();
        self.gas_price_handle.abort();
        self.metrics_sampler_handle.abort();
        self.pyth_report_handle.abort();
        self.router_fee_handle.abort();
    }

    /// Consumes the solver into its raw parts for callers that add their own layer.
    pub fn into_parts(self) -> SolverParts {
        SolverParts {
            router: self.router,
            worker_pools: self.worker_pools,
            market_data: self.market_data,
            derived_data: self.derived_data,
            router_fees: self.router_fees,
            feed_handle: self.feed_handle,
            gas_price_handle: self.gas_price_handle,
            metrics_sampler_handle: self.metrics_sampler_handle,
            pyth_report_handle: self.pyth_report_handle,
            router_fee_handle: self.router_fee_handle,
            computation_handle: self.computation_handle,
            computation_shutdown_tx: self.computation_shutdown_tx,
            chain: self.chain,
            router_address: self.router_address,
        }
    }
}

/// Raw components of a [`Solver`], for callers adding their own layer (e.g., an HTTP server).
///
/// Obtained via [`Solver::into_parts`].
pub struct SolverParts {
    /// Routes quote requests across worker pools.
    router: WorkerPoolRouter,
    /// One [`WorkerPool`] per entry configured via [`FyndBuilder::add_pool`].
    worker_pools: Vec<WorkerPool>,
    /// Live market snapshot shared across all components.
    market_data: MarketData,
    /// Derived on-chain data (spot prices, depths, gas costs) shared across all components.
    derived_data: SharedDerivedDataRef,
    /// Router fee configuration, refreshed from chain by the router-fee fetcher.
    router_fees: SharedRouterFees,
    /// Background task running the Tycho market-data feed.
    feed_handle: JoinHandle<()>,
    /// Background task polling the RPC node for gas prices.
    gas_price_handle: JoinHandle<()>,
    /// Background task exporting per-protocol market metrics.
    metrics_sampler_handle: JoinHandle<()>,
    /// Background task streaming signed Pyth reports. Ends at once when no stream is configured.
    pyth_report_handle: JoinHandle<()>,
    /// Background task refreshing router fees from the on-chain FeeCalculator.
    router_fee_handle: JoinHandle<()>,
    /// Background task running the computation manager.
    computation_handle: JoinHandle<()>,
    /// Send a unit value on this channel to trigger a graceful computation-manager shutdown.
    computation_shutdown_tx: broadcast::Sender<()>,
    /// Chain this solver is configured for.
    chain: Chain,
    /// Address of the Tycho Router contract on this chain, or `None` on a quote-only chain.
    router_address: Option<Bytes>,
}

impl SolverParts {
    /// Returns the chain this solver is configured for.
    pub fn chain(&self) -> Chain {
        self.chain
    }

    /// Returns the Tycho Router contract address for this chain, or `None` on a quote-only chain.
    pub fn router_address(&self) -> Option<&Bytes> {
        self.router_address.as_ref()
    }

    /// Returns a reference to the worker pools.
    pub fn worker_pools(&self) -> &[WorkerPool] {
        &self.worker_pools
    }

    /// Returns a reference to the shared market data.
    pub fn market_data(&self) -> &MarketData {
        &self.market_data
    }

    /// Returns a reference to the shared derived data.
    pub fn derived_data(&self) -> &SharedDerivedDataRef {
        &self.derived_data
    }

    /// Returns a reference to the shared router fee configuration.
    pub fn router_fees(&self) -> &SharedRouterFees {
        &self.router_fees
    }

    /// Consumes the parts and returns the router.
    pub fn into_router(self) -> WorkerPoolRouter {
        self.router
    }

    /// Consumes the parts, returning all owned components.
    #[allow(clippy::type_complexity)]
    pub fn into_components(
        self,
    ) -> (
        WorkerPoolRouter,
        Vec<WorkerPool>,
        MarketData,
        SharedDerivedDataRef,
        JoinHandle<()>,
        JoinHandle<()>,
        JoinHandle<()>,
        JoinHandle<()>,
        JoinHandle<()>,
        JoinHandle<()>,
        broadcast::Sender<()>,
    ) {
        (
            self.router,
            self.worker_pools,
            self.market_data,
            self.derived_data,
            self.feed_handle,
            self.gas_price_handle,
            self.metrics_sampler_handle,
            self.pyth_report_handle,
            self.router_fee_handle,
            self.computation_handle,
            self.computation_shutdown_tx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unscoped pool resolves to `PublicOnly` — exclusive components are filtered out unless
    /// a pool explicitly opts in with `IncludeExclusive`.
    #[test]
    fn test_unscoped_pool_resolves_to_public_only() {
        let config = PoolConfig::new("most_liquid");
        assert_eq!(config.liquidity_scope(), None);
        assert_eq!(
            config
                .liquidity_scope()
                .unwrap_or_default(),
            LiquidityScope::PublicOnly
        );
    }

    /// A deployment of nothing but exclusive-access pools would serve requests without access
    /// from no pool at all.
    #[test]
    fn test_build_all_exclusive_pools() {
        let config =
            PoolConfig::new("most_liquid").with_liquidity_scope(LiquidityScope::IncludeExclusive);
        let result = FyndBuilder::new(
            Chain::Ethereum,
            "wss://example.invalid",
            "https://example.invalid",
            vec!["uniswap_v2".to_string()],
            100.0,
        )
        .add_pool("exclusive", &config)
        .expect("add_pool should accept the config")
        .build();

        assert!(matches!(result, Err(SolverBuildError::NoPublicPool)));
    }

    fn market_builder(rpc_url: &str) -> FyndBuilder {
        FyndBuilder::new(
            Chain::Ethereum,
            "wss://example.invalid",
            rpc_url,
            vec!["uniswap_v2".to_string()],
            100.0,
        )
    }

    /// The market starts without any worker pool, and reports not ready until a block arrives.
    #[tokio::test]
    async fn test_build_market_without_pools() {
        let market = market_builder("https://example.invalid")
            .build_market()
            .expect("a market needs no worker pool");

        let ready = market
            .wait_until_ready(Duration::from_millis(20))
            .await;
        let mut events = market.subscribe_market_events();

        assert!(ready.is_err(), "no block has arrived");
        assert!(events.try_recv().is_err());
        assert_eq!(market.chain(), Chain::Ethereum);
        assert!(market
            .market_data()
            .read()
            .await
            .last_updated()
            .is_none());
        market.shutdown();
    }

    #[tokio::test]
    async fn test_build_market_invalid_rpc_url() {
        let Err(error) = market_builder("not a url").build_market() else {
            panic!("an invalid RPC URL must not build");
        };

        assert!(matches!(error, SolverBuildError::RpcClient(_)), "got: {error:?}");
    }

    #[tokio::test]
    async fn test_build_market_invalid_nexus_url() {
        let Err(error) = market_builder("https://example.invalid")
            .nexus_url("shared:3000")
            .build_market()
        else {
            panic!("a nexus URL without a scheme must not build");
        };

        assert!(matches!(error, SolverBuildError::ComputationManager(_)), "got: {error:?}");
        assert!(
            error
                .to_string()
                .contains("http:// or https://"),
            "got: {error}"
        );
    }

    /// A pool budget above the router deadline cannot take effect for a request that does not
    /// raise its own `timeout_ms`: the router stops waiting first.
    #[test]
    fn test_pools_over_router_timeout_names_the_offenders() {
        let over = pools_over_router_timeout(
            [("deep", Duration::from_millis(1000)), ("shallow", Duration::from_millis(50))],
            Duration::from_millis(100),
        );
        assert_eq!(over, vec![("deep", Duration::from_millis(1000))]);
    }

    /// A budget equal to the router deadline is honoured in full, so it is not reported.
    #[test]
    fn test_pool_budget_equal_to_the_router_timeout_is_not_reported() {
        let over = pools_over_router_timeout(
            [("exact", Duration::from_millis(100))],
            Duration::from_millis(100),
        );
        assert!(over.is_empty());
    }

    #[test]
    fn test_pool_config_with_post_processors() {
        let config = PoolConfig::new("most_liquid")
            .with_post_processors(vec!["a".to_string(), "b".to_string()]);

        assert_eq!(config.post_processors(), ["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn test_pool_config_default_post_processors() {
        assert!(PoolConfig::new("most_liquid")
            .post_processors()
            .is_empty());
    }

    /// A misspelled name has to stop the build, not the first quote that reaches the pool.
    #[tokio::test]
    async fn test_build_unregistered_post_processor() {
        let config = PoolConfig::new("most_liquid").with_post_processors(vec!["rfq".to_string()]);
        let result = FyndBuilder::new(
            Chain::Ethereum,
            "wss://example.invalid",
            "https://example.invalid",
            vec!["uniswap_v2".to_string()],
            100.0,
        )
        .add_pool("pool", &config)
        .expect("add_pool should accept the config")
        .build();

        let Err(error) = result else {
            panic!("a pool listing an unregistered post-processor must not build");
        };
        assert!(
            matches!(error, SolverBuildError::UnknownPostProcessor(_)),
            "expected UnknownPostProcessor, got: {error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("pool 'pool'") &&
                error.to_string().contains("'rfq'"),
            "expected the error to name the pool and the unregistered post-processor 'rfq', \
             got: {error}"
        );
    }

    /// Arc's native gas asset sits at the zero address, with 18 decimals; its routable ERC-20 at
    /// `0x3600…` has 6, and the two share one balance. The router cannot settle the native side
    /// yet, so an order for the zero address is rejected as an unsupported native token. The
    /// routable token's own quote charges gas at the native scale.
    #[cfg(feature = "test-utils")]
    #[tokio::test]
    async fn test_arc_native_address_quote() {
        use std::collections::HashMap;

        use num_bigint::BigUint;
        use tycho_simulation::{
            protocol::models::{ProtocolComponent, Update},
            tycho_client::feed::{BlockHeader, SynchronizerState},
            tycho_common::{models::token::Token, simulation::protocol_sim::ProtocolSim},
        };

        use crate::{
            algorithm::test_utils::{token, MockProtocolSim},
            types::{constants::gas_token, Order, OrderSide, QuoteOptions, QuoteStatus},
        };

        let usdc = Token {
            address: gas_token(&Chain::Arc).unwrap(),
            decimals: 6,
            chain: Chain::Arc,
            ..token(0x01, "USDC")
        };
        let other = Token { chain: Chain::Arc, ..token(0x02, "X") };
        let component_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let component = ProtocolComponent::new(
            Bytes::from(component_id.as_str()),
            "uniswap_v2".to_string(),
            "uniswap_v2_pool".to_string(),
            Chain::Arc,
            vec![usdc.clone(), other.clone()],
            vec![],
            HashMap::new(),
            Bytes::default(),
            chrono::NaiveDateTime::default(),
        );
        let state: Box<dyn ProtocolSim> = Box::new(MockProtocolSim::new(2.0).with_gas(50_000));
        let update = Update::new(
            1,
            HashMap::from([(component_id.clone(), state)]),
            HashMap::from([(component_id, component)]),
        )
        .set_sync_states(HashMap::from([(
            "uniswap_v2".to_string(),
            SynchronizerState::Ready(BlockHeader { number: 1, ..Default::default() }),
        )]));
        let pools = HashMap::from([("most_liquid".to_string(), PoolConfig::new("most_liquid"))]);
        let solver =
            Solver::from_recording(Chain::Arc, vec![update], pools, Some(BigUint::from(1u8)))
                .await
                .expect("an Arc market should build");
        solver
            .wait_until_ready(Duration::from_secs(30))
            .await
            .expect("solver should become ready");
        let quote_one = |token_in: &Address, amount: u64| {
            let order = Order::new(
                token_in.clone(),
                other.address.clone(),
                BigUint::from(amount),
                OrderSide::Sell,
                Address::zero(20),
            );
            solver.quote(QuoteRequest::new(vec![order], QuoteOptions::default()))
        };

        let native = quote_one(&Address::zero(20), 1_000_000).await;
        let routable = quote_one(&usdc.address, 1_000_000)
            .await
            .unwrap();

        assert_eq!(
            native
                .as_ref()
                .err()
                .map(|error| error.label()),
            Some("unsupported_native_token")
        );
        let routable = &routable.orders()[0];
        assert_eq!(routable.status(), QuoteStatus::Success);
        // One USDC buys 0.5 X (5 * 10^17 raw units), so X is priced at 0.5 raw units per native
        // raw unit, and 50_000 gas at 1 wei costs 25_000. Unscaled, it would cost 2.5 * 10^16.
        assert_eq!(routable.amount_out(), &BigUint::from(500_000_000_000_000_000u64));
        assert_eq!(routable.amount_out() - routable.amount_out_net_gas(), BigUint::from(25_000u32));
    }
}
