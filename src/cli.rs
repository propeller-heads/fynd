use std::{num::NonZeroU64, path::PathBuf};

use clap::Parser;
use fynd_rpc::config::defaults;
use tycho_simulation::tycho_core::Bytes;

#[cfg(feature = "metrics")]
pub(crate) const METRICS_PORT: u16 = 9898;

#[cfg(feature = "metrics")]
pub(crate) const METRICS_HOST: &str = "0.0.0.0";

use crate::commands::derive_connector_tokens::DeriveConnectorTokensArgs;

/// Fynd - High-performance DEX solver built on Tycho
///
/// Finds optimal swap routes across multiple protocols using real-time market data.
#[derive(Parser, PartialEq, Debug)]
#[command(name = "fynd", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// Available subcommands.
#[derive(clap::Subcommand, PartialEq, Debug)]
pub enum Commands {
    /// Run the solver HTTP server
    Serve(Box<ServeArgs>),
    /// Print the OpenAPI spec as JSON to stdout
    Openapi,
    /// Analyze live Tycho market data and suggest connector tokens for routing
    DeriveConnectorTokens(Box<DeriveConnectorTokensArgs>),
}

/// Arguments for the `serve` subcommand.
#[derive(clap::Args, PartialEq, Debug)]
pub struct ServeArgs {
    /// Target chain (e.g. Ethereum)
    #[arg(short, long, default_value = "Ethereum")]
    pub chain: String,

    /// HTTP host (e.g. 0.0.0.0)
    #[arg(long, default_value = defaults::HTTP_HOST, env)]
    pub http_host: String,

    /// HTTP port
    #[arg(long, default_value_t = defaults::HTTP_PORT, env)]
    pub http_port: u16,

    /// Tycho URL. Defaults to the Fynd endpoint for the selected chain.
    #[arg(long, env)]
    pub tycho_url: Option<String>,

    /// Tycho API key
    #[arg(long, env)]
    pub tycho_api_key: Option<String>,

    /// Number of delta messages buffered for each Tycho subscription. Unset keeps Tycho's
    /// native default.
    #[arg(long, env)]
    pub tycho_subscription_buffer_size: Option<usize>,

    /// How many seconds of block time a protocol Tycho reports as Delayed may lag behind the
    /// newest block any protocol reported as Ready before its pools are excluded from routing.
    /// A protocol Tycho reports as Stale is excluded until it catches up; one reported as Ended
    /// stays excluded.
    #[arg(long, default_value_t = defaults::MAX_SYNC_LAG.as_secs(), env)]
    pub max_sync_lag_secs: u64,

    /// How far from the gas token the token-pricing pass reaches, in hops. A token within this
    /// many hops gets a gas price; one beyond it is quoted gas-blind even when a worker pool's
    /// `max_hops` can route to it. Each extra hop widens the walk every pass makes. Unset keeps
    /// the built-in default.
    #[arg(long, env)]
    pub pricing_max_hops: Option<usize>,

    /// How many tokens one token-pricing pass may attempt. A pass ranks its candidates — the
    /// tokens a component arrival brought first, then the ones with no price and the ones a
    /// change points at, longest-unattempted first — and takes this many. Tokens it leaves out
    /// keep their previous price and rank first next time. Unset keeps the built-in default.
    #[arg(long, env)]
    pub pricing_max_tokens_per_pass: Option<usize>,

    /// How long, in milliseconds, after a token-pricing pass starts the next one may start. A
    /// block inside the interval serves the stored prices. A component that brings a token with
    /// no price runs a pass anyway, so a newly listed token is priced on the block it appears.
    /// Unset keeps the built-in default.
    #[arg(long, env)]
    pub pricing_min_pass_interval_ms: Option<u64>,

    /// Disable TLS for Tycho connection
    #[arg(long)]
    pub disable_tls: bool,

    /// Node RPC URL for the target chain. Defaults to a public endpoint if not set.
    #[arg(long, env)]
    pub rpc_url: Option<String>,

    /// List of protocols to index (comma-separated, e.g., uniswap_v2,uniswap_v3).
    /// If omitted, all on-chain protocols are fetched from Tycho RPC.
    /// Use "all_onchain" to fetch all on-chain protocols and combine with explicit entries,
    /// e.g., --protocols all_onchain,rfq:bebop.
    /// Prefix a protocol with "exclusive:" to also stream its exclusive pools,
    /// e.g., --protocols all_onchain,exclusive:ekubo_v3.
    /// Prefix a protocol with "exclude:" to drop it from the list,
    /// e.g., --protocols all_onchain,exclude:vm:fermiswap.
    /// Use "pricelevelstream:<venue>" to serve a pAMM from the Titan price level stream,
    /// e.g., --protocols all_onchain,exclude:vm:fermiswap,pricelevelstream:fermiswap.
    /// Use "fallback:rfq:metric" or "fallback:rfq:bebop" to execute that RFQ protocol through its
    /// fallback router (MetricFallbackRouter, BebopFallbackRouter),
    /// e.g., --protocols all_onchain,fallback:rfq:metric.
    #[arg(short, long, value_delimiter = ',', value_name = "PROTO1,PROTO2")]
    pub protocols: Vec<String>,

    /// Minimum TVL threshold in native token (e.g. ETH). Components below this threshold will be
    /// removed from the market data. Defaults to a chain-specific value if not set.
    #[arg(long)]
    pub min_tvl: Option<f64>,

    /// TVL buffer ratio.
    /// Used to avoid fluctuations caused by components hovering around a single threshold.
    /// Default is 1.1 (10% buffer). For example, if the minimum TVL is 10 ETH, components are
    /// added when TVL >= 10 ETH and removed when TVL drops below 10 / 1.1 ≈ 9.09 ETH.
    #[arg(long, default_value_t = defaults::TVL_BUFFER_RATIO)]
    pub tvl_buffer_ratio: f64,

    /// Minimum token quality filter.
    #[arg(long, default_value_t = defaults::MIN_TOKEN_QUALITY)]
    pub min_token_quality: i32,

    /// Only include tokens traded within this many days.
    #[arg(long, default_value_t = defaults::TRADED_N_DAYS_AGO)]
    pub traded_n_days_ago: u64,

    /// Gas price refresh interval in seconds
    #[arg(long, default_value_t = defaults::GAS_REFRESH_INTERVAL.as_secs())]
    pub gas_refresh_interval_secs: u64,

    /// Reconnect delay on connection failure in seconds
    #[arg(long, default_value_t = defaults::RECONNECT_DELAY.as_secs())]
    pub reconnect_delay_secs: u64,

    /// Worker router timeout in milliseconds
    #[arg(long, default_value_t = defaults::WORKER_ROUTER_TIMEOUT_MS)]
    pub worker_router_timeout_ms: u64,

    /// Minimum solver responses before early return (0 = wait for all)
    #[arg(long, default_value_t = defaults::ROUTER_MIN_RESPONSES)]
    pub worker_router_min_responses: usize,

    /// Milliseconds after the best candidates were encoded during which a failed encoding may
    /// still be retried on the next candidate (0 = no retries)
    #[arg(long, default_value_t = defaults::ENCODING_RETRY_BUDGET.as_millis() as u64)]
    pub encoding_retry_budget_ms: u64,

    /// Largest gas estimate a quote may be served with: every request's `max_gas` is capped at it,
    /// so a route that cannot fit in one transaction is never returned. Set it to the chain's
    /// per-transaction gas limit plus a margin, since gas estimates are rough. No cap when unset
    #[arg(long, env)]
    pub max_transaction_gas: Option<NonZeroU64>,

    /// Path to worker pools TOML config file
    #[arg(short, long, env, default_value = "worker_pools.toml")]
    pub worker_pools_config: PathBuf,

    /// Path to blocklist TOML config file. Components listed here are excluded from the
    /// Tycho stream.
    #[arg(long, env)]
    pub blocklist_config: Option<PathBuf>,

    /// Path to the custom-chains config (chains.yaml). Required to run a chain that Tycho does
    /// not know as a built-in. Uses the same file the indexer reads.
    #[arg(long, env = "TYCHO_CHAINS_CONFIG")]
    pub chains_config: Option<PathBuf>,

    /// Gas price staleness threshold in seconds. Health returns 503 when exceeded.
    /// Disabled by default.
    #[arg(long)]
    pub gas_price_stale_threshold_secs: Option<u64>,

    /// Enable partial block updates from the Tycho stream, on chains that have them.
    /// When enabled, component state updates arrive mid-block rather than only at finalization,
    /// reducing latency. Only applies to on-chain protocols.
    #[arg(long)]
    pub partial_blocks: bool,

    /// Stream each Bebop and Hashflow venue as one component instead of one per token pair.
    /// Metric, Native and Liquorice always stream per pair.
    #[arg(long, env)]
    pub aggregate_rfqs: bool,

    /// Read Bebop, Hashflow and Metric prices, and the spot prices, pool depths and token
    /// prices derived from the market, from Fynd Nexus instead of connecting to those venues
    /// and computing them, e.g. http://fynd-nexus:3000, the instance of this pod's chain. The
    /// instance must run the market (--tycho-url). Venue prices apply to the `rfq:` and
    /// `fallback:rfq:` entries in --protocols; Native and Liquorice always connect directly.
    #[arg(long, env)]
    pub nexus_url: Option<String>,

    /// Enable price guard validation against external price sources.
    /// Disabled by default.
    #[arg(long)]
    pub enable_price_guard: bool,

    /// Enable simulation of encoded quotes against the latest block.
    /// Disabled by default.
    #[arg(long)]
    pub enable_simulation: bool,

    /// Simulate each quote on the block that it was priced on, instead of the latest block.
    /// A node that does not have that block yet is asked again, for at most two block times.
    /// Disabled by default.
    #[arg(long)]
    pub simulate_on_quote_block: bool,

    /// Do not read Titan's quote stream, the second websocket that carries the account state Titan
    /// priced each pAMM quote on. pAMM swaps then carry no simulation overrides, and simulation
    /// runs their routes on chain state. Quoting is unaffected. Overrides are on by default.
    #[arg(long, env = "DISABLE_PAMM_SIMULATION_OVERRIDES")]
    pub disable_pamm_simulation_overrides: bool,

    /// Watermark appended to every encoded transaction's calldata (e.g. "fynd"), so on-chain
    /// observers can attribute router calls to this deployment. The EVM ignores calldata past
    /// the ABI-encoded arguments, so the watermark does not change execution. When unset, the
    /// calldata is stamped with `fynd/<version>` followed by a truncated SHA-256 of the Tycho
    /// API key when one is configured.
    #[arg(long, env)]
    pub calldata_watermark: Option<String>,

    /// Address of the chain's FyndJITRouter. A quote request that the authenticating proxy
    /// marks with `x-jit-router: true` is encoded to be sent there instead of to the Tycho
    /// router, with the same calldata. Unset by default: such requests then go to the Tycho
    /// router.
    #[arg(long, env)]
    pub jit_router_address: Option<Bytes>,

    /// URL of the hosted gateway fronting this instance. When set, a second Swagger UI is served
    /// at /docs/hosted/, describing the gateway's per-chain paths and API-key auth. When unset,
    /// only the self-hosted /docs/ is served.
    #[arg(long, env = "FYND_HOSTED_SWAGGER_URL")]
    pub hosted_swagger_url: Option<String>,

    /// Root URL of the collector every answered quote's record is posted to, in batches, on
    /// `<url>/v1/records`. When unset, no records are queued and none are sent.
    #[arg(long, env = "FYND_COLLECTOR_URL")]
    pub collector_url: Option<String>,

    /// Port for the Prometheus metrics HTTP server (requires `metrics` feature).
    #[cfg(feature = "metrics")]
    #[arg(long, default_value_t = METRICS_PORT, env)]
    pub metrics_port: u16,

    /// Host/address the Prometheus metrics HTTP server binds to (requires `metrics` feature).
    /// Defaults to all interfaces; set to `127.0.0.1` to expose metrics on loopback only.
    #[cfg(feature = "metrics")]
    #[arg(long, default_value = METRICS_HOST, env)]
    pub metrics_host: String,
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_arg_parsing() {
        let cli = Cli::try_parse_from(vec![
            "fynd",
            "serve",
            "--chain",
            "Ethereum",
            "--http-host",
            "127.0.0.1",
            "--http-port",
            "8080",
            "--tycho-api-key",
            "test-key",
            "--rpc-url",
            "https://rpc.example.com",
            "--tycho-url",
            "wss://custom.tycho.url",
            "--tycho-subscription-buffer-size",
            "1024",
            "--protocols",
            "uniswap_v2,uniswap_v3",
            "--min-tvl",
            "20.0",
            "--worker-pools-config",
            "new_worker_pools.toml",
            "--hosted-swagger-url",
            "https://gateway.example.com",
            "--collector-url",
            "http://collector.internal:8080",
        ])
        .expect("parse errored");

        let Commands::Serve(args) = cli.command else {
            panic!("expected Serve command");
        };
        assert_eq!(args.chain, "Ethereum");
        assert_eq!(args.http_host, "127.0.0.1");
        assert_eq!(args.http_port, 8080);
        assert_eq!(args.tycho_api_key, Some("test-key".to_string()));
        assert_eq!(args.rpc_url, Some("https://rpc.example.com".to_string()));
        assert_eq!(args.tycho_url, Some("wss://custom.tycho.url".to_string()));
        assert_eq!(args.tycho_subscription_buffer_size, Some(1024));
        assert_eq!(args.protocols, vec!["uniswap_v2", "uniswap_v3"]);
        assert_eq!(args.min_tvl, Some(20.0));
        assert_eq!(args.worker_pools_config, PathBuf::from("new_worker_pools.toml"));
        assert_eq!(args.blocklist_config, None);
        assert_eq!(args.hosted_swagger_url, Some("https://gateway.example.com".to_string()));
        assert_eq!(args.collector_url, Some("http://collector.internal:8080".to_string()));
    }

    #[test]
    fn test_arg_parsing_defaults() {
        let _env_lock = ENV_LOCK
            .lock()
            .expect("environment lock poisoned");
        // Clear ambient env vars so the test is deterministic regardless of the shell environment.
        std::env::remove_var("RPC_URL");
        std::env::remove_var("TYCHO_API_KEY");
        std::env::remove_var("TYCHO_SUBSCRIPTION_BUFFER_SIZE");
        std::env::remove_var("DISABLE_PAMM_SIMULATION_OVERRIDES");
        std::env::remove_var("MAX_SYNC_LAG_SECS");
        std::env::remove_var("TYCHO_URL");
        std::env::remove_var("HTTP_HOST");
        std::env::remove_var("HTTP_PORT");
        std::env::remove_var("FYND_HOSTED_SWAGGER_URL");
        let cli = Cli::try_parse_from(vec!["fynd", "serve"]).expect("parse errored");

        let Commands::Serve(args) = cli.command else {
            panic!("expected Serve command");
        };
        assert_eq!(args.chain, "Ethereum");
        assert_eq!(args.http_host, "0.0.0.0");
        assert_eq!(args.http_port, 3000);
        assert_eq!(args.tycho_api_key, None);
        assert_eq!(args.tycho_subscription_buffer_size, None);
        assert_eq!(args.rpc_url, None);
        assert_eq!(args.tycho_url, None);
        assert!(args.protocols.is_empty());
        assert_eq!(args.min_tvl, None);
        assert_eq!(args.tvl_buffer_ratio, 1.1);
        assert_eq!(args.max_sync_lag_secs, 15);
        assert_eq!(args.gas_refresh_interval_secs, 30);
        assert_eq!(args.reconnect_delay_secs, 5);
        assert_eq!(args.worker_router_timeout_ms, 100);
        assert_eq!(args.worker_router_min_responses, 0);
        assert_eq!(args.encoding_retry_budget_ms, 5);
        assert_eq!(args.max_transaction_gas, None);
        assert_eq!(args.blocklist_config, None);
        assert_eq!(args.hosted_swagger_url, None);
        assert_eq!(args.collector_url, None);
        assert!(!args.partial_blocks);
        assert!(!args.disable_pamm_simulation_overrides);
        #[cfg(feature = "metrics")]
        assert_eq!(args.metrics_port, METRICS_PORT);
    }

    #[test]
    fn test_parses_tycho_subscription_buffer_size_from_environment() {
        let _env_lock = ENV_LOCK
            .lock()
            .expect("environment lock poisoned");
        std::env::set_var("TYCHO_SUBSCRIPTION_BUFFER_SIZE", "1024");

        let cli = Cli::try_parse_from(vec!["fynd", "serve"]).expect("parse errored");
        let Commands::Serve(args) = cli.command else { panic!("expected Serve command") };

        std::env::remove_var("TYCHO_SUBSCRIPTION_BUFFER_SIZE");
        assert_eq!(args.tycho_subscription_buffer_size, Some(1024));
    }

    #[test]
    fn test_parses_max_sync_lag_secs_from_environment() {
        let _env_lock = ENV_LOCK
            .lock()
            .expect("environment lock poisoned");
        std::env::set_var("MAX_SYNC_LAG_SECS", "30");

        let cli = Cli::try_parse_from(vec!["fynd", "serve"]).expect("parse errored");
        let Commands::Serve(args) = cli.command else { panic!("expected Serve command") };

        std::env::remove_var("MAX_SYNC_LAG_SECS");
        assert_eq!(args.max_sync_lag_secs, 30);
    }

    /// `--max-transaction-gas` takes a gas amount above 0; 0 is refused.
    #[test]
    fn test_parses_max_transaction_gas() {
        let cli = Cli::try_parse_from(vec!["fynd", "serve", "--max-transaction-gas", "40000000"])
            .expect("parse errored");
        let Commands::Serve(args) = cli.command else {
            panic!("expected Serve command");
        };

        assert_eq!(args.max_transaction_gas, NonZeroU64::new(40_000_000));
        assert!(Cli::try_parse_from(vec!["fynd", "serve", "--max-transaction-gas", "0"]).is_err());
    }

    #[test]
    fn test_arg_parsing_default_worker_pools() {
        let cli = Cli::try_parse_from(vec!["fynd", "serve", "--tycho-api-key", "test-key"])
            .expect("parse errored");

        let Commands::Serve(args) = cli.command else {
            panic!("expected Serve command");
        };
        assert_eq!(args.worker_pools_config, PathBuf::from("worker_pools.toml"));
    }

    #[test]
    fn test_openapi_subcommand() {
        let cli = Cli::try_parse_from(vec!["fynd", "openapi"]).expect("parse errored");
        assert_eq!(cli.command, Commands::Openapi);
    }

    #[test]
    fn test_parses_calldata_watermark() {
        std::env::remove_var("CALLDATA_WATERMARK");
        let cli = Cli::try_parse_from(vec!["fynd", "serve", "--calldata-watermark", "fynd"])
            .expect("parse errored");
        let Commands::Serve(args) = cli.command else { panic!("expected serve") };
        assert_eq!(args.calldata_watermark, Some("fynd".to_string()));

        let cli = Cli::try_parse_from(vec!["fynd", "serve"]).expect("parse errored");
        let Commands::Serve(args) = cli.command else { panic!("expected serve") };
        assert_eq!(args.calldata_watermark, None);
    }

    #[test]
    fn parses_chains_config() {
        let cli = Cli::try_parse_from(vec!["fynd", "serve", "--chains-config", "chains.yaml"])
            .expect("parse errored");
        let Commands::Serve(args) = cli.command else { panic!("expected serve") };
        assert_eq!(args.chains_config, Some(PathBuf::from("chains.yaml")));
    }
}
