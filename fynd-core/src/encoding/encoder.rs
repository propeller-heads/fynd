use std::{sync::Arc, time::Instant};

use alloy::{
    primitives::{aliases::U48, keccak256, Address, Keccak256, U160, U256},
    sol_types::SolValue,
};
use futures::{StreamExt, TryStreamExt};
use num_bigint::BigUint;
use serde_json::Value;
use tycho_execution::encoding::{
    errors::EncodingError,
    evm::{
        approvals::permit2::{PermitDetails as SolPermitDetails, PermitSingle},
        encoder_builders::TychoRouterEncoderBuilder,
        get_router_address,
        swap_encoder::swap_encoder_registry::SwapEncoderRegistry,
        utils::{biguint_to_u256, bytes_to_address},
        ROUTER_ETH_ADDRESS,
    },
    models::{EncodedSolution, Solution, Swap, UserTransferType},
    tycho_encoder::TychoEncoder,
};
use tycho_simulation::tycho_common::{models::Chain, Bytes};

use crate::{
    encoding::{
        exclusive_swap::ExclusiveSwapSigner,
        hooks::SolutionHook,
        router_call::{RouterCall, RouterLayout},
        router_fees::{FeeRates, RouterFees, SharedRouterFees},
    },
    exclusive_protocol::{protocol_of, Grantor},
    exclusive_route::{is_exclusive_leg, upstream_fee_shares},
    fallback::user_data::fallback_user_data,
    types::quote::FallbackFloor,
    EncodingOptions, FeeBreakdown, OrderQuote, QuoteStatus, Route, SolveError, Transaction,
};

/// Canonical Permit2 contract address — identical on all EVM chains.
pub const PERMIT2_ADDRESS: &str = "0x000000000022D473030F116dDEE9F6B43aC78BA3";

/// How many quotes of one request encode at the same time.
///
/// Matches `tycho-execution`'s `MAX_ENCODING_THREADS`, which caps the same fan-out when it encodes
/// a batch itself. Encoding one quote per call takes that crate's single-item path, so the cap has
/// to be applied here. An encoding task blocks on the RFQ round trip and holds a thread of the
/// runtime's blocking pool for it, and that pool is shared with every other request.
const MAX_CONCURRENT_ENCODES: usize = 32;

/// One quote's solution, ready to encode, with the fee figures its router call carries.
#[derive(Debug)]
struct PreparedSolution {
    solution: Solution,
    fee_breakdown: FeeBreakdown,
    fee_rates: FeeRates,
}

/// Encodes solution into tycho compatible transactions.
///
/// # Fields
/// * `tycho_encoder` - Encoder created using the configured chain for encoding solutions into tycho
///   compatible transactions. `None` when the encoder is disabled (router-less / quote-only chain).
/// * `chain` - Chain to be used.
/// * `router_address` - Address of the Tycho Router contract on this chain, or `None` if Tycho has
///   no router deployed there — encoding is then unavailable and `encode()` fails clearly.
/// * `router_fees` - Router fee configuration, refreshed from chain by a background fetcher.
/// * `jit_router_address` - Address of the chain's `FyndJITRouter`, or `None` when the deployment
///   has none. It fronts the router with the same entrypoints, so a transaction sent to it carries
///   the same calldata.
#[derive(Clone)]
pub struct Encoder {
    tycho_encoder: Option<Arc<dyn TychoEncoder>>,
    chain: Chain,
    router_address: Option<Bytes>,
    jit_router_address: Option<Bytes>,
    router_fees: SharedRouterFees,
    /// Signs exclusive legs. `None` disables signing (no controller key configured).
    exclusive_swap_signer: Option<Arc<ExclusiveSwapSigner>>,
    /// Bytes appended to every encoded transaction's calldata to tag its origin. Trailing
    /// calldata beyond the ABI-encoded arguments is ignored by the EVM, so the tag is free of
    /// on-chain effect. `None` (the default) appends nothing. A request that carries its own
    /// watermark in [`EncodingOptions`] replaces this one.
    calldata_watermark: Option<Vec<u8>>,
}

/// Maps a successful quote onto an encodable solution, leaving `min_amount_out` equal to the
/// quoted output. That is the widest floor the router accepts; callers that emit calldata must
/// use `solution_from_quote` to supply the fee- and slippage-adjusted floor instead. The user
/// transfer type is not part of the quote either — callers apply it from their `EncodingOptions`
/// via `with_user_transfer_type`.
impl TryFrom<&OrderQuote> for Solution {
    type Error = SolveError;

    fn try_from(quote: &OrderQuote) -> Result<Self, Self::Error> {
        solution_from_quote(quote, quote.amount_out().clone(), None)
    }
}

/// Maps a successful quote onto an encodable solution with an explicit `min_amount_out`.
///
/// `min_amount_out` is the router's revert guardrail: it must be non-zero, and the router rejects
/// a value above `expected_amount_out` (the quoted output). With `max_signed_quote_shortfall_bps`,
/// encoding an RFQ swap fails when the maker signs further below its price levels than that.
fn solution_from_quote(
    quote: &OrderQuote,
    min_amount_out: BigUint,
    max_signed_quote_shortfall_bps: Option<u32>,
) -> Result<Solution, SolveError> {
    if quote.status() != QuoteStatus::Success {
        return Err(SolveError::FailedEncoding(format!(
            "cannot convert quote with status {:?} to Solution",
            quote.status()
        )));
    }

    let route = quote.route().ok_or_else(|| {
        SolveError::FailedEncoding("successful quote must have a route".to_string())
    })?;

    let token_in = route
        .input_token()
        .ok_or_else(|| SolveError::FailedEncoding("route has no input token".to_string()))?;
    let token_out = route
        .output_token()
        .ok_or_else(|| SolveError::FailedEncoding("route has no output token".to_string()))?;

    let token_map = route.tokens();
    let lookup_token = |addr: &Bytes| {
        token_map
            .get(addr)
            .cloned()
            .ok_or_else(|| {
                SolveError::FailedEncoding(format!(
                    "token {addr:?} not found in route's token map; \
                 algorithm must pass every swap token to Route::new"
                ))
            })
    };
    let swaps = route
        .swaps()
        .iter()
        .map(|s| {
            let token_in = lookup_token(s.token_in())?;
            let token_out = lookup_token(s.token_out())?;
            let swap = Swap::new(
                s.protocol_component().clone(),
                token_in,
                token_out,
                s.gas_estimate().clone(),
            )
            .with_split(*s.split())
            .with_protocol_state(Arc::from(s.protocol_state().clone_box()))
            .with_estimated_amount_in(s.amount_in().clone());
            let swap = match max_signed_quote_shortfall_bps {
                Some(max_bps) => swap.with_max_signed_quote_shortfall_bps(max_bps),
                None => swap,
            };
            // `TychoFallbackRouter` refuses a swap that does not name its fallback, and the
            // fallback pool goes in `user_data`.
            let Some(fallback) = s.fallback() else { return Ok(swap) };
            let user_data =
                fallback_user_data(fallback, s.token_in(), s.token_out()).map_err(|error| {
                    SolveError::FailedEncoding(format!("pAMM leg {}: {error}", s.component_id()))
                })?;
            Ok(swap.with_user_data(Bytes::from(user_data.into_bytes())))
        })
        .collect::<Result<Vec<_>, SolveError>>()?;

    Ok(Solution::new(
        quote.sender().clone(),
        quote.receiver().clone(),
        Bytes::from(token_in.as_ref()),
        Bytes::from(token_out.as_ref()),
        quote.amount_in().clone(),
        quote.amount_out().clone(),
        min_amount_out,
        swaps,
    )
    .with_origin(quote.sender().clone()))
}

/// Converts a slippage fraction (`0.005` = 0.5%) to whole basis points, clamped to 0..=10_000.
fn slippage_bps(slippage: f64) -> u32 {
    (slippage * 10_000.0)
        .round()
        .clamp(0.0, 10_000.0) as u32
}

/// Fields of the tycho `Solution` a solution hook may change.
/// `subsidy` carries signed subsidy terms the embedder attaches; tycho validates them when it
/// encodes the solution.
const HOOK_MUTABLE_FIELDS: &[&str] = &["expected_amount_out", "subsidy"];

/// Returns the name of the first field outside `HOOK_MUTABLE_FIELDS` where `hooked` differs from
/// `original`.
///
/// Compares the serialized solutions, so a field tycho adds later is checked without a change
/// here: tycho's `Solution` and `Swap` have no `PartialEq`. `Swap.protocol_state` is not
/// serialized, and RFQ encoders request their quote from it, so it is compared separately.
fn changed_solution_field(
    original_solution: &Solution,
    hooked_solution: &Solution,
) -> Result<Option<String>, SolveError> {
    let serialize = |solution: &Solution| match serde_json::to_value(solution) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(other) => Err(SolveError::FailedEncoding(format!(
            "a tycho solution serialized to {other} instead of an object; cannot check the \
             solution hook's changes"
        ))),
        Err(error) => Err(SolveError::FailedEncoding(format!(
            "failed to serialize a tycho solution to check the solution hook's changes: {error}"
        ))),
    };
    let original = serialize(original_solution)?;
    let hooked = serialize(hooked_solution)?;
    let changed_field = original
        .into_iter()
        .find(|(field, value)| {
            !HOOK_MUTABLE_FIELDS.contains(&field.as_str()) && hooked.get(field) != Some(value)
        })
        .map(|(field, _)| field);
    if changed_field.is_some() {
        return Ok(changed_field);
    }
    // The serialized swaps matched, so both solutions have the same number of swaps.
    let same_states = original_solution
        .swaps()
        .iter()
        .zip(hooked_solution.swaps())
        .all(|(original, hooked)| same_protocol_state(original, hooked));
    Ok((!same_states).then(|| "swaps.protocol_state".to_string()))
}

/// Whether both swaps hold the same protocol state object. A hook gets a clone of the solution,
/// which shares each swap's state, so any other state was put there by the hook.
fn same_protocol_state(original: &Swap, hooked: &Swap) -> bool {
    match (original.protocol_state(), hooked.protocol_state()) {
        (Some(original), Some(hooked)) => Arc::ptr_eq(original, hooked),
        (None, None) => true,
        _ => false,
    }
}

/// Counts an RFQ leg rejected because its signed quote fell short of the user's slippage, by
/// protocol and route shape. The leg-level check is exact only for a single-hop route, so the
/// shape shows how many rejections a route-level check could have let through.
///
/// tycho-execution reports the rejection as a `RecoverableError` reading
/// `"{protocol} signed {n} bps below its price levels; the swap allows {max} bps"`.
fn record_signed_quote_shortfall(quote: &OrderQuote, error: &EncodingError) {
    let EncodingError::RecoverableError(message) = error else { return };
    if !message.contains("bps below its price levels") {
        return;
    }
    let Some((protocol, _)) = message.split_once(' ') else { return };
    let route_shape = match quote.route().map(|route| route.swaps()) {
        None => "unknown",
        Some([_]) => "single_hop",
        Some(swaps)
            if swaps
                .iter()
                .any(|swap| *swap.split() > 0.0) =>
        {
            "split"
        }
        Some(_) => "multi_hop",
    };
    metrics::counter!(
        "rfq_slippage_rejections_total",
        "protocol" => protocol.to_string(),
        "route_shape" => route_shape
    )
    .increment(1);
}

/// Counts one signature of the exclusive leg `swap`, under its protocol and pool, by whether it
/// was signed.
///
/// A quote is signed each time it is encoded, so an order the router retries can count more than
/// once.
fn record_exclusive_signature(swap: &crate::Swap, signed: bool) {
    metrics::counter!(
        "exclusive_legs_signed_total",
        "protocol" => swap.protocol().to_string(),
        "component" => swap.component_id().to_string(),
        "outcome" => if signed { "signed" } else { "failed" }
    )
    .increment(1);
}

impl Encoder {
    /// Whether Tycho has a router deployment (and thus encoding support) for `chain`.
    pub fn is_supported(chain: Chain) -> bool {
        get_router_address(&chain).is_ok()
    }

    /// Creates a new `Encoder` for the given chain.
    ///
    /// # Arguments
    /// * `chain` - Chain to encode solutions for.
    /// * `swap_encoder_registry` - Registry of swap encoders for supported protocols.
    ///
    /// # Returns
    /// A new `Encoder` configured with `TransferFrom` user transfer type. If `chain` has no Tycho
    /// router deployment, the encoder is returned in a disabled state: it can still be used to
    /// quote, but [`Self::encode`] will fail with [`SolveError::FailedEncoding`].
    pub fn new(
        chain: Chain,
        swap_encoder_registry: SwapEncoderRegistry,
    ) -> Result<Self, SolveError> {
        let router_address = get_router_address(&chain).ok().cloned();
        let tycho_encoder = router_address
            .is_some()
            .then(|| {
                TychoRouterEncoderBuilder::new()
                    .chain(chain)
                    .swap_encoder_registry(swap_encoder_registry)
                    .build()
                    // Shared so the encode can move to a blocking thread.
                    .map(|encoder| Arc::from(encoder) as Arc<dyn TychoEncoder>)
            })
            .transpose()?;
        // Without a router address there is no locker to authorize, and `encode` already fails on
        // this chain, so an exclusive leg could not be encoded either way.
        let exclusive_swap_signer = match &router_address {
            Some(router) => ExclusiveSwapSigner::from_env(chain.id(), router)?.map(Arc::new),
            None => None,
        };
        Ok(Self {
            tycho_encoder,
            chain,
            router_address,
            jit_router_address: None,
            router_fees: SharedRouterFees::default(),
            exclusive_swap_signer,
            calldata_watermark: None,
        })
    }

    /// Sets the chain's `FyndJITRouter`, so a request with [`EncodingOptions::jit_router`] gets a
    /// transaction sent to it, with the calldata of a router call except that exclusive legs are
    /// signed for the `FyndJITRouter`. Without it, such a request goes to the router. Fails on
    /// a chain without a router: there is nothing for it to front.
    pub fn with_jit_router(mut self, jit_router: Bytes) -> Result<Self, SolveError> {
        if self.router_address.is_none() {
            return Err(SolveError::EncodingUnavailable(format!(
                "cannot configure a FyndJITRouter on chain '{}': no Tycho router is deployed \
                 there for it to front",
                self.chain
            )));
        }
        self.jit_router_address = Some(jit_router);
        Ok(self)
    }

    /// Sets a watermark appended to every encoded transaction's calldata (e.g. `"fynd"`), so
    /// on-chain observers can attribute router calls to this deployment. The EVM ignores
    /// calldata past the ABI-encoded arguments, so the watermark does not change execution.
    #[must_use]
    pub fn with_calldata_watermark(mut self, watermark: impl Into<Vec<u8>>) -> Self {
        self.calldata_watermark = Some(watermark.into());
        self
    }

    /// Overrides the exclusive-swap signer, replacing whatever was read from the environment.
    #[must_use]
    pub fn with_exclusive_swap_signer(mut self, signer: ExclusiveSwapSigner) -> Self {
        self.exclusive_swap_signer = Some(Arc::new(signer));
        self
    }

    /// The controller address and router of the exclusive swaps this encoder signs, if it signs
    /// any.
    pub(crate) fn grantor(&self) -> Option<Grantor> {
        self.exclusive_swap_signer
            .as_ref()
            .map(|signer| signer.grantor())
    }

    /// Returns the Tycho Router contract address for this chain, or `None` if encoding is
    /// unavailable because no router is deployed there.
    pub fn router_address(&self) -> Option<&Bytes> {
        self.router_address.as_ref()
    }

    /// Returns the chain's `FyndJITRouter` address, or `None` when the deployment has none.
    pub fn jit_router_address(&self) -> Option<&Bytes> {
        self.jit_router_address.as_ref()
    }

    /// Returns the chain this encoder targets.
    pub fn chain(&self) -> Chain {
        self.chain
    }

    /// Returns the shared router fee handle this encoder reads on every encode.
    ///
    /// Pass it to a [`RouterFeeFetcher`](crate::encoding::fee_fetcher::RouterFeeFetcher)
    /// to keep the fees in sync with the on-chain FeeCalculator.
    pub fn router_fees(&self) -> SharedRouterFees {
        self.router_fees.clone()
    }

    /// Encodes the quotes of a request for execution.
    ///
    /// Each quote is encoded on its own: a quote that fails keeps its route and amounts, gets
    /// [`QuoteStatus::EncodingFailed`] and no transaction, while every other quote in the request
    /// keeps its calldata. A caller reads the status of each quote, as it already does for
    /// [`QuoteStatus::NoRouteFound`] and [`QuoteStatus::PriceCheckFailed`].
    ///
    /// # Arguments
    /// * `quotes` - The winning quote of every order in the request.
    /// * `encoding_options` - Additional context needed for encoding.
    ///
    /// # Returns
    /// The input quotes, with the encoded transaction added to each quote that encoded.
    ///
    /// # Errors
    /// Returns [`SolveError::EncodingUnavailable`] on a chain with no Tycho router. A failure that
    /// belongs to one quote never fails the call.
    pub async fn encode(
        &self,
        quotes: Vec<OrderQuote>,
        encoding_options: EncodingOptions,
    ) -> Result<Vec<OrderQuote>, SolveError> {
        self.encode_until(quotes, encoding_options, None)
            .await
    }

    /// Encodes like [`Self::encode`], except that a quote still encoding at `deadline` is given
    /// up as [`QuoteStatus::EncodingFailed`].
    ///
    /// Blocking code cannot be cancelled, so the abandoned encode keeps its thread of the
    /// blocking pool until its own network timeout; only its result is dropped.
    pub(crate) async fn encode_until(
        &self,
        mut quotes: Vec<OrderQuote>,
        encoding_options: EncodingOptions,
        deadline: Option<Instant>,
    ) -> Result<Vec<OrderQuote>, SolveError> {
        let Some(tycho_encoder) = self.tycho_encoder.as_ref() else {
            return Err(SolveError::EncodingUnavailable(format!(
                "encoding is unavailable on chain '{}': no Tycho router is deployed. Fynd is \
                 running quote-only; contact ops to deploy the router/executor contracts.",
                self.chain
            )));
        };
        let slippage = encoding_options.slippage();
        if slippage == 0.0 {
            tracing::warn!("slippage is 0, transaction will likely revert");
        } else if slippage > 0.5 {
            tracing::warn!(slippage, "slippage exceeds 50%, possible misconfiguration");
        }

        let encoded_quotes = self
            .encode_quotes(tycho_encoder, &quotes, encoding_options, deadline)
            .await?;

        for (quote_index, encoded_quote) in encoded_quotes {
            match encoded_quote {
                Ok(encoded_quote) => quotes[quote_index] = encoded_quote,
                Err(error) => {
                    tracing::warn!(
                        order_id = %quotes[quote_index].order_id(),
                        %error,
                        "this candidate failed to encode"
                    );
                    quotes[quote_index].set_status(QuoteStatus::EncodingFailed);
                }
            }
        }

        Ok(quotes)
    }

    /// Builds the encodable solution for one quote, with the fee-adjusted floor the router checks
    /// and any signature an exclusive leg needs.
    fn prepare_solution(
        &self,
        quote: &OrderQuote,
        encoding_options: &EncodingOptions,
        router_fees: &RouterFees,
    ) -> Result<PreparedSolution, SolveError> {
        let fee_client = Self::fee_client(encoding_options, quote);
        let fee_rates = router_fees.fees_for(&fee_client);
        let client_fee_bps = encoding_options
            .client_fee_params()
            .map_or(0, |f| f.bps());
        let fee_breakdown = Self::calculate_fee_breakdown(
            quote.amount_out(),
            client_fee_bps,
            encoding_options.slippage(),
            fee_rates,
        )?;
        Self::check_min_amount_out(fee_breakdown.min_amount_received())?;

        // A signed RFQ quote further below its levels than the user's slippage is likely to leave
        // the route under `min_amount_out` and revert on-chain, so it fails here instead. Not
        // certain: in a split route the other legs may make up the shortfall.
        let solution = solution_from_quote(
            quote,
            fee_breakdown
                .min_amount_received()
                .clone(),
            Some(slippage_bps(encoding_options.slippage())),
        )?
        .with_user_transfer_type(encoding_options.transfer_type().clone());

        check_exclusive_legs_committed(quote)?;
        let solution = match &self.exclusive_swap_signer {
            Some(signer) => {
                self.stamp_exclusive_swaps(solution, quote, signer, encoding_options)?
            }
            None => {
                // Fail fast rather than emit on-chain-invalid unsigned calldata for an
                // exclusive leg: an exclusive route requires a signature.
                if quote
                    .route()
                    .is_some_and(Route::has_exclusive_leg)
                {
                    return Err(SolveError::FailedEncoding(
                        "quote routes through an exclusive pool but no signing key is \
                         configured (set EXCLUSIVE_SWAP_CONTROLLER_KEY)"
                            .to_string(),
                    ));
                }
                solution
            }
        };
        let Some(hook) = encoding_options.solution_hook() else {
            return Ok(PreparedSolution { solution, fee_breakdown, fee_rates });
        };
        let unhooked_amount_out = solution.expected_amount_out().clone();
        let solution = Self::apply_solution_hook(hook, quote, solution)?;
        if *solution.expected_amount_out() == unhooked_amount_out {
            return Ok(PreparedSolution { solution, fee_breakdown, fee_rates });
        }
        // The router takes its fees on the full output, including the hook's raise, and the floor
        // follows the raised output, so a client that checks it against the quoted amount reads the
        // slippage it asked for. The raise is not guaranteed on chain: a route that fills without
        // it has the slippage less the raise before it reverts.
        let fee_breakdown = Self::calculate_fee_breakdown(
            solution.expected_amount_out(),
            client_fee_bps,
            encoding_options.slippage(),
            fee_rates,
        )?;
        let solution = solution.with_min_amount_out(
            fee_breakdown
                .min_amount_received()
                .clone(),
        );
        Ok(PreparedSolution { solution, fee_breakdown, fee_rates })
    }

    /// Runs `hook` and checks the `Solution` it returns: only the fields in `HOOK_MUTABLE_FIELDS`
    /// may change, and `expected_amount_out` may only rise.
    ///
    /// The router keeps any output above `expected_amount_out` as positive slippage. A lowered
    /// `expected_amount_out` makes it keep part of the route's output, so the user could receive
    /// less than `min_amount_out` from a route that fills in full, and the call would revert.
    fn apply_solution_hook(
        hook: &dyn SolutionHook,
        quote: &OrderQuote,
        solution: Solution,
    ) -> Result<Solution, SolveError> {
        let hooked = hook.apply(quote, solution.clone())?;
        if let Some(field) = changed_solution_field(&solution, &hooked)? {
            return Err(SolveError::FailedEncoding(format!(
                "the solution hook changed {field}; it may change only {}",
                HOOK_MUTABLE_FIELDS.join(", ")
            )));
        }
        if hooked.expected_amount_out() < solution.expected_amount_out() {
            return Err(SolveError::FailedEncoding(format!(
                "the solution hook lowered expected_amount_out from {} to {}; it may only raise it",
                solution.expected_amount_out(),
                hooked.expected_amount_out()
            )));
        }
        Ok(hooked)
    }

    /// Builds the router call for one encoded solution and writes its transaction, gas estimate,
    /// fee breakdown and amount out to the quote.
    ///
    /// The calldata hook runs before the watermark is appended, so it gets only the router call:
    /// the same bytes whichever client the watermark names. The fee breakdown's swaps hash is taken
    /// after the hook, because the hook may write into the swaps bytes.
    fn attach_transaction(
        &self,
        quote: &mut OrderQuote,
        encoded_solution: Result<EncodedSolution, EncodingError>,
        prepared: PreparedSolution,
        encoding_options: &EncodingOptions,
    ) -> Result<(), SolveError> {
        let encoded_solution =
            encoded_solution.map_err(|error| Self::failed_encoding_error(quote, error))?;
        let mut transaction = self
            .encode_tycho_router_call(
                &encoded_solution,
                &prepared.solution,
                encoding_options,
                &prepared.fee_rates,
            )
            .map_err(|error| Self::failed_encoding_error(quote, error))?;
        let calldata = transaction.data_mut();
        if let Some(hook) = encoding_options.calldata_hook() {
            hook.apply(quote, &prepared.solution, &encoded_solution, calldata)?;
        }
        let call = RouterCall::decode(encoded_solution.function_signature(), calldata)?;
        let swaps = call.swaps().as_ref();
        let fee_breakdown = if encoding_options
            .client_fee_params()
            .is_some()
        {
            prepared
                .fee_breakdown
                .with_swaps_hash(keccak256(swaps).0)
        } else {
            prepared.fee_breakdown
        };
        let watermark = encoding_options
            .calldata_watermark()
            .or(self.calldata_watermark.as_deref());
        if let Some(watermark) = watermark {
            calldata.extend_from_slice(watermark);
        }
        // A solution hook may change `expected_amount_out`; the quote reports what the calldata
        // carries, because a client signs its fee over the reported amounts.
        quote.set_amount_out(
            prepared
                .solution
                .expected_amount_out()
                .clone(),
        );
        quote.set_gas_estimate(encoded_solution.estimated_gas().clone());
        quote.set_subsidy_amount(
            prepared
                .solution
                .subsidy()
                .map(|terms| terms.amount.clone()),
        );
        quote.set_transaction(transaction);
        quote.set_fee_breakdown(fee_breakdown);
        Ok(())
    }

    /// Converts `error` into `SolveError::FailedEncoding`, counting a signed-quote shortfall if it
    /// is one.
    fn failed_encoding_error(quote: &OrderQuote, error: EncodingError) -> SolveError {
        record_signed_quote_shortfall(quote, &error);
        SolveError::FailedEncoding(error.to_string())
    }

    /// Encodes one quote: builds its solution, encodes it and writes the router call to `quote`.
    fn encode_quote(
        &self,
        tycho_encoder: &dyn TychoEncoder,
        quote: &mut OrderQuote,
        encoding_options: &EncodingOptions,
        router_fees: &RouterFees,
    ) -> Result<(), SolveError> {
        let prepared = self.prepare_solution(quote, encoding_options, router_fees)?;
        let encoded_solution = tycho_encoder
            .encode_solutions(vec![prepared.solution.clone()])
            .and_then(|mut encoded| {
                encoded.pop().ok_or_else(|| {
                    EncodingError::FatalError(
                        "the encoder returned no encoded solution".to_string(),
                    )
                })
            });
        self.attach_transaction(quote, encoded_solution, prepared, encoding_options)
    }

    /// Encodes each successful quote, returning its position in `quotes` and either the encoded
    /// quote or the error that fails it, in quote order.
    ///
    /// Every quote gets its own blocking task, [`MAX_CONCURRENT_ENCODES`] of them at a time, and
    /// the deadline covers the whole task, both hooks included. `encode_solutions` blocks: an RFQ
    /// swap fetches its signed quote over the network and waits for it, so on the runtime a single
    /// task would park a worker for a whole round trip, and every task sharing that worker -- the
    /// market feed included -- would wait with it. One task per quote also keeps a failing quote
    /// from discarding the calldata of the others, and the round trips still overlap.
    async fn encode_quotes(
        &self,
        tycho_encoder: &Arc<dyn TychoEncoder>,
        quotes: &[OrderQuote],
        encoding_options: EncodingOptions,
        deadline: Option<Instant>,
    ) -> Result<Vec<(usize, Result<OrderQuote, SolveError>)>, SolveError> {
        let encoder = Arc::new(self.clone());
        let encoding_options = Arc::new(encoding_options);
        let router_fees = Arc::new(self.router_fees.snapshot());
        // Owned clones, so no task borrows from `quotes`: a future that holds such a borrow is not
        // general enough over its lifetime for an async caller further up.
        let tasks: Vec<_> = quotes
            .iter()
            .enumerate()
            .filter(|(_, quote)| quote.status() == QuoteStatus::Success)
            .map(|(quote_index, quote)| {
                let mut quote = quote.clone();
                let (encoder, tycho_encoder) = (Arc::clone(&encoder), Arc::clone(tycho_encoder));
                let (encoding_options, router_fees) =
                    (Arc::clone(&encoding_options), Arc::clone(&router_fees));
                async move {
                    let encode = tokio::task::spawn_blocking(move || {
                        encoder
                            .encode_quote(
                                &*tycho_encoder,
                                &mut quote,
                                &encoding_options,
                                &router_fees,
                            )
                            .map(|()| quote)
                    });
                    let Some(deadline) = deadline else {
                        return encode
                            .await
                            .map(|encoded| (quote_index, encoded));
                    };
                    match tokio::time::timeout_at(deadline.into(), encode).await {
                        Ok(joined) => joined.map(|encoded| (quote_index, encoded)),
                        Err(_) => Ok((
                            quote_index,
                            Err(SolveError::FailedEncoding(
                                "the quote did not encode before the deadline".to_string(),
                            )),
                        )),
                    }
                }
            })
            .collect();

        // `buffered` keeps the results in quote order and spawns no more than the limit at a time;
        // the rest wait for a permit rather than for a thread.
        futures::stream::iter(tasks)
            .buffered(MAX_CONCURRENT_ENCODES)
            .map(|joined| {
                joined.map_err(|e| {
                    SolveError::FailedEncoding(format!("the encoding task failed: {e}"))
                })
            })
            .try_collect()
            .await
    }

    /// Predicts which client address the on-chain FeeCalculator will charge fees for, so the
    /// fee math matches the contract: the client fee receiver when fee params are set, otherwise
    /// the order sender. Without fee params the contract charges `tx.origin`, and the sender is
    /// the best guess for it.
    fn fee_client(encoding_options: &EncodingOptions, quote: &OrderQuote) -> Bytes {
        encoding_options
            .client_fee_params()
            .map_or_else(|| quote.sender().clone(), |f| f.receiver().clone())
    }

    /// The `FyndJITRouter` a transaction encoded with `encoding_options` is sent to, or `None` when
    /// it goes to the router.
    ///
    /// FyndJITRouter has no vault entrypoints: a vault-funded swap keeps going to the router.
    /// A deployment without a FyndJITRouter sends every request to the router.
    fn jit_router_in_use(&self, encoding_options: &EncodingOptions) -> Option<&Bytes> {
        let jit_router = self.jit_router_address.as_ref()?;
        let sends_to_jit_router = encoding_options.jit_router() &&
            encoding_options.transfer_type() != &UserTransferType::UseVaultsFunds;
        sends_to_jit_router.then_some(jit_router)
    }

    /// Stamps controller-signed `user_data` onto each exclusive leg of `solution`.
    ///
    /// Each leg is signed for the router's caller: the `FyndJITRouter` when the transaction is sent
    /// to it, otherwise the order's sender.
    ///
    /// A leg is exclusive when its route swap carries a committed amount. Each leg's input floor
    /// allows for the request's slippage plus the fees of the exclusive legs that feed it. The
    /// solution's swaps are built 1:1 from the route's swaps, so they are matched by index.
    /// Returns `solution` unchanged when no leg is exclusive.
    fn stamp_exclusive_swaps(
        &self,
        solution: Solution,
        quote: &OrderQuote,
        signer: &ExclusiveSwapSigner,
        encoding_options: &EncodingOptions,
    ) -> Result<Solution, SolveError> {
        let route = quote.route().ok_or_else(|| {
            SolveError::FailedEncoding("successful quote must have a route".to_string())
        })?;
        let route_swaps = route.swaps();

        // Nothing to sign unless a leg carries a committed amount; leave the solution untouched.
        if !route_swaps
            .iter()
            .any(|s| s.committed_amount_out().is_some())
        {
            return Ok(solution);
        }

        // `route_swaps` carry `committed_amount_out` and the component attributes;
        // `solution.swaps()` are built 1:1 from them by `Solution::try_from` and are what the
        // router executes. We read the committed amount from the route swap but stamp `user_data`
        // onto the matching solution swap, matched by index.
        //
        // The fees of exclusive legs upstream lower a leg's input, so its input floor allows for
        // them on top of the slippage.
        let taker = self
            .jit_router_in_use(encoding_options)
            .unwrap_or(quote.sender());
        let fee_shares = upstream_fee_shares(route_swaps);
        let mut swaps = Vec::with_capacity(route_swaps.len());
        for ((solution_swap, route_swap), fee_share) in solution
            .swaps()
            .iter()
            .cloned()
            .zip(route_swaps.iter())
            .zip(fee_shares)
        {
            if route_swap
                .committed_amount_out()
                .is_none()
            {
                swaps.push(solution_swap);
                continue;
            }
            let protocol = protocol_of(route_swap).ok_or_else(|| {
                SolveError::FailedEncoding(format!(
                    "committed leg through {} is not an exclusive leg",
                    route_swap.component_id()
                ))
            })?;
            let leg_slippage = encoding_options.slippage() + fee_share;
            let signed = protocol.sign(signer, route_swap, taker, leg_slippage);
            record_exclusive_signature(route_swap, signed.is_ok());
            swaps.push(solution_swap.with_user_data(signed?));
        }

        Ok(solution.with_swaps(swaps))
    }

    /// Encodes a call using one of the router's swap methods.
    ///
    /// Selects the appropriate router function based on the function signature in
    /// `encoded_solution` (single/sequential/split, with optional Permit2 or Vault variants),
    /// prepends the 4-byte selector, and returns a `Transaction` ready for submission.
    ///
    /// Both amounts the router compares come off `solution`: `expected_amount_out`, its reference
    /// for positive and negative slippage, and `min_amount_out`, the post-fee floor below which it
    /// reverts.
    pub fn encode_tycho_router_call(
        &self,
        encoded_solution: &EncodedSolution,
        solution: &Solution,
        encoding_options: &EncodingOptions,
        fee_rates: &FeeRates,
    ) -> Result<Transaction, EncodingError> {
        let amount_in = biguint_to_u256(solution.amount_in());
        let expected_amount_out = biguint_to_u256(solution.expected_amount_out());
        let min_amount_out = biguint_to_u256(solution.min_amount_out());
        let native_address = &self.chain.native_token().address;
        let router_eth = Address::from_slice(ROUTER_ETH_ADDRESS.as_ref());
        let to_router_address = |raw: Address| {
            if raw.as_slice() == native_address.as_ref() {
                router_eth
            } else {
                raw
            }
        };

        let token_in = to_router_address(bytes_to_address(solution.token_in())?);
        let token_out = to_router_address(bytes_to_address(solution.token_out())?);
        let receiver = bytes_to_address(solution.receiver())?;

        let (permit, permit2_sig) = if let Some(p) = encoding_options.permit() {
            let d = p.details();
            let permit = Some(PermitSingle {
                details: SolPermitDetails {
                    token: bytes_to_address(d.token())?,
                    amount: U160::from(biguint_to_u256(d.amount())),
                    expiration: U48::from(biguint_to_u256(d.expiration())),
                    nonce: U48::from(biguint_to_u256(d.nonce())),
                },
                spender: bytes_to_address(p.spender())?,
                sigDeadline: biguint_to_u256(p.sig_deadline()),
            });
            let sig = encoding_options
                .permit2_signature()
                .ok_or_else(|| {
                    EncodingError::FatalError("Signature must be provided for permit2".to_string())
                })?
                .to_vec();
            (permit, sig)
        } else {
            (None, vec![])
        };

        let client_fee_params = if let Some(fee) = encoding_options.client_fee_params() {
            // The router takes the client fee in the FeeCalculator's fee units, while Fynd's
            // API expresses it in legacy basis points.
            let fee_units = fee_rates.client_fee_units(fee.bps());
            let fee_units = u32::try_from(fee_units).map_err(|_| {
                EncodingError::FatalError(format!(
                    "client fee ({} bps) scales to {fee_units} fee units, which overflows the \
                     router's uint32 clientFeeBps",
                    fee.bps()
                ))
            })?;
            (
                fee_units,
                bytes_to_address(fee.receiver())?,
                biguint_to_u256(fee.max_contribution()),
                U256::from(fee.deadline()),
                // Pad a shorter signature to 65 bytes, so the calldata reserves room for the
                // client to patch an ECDSA signature in after signing. A longer one is an ERC-1271
                // contract signature and is kept whole.
                {
                    let mut sig = fee.signature().to_vec();
                    if sig.len() < 65 {
                        sig.resize(65, 0);
                    }
                    sig
                },
            )
        } else {
            (0u32, Address::ZERO, U256::ZERO, U256::MAX, vec![])
        };

        let swaps = encoded_solution.swaps();
        let fn_sig = encoded_solution.function_signature();

        let layout = RouterLayout::of(fn_sig).ok_or_else(|| {
            EncodingError::FatalError(format!(
                "unsupported function signature for Tycho router: {fn_sig}"
            ))
        })?;
        let method_calldata =
            if matches!(layout, RouterLayout::SequentialPermit2 | RouterLayout::SplitPermit2) {
                let permit = permit.ok_or(EncodingError::FatalError(
                    "permit2 object must be set to use permit2".to_string(),
                ))?;
                if layout == RouterLayout::SplitPermit2 {
                    (
                        amount_in,
                        token_in,
                        token_out,
                        expected_amount_out,
                        min_amount_out,
                        U256::from(encoded_solution.n_tokens()),
                        receiver,
                        client_fee_params,
                        permit,
                        permit2_sig,
                        swaps,
                    )
                        .abi_encode()
                } else {
                    (
                        amount_in,
                        token_in,
                        token_out,
                        expected_amount_out,
                        min_amount_out,
                        receiver,
                        client_fee_params,
                        permit,
                        permit2_sig,
                        swaps,
                    )
                        .abi_encode()
                }
            } else if layout == RouterLayout::Split {
                (
                    amount_in,
                    token_in,
                    token_out,
                    expected_amount_out,
                    min_amount_out,
                    U256::from(encoded_solution.n_tokens()),
                    receiver,
                    client_fee_params,
                    swaps,
                )
                    .abi_encode()
            } else {
                (
                    amount_in,
                    token_in,
                    token_out,
                    expected_amount_out,
                    min_amount_out,
                    receiver,
                    client_fee_params,
                    swaps,
                )
                    .abi_encode()
            };

        let contract_interaction =
            Self::encode_input(encoded_solution.function_signature(), method_calldata);

        let value =
            if token_in == router_eth { solution.amount_in().clone() } else { BigUint::ZERO };
        let to = self
            .jit_router_in_use(encoding_options)
            .unwrap_or(encoded_solution.interacting_with())
            .clone();
        let mut transaction = Transaction::new(to, value, contract_interaction);
        if encoding_options
            .client_fee_params()
            .is_some()
        {
            let offset = encoded_solution.client_fee_signature_offset();
            transaction = transaction.with_client_fee_signature_offset(offset);
        }
        Ok(transaction)
    }

    /// Rejects calldata the router would revert on.
    ///
    /// `TychoRouter` reverts with `TychoRouter__InvalidMinAmountOut` when `minAmountOut` is zero,
    /// which happens once fees plus slippage eat the whole quoted output. The router sets no lower
    /// bound beyond that, so any positive floor is accepted.
    fn check_min_amount_out(min_amount_out: &BigUint) -> Result<(), EncodingError> {
        if *min_amount_out == BigUint::ZERO {
            return Err(EncodingError::FatalError(
                "minimum amount out is zero; the router rejects it. Reduce slippage or the client \
                 fee"
                .to_string(),
            ));
        }
        Ok(())
    }

    /// Prepends the 4-byte Keccak selector for `selector` to the ABI-encoded args.
    fn encode_input(selector: &str, mut encoded_args: Vec<u8>) -> Vec<u8> {
        let mut hasher = Keccak256::new();
        hasher.update(selector.as_bytes());
        let selector_bytes = &hasher.finalize()[..4];
        let mut call_data = selector_bytes.to_vec();
        // Remove extra prefix if present (32 bytes for dynamic data)
        // Alloy encoding is including a prefix for dynamic data indicating the offset or length
        // but at this point we don't want that
        if encoded_args.len() > 32 &&
            encoded_args[..32] ==
                [0u8; 31]
                    .into_iter()
                    .chain([32].to_vec())
                    .collect::<Vec<u8>>()
        {
            encoded_args = encoded_args[32..].to_vec();
        }
        call_data.extend(encoded_args);
        call_data
    }

    /// Whether the quote's pAMM legs fall back to a fill that still pays the user's
    /// `min_amount_out`.
    ///
    /// A pAMM leg fills on the venue when the maker's quote reaches the chain, and on its fallback
    /// pool when it does not. `min_amount_out` keeps describing the venue quote and the slippage
    /// the user accepted, so a fallback below that floor reverts. Such a quote must be dropped
    /// before the router picks it, so the next-best candidate is quoted instead.
    ///
    /// Returns `true` for a quote whose route carries no fallback amount — there is no floor to
    /// miss. The fee math mirrors `encode`, so both read the same floor for the same quote.
    pub(crate) fn fallback_clears_min_amount_out(
        &self,
        quote: &OrderQuote,
        encoding_options: &EncodingOptions,
    ) -> Result<bool, SolveError> {
        let Some(fallback_amount_out) = quote
            .route()
            .and_then(|route| route.fallback_amount_out())
        else {
            return Ok(true);
        };

        let client_fee_bps = encoding_options
            .client_fee_params()
            .map_or(0, |f| f.bps());
        let fee_client = Self::fee_client(encoding_options, quote);
        let fee_rates = self
            .router_fees
            .snapshot()
            .fees_for(&fee_client);
        let floor = FallbackFloor::new(encoding_options.slippage(), client_fee_bps, fee_rates);
        Ok(Self::route_fallback_clears_floor(
            quote.amount_out(),
            fallback_amount_out,
            floor,
        )?)
    }

    /// Whether a route paying `amount_out` whose fallbacks pay `fallback_amount_out` clears the
    /// minimum output floor for `floor`.
    pub(crate) fn route_fallback_clears_floor(
        amount_out: &BigUint,
        fallback_amount_out: &BigUint,
        floor: FallbackFloor,
    ) -> Result<bool, EncodingError> {
        let breakdown = Self::calculate_fee_breakdown(
            amount_out,
            floor.client_fee_bps(),
            floor.slippage(),
            floor.fee_rates(),
        )?;
        Self::fallback_clears_floor(
            breakdown.min_amount_received(),
            fallback_amount_out,
            floor.client_fee_bps(),
            floor.fee_rates(),
        )
    }

    /// Whether a pAMM route's fallback fill clears the floor the router checks.
    ///
    /// `floor` is `min_amount_out`: the venue quote, less fees, less the slippage the user
    /// accepted. The fallback pays less than the venue quote, and when it pays less than the floor
    /// the router reverts. Lowering the floor to fit would hand the user less than the slippage
    /// they accepted, so the quote is dropped instead.
    ///
    /// A fallback fill credits `fallback_amount_out` less fees. Running the fee math at zero
    /// slippage returns exactly that amount, which is what the on-chain post-fee check compares
    /// against the floor.
    fn fallback_clears_floor(
        floor: &BigUint,
        fallback_amount_out: &BigUint,
        client_fee_bps: u16,
        fee_rates: FeeRates,
    ) -> Result<bool, EncodingError> {
        let fallback_fill =
            Self::calculate_fee_breakdown(fallback_amount_out, client_fee_bps, 0.0, fee_rates)?;
        Ok(fallback_fill.min_amount_received() >= floor)
    }

    /// Mirrors the on-chain `FeeCalculator.calculateFee` using identical integer arithmetic.
    ///
    /// Given the raw swap output, client fee in bps, slippage tolerance, and the effective
    /// router fee rates for the client, computes the exact fee amounts and the minimum
    /// amount the user will receive.
    ///
    /// # Errors
    ///
    /// Returns an error when the combined fees exceed 100%, which would make the on-chain
    /// call revert with `FeeCalculator__FeeTooHigh`.
    fn calculate_fee_breakdown(
        swap_output: &BigUint,
        client_fee_bps: u16,
        slippage: f64,
        fee_rates: FeeRates,
    ) -> Result<FeeBreakdown, EncodingError> {
        let (router_fee, client_fee) =
            Self::calculate_fees(swap_output, client_fee_bps, fee_rates)?;
        let amount_after_fees = swap_output - &client_fee - &router_fee;

        let precision = BigUint::from(1_000_000u64);
        let slippage_amount =
            &amount_after_fees * BigUint::from((slippage * 1_000_000.0) as u64) / &precision;

        let min_amount_received = &amount_after_fees - &slippage_amount;

        Ok(FeeBreakdown::new(router_fee, client_fee, slippage_amount, min_amount_received))
    }

    /// Mirrors the fee half of the on-chain `FeeCalculator.calculateFee`: the router fee and the
    /// client's portion the router takes from `swap_output`, in that order.
    ///
    /// # Errors
    ///
    /// Returns an error when the combined fees exceed 100%, which would make the on-chain
    /// call revert with `FeeCalculator__FeeTooHigh`.
    fn calculate_fees(
        swap_output: &BigUint,
        client_fee_bps: u16,
        fee_rates: FeeRates,
    ) -> Result<(BigUint, BigUint), EncodingError> {
        let max_fee_units = fee_rates.max_fee_units();
        // Scale the client fee from legacy bps (10_000 = 100%) to the fee units the router
        // takes in calldata, so both fee types share the same denominator.
        let scaled_client_fee = fee_rates.client_fee_units(client_fee_bps);
        let fee_on_output = fee_rates.on_output() as u64;
        let fee_on_client_fee = fee_rates.on_client_fee() as u64;

        if scaled_client_fee + fee_on_output >= max_fee_units {
            return Err(EncodingError::FatalError(format!(
                "client fee ({client_fee_bps} bps) plus router fee on output \
                 ({fee_on_output} fee units) reach the {max_fee_units} fee-unit cap (100%); \
                 nothing would be left for the receiver"
            )));
        }
        if fee_on_client_fee > max_fee_units {
            return Err(EncodingError::FatalError(format!(
                "router fee on client fee ({fee_on_client_fee} fee units) exceeds the \
                 {max_fee_units} fee-unit cap (100%); the router would revert"
            )));
        }

        let mut router_fee_on_client = BigUint::ZERO;
        let mut client_portion = BigUint::ZERO;

        if scaled_client_fee > 0 {
            let client_fee_numerator = swap_output * scaled_client_fee;
            let total_client_fee = &client_fee_numerator / max_fee_units;

            router_fee_on_client = client_fee_numerator * fee_on_client_fee /
                BigUint::from(fee_rates.max_fee_units_squared());

            client_portion = total_client_fee - &router_fee_on_client;
        }

        let router_fee_on_output = swap_output * fee_on_output / max_fee_units;
        let total_router_fee = router_fee_on_client + router_fee_on_output;
        Ok((total_router_fee, client_portion))
    }
}

impl From<EncodingError> for SolveError {
    fn from(err: EncodingError) -> Self {
        SolveError::FailedEncoding(err.to_string())
    }
}

/// Fails when an exclusive leg of `quote` has no committed amount.
///
/// The encoder signs only the legs with a committed amount. An exclusive leg is priced at the
/// price its signature gives, so an unsigned one reverts (a signed Ekubo pool) or charges the
/// pool's full fee (a dual Curve pool), and the user gets less than the quote.
fn check_exclusive_legs_committed(quote: &OrderQuote) -> Result<(), SolveError> {
    let Some(route) = quote.route() else {
        return Ok(());
    };
    let uncommitted = route
        .swaps()
        .iter()
        .find(|swap| is_exclusive_leg(swap) && swap.committed_amount_out().is_none());
    match uncommitted {
        Some(swap) => Err(SolveError::FailedEncoding(format!(
            "exclusive leg through {} has no committed amount, so it would not be signed",
            swap.component_id()
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address as EvmAddress, Bytes as EvmBytes, B256};
    use num_bigint::BigUint;
    use rstest::rstest;
    use rustc_hash::FxHashMap;
    use tycho_execution::encoding::{
        errors::EncodingError,
        models::{EncodedSolution, Solution, SubsidyTerms},
        tycho_encoder::TychoEncoder,
    };
    use tycho_simulation::tycho_core::{
        models::{token::Token, Address, Chain as SimChain},
        Bytes,
    };

    use super::*;
    use crate::{
        algorithm::test_utils::{component, component_with_protocol, MockProtocolSim},
        encoding::{
            hooks::{CalldataHook, SolutionHook},
            router_fees::RouterFees,
        },
        simulation::pamm_overrides::fixtures as pamm_fixtures,
        BlockInfo, OrderQuote, QuoteStatus,
    };

    fn make_token(addr: Address) -> Token {
        Token {
            address: addr,
            symbol: "T".to_string(),
            decimals: 18,
            tax: Default::default(),
            gas: vec![],
            chain: SimChain::Ethereum,
            quality: 100,
        }
    }

    fn make_route_swap_addrs(token_in: Address, token_out: Address) -> crate::types::Swap {
        let tin = make_token(token_in.clone());
        let tout = make_token(token_out.clone());
        // Component ID must be a valid address for the USV2 swap encoder
        let component_addr = "0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc";
        crate::types::Swap::new(
            component_addr.to_string(),
            "uniswap_v2".to_string(),
            token_in,
            token_out,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(50_000u64),
            component(component_addr, &[tin, tout]),
            Box::new(MockProtocolSim::default()),
        )
    }

    /// Builds a `Route` with both swaps and the token map populated, mirroring
    /// what the algorithms do in production.
    fn make_route_with_tokens(pairs: &[(Address, Address)]) -> crate::types::Route {
        let mut tokens = rustc_hash::FxHashMap::default();
        let swaps = pairs
            .iter()
            .map(|(tin, tout)| {
                tokens
                    .entry(tin.clone())
                    .or_insert_with(|| make_token(tin.clone()));
                tokens
                    .entry(tout.clone())
                    .or_insert_with(|| make_token(tout.clone()));
                make_route_swap_addrs(tin.clone(), tout.clone())
            })
            .collect();
        crate::types::Route::new(swaps, tokens).expect("non-empty route")
    }

    fn make_address(byte: u8) -> Address {
        Address::from([byte; 20])
    }

    fn make_order_quote(amount_out: u64) -> OrderQuote {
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
    }

    struct MockTychoEncoder;

    impl TychoEncoder for MockTychoEncoder {
        fn encode_solutions(
            &self,
            _solutions: Vec<Solution>,
        ) -> Result<Vec<EncodedSolution>, EncodingError> {
            Ok(vec![])
        }

        fn validate_solution(&self, _solution: &Solution) -> Result<(), EncodingError> {
            Ok(())
        }
    }

    fn mock_encoder(chain: Chain) -> Encoder {
        encoder_with(chain, Arc::new(MockTychoEncoder))
    }

    fn encoder_with(chain: Chain, tycho_encoder: Arc<dyn TychoEncoder>) -> Encoder {
        let router_fees = SharedRouterFees::default();
        router_fees.set(RouterFees::new(
            FEE_SCALE,
            100_000,
            20_000_000,
            rustc_hash::FxHashMap::default(),
        ));
        Encoder {
            tycho_encoder: Some(tycho_encoder),
            chain,
            router_address: Some(Bytes::from([0u8; 20].as_ref())),
            jit_router_address: None,
            router_fees,
            exclusive_swap_signer: None,
            calldata_watermark: None,
        }
    }

    #[test]
    fn test_encoder_new_disabled_on_unsupported_chain() {
        // Starknet has no entry in ROUTER_ADDRESSES_JSON.
        // Build a registry for Ethereum (which is valid) but pass Starknet to Encoder::new —
        // this must succeed with a disabled encoder rather than fail.
        let registry =
            tycho_execution::encoding::evm::swap_encoder::swap_encoder_registry::SwapEncoderRegistry::new(Chain::Ethereum)
                .add_default_encoders(None)
                .expect("registry should build for Ethereum");
        let encoder = Encoder::new(Chain::Starknet, registry)
            .expect("new must not fail for a router-less chain");
        assert!(
            encoder.router_address().is_none(),
            "expected disabled encoder, got a router address"
        );
    }

    #[tokio::test]
    async fn disabled_encoder_quotes_but_refuses_to_encode() {
        // A chain with no Tycho router deployment yields a disabled encoder.
        let registry = SwapEncoderRegistry::new(Chain::Ethereum)
            .add_default_encoders(None)
            .unwrap();
        let encoder =
            Encoder::new(Chain::Starknet, registry).expect("new must not fail when disabled");
        assert!(encoder.router_address().is_none());

        let err = encoder
            .encode(vec![], EncodingOptions::new(0.01))
            .await
            .expect_err("encoding must fail on a router-less chain");
        assert!(matches!(err, SolveError::EncodingUnavailable(_)));
    }

    #[test]
    fn test_try_from_without_route_errors() {
        let quote = make_order_quote(990);

        let result = Solution::try_from(&quote);

        assert!(result.is_err());
    }

    #[test]
    fn test_try_from_non_success_errors() {
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::NoRouteFound,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(100_000u64),
            BigUint::from(990u64),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        );

        let result = Solution::try_from(&quote);

        assert!(result.is_err());
    }

    #[test]
    fn test_try_from_maps_tokens_and_amounts() {
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let solution = Solution::try_from(&quote).unwrap();

        assert_eq!(*solution.token_in(), Bytes::from(make_address(0x01).as_ref()));
        assert_eq!(*solution.token_out(), Bytes::from(make_address(0x02).as_ref()));
        assert_eq!(*solution.amount_in(), *quote.amount_in());
        assert_eq!(*solution.expected_amount_out(), *quote.amount_out());
        // `TryFrom` leaves the floor at the quoted output; only `encode` narrows it.
        assert_eq!(*solution.min_amount_out(), *quote.amount_out());
        assert_eq!(solution.swaps().len(), 1);
    }

    const CONTROLLER_KEY: &str =
        "0x1111111111111111111111111111111111111111111111111111111111111111";
    const LOCKER: alloy::primitives::Address = alloy::primitives::Address::repeat_byte(0x77);

    fn ekubo_signed_swap(committed: Option<u64>) -> crate::types::Swap {
        ekubo_swap(committed, true)
    }

    /// A swap through an Ekubo pool with the signed-swap extension, flagged exclusive when
    /// `exclusive`.
    fn ekubo_swap(committed: Option<u64>, exclusive: bool) -> crate::types::Swap {
        ekubo_hop(0x11, 0x22, committed, exclusive, [0x55; 20])
    }

    /// A swap from `token_in` to `token_out` through an Ekubo pool on `extension`, 1_000_000 in
    /// and out, flagged exclusive when `exclusive`.
    fn ekubo_hop(
        token_in: u8,
        token_out: u8,
        committed: Option<u64>,
        exclusive: bool,
        extension: [u8; 20],
    ) -> crate::types::Swap {
        let token_in = make_address(token_in);
        let token_out = make_address(token_out);
        let mut comp =
            component_with_protocol(&format!("ekubo-{token_in}-{token_out}"), "ekubo_v3", &[]);
        if exclusive {
            crate::feed::exclusivity::mark_exclusive(&mut comp);
        }
        comp.static_attributes
            .insert("extension".to_string(), Bytes::from(extension.as_ref()));
        comp.static_attributes
            .insert("fee".to_string(), Bytes::from(0u64));
        comp.static_attributes
            .insert("pool_type_config".to_string(), Bytes::from(0u32));

        let mut swap = crate::types::Swap::new(
            comp.id.clone(),
            "ekubo_v3".to_string(),
            token_in,
            token_out,
            BigUint::from(1_000_000u64),
            BigUint::from(1_000_000u64),
            BigUint::from(50_000u64),
            comp,
            Box::new(MockProtocolSim::default()),
        );
        if let Some(committed) = committed {
            swap.set_committed_amount_out(BigUint::from(committed));
        }
        swap
    }

    fn single_swap_route(swap: crate::types::Swap) -> crate::types::Route {
        let tokens = FxHashMap::from_iter([
            (swap.token_in().clone(), make_token(swap.token_in().clone())),
            (swap.token_out().clone(), make_token(swap.token_out().clone())),
        ]);
        crate::types::Route::new(vec![swap], tokens).expect("non-empty route")
    }

    #[rstest]
    #[case::exclusive_leg_signed(Some(990_000), true)]
    #[case::public_leg_untouched(None, false)]
    fn test_stamp_exclusive_swaps(#[case] committed: Option<u64>, #[case] signed: bool) {
        let quote =
            make_order_quote(990_000).with_route(single_swap_route(ekubo_signed_swap(committed)));
        let signer = ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let solution = real_encoder()
            .stamp_exclusive_swaps(
                Solution::try_from(&quote).unwrap(),
                &quote,
                &signer,
                &EncodingOptions::new(0.01),
            )
            .unwrap();

        assert_eq!(
            solution.swaps()[0]
                .user_data()
                .is_some(),
            signed
        );
    }

    #[rstest]
    #[case::signed(Some(990_000), 120, Some("signed"))]
    #[case::deadline_overflows(Some(990_000), u32::MAX, Some("failed"))]
    #[case::public_leg(None, 120, None)]
    fn test_stamp_exclusive_swaps_metrics(
        #[case] committed: Option<u64>,
        #[case] deadline_window_secs: u32,
        #[case] outcome: Option<&str>,
    ) {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let quote =
            make_order_quote(990_000).with_route(single_swap_route(ekubo_signed_swap(committed)));
        let signer = ExclusiveSwapSigner::new(
            CONTROLLER_KEY.parse().unwrap(),
            1,
            0,
            deadline_window_secs,
            LOCKER,
        );

        let _ = metrics::with_local_recorder(&recorder, || {
            real_encoder().stamp_exclusive_swaps(
                Solution::try_from(&quote).unwrap(),
                &quote,
                &signer,
                &EncodingOptions::new(0.01),
            )
        });

        let component = quote.route().expect("route").swaps()[0]
            .component_id()
            .to_string();
        let expected: Vec<_> = outcome
            .into_iter()
            .map(|outcome| {
                (
                    "exclusive_legs_signed_total".to_string(),
                    vec![
                        "protocol=ekubo_v3".to_string(),
                        format!("component={component}"),
                        format!("outcome={outcome}"),
                    ],
                    metrics_util::debugging::DebugValue::Counter(1),
                )
            })
            .collect();
        assert_eq!(crate::tests::metrics::recorded_metrics(&snapshotter), expected);
    }

    /// A committed leg that no exclusive protocol owns has nothing to sign it with.
    #[test]
    fn test_stamp_exclusive_swaps_unowned_leg() {
        let swap = ekubo_swap(Some(990_000), false);
        let quote = make_order_quote(990_000).with_route(single_swap_route(swap));
        let signer = ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let result = real_encoder().stamp_exclusive_swaps(
            Solution::try_from(&quote).unwrap(),
            &quote,
            &signer,
            &EncodingOptions::new(0.01),
        );

        assert!(matches!(result, Err(SolveError::FailedEncoding(_))));
    }

    /// A swap through a dual Curve pool from `token_in` to `token_out`, 1_000_000 in and out,
    /// priced with a grant and committed to `committed`.
    fn curve_grant_swap(token_in: u8, token_out: u8, committed: u64) -> crate::types::Swap {
        let mut swap = dual_curve_swap(token_in, token_out, true);
        swap.set_committed_amount_out(BigUint::from(committed));
        swap
    }

    /// A swap through a dual Curve pool from `token_in` to `token_out`, 1_000_000 in and out,
    /// priced with a grant when `with_grant`, at the pool's public fee otherwise.
    fn dual_curve_swap(token_in: u8, token_out: u8, with_grant: bool) -> crate::types::Swap {
        let state = crate::exclusive_protocol::test_curve::dual_curve_state();
        let state: Box<dyn tycho_simulation::tycho_common::simulation::protocol_sim::ProtocolSim> =
            if with_grant {
                Box::new(
                    state
                        .exclusive_view()
                        .expect("supported policy"),
                )
            } else {
                Box::new(state)
            };
        let token_in = make_address(token_in);
        let token_out = make_address(token_out);
        let mut curve = component(&format!("curve-{token_in}-{token_out}"), &[]);
        let coins = format!(r#"["{token_in}","{token_out}"]"#);
        curve
            .static_attributes
            .insert("coins".to_string(), Bytes::from(coins.as_bytes()));
        crate::types::Swap::new(
            curve.id.clone(),
            "vm:curve".to_string(),
            token_in,
            token_out,
            BigUint::from(1_000_000u64),
            BigUint::from(1_000_000u64),
            BigUint::from(50_000u64),
            curve,
            state,
        )
    }

    /// An exclusive leg must carry a committed amount to be encoded: the encoder signs only legs
    /// that have one. A dual Curve pool at its public fee is not an exclusive leg.
    #[rstest]
    #[case::uncommitted_ekubo_leg(ekubo_swap(None, true), false)]
    #[case::uncommitted_curve_leg_with_grant(dual_curve_swap(0x11, 0x22, true), false)]
    #[case::curve_leg_at_public_fee(dual_curve_swap(0x11, 0x22, false), true)]
    #[case::committed_ekubo_leg(ekubo_swap(Some(990_000), true), true)]
    #[case::committed_curve_leg_with_grant(curve_grant_swap(0x11, 0x22, 990_000), true)]
    #[case::public_ekubo_leg(ekubo_swap(None, false), true)]
    fn test_check_exclusive_legs_committed(
        #[case] swap: crate::types::Swap,
        #[case] encodable: bool,
    ) {
        let quote = make_order_quote(990_000).with_route(single_swap_route(swap));

        let result = check_exclusive_legs_committed(&quote);

        assert_eq!(result.is_ok(), encodable, "{result:?}");
    }

    /// An exclusive leg with no committed amount fails the encoding instead of shipping unsigned.
    #[tokio::test]
    async fn test_encode_rejects_uncommitted_exclusive_leg() {
        let encoder = real_encoder();
        let quote =
            make_order_quote(990_000).with_route(single_swap_route(ekubo_signed_swap(None)));

        let result = encoder
            .encode(vec![quote], EncodingOptions::new(0.01))
            .await
            .expect("a failing order is reported on the order, not on the call");

        assert_eq!(result[0].status(), QuoteStatus::EncodingFailed);
        assert!(result[0].transaction().is_none());
    }

    /// The `min_amount_in` of a signed Curve grant.
    fn grant_min_amount_in(user_data: &Bytes) -> BigUint {
        BigUint::from_bytes_be(&user_data[20..52])
    }

    /// A Curve hop priced with a grant gets a grant signed for the order's sender.
    #[test]
    fn test_stamp_exclusive_swaps_curve_grant() {
        let quote = make_order_quote(990_000)
            .with_route(single_swap_route(curve_grant_swap(0x11, 0x22, 990_000)));
        let signer = ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let solution = real_encoder()
            .stamp_exclusive_swaps(
                Solution::try_from(&quote).unwrap(),
                &quote,
                &signer,
                &EncodingOptions::new(0.01),
            )
            .unwrap();

        let user_data = solution.swaps()[0]
            .user_data()
            .clone()
            .expect("signed");
        assert_eq!(user_data.len(), 193, "the grant size the Curve executor reads");
        assert_eq!(grant_min_amount_in(&user_data), BigUint::from(990_000u64));
    }

    /// The taker of a Curve grant is the router's caller: the FyndJITRouter when the transaction
    /// is sent to it, otherwise the order's sender.
    #[rstest]
    #[case::router(EncodingOptions::new(0.01), false)]
    #[case::jit_router(EncodingOptions::new(0.01).with_jit_router(true), true)]
    #[case::jit_router_with_vault_funds(
        EncodingOptions::new(0.01)
            .with_jit_router(true)
            .with_transfer_type(UserTransferType::UseVaultsFunds),
        false
    )]
    fn test_stamp_exclusive_swaps_grant_taker(
        #[case] options: EncodingOptions,
        #[case] taker_is_jit_router: bool,
    ) {
        let encoder = real_encoder()
            .with_jit_router(jit_router())
            .unwrap();
        let quote = make_order_quote(990_000)
            .with_route(single_swap_route(curve_grant_swap(0x11, 0x22, 990_000)));
        let signer = ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let solution = encoder
            .stamp_exclusive_swaps(Solution::try_from(&quote).unwrap(), &quote, &signer, &options)
            .unwrap();

        let user_data = solution.swaps()[0]
            .user_data()
            .clone()
            .expect("signed");
        let expected_taker =
            if taker_is_jit_router { jit_router() } else { quote.sender().clone() };
        assert_eq!(&user_data[..20], expected_taker.as_ref());
    }

    /// Each exclusive leg keeps 1% as its fee, and the slippage is 1%. A leg's input floor allows
    /// for the slippage plus the fees of the exclusive legs that feed it. Expected: the floor of
    /// each signed leg, which the bps rounding of the slippage may put up to 1 bp lower.
    #[rstest]
    // The second leg's input lost the first leg's 1%.
    #[case::legs_in_sequence(
        vec![curve_grant_swap(0x11, 0x22, 990_000), curve_grant_swap(0x22, 0x33, 990_000)],
        vec![990_000, 980_000]
    )]
    // The second leg's input comes from a public pool, not from the first leg.
    #[case::legs_on_parallel_branches(
        vec![
            curve_grant_swap(0x11, 0x33, 990_000).with_split(0.5),
            ekubo_swap(None, false),
            curve_grant_swap(0x22, 0x33, 990_000),
        ],
        vec![990_000, 990_000]
    )]
    // Half of the last leg's input comes from the first leg, which kept 1% of it.
    #[case::legs_after_a_merge(
        vec![
            curve_grant_swap(0x11, 0x22, 990_000).with_split(0.5),
            ekubo_swap(None, false),
            curve_grant_swap(0x22, 0x33, 990_000),
        ],
        vec![990_000, 985_000]
    )]
    fn test_stamp_exclusive_swaps_input_floors(
        #[case] swaps: Vec<crate::types::Swap>,
        #[case] expected_floors: Vec<u64>,
    ) {
        let tokens = FxHashMap::from_iter(
            [0x11, 0x22, 0x33].map(|byte| (make_address(byte), make_token(make_address(byte)))),
        );
        let route = crate::types::Route::new(swaps, tokens).expect("non-empty route");
        let quote = make_order_quote(980_100).with_route(route);
        let signer = ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let solution = real_encoder()
            .stamp_exclusive_swaps(
                Solution::try_from(&quote).unwrap(),
                &quote,
                &signer,
                &EncodingOptions::new(0.01),
            )
            .unwrap();

        let floors: Vec<BigUint> = solution
            .swaps()
            .iter()
            .filter_map(|swap| {
                swap.user_data()
                    .as_ref()
                    .map(grant_min_amount_in)
            })
            .collect();
        assert_eq!(floors.len(), expected_floors.len(), "floors {floors:?}");
        for (floor, expected) in floors.iter().zip(expected_floors) {
            let expected = BigUint::from(expected);
            let lowest = &expected - BigUint::from(100u64);
            assert!(*floor <= expected && *floor >= lowest, "floor {floor}, expected {expected}");
        }
    }

    #[tokio::test]
    async fn test_encode_rejects_exclusive_leg_without_signer() {
        // mock_encoder has no exclusive_swap_signer, so an exclusive leg must fail fast rather than
        // produce unsigned (on-chain-invalid) calldata.
        let encoder = mock_encoder(Chain::Ethereum);
        let quote = make_order_quote(990_000)
            .with_route(single_swap_route(ekubo_signed_swap(Some(990_000))));

        let result = encoder
            .encode(vec![quote], EncodingOptions::new(0.01))
            .await
            .expect("a failing order is reported on the order, not on the call");

        assert_eq!(result[0].status(), QuoteStatus::EncodingFailed);
        assert!(result[0].transaction().is_none(), "an unsigned exclusive leg must not be encoded");
    }

    /// Two Ekubo hops in a row form one swap group, whether both are signed or only one is. The
    /// calldata carries the signed balance limits of each signed hop.
    #[rstest]
    #[case::both_signed(Some(990_000), Some(990_000))]
    #[case::public_then_signed(None, Some(990_000))]
    #[case::signed_then_public(Some(990_000), None)]
    #[tokio::test]
    async fn test_encode_groups_signed_ekubo_hops(
        #[case] first_committed: Option<u64>,
        #[case] second_committed: Option<u64>,
    ) {
        let hop = |token_in, token_out, committed: Option<u64>| {
            let extension = if committed.is_some() { [0x55; 20] } else { [0; 20] };
            ekubo_hop(token_in, token_out, committed, committed.is_some(), extension)
        };
        let swaps = vec![hop(0x11, 0x22, first_committed), hop(0x22, 0x33, second_committed)];
        let tokens = FxHashMap::from_iter(
            [0x11, 0x22, 0x33].map(|byte| (make_address(byte), make_token(make_address(byte)))),
        );
        let route = crate::types::Route::new(swaps, tokens).expect("non-empty route");
        let quote = make_order_quote(980_100).with_route(route);
        let signer =
            || ExclusiveSwapSigner::new(CONTROLLER_KEY.parse().unwrap(), 1, 0, 120, LOCKER);

        let stamped = real_encoder()
            .stamp_exclusive_swaps(
                Solution::try_from(&quote).unwrap(),
                &quote,
                &signer(),
                &EncodingOptions::new(0.01),
            )
            .unwrap();
        let groups = tycho_execution::encoding::evm::group_swaps(stamped.swaps());
        assert_eq!(groups.len(), 1, "both hops in one group");
        assert_eq!(groups[0].swaps.len(), 2);

        let encoder = real_encoder().with_exclusive_swap_signer(signer());
        let result = encoder
            .encode(vec![quote], EncodingOptions::new(0.01))
            .await
            .unwrap();

        assert_eq!(result[0].status(), QuoteStatus::Success);
        let calldata = result[0]
            .transaction()
            .expect("encoded")
            .data();
        let signed_hops: Vec<&Bytes> = stamped
            .swaps()
            .iter()
            .filter_map(|swap| swap.user_data().as_ref())
            .collect();
        let expected_signed = [first_committed, second_committed]
            .iter()
            .filter(|committed| committed.is_some())
            .count();
        assert_eq!(signed_hops.len(), expected_signed);
        for user_data in signed_hops {
            // fee(8) | meta(32) | minBalanceUpdate(32) | signature: the balance limits do not
            // depend on the signing time, so the calldata carries the same 32 bytes.
            let min_balance_update = &user_data[40..72];
            assert!(
                calldata
                    .windows(min_balance_update.len())
                    .any(|window| window == min_balance_update),
                "calldata misses a signed hop's balance limits"
            );
        }
    }

    #[test]
    fn test_encoder_authorizes_the_router_as_locker() {
        // nextest runs each test in its own process, so setting the key here affects no other test.
        std::env::set_var(crate::encoding::exclusive_swap::ENV_CONTROLLER_KEY, CONTROLLER_KEY);
        let registry = SwapEncoderRegistry::new(Chain::Ethereum)
            .add_default_encoders(None)
            .unwrap();

        let encoder = Encoder::new(Chain::Ethereum, registry).unwrap();

        let signer = encoder
            .exclusive_swap_signer
            .as_ref()
            .expect("controller key is set, so the signer must exist");
        let router = get_router_address(&Chain::Ethereum).unwrap();
        assert_eq!(signer.authorized_locker(), bytes_to_address(router).unwrap());
    }

    #[test]
    fn test_try_from_multi_hop_uses_boundary_swap_tokens() {
        let quote = make_order_quote(990).with_route(make_route_with_tokens(&[
            (make_address(0x01), make_address(0x02)),
            (make_address(0x02), make_address(0x03)),
        ]));

        let solution = Solution::try_from(&quote).unwrap();

        assert_eq!(*solution.token_in(), Bytes::from(make_address(0x01).as_ref()));
        assert_eq!(*solution.token_out(), Bytes::from(make_address(0x03).as_ref()));
        assert_eq!(solution.swaps().len(), 2);
    }

    /// The encode has to leave the runtime thread free while it waits. `spawn_blocking` does;
    /// `block_in_place` would panic here, because a single-threaded runtime has no other worker to
    /// move the remaining tasks to.
    #[tokio::test(flavor = "current_thread")]
    async fn test_encode_does_not_block_the_runtime_thread() {
        let encoder = mock_encoder(Chain::Ethereum);

        let encoded = encoder
            .encode(vec![], EncodingOptions::new(0.01))
            .await
            .expect("encoding an empty batch is not an error");

        assert!(encoded.is_empty());
    }

    #[tokio::test]
    async fn test_encode_skips_non_successful_solutions() {
        let encoder = mock_encoder(Chain::Ethereum);
        let quote = OrderQuote::new(
            "test-order".to_string(),
            QuoteStatus::NoRouteFound,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(100_000u64),
            BigUint::from(990u64),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        );

        let encoding_options = EncodingOptions::new(0.01);

        let result = encoder
            .encode(vec![quote], encoding_options)
            .await
            .unwrap();

        assert!(result[0].transaction().is_none());
    }

    fn real_encoder() -> Encoder {
        let registry = SwapEncoderRegistry::new(Chain::Ethereum)
            .add_default_encoders(None)
            .unwrap();
        let encoder = Encoder::new(Chain::Ethereum, registry).unwrap();
        // Load fees so encode() can run; in production the fetcher supplies on-chain values.
        encoder
            .router_fees()
            .set(RouterFees::new(FEE_SCALE, 100_000, 20_000_000, rustc_hash::FxHashMap::default()));
        encoder
    }

    /// A quote whose single leg swaps on `protocol`. No swap encoder is registered for a protocol
    /// the router does not know, so such a quote fails inside `encode_solutions` — the same place
    /// an RFQ leg fails when its signed quote does not arrive.
    fn quote_on_protocol(order_id: &str, protocol: &str) -> OrderQuote {
        let (token_in, token_out) = (make_address(0x01), make_address(0x02));
        let (tin, tout) = (make_token(token_in.clone()), make_token(token_out.clone()));
        let mut tokens = rustc_hash::FxHashMap::default();
        tokens.insert(token_in.clone(), tin.clone());
        tokens.insert(token_out.clone(), tout.clone());
        // Component ID must be a valid address for the USV2 swap encoder
        let component_addr = "0xB4e16d0168e52d35CaCD2c6185b44281Ec28C9Dc";
        let swap = crate::types::Swap::new(
            component_addr.to_string(),
            protocol.to_string(),
            token_in,
            token_out,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(50_000u64),
            component_with_protocol(component_addr, protocol, &[tin, tout]),
            Box::new(MockProtocolSim::default()),
        );
        let route = crate::types::Route::new(vec![swap], tokens).expect("non-empty route");
        OrderQuote::new(
            order_id.to_string(),
            QuoteStatus::Success,
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(100_000u64),
            BigUint::from(990u64),
            BlockInfo::new(1, "0x123".to_string(), 1000),
            "test".to_string(),
            Bytes::from(make_address(0xAA).as_ref()),
            Bytes::from(make_address(0xAA).as_ref()),
            "1".to_string(),
        )
        .with_route(route)
    }

    /// Counts how many encodes run at the same time. Every call fails, which is all the encoder
    /// needs here: the count is taken before the failure.
    struct ConcurrencyProbe {
        running: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    impl TychoEncoder for ConcurrencyProbe {
        fn encode_solutions(
            &self,
            _solutions: Vec<Solution>,
        ) -> Result<Vec<EncodedSolution>, EncodingError> {
            use std::sync::atomic::Ordering::SeqCst;
            let running = self.running.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(running, SeqCst);
            // Long enough for the tasks that share a window to overlap in it.
            std::thread::sleep(std::time::Duration::from_millis(20));
            self.running.fetch_sub(1, SeqCst);
            Err(EncodingError::FatalError("probe".to_string()))
        }

        fn validate_solution(&self, _solution: &Solution) -> Result<(), EncodingError> {
            Ok(())
        }
    }

    /// Takes longer to encode than any deadline under test.
    struct SlowEncoder;

    impl TychoEncoder for SlowEncoder {
        fn encode_solutions(
            &self,
            _solutions: Vec<Solution>,
        ) -> Result<Vec<EncodedSolution>, EncodingError> {
            std::thread::sleep(std::time::Duration::from_millis(500));
            Err(EncodingError::FatalError("slow".to_string()))
        }

        fn validate_solution(&self, _solution: &Solution) -> Result<(), EncodingError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_encode_until_deadline() {
        let encoder = encoder_with(Chain::Ethereum, Arc::new(SlowEncoder));
        let started = Instant::now();

        let quotes = encoder
            .encode_until(
                vec![quote_on_protocol("slow", "uniswap_v2")],
                EncodingOptions::new(0.01),
                Some(started + std::time::Duration::from_millis(10)),
            )
            .await
            .expect("a quote that misses the deadline is reported on its order");

        assert_eq!(quotes[0].status(), QuoteStatus::EncodingFailed);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "waited {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn test_encode_concurrency_stays_within_the_limit() {
        let probe = Arc::new(ConcurrencyProbe {
            running: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
        });
        let encoder = encoder_with(Chain::Ethereum, Arc::clone(&probe) as Arc<dyn TychoEncoder>);
        let quotes = (0..MAX_CONCURRENT_ENCODES * 2)
            .map(|i| quote_on_protocol(&format!("order-{i}"), "uniswap_v2"))
            .collect();

        encoder
            .encode(quotes, EncodingOptions::new(0.01))
            .await
            .expect("failing orders are reported on the orders");

        let peak = probe
            .peak
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(peak <= MAX_CONCURRENT_ENCODES, "{peak} encodes ran at once");
    }

    #[tokio::test]
    async fn test_encode_one_order_failing_of_two() {
        let encoder = real_encoder();
        let quotes = vec![
            quote_on_protocol("encodes", "uniswap_v2"),
            quote_on_protocol("fails", "no_such_protocol"),
        ];

        let result = encoder
            .encode(quotes, EncodingOptions::new(0.01))
            .await
            .expect("one failing order must not discard the other");

        assert_eq!(result[0].status(), QuoteStatus::Success);
        assert!(result[0].transaction().is_some());
        assert_eq!(result[1].status(), QuoteStatus::EncodingFailed);
        assert!(result[1].transaction().is_none());
    }

    #[tokio::test]
    async fn test_encode_every_order_failing() {
        let encoder = real_encoder();
        let quotes = vec![
            quote_on_protocol("fails", "no_such_protocol"),
            quote_on_protocol("also_fails", "no_such_protocol"),
        ];

        let result = encoder
            .encode(quotes, EncodingOptions::new(0.01))
            .await
            .expect("a failing order is reported on the order, not on the call");

        for quote in result {
            assert_eq!(quote.status(), QuoteStatus::EncodingFailed);
            assert!(quote.transaction().is_none());
        }
    }

    #[tokio::test]
    async fn test_encode_sets_transaction_on_successful_solution() {
        let encoder = real_encoder();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let encoding_options = EncodingOptions::new(0.01);

        let result = encoder
            .encode(vec![quote], encoding_options)
            .await
            .unwrap();

        assert!(result[0].transaction().is_some());
        let tx = result[0].transaction().unwrap();
        assert!(!tx.data().is_empty());
        // Data starts with a 4-byte function selector
        assert!(tx.data().len() > 4);
    }

    fn jit_router() -> Bytes {
        Bytes::from([0xDAu8; 20].as_ref())
    }

    #[tokio::test]
    async fn test_encode_jit_router_sends_the_same_calldata_to_the_jit_router() {
        let encoder = real_encoder()
            .with_jit_router(jit_router())
            .unwrap();
        let quote = || {
            make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]))
        };

        let through_router = encoder
            .encode(vec![quote()], EncodingOptions::new(0.01))
            .await
            .unwrap();
        let through_jit_router = encoder
            .encode(vec![quote()], EncodingOptions::new(0.01).with_jit_router(true))
            .await
            .unwrap();

        let router_tx = through_router[0].transaction().unwrap();
        let jit_tx = through_jit_router[0]
            .transaction()
            .unwrap();
        assert_eq!(router_tx.to(), encoder.router_address().unwrap());
        assert_eq!(jit_tx.to(), &jit_router());
        assert_eq!(jit_tx.data(), router_tx.data());
    }

    /// A request for the FyndJITRouter on a deployment without one still encodes, to the router.
    #[tokio::test]
    async fn test_encode_jit_router_falls_back_to_the_router_when_none_is_configured() {
        let encoder = real_encoder();
        let quote = || {
            make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]))
        };

        let through_router = encoder
            .encode(vec![quote()], EncodingOptions::new(0.01))
            .await
            .unwrap();
        let requested_jit_router = encoder
            .encode(vec![quote()], EncodingOptions::new(0.01).with_jit_router(true))
            .await
            .unwrap();

        let router_tx = through_router[0].transaction().unwrap();
        let tx = requested_jit_router[0]
            .transaction()
            .unwrap();
        assert_eq!(tx.to(), encoder.router_address().unwrap());
        assert_eq!(tx.data(), router_tx.data());
    }

    #[tokio::test]
    async fn test_encode_jit_router_keeps_vault_funded_swaps_on_the_router() {
        let encoder = real_encoder()
            .with_jit_router(jit_router())
            .unwrap();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
        let options = EncodingOptions::new(0.01)
            .with_jit_router(true)
            .with_transfer_type(UserTransferType::UseVaultsFunds);

        let result = encoder
            .encode(vec![quote], options)
            .await
            .unwrap();

        let tx = result[0].transaction().unwrap();
        assert_eq!(tx.to(), encoder.router_address().unwrap());
        assert!(tx.data().len() > 4);
    }

    #[test]
    fn test_with_jit_router_fails_without_a_router() {
        let registry = SwapEncoderRegistry::new(Chain::Starknet);
        let encoder = Encoder::new(Chain::Starknet, registry).unwrap();

        let result = encoder.with_jit_router(jit_router());

        assert!(matches!(result, Err(SolveError::EncodingUnavailable(_))));
    }

    /// Argument layout of `singleSwap(uint256,address,address,uint256,uint256,address,
    /// (uint32,address,uint256,uint256,bytes),bytes)`.
    type SingleSwapCalldata = (
        U256,
        EvmAddress,
        EvmAddress,
        U256,
        U256,
        EvmAddress,
        (u32, EvmAddress, U256, U256, EvmBytes),
        EvmBytes,
    );

    #[tokio::test]
    async fn test_encode_calldata_amounts_and_client_fee_units() {
        let encoder = real_encoder();
        let quote = make_order_quote(1_000_000_000)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
        let amount_in = quote.amount_in().clone();
        let amount_out = quote.amount_out().clone();
        let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

        let result = encoder
            .encode(vec![quote], opts)
            .await
            .unwrap();

        let tx = result[0].transaction().unwrap();
        let breakdown = result[0].fee_breakdown().unwrap();
        let (encoded_amount_in, _, _, expected_amount_out, min_amount_out, _, client_fee, _) =
            <SingleSwapCalldata as SolValue>::abi_decode_params(&tx.data()[4..]).unwrap();

        assert_eq!(encoded_amount_in, biguint_to_u256(&amount_in));
        // The quoted output is the router's positive-slippage baseline.
        assert_eq!(expected_amount_out, biguint_to_u256(&amount_out));
        assert_eq!(min_amount_out, biguint_to_u256(breakdown.min_amount_received()));
        assert!(min_amount_out < expected_amount_out);
        // 100 bps, scaled into the FeeCalculator's 1e8 fee units.
        assert_eq!(client_fee.0, 1_000_000);
    }

    #[tokio::test]
    async fn test_encode_with_slippage_above_20_percent() {
        let encoder = real_encoder();
        let quote = make_order_quote(1_000_000_000)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let result = encoder
            .encode(vec![quote], EncodingOptions::new(0.25))
            .await
            .expect("the router no longer caps how far minAmountOut sits below the quote");

        assert!(result[0].transaction().is_some());
    }

    #[tokio::test]
    async fn test_encode_with_zero_min_amount_out() {
        let encoder = real_encoder();
        let quote = make_order_quote(1_000_000_000)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let opts = EncodingOptions::new(1.0);
        let err = encoder
            .prepare_solution(&quote, &opts, &encoder.router_fees().snapshot())
            .expect_err("100% slippage leaves nothing for the router's floor");
        assert!(
            err.to_string()
                .contains("minimum amount out is zero"),
            "got {err:?}"
        );

        let result = encoder
            .encode(vec![quote], opts)
            .await
            .expect("a failing order is reported on the order, not on the call");
        assert_eq!(result[0].status(), QuoteStatus::EncodingFailed);
    }

    #[test]
    fn test_prepare_solution_origin() {
        let encoder = real_encoder();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let prepared = encoder
            .prepare_solution(
                &quote,
                &EncodingOptions::new(0.01),
                &encoder.router_fees().snapshot(),
            )
            .expect("a valid quote prepares a solution");

        assert_eq!(prepared.solution.origin(), Some(quote.sender()));
    }

    #[tokio::test]
    async fn test_encode_with_client_fee_params() {
        let encoder = real_encoder();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let fee = crate::ClientFeeParams::new(
            100,
            Bytes::from(make_address(0xBB).as_ref()),
            BigUint::from(0u64),
            1_893_456_000u64,
            Bytes::from(vec![0xAB; 65]),
        );
        let encoding_options = EncodingOptions::new(0.01).with_client_fee_params(fee);

        let result = encoder
            .encode(vec![quote], encoding_options)
            .await
            .unwrap();

        assert!(result[0].transaction().is_some());
        let tx = result[0].transaction().unwrap();
        assert!(!tx.data().is_empty());
        // Calldata with fee params should be longer than without
        assert!(tx.data().len() > 4);
    }

    #[tokio::test]
    async fn test_encode_without_client_fee_produces_transaction() {
        let encoder = real_encoder();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let encoding_options = EncodingOptions::new(0.01);

        let result = encoder
            .encode(vec![quote], encoding_options)
            .await
            .unwrap();

        assert!(result[0].transaction().is_some());
    }

    /// Encodes one quote whose route carries `fallback_amount_out`, at 1% slippage on a quoted
    /// 990 out.
    async fn encode_with_fallback(fallback_amount_out: u64) -> OrderQuote {
        let encoder = real_encoder();
        let mut route = make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]);
        route.set_fallback_amount_out(BigUint::from(fallback_amount_out));
        let quote = make_order_quote(990).with_route(route);

        encoder
            .encode(vec![quote], EncodingOptions::new(0.01))
            .await
            .expect("encode")
            .remove(0)
    }

    /// A fallback that pays less than the user's accepted slippage misses the floor: the floor
    /// stays where the user put it, so the route would only revert. The router drops such a
    /// candidate before ranking.
    #[rstest]
    #[case::below_the_floor(500, false)]
    #[case::above_the_floor(985, true)]
    fn test_fallback_clears_min_amount_out(#[case] fallback: u64, #[case] clears: bool) {
        let encoder = real_encoder();
        let mut route = make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]);
        route.set_fallback_amount_out(BigUint::from(fallback));
        let quote = make_order_quote(990).with_route(route);

        assert_eq!(
            encoder
                .fallback_clears_min_amount_out(&quote, &EncodingOptions::new(0.01))
                .expect("floor check"),
            clears
        );
    }

    /// A route without a pAMM leg carries no fallback amount, so there is no floor to miss.
    #[test]
    fn test_fallback_clears_min_amount_out_without_a_fallback_amount() {
        let encoder = real_encoder();
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        assert!(encoder
            .fallback_clears_min_amount_out(&quote, &EncodingOptions::new(0.01))
            .expect("floor check"));
    }

    /// A fallback that clears the floor changes nothing: `min_amount_out` still describes the
    /// venue quote less fees and the user's slippage.
    #[tokio::test]
    async fn test_encode_keeps_floor_when_fallback_clears_it() {
        let encoder = real_encoder();
        let venue_quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
        let venue = encoder
            .encode(vec![venue_quote], EncodingOptions::new(0.01))
            .await
            .expect("encode")
            .remove(0);

        let with_fallback = encode_with_fallback(985).await;

        let venue_fees = venue
            .fee_breakdown()
            .expect("venue fee breakdown");
        let fallback_fees = with_fallback
            .fee_breakdown()
            .expect("fallback fee breakdown");

        assert_eq!(with_fallback.status(), QuoteStatus::Success);
        assert!(with_fallback.transaction().is_some());
        assert_eq!(fallback_fees.min_amount_received(), venue_fees.min_amount_received());
        assert_eq!(fallback_fees.router_fee(), venue_fees.router_fee());
        assert_eq!(fallback_fees.client_fee(), venue_fees.client_fee());
        assert_eq!(fallback_fees.max_slippage(), venue_fees.max_slippage());
    }

    /// The pAMM address tycho's `FallbackSwapEncoder` reads off the component, and the Uniswap V3
    /// pool `select_fallback` stamped on the leg.
    const PAMM_ADDRESS: &str = "0x1111111111111111111111111111111111111111";
    const FALLBACK_POOL: &str = "0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640";

    /// A quote whose single leg is a pAMM on the `fallback:` family, stamped with a Uniswap V3
    /// fallback pool as `price_through_fallbacks` leaves it: a `FallbackLeg` on the swap and a
    /// `fallback_amount_out` on the route that clears the 1% floor the tests encode at.
    fn quote_with_fallback_leg() -> OrderQuote {
        quote_with_fallback_leg_on(Box::new(MockProtocolSim::default()))
    }

    /// [`quote_with_fallback_leg`] with its pAMM leg priced on `state`.
    fn quote_with_fallback_leg_on(
        state: Box<dyn tycho_simulation::tycho_common::simulation::protocol_sim::ProtocolSim>,
    ) -> OrderQuote {
        let (token_in, token_out) = (make_address(0x01), make_address(0x02));
        let (tin, tout) = (make_token(token_in.clone()), make_token(token_out.clone()));
        let mut pamm = component_with_protocol(
            "0xpamm-weth-usdc",
            "fallback:fermiswap",
            &[tin.clone(), tout.clone()],
        );
        pamm.static_attributes
            .insert("pamm_address".to_string(), Bytes::from(PAMM_ADDRESS));
        let pool =
            component_with_protocol(FALLBACK_POOL, "uniswap_v3", &[tin.clone(), tout.clone()]);

        let mut swap = crate::types::Swap::new(
            pamm.id.clone(),
            pamm.protocol_system.clone(),
            token_in.clone(),
            token_out.clone(),
            BigUint::from(1000u64),
            BigUint::from(990u64),
            BigUint::from(50_000u64),
            pamm,
            state,
        );
        swap.set_fallback(crate::types::FallbackLeg::new(
            pool,
            Box::new(MockProtocolSim::default()),
            BigUint::from(985u64),
        ));
        let tokens = FxHashMap::from_iter([(token_in, tin), (token_out, tout)]);
        let mut route = crate::types::Route::new(vec![swap], tokens).expect("non-empty route");
        route.set_fallback_amount_out(BigUint::from(985u64));
        make_order_quote(990).with_route(route)
    }

    /// A `fallback:` leg encodes through tycho's default executor config, which ships the deployed
    /// `FallbackExecutor` from 0.420.0 on. The executor's swap data is
    /// `token_in ++ token_out ++ pamm ++ protocol byte ++ pool`, so the pool `select_fallback`
    /// chose is what the calldata carries.
    #[tokio::test]
    async fn test_encode_fallback_leg_through_the_default_executors() {
        let encoder = real_encoder();

        let result = encoder
            .encode(vec![quote_with_fallback_leg()], EncodingOptions::new(0.01))
            .await
            .expect("encode");

        assert_eq!(result[0].status(), QuoteStatus::Success, "{:?}", result[0]);
        let calldata = result[0]
            .transaction()
            .expect("transaction")
            .data();
        let uniswap_v3_protocol_byte = [0x01u8];
        let fallback_swap_data = [
            make_address(0x01).as_ref(),
            make_address(0x02).as_ref(),
            Bytes::from(PAMM_ADDRESS).as_ref(),
            &uniswap_v3_protocol_byte,
            Bytes::from(FALLBACK_POOL).as_ref(),
        ]
        .concat();
        assert!(
            calldata
                .windows(fallback_swap_data.len())
                .any(|window| window == fallback_swap_data),
            "calldata does not carry the fallback swap data: 0x{}",
            alloy::hex::encode(calldata)
        );
    }

    /// A pAMM leg encodes to the same calldata whether its state carries simulation overrides,
    /// none, or overrides that do not convert: encoding never reads them.
    #[rstest]
    #[case::without_overrides(None)]
    #[case::with_overrides(Some(pamm_fixtures::overrides(
        Some(26_201_954),
        [(0xa1, pamm_fixtures::storage(&[(0, 1)]))],
    )))]
    #[case::unconvertible_overrides(Some({
        let mut overrides = pamm_fixtures::overrides(Some(26_201_954), []);
        overrides
            .accounts
            .insert(Bytes::from(vec![0xa1; 19]), pamm_fixtures::storage(&[(0, 1)]));
        overrides
    }))]
    #[tokio::test]
    async fn test_encode_pamm_leg_whatever_its_overrides(
        #[case] overrides: Option<
            tycho_simulation::price_level_stream::overrides::PammSimulationOverrides,
        >,
    ) {
        let encoder = real_encoder();
        let state = Box::new(pamm_fixtures::pamm_state(overrides));

        let result = encoder
            .encode(vec![quote_with_fallback_leg_on(state)], EncodingOptions::new(0.01))
            .await
            .expect("encode");
        let reference = encoder
            .encode(vec![quote_with_fallback_leg()], EncodingOptions::new(0.01))
            .await
            .expect("encode");

        assert_eq!(result[0].status(), QuoteStatus::Success, "{:?}", result[0]);
        assert_eq!(
            result[0]
                .transaction()
                .map(|transaction| transaction.data()),
            reference[0]
                .transaction()
                .map(|transaction| transaction.data()),
        );
    }

    fn make_client_fee(bps: u16) -> crate::ClientFeeParams {
        crate::ClientFeeParams::new(
            bps,
            Bytes::from(make_address(0xBB).as_ref()),
            BigUint::from(0u64),
            1_893_456_000u64,
            Bytes::from(vec![]),
        )
    }

    /// FeeCalculator precision used in these tests: 100% = 100,000,000 fee units.
    const FEE_SCALE: u64 = 100_000_000;

    mod signature_offset {
        use super::*;

        #[tokio::test]
        async fn test_encode_with_client_fee_returns_signature_offset() {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            tx.client_fee_signature_offset()
                .expect("client_fee_signature_offset must be present with client fee");
        }

        #[tokio::test]
        async fn test_encode_without_client_fee_has_no_signature_offset() {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01);

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            assert!(tx
                .client_fee_signature_offset()
                .is_none());
        }

        #[tokio::test]
        async fn test_signature_offset_allows_patching() {
            let encoder = real_encoder();
            let real_sig = vec![0xFF; 65];
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            let offset = tx
                .client_fee_signature_offset()
                .unwrap();

            let mut calldata = tx.data().to_vec();
            calldata[offset..offset + 65].copy_from_slice(&real_sig);
            assert_eq!(&calldata[offset..offset + 65], &real_sig[..]);
        }

        #[tokio::test]
        async fn test_encode_with_contract_signature() {
            let encoder = real_encoder();
            let contract_sig = vec![0xAB; 130];
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let client_fee = crate::ClientFeeParams::new(
                100,
                Bytes::from(make_address(0xBB).as_ref()),
                BigUint::from(0u64),
                1_893_456_000u64,
                Bytes::from(contract_sig.clone()),
            );
            let opts = EncodingOptions::new(0.01).with_client_fee_params(client_fee);

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            let offset = tx
                .client_fee_signature_offset()
                .unwrap();
            let calldata = tx.data();
            let length_word = U256::from_be_slice(&calldata[offset - 32..offset]);
            assert_eq!(length_word, U256::from(contract_sig.len()));
            assert_eq!(&calldata[offset..offset + contract_sig.len()], &contract_sig[..]);
        }
    }

    mod calldata_watermark {
        use super::*;

        #[tokio::test]
        async fn test_encode_appends_calldata_watermark() {
            let encoder = real_encoder().with_calldata_watermark("fynd");
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

            let result = encoder
                .encode(vec![quote], EncodingOptions::new(0.01))
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            assert!(
                tx.data().ends_with(b"fynd"),
                "calldata must end with the watermark bytes, got suffix {:?}",
                &tx.data()[tx.data().len().saturating_sub(4)..]
            );
        }

        #[tokio::test]
        async fn test_encode_without_watermark_leaves_calldata_unchanged() {
            let make_quote = || {
                make_order_quote(990)
                    .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]))
            };

            let plain = real_encoder()
                .encode(vec![make_quote()], EncodingOptions::new(0.01))
                .await
                .unwrap();
            let watermarked = real_encoder()
                .with_calldata_watermark("fynd")
                .encode(vec![make_quote()], EncodingOptions::new(0.01))
                .await
                .unwrap();

            let plain_data = plain[0].transaction().unwrap().data();
            let watermarked_data = watermarked[0]
                .transaction()
                .unwrap()
                .data();
            // The watermark is a pure suffix: stripping it yields the unwatermarked calldata.
            assert_eq!(*plain_data, watermarked_data[..watermarked_data.len() - 4]);
        }

        #[tokio::test]
        async fn test_request_watermark_replaces_encoder_watermark() {
            let encoder = real_encoder().with_calldata_watermark("fynd");
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_calldata_watermark("propeller/acme");

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let data = result[0].transaction().unwrap().data();
            assert!(data.ends_with(b"propeller/acme"), "request watermark must be the suffix");
            let before_suffix = &data[..data.len() - b"propeller/acme".len()];
            assert!(!before_suffix.ends_with(b"fynd"), "encoder watermark must not be stamped too");
        }

        #[tokio::test]
        async fn test_request_watermark_applies_without_encoder_watermark() {
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_calldata_watermark("propeller/acme");

            let result = real_encoder()
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let data = result[0].transaction().unwrap().data();
            assert!(data.ends_with(b"propeller/acme"));
        }

        #[tokio::test]
        async fn test_watermarked_calldata_still_decodes() {
            let encoder = real_encoder().with_calldata_watermark("fynd");
            let quote = make_order_quote(1_000_000_000)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let amount_in = quote.amount_in().clone();
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            // Solidity's ABI decoder ignores trailing calldata, so decoding the args without the
            // 4-byte watermark suffix must still work.
            let (encoded_amount_in, _, _, _, _, _, _, _) =
                <SingleSwapCalldata as SolValue>::abi_decode_params(
                    &tx.data()[4..tx.data().len() - 4],
                )
                .unwrap();
            assert_eq!(encoded_amount_in, biguint_to_u256(&amount_in));
        }

        #[tokio::test]
        async fn test_signature_offset_unaffected_by_watermark() {
            let encoder = real_encoder().with_calldata_watermark("fynd");
            let real_sig = vec![0xFF; 65];
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            let offset = tx
                .client_fee_signature_offset()
                .unwrap();

            let mut calldata = tx.data().to_vec();
            calldata[offset..offset + 65].copy_from_slice(&real_sig);
            assert_eq!(&calldata[offset..offset + 65], &real_sig[..]);
            assert!(calldata.ends_with(b"fynd"));
        }
    }

    mod fee_breakdown {
        use super::*;

        #[test]
        fn test_calculate_fee_breakdown() {
            // 10 bps router fee on output, 20% router share of the client fee, 1% client fee.
            let rates = FeeRates::new(100_000, 20_000_000, FEE_SCALE);

            let breakdown =
                Encoder::calculate_fee_breakdown(&BigUint::from(1_000_000u64), 100, 0.0, rates)
                    .unwrap();

            // total client fee = 1% of 1_000_000 = 10_000; router takes 20% of it = 2_000.
            // router fee on output = 0.1% of 1_000_000 = 1_000.
            assert_eq!(*breakdown.client_fee(), BigUint::from(8_000u64));
            assert_eq!(*breakdown.router_fee(), BigUint::from(3_000u64));
            assert_eq!(*breakdown.min_amount_received(), BigUint::from(989_000u64));
        }

        #[test]
        fn test_calculate_fee_breakdown_zero_fees() {
            let rates = FeeRates::new(0, 0, FEE_SCALE);

            let breakdown =
                Encoder::calculate_fee_breakdown(&BigUint::from(1_000_000u64), 0, 0.0, rates)
                    .unwrap();

            assert_eq!(*breakdown.client_fee(), BigUint::ZERO);
            assert_eq!(*breakdown.router_fee(), BigUint::ZERO);
            assert_eq!(*breakdown.min_amount_received(), BigUint::from(1_000_000u64));
        }

        #[test]
        fn test_calculate_fee_breakdown_fee_too_high() {
            // 100% client fee plus any router fee on output exceeds the maximum.
            let rates = FeeRates::new(1, 0, FEE_SCALE);

            let result =
                Encoder::calculate_fee_breakdown(&BigUint::from(1_000_000u64), 10_000, 0.0, rates);

            assert!(result.is_err());
        }

        #[test]
        fn test_calculate_fee_breakdown_fees_take_everything() {
            // A 100% client fee alone leaves nothing for the receiver.
            let rates = FeeRates::new(0, 0, FEE_SCALE);

            let result =
                Encoder::calculate_fee_breakdown(&BigUint::from(1_000_000u64), 10_000, 0.0, rates);

            assert!(result.is_err());
        }

        #[tokio::test]
        async fn test_encode_uses_custom_fees_for_client_fee_receiver() {
            let encoder = real_encoder();
            // Default 1% router fee on output; receiver 0xBB pays no router fees at all.
            let custom =
                FxHashMap::from_iter([(Bytes::from(make_address(0xBB).as_ref()), (0u32, 0u32))]);
            encoder
                .router_fees()
                .set(RouterFees::new(FEE_SCALE, 1_000_000, 20_000_000, custom));
            let quote = make_order_quote(1_000_000_000)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.0).with_client_fee_params(make_client_fee(100));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let breakdown = result[0].fee_breakdown().unwrap();
            assert_eq!(*breakdown.router_fee(), BigUint::ZERO);
            // Client keeps the full 1% fee since the router's share is overridden to zero.
            assert_eq!(*breakdown.client_fee(), BigUint::from(10_000_000u64));
        }

        #[tokio::test]
        async fn test_encode_falls_back_to_sender() {
            let encoder = real_encoder();
            // The order sender (0xAA) has a custom zero router fee on output; client-fee share
            // inherits the 20% default.
            let custom = FxHashMap::from_iter([(
                Bytes::from(make_address(0xAA).as_ref()),
                (0u32, 20_000_000u32),
            )]);
            encoder
                .router_fees()
                .set(RouterFees::new(FEE_SCALE, 1_000_000, 20_000_000, custom));
            let quote = make_order_quote(1_000_000_000)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

            let result = encoder
                .encode(vec![quote], EncodingOptions::new(0.0))
                .await
                .unwrap();

            let breakdown = result[0].fee_breakdown().unwrap();
            assert_eq!(*breakdown.router_fee(), BigUint::ZERO);
        }

        #[tokio::test]
        async fn test_encode_unknown_client() {
            let encoder = real_encoder();
            encoder
                .router_fees()
                .set(RouterFees::new(
                    FEE_SCALE,
                    1_000_000,
                    20_000_000,
                    rustc_hash::FxHashMap::default(),
                ));
            let quote = make_order_quote(1_000_000_000)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

            let result = encoder
                .encode(vec![quote], EncodingOptions::new(0.0))
                .await
                .unwrap();

            let breakdown = result[0].fee_breakdown().unwrap();
            // 1% of 1_000_000_000.
            assert_eq!(*breakdown.router_fee(), BigUint::from(10_000_000u64));
        }
    }

    #[rstest]
    #[case::half_percent(0.005, 50)]
    #[case::zero(0.0, 0)]
    #[case::twenty_percent(0.2, 2_000)]
    #[case::above_one(1.5, 10_000)]
    #[case::negative(-0.1, 0)]
    fn test_slippage_bps(#[case] slippage: f64, #[case] expected_bps: u32) {
        assert_eq!(slippage_bps(slippage), expected_bps);
    }

    #[test]
    fn test_try_from_sets_no_signed_quote_limit() {
        let quote = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));

        let solution = Solution::try_from(&quote).unwrap();

        assert_eq!(solution.swaps()[0].max_signed_quote_shortfall_bps(), None);
    }

    /// Answers every solution with a signed-quote shortfall, keeping the limit each swap carried.
    #[derive(Default)]
    struct ShortfallTychoEncoder {
        limits: std::sync::Mutex<Vec<Option<u32>>>,
    }

    impl TychoEncoder for ShortfallTychoEncoder {
        fn encode_solutions(
            &self,
            solutions: Vec<Solution>,
        ) -> Result<Vec<EncodedSolution>, EncodingError> {
            let mut limits = self
                .limits
                .lock()
                .expect("the limits lock is not poisoned");
            for solution in &solutions {
                for swap in solution.swaps() {
                    limits.push(swap.max_signed_quote_shortfall_bps());
                }
            }
            Err(EncodingError::RecoverableError(
                "rfq:hashflow signed 80 bps below its price levels; the swap allows 50 bps"
                    .to_string(),
            ))
        }

        fn validate_solution(&self, _solution: &Solution) -> Result<(), EncodingError> {
            Ok(())
        }
    }

    #[test]
    fn test_encode_fails_on_signed_quote_shortfall() {
        let tycho_encoder = Arc::new(ShortfallTychoEncoder::default());
        let encoder = encoder_with(Chain::Ethereum, tycho_encoder.clone());
        let mut quote = make_order_quote(990).with_route(make_route_with_tokens(&[
            (make_address(0x01), make_address(0x02)),
            (make_address(0x02), make_address(0x03)),
        ]));
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        // `encode` runs this on a blocking thread, which the local recorder does not reach.
        metrics::with_local_recorder(&recorder, || {
            encoder.encode_quote(
                &*tycho_encoder,
                &mut quote,
                &EncodingOptions::new(0.005),
                &encoder.router_fees().snapshot(),
            )
        })
        .expect_err("the signed quote falls short of the slippage");

        assert_eq!(
            *tycho_encoder
                .limits
                .lock()
                .expect("the limits lock is not poisoned"),
            vec![Some(50), Some(50)]
        );
        let rejections: Vec<_> = crate::tests::metrics::recorded_metrics(&snapshotter)
            .into_iter()
            .filter(|(metric, _, _)| metric == "rfq_slippage_rejections_total")
            .collect();
        assert_eq!(
            rejections,
            vec![(
                "rfq_slippage_rejections_total".to_string(),
                vec!["protocol=rfq:hashflow".to_string(), "route_shape=multi_hop".to_string()],
                metrics_util::debugging::DebugValue::Counter(1),
            )]
        );
    }

    #[test]
    fn test_record_signed_quote_shortfall_route_shapes() {
        let (a, b, c) = (make_address(0x01), make_address(0x02), make_address(0x03));
        let single_hop =
            make_order_quote(990).with_route(make_route_with_tokens(&[(a.clone(), b.clone())]));
        let multi_hop = make_order_quote(990)
            .with_route(make_route_with_tokens(&[(a.clone(), b.clone()), (b.clone(), c)]));
        let split_tokens = FxHashMap::from_iter([
            (a.clone(), make_token(a.clone())),
            (b.clone(), make_token(b.clone())),
        ]);
        let split = make_order_quote(990).with_route(
            crate::types::Route::new(
                vec![
                    make_route_swap_addrs(a.clone(), b.clone()).with_split(0.4),
                    make_route_swap_addrs(a, b),
                ],
                split_tokens,
            )
            .expect("non-empty route"),
        );
        let shortfall = EncodingError::RecoverableError(
            "rfq:bebop signed 80 bps below its price levels; the swap allows 50 bps".to_string(),
        );
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            for quote in [&single_hop, &multi_hop, &split] {
                record_signed_quote_shortfall(quote, &shortfall);
            }
            record_signed_quote_shortfall(&single_hop, &EncodingError::FatalError("x".into()));
            record_signed_quote_shortfall(
                &single_hop,
                &EncodingError::RecoverableError("the maker did not answer".into()),
            );
        });

        let mut shapes: Vec<_> = crate::tests::metrics::recorded_metrics(&snapshotter)
            .into_iter()
            .filter(|(metric, _, _)| metric == "rfq_slippage_rejections_total")
            .map(|(_, labels, value)| (labels[1].clone(), value))
            .collect();
        shapes.sort_by(|left, right| left.0.cmp(&right.0));
        let counter = |count| metrics_util::debugging::DebugValue::Counter(count);
        assert_eq!(
            shapes,
            vec![
                ("route_shape=multi_hop".to_string(), counter(1)),
                ("route_shape=single_hop".to_string(), counter(1)),
                ("route_shape=split".to_string(), counter(1)),
            ]
        );
    }

    mod encoding_hooks {
        use super::*;

        /// Rebuilds `solution` with the given receiver and amounts out.
        fn rebuilt_solution(
            solution: &Solution,
            receiver: Bytes,
            expected_amount_out: BigUint,
            min_amount_out: BigUint,
        ) -> Solution {
            let rebuilt = Solution::new(
                solution.sender().clone(),
                receiver,
                solution.token_in().clone(),
                solution.token_out().clone(),
                solution.amount_in().clone(),
                expected_amount_out,
                min_amount_out,
                solution.swaps().to_vec(),
            )
            .with_user_transfer_type(solution.user_transfer_type().clone());
            match solution.origin() {
                Some(origin) => rebuilt.with_origin(origin.clone()),
                None => rebuilt,
            }
        }

        /// Replaces the solution's expected amount out.
        #[derive(Debug)]
        struct SetExpectedAmountOut(BigUint);

        impl SolutionHook for SetExpectedAmountOut {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                Ok(rebuilt_solution(
                    &solution,
                    solution.receiver().clone(),
                    self.0.clone(),
                    solution.min_amount_out().clone(),
                ))
            }
        }

        /// Replaces the solution's minimum amount out.
        #[derive(Debug)]
        struct SetMinAmountOut(BigUint);

        impl SolutionHook for SetMinAmountOut {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                Ok(rebuilt_solution(
                    &solution,
                    solution.receiver().clone(),
                    solution.expected_amount_out().clone(),
                    self.0.clone(),
                ))
            }
        }

        /// Replaces the solution's receiver.
        #[derive(Debug)]
        struct SetReceiver(Bytes);

        impl SolutionHook for SetReceiver {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                Ok(rebuilt_solution(
                    &solution,
                    self.0.clone(),
                    solution.expected_amount_out().clone(),
                    solution.min_amount_out().clone(),
                ))
            }
        }

        /// Records the `min_amount_out` of the solution it receives and returns the solution.
        #[derive(Debug, Default)]
        struct RecordMinAmountOut {
            received: std::sync::Mutex<Option<BigUint>>,
        }

        impl SolutionHook for RecordMinAmountOut {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                *self.received.lock().unwrap() = Some(solution.min_amount_out().clone());
                Ok(solution)
            }
        }

        /// Writes its bytes over the client fee signature placeholder and records the length of the
        /// calldata it received.
        #[derive(Debug)]
        struct WriteClientFeeSignature {
            signature: [u8; 65],
            received_len: std::sync::Mutex<Option<usize>>,
        }

        impl CalldataHook for WriteClientFeeSignature {
            fn apply(
                &self,
                _quote: &OrderQuote,
                _solution: &Solution,
                encoded: &EncodedSolution,
                calldata: &mut [u8],
            ) -> Result<(), SolveError> {
                *self.received_len.lock().unwrap() = Some(calldata.len());
                let offset = encoded.client_fee_signature_offset();
                calldata[offset..offset + 65].copy_from_slice(&self.signature);
                Ok(())
            }
        }

        /// Fails the quote of one order and passes every other quote through.
        #[derive(Debug)]
        struct FailOrder {
            order_id: &'static str,
        }

        impl FailOrder {
            fn fail_if_order(&self, quote: &OrderQuote) -> Result<(), SolveError> {
                if quote.order_id() == self.order_id {
                    return Err(SolveError::FailedEncoding(
                        "the hook rejected this quote".to_string(),
                    ));
                }
                Ok(())
            }
        }

        impl SolutionHook for FailOrder {
            fn apply(
                &self,
                quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                self.fail_if_order(quote)?;
                Ok(solution)
            }
        }

        impl CalldataHook for FailOrder {
            fn apply(
                &self,
                quote: &OrderQuote,
                _solution: &Solution,
                _encoded: &EncodedSolution,
                _calldata: &mut [u8],
            ) -> Result<(), SolveError> {
                self.fail_if_order(quote)
            }
        }

        #[tokio::test]
        async fn test_solution_hook_changes_expected_amount_out() {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let hook = SetExpectedAmountOut(BigUint::from(1_500u64));
            let opts = EncodingOptions::new(0.01)
                .with_client_fee_params(make_client_fee(100))
                .with_solution_hook(Arc::new(hook));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            assert_eq!(result[0].status(), QuoteStatus::Success);
            let tx = result[0].transaction().unwrap();
            let (_, _, _, expected_amount_out, min_amount_out, _, _, _) =
                <SingleSwapCalldata as SolValue>::abi_decode_params(&tx.data()[4..]).unwrap();
            assert_eq!(expected_amount_out, U256::from(1_500u64));
            assert_eq!(*result[0].amount_out(), BigUint::from(1_500u64));
            let min_amount_received = result[0]
                .fee_breakdown()
                .unwrap()
                .min_amount_received();
            assert_eq!(min_amount_out, biguint_to_u256(min_amount_received));
            assert!(*min_amount_received > BigUint::from(990u64), "the floor follows the raise");
        }

        #[tokio::test]
        async fn test_solution_hook_with_client_fee() {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));
            let hook = Arc::new(RecordMinAmountOut::default());

            let without_hook = encoder
                .encode(vec![quote.clone()], opts.clone())
                .await
                .unwrap();
            encoder
                .encode(vec![quote], opts.with_solution_hook(hook.clone()))
                .await
                .unwrap();

            let received = hook
                .received
                .lock()
                .unwrap()
                .clone()
                .expect("the solution hook ran");
            assert_eq!(
                &received,
                without_hook[0]
                    .fee_breakdown()
                    .unwrap()
                    .min_amount_received()
            );
        }

        #[tokio::test]
        async fn test_solution_hook_raised_amount_out_fees() {
            let (route_amount_out, raise) = (1_000_000u64, 50_000u64);
            let raised_amount_out = BigUint::from(route_amount_out + raise);
            let encoder = real_encoder();
            let quote = make_order_quote(route_amount_out)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let without_hook = encoder
                .encode(vec![quote.clone()], opts.clone())
                .await
                .unwrap();
            let hook = SetExpectedAmountOut(raised_amount_out.clone());
            let with_hook = encoder
                .encode(vec![quote], opts.with_solution_hook(Arc::new(hook)))
                .await
                .unwrap();

            let unhooked_fees = without_hook[0].fee_breakdown().unwrap();
            let fees = with_hook[0].fee_breakdown().unwrap();
            let rates = FeeRates::new(100_000, 20_000_000, FEE_SCALE);
            let raised_fees =
                Encoder::calculate_fee_breakdown(&raised_amount_out, 100, 0.01, rates).unwrap();
            assert_eq!(fees.router_fee(), raised_fees.router_fee());
            assert_eq!(fees.client_fee(), raised_fees.client_fee());
            assert_eq!(fees.min_amount_received(), raised_fees.min_amount_received());
            assert_eq!(fees.max_slippage(), raised_fees.max_slippage());
            assert!(fees.min_amount_received() > unhooked_fees.min_amount_received());
            let tx = with_hook[0].transaction().unwrap();
            let (_, _, _, _, min_amount_out, _, _, _) =
                <SingleSwapCalldata as SolValue>::abi_decode_params(&tx.data()[4..]).unwrap();
            assert_eq!(min_amount_out, biguint_to_u256(raised_fees.min_amount_received()));
        }

        #[rstest]
        #[case::changed_min(Arc::new(SetMinAmountOut(BigUint::from(1u64))))]
        #[case::expected_below_min(Arc::new(SetExpectedAmountOut(BigUint::from(1u64))))]
        #[case::expected_lowered_above_min(Arc::new(SetExpectedAmountOut(BigUint::from(
            985u64
        ))))]
        #[case::changed_receiver(Arc::new(SetReceiver(Bytes::from(make_address(0xCC).as_ref()))))]
        #[case::changed_swaps(Arc::new(SetSwapUserData))]
        #[case::replaced_protocol_state(Arc::new(ReplaceProtocolState))]
        #[tokio::test]
        async fn test_solution_hook_invalid_output(#[case] hook: Arc<dyn SolutionHook>) {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_solution_hook(hook);

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .expect("an invalid hooked solution is reported on its quote, not on the call");

            assert_eq!(result[0].status(), QuoteStatus::EncodingFailed);
            assert!(result[0].transaction().is_none());
            assert_eq!(*result[0].amount_out(), BigUint::from(990u64));
        }

        /// Attaches subsidy terms and raises the expected amount out by the subsidy.
        #[derive(Debug)]
        struct AttachSubsidy;

        impl SolutionHook for AttachSubsidy {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                let amount = BigUint::from(5u64);
                let raised = rebuilt_solution(
                    &solution,
                    solution.receiver().clone(),
                    solution.expected_amount_out() + &amount,
                    solution.min_amount_out().clone(),
                );
                Ok(raised.with_subsidy(SubsidyTerms {
                    amount,
                    min_amount_in: BigUint::from(1u64),
                    nonce: B256::repeat_byte(0x11),
                    deadline: 1_000,
                    subsidized_swap_index: 0,
                }))
            }
        }

        #[test]
        fn test_solution_hook_may_attach_subsidy() {
            let address = |byte| Bytes::from(make_address(byte).as_ref());
            let solution = Solution::new(
                address(0xAA),
                address(0xAA),
                address(0x01),
                address(0x02),
                BigUint::from(1_000u64),
                BigUint::from(990u64),
                BigUint::from(980u64),
                vec![],
            );

            let hooked =
                Encoder::apply_solution_hook(&AttachSubsidy, &make_order_quote(990), solution)
                    .expect("a hook may attach subsidy terms");

            assert_eq!(
                hooked
                    .subsidy()
                    .map(|terms| terms.amount.clone()),
                Some(5u64.into())
            );
            assert_eq!(*hooked.expected_amount_out(), BigUint::from(995u64));
        }

        /// Encodes each solution without its subsidy terms, so a test can attach terms that the
        /// test chain has no subsidizing executor for.
        struct EncodeWithoutSubsidy(Box<dyn TychoEncoder>);

        impl TychoEncoder for EncodeWithoutSubsidy {
            fn encode_solutions(
                &self,
                solutions: Vec<Solution>,
            ) -> Result<Vec<EncodedSolution>, EncodingError> {
                let unsubsidized = solutions
                    .iter()
                    .map(|solution| {
                        rebuilt_solution(
                            solution,
                            solution.receiver().clone(),
                            solution.expected_amount_out().clone(),
                            solution.min_amount_out().clone(),
                        )
                    })
                    .collect();
                self.0.encode_solutions(unsubsidized)
            }

            fn validate_solution(&self, _solution: &Solution) -> Result<(), EncodingError> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn test_encode_reports_subsidy_amount() {
            let registry = SwapEncoderRegistry::new(Chain::Ethereum)
                .add_default_encoders(None)
                .unwrap();
            let tycho_encoder = TychoRouterEncoderBuilder::new()
                .chain(Chain::Ethereum)
                .swap_encoder_registry(registry)
                .build()
                .unwrap();
            let encoder =
                encoder_with(Chain::Ethereum, Arc::new(EncodeWithoutSubsidy(tycho_encoder)));
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_solution_hook(Arc::new(AttachSubsidy));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            assert_eq!(result[0].status(), QuoteStatus::Success);
            assert_eq!(result[0].subsidy_amount(), Some(&BigUint::from(5u64)));
            assert_eq!(*result[0].amount_out(), BigUint::from(995u64));
        }

        #[tokio::test]
        async fn test_raised_floor_keeps_subsidy() {
            let registry = SwapEncoderRegistry::new(Chain::Ethereum)
                .add_default_encoders(None)
                .unwrap();
            let tycho_encoder = TychoRouterEncoderBuilder::new()
                .chain(Chain::Ethereum)
                .swap_encoder_registry(registry)
                .build()
                .unwrap();
            let encoder =
                encoder_with(Chain::Ethereum, Arc::new(EncodeWithoutSubsidy(tycho_encoder)));
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_solution_hook(Arc::new(AttachSubsidy));

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            assert_eq!(result[0].status(), QuoteStatus::Success);
            assert_eq!(result[0].subsidy_amount(), Some(&BigUint::from(5u64)));
            assert_eq!(*result[0].amount_out(), BigUint::from(995u64));
            let fees = result[0].fee_breakdown().unwrap();
            assert_eq!(fees.min_amount_received() + fees.max_slippage(), BigUint::from(995u64));
        }

        #[tokio::test]
        async fn test_calldata_hook_with_watermark() {
            let encoder = real_encoder();
            let signature = [0xAB; 65];
            let hook = Arc::new(WriteClientFeeSignature {
                signature,
                received_len: std::sync::Mutex::new(None),
            });
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01)
                .with_client_fee_params(make_client_fee(100))
                .with_calldata_watermark("fynd")
                .with_calldata_hook(hook.clone());

            let result = encoder
                .encode(vec![quote], opts)
                .await
                .unwrap();

            let tx = result[0].transaction().unwrap();
            let offset = tx
                .client_fee_signature_offset()
                .unwrap();
            assert_eq!(&tx.data()[offset..offset + 65], &signature[..]);
            assert!(tx.data().ends_with(b"fynd"));
            let received_len = hook
                .received_len
                .lock()
                .unwrap()
                .expect("the calldata hook ran");
            assert_eq!(received_len, tx.data().len() - b"fynd".len());
        }

        #[rstest]
        #[case::solution_hook(
            EncodingOptions::new(0.01).with_solution_hook(Arc::new(FailOrder { order_id: "fails" }))
        )]
        #[case::calldata_hook(
            EncodingOptions::new(0.01).with_calldata_hook(Arc::new(FailOrder { order_id: "fails" }))
        )]
        #[tokio::test]
        async fn test_hook_error_with_two_quotes(#[case] opts: EncodingOptions) {
            let encoder = real_encoder();
            let quotes = vec![
                quote_on_protocol("encodes", "uniswap_v2"),
                quote_on_protocol("fails", "uniswap_v2"),
            ];

            let result = encoder
                .encode(quotes, opts)
                .await
                .expect("a hook error is reported on its quote, not on the call");

            assert_eq!(result[0].status(), QuoteStatus::Success);
            assert!(result[0].transaction().is_some());
            assert_eq!(result[1].status(), QuoteStatus::EncodingFailed);
            assert!(result[1].transaction().is_none());
        }

        /// Takes longer than any deadline under test.
        #[derive(Debug)]
        struct SlowHook;

        impl SolutionHook for SlowHook {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                std::thread::sleep(std::time::Duration::from_millis(500));
                Ok(solution)
            }
        }

        impl CalldataHook for SlowHook {
            fn apply(
                &self,
                _quote: &OrderQuote,
                _solution: &Solution,
                _encoded: &EncodedSolution,
                _calldata: &mut [u8],
            ) -> Result<(), SolveError> {
                std::thread::sleep(std::time::Duration::from_millis(500));
                Ok(())
            }
        }

        /// On a single-threaded runtime the deadline can fire only while the hook runs off it.
        #[rstest]
        #[case::solution_hook(EncodingOptions::new(0.01).with_solution_hook(Arc::new(SlowHook)))]
        #[case::calldata_hook(EncodingOptions::new(0.01).with_calldata_hook(Arc::new(SlowHook)))]
        #[tokio::test(flavor = "current_thread")]
        async fn test_encode_until_deadline_with_slow_hook(#[case] opts: EncodingOptions) {
            let encoder = real_encoder();
            let started = Instant::now();

            let quotes = encoder
                .encode_until(
                    vec![quote_on_protocol("slow", "uniswap_v2")],
                    opts,
                    Some(started + std::time::Duration::from_millis(10)),
                )
                .await
                .expect("a quote that misses the deadline is reported on its order");

            assert_eq!(quotes[0].status(), QuoteStatus::EncodingFailed);
            assert!(
                started.elapsed() < std::time::Duration::from_millis(500),
                "waited {:?}",
                started.elapsed()
            );
        }

        /// Sets `user_data` on the solution's first swap.
        #[derive(Debug)]
        struct SetSwapUserData;

        impl SolutionHook for SetSwapUserData {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                let mut swaps = solution.swaps().to_vec();
                swaps[0] = swaps[0]
                    .clone()
                    .with_user_data(Bytes::from(vec![0xEE]));
                Ok(solution.with_swaps(swaps))
            }
        }

        /// Replaces the protocol state of the solution's first swap with an equal, new one.
        #[derive(Debug)]
        struct ReplaceProtocolState;

        impl SolutionHook for ReplaceProtocolState {
            fn apply(
                &self,
                _quote: &OrderQuote,
                solution: Solution,
            ) -> Result<Solution, SolveError> {
                let mut swaps = solution.swaps().to_vec();
                swaps[0] = swaps[0]
                    .clone()
                    .with_protocol_state(Arc::new(MockProtocolSim::default()));
                Ok(solution.with_swaps(swaps))
            }
        }

        /// Flips the first byte of the swaps in the calldata, as a hook writing a signature into a
        /// swap would.
        #[derive(Debug)]
        struct ChangeSwapsByte;

        impl CalldataHook for ChangeSwapsByte {
            fn apply(
                &self,
                _quote: &OrderQuote,
                _solution: &Solution,
                encoded: &EncodedSolution,
                calldata: &mut [u8],
            ) -> Result<(), SolveError> {
                let swaps = encoded.swaps();
                let start = calldata
                    .windows(swaps.len())
                    .rposition(|window| window == swaps)
                    .expect("the calldata carries the encoded swaps");
                calldata[start] ^= 0xFF;
                Ok(())
            }
        }

        #[tokio::test]
        async fn test_calldata_hook_changes_swaps() {
            let encoder = real_encoder();
            let quote = make_order_quote(990)
                .with_route(make_route_with_tokens(&[(make_address(0x01), make_address(0x02))]));
            let opts = EncodingOptions::new(0.01).with_client_fee_params(make_client_fee(100));

            let without_hook = encoder
                .encode(vec![quote.clone()], opts.clone())
                .await
                .unwrap();
            let with_hook = encoder
                .encode(vec![quote], opts.with_calldata_hook(Arc::new(ChangeSwapsByte)))
                .await
                .unwrap();

            assert_eq!(with_hook[0].status(), QuoteStatus::Success);
            let tx = with_hook[0].transaction().unwrap();
            let (_, _, _, _, _, _, _, swaps) =
                <SingleSwapCalldata as SolValue>::abi_decode_params(&tx.data()[4..]).unwrap();
            let swaps_hash = |quote: &OrderQuote| {
                *quote
                    .fee_breakdown()
                    .unwrap()
                    .swaps_hash()
                    .unwrap()
            };
            assert_eq!(swaps_hash(&with_hook[0]), keccak256(&swaps).0);
            assert_ne!(swaps_hash(&with_hook[0]), swaps_hash(&without_hook[0]));
        }
    }

    mod router_call_decode {
        use super::*;
        use crate::{PermitDetails, PermitSingle as FyndPermitSingle};

        /// Decodes the calldata it is handed, as a hook that signs over it would, and keeps the
        /// result.
        #[derive(Debug, Default)]
        struct DecodeCall {
            decoded: std::sync::Mutex<Option<(RouterLayout, RouterCall)>>,
        }

        impl CalldataHook for DecodeCall {
            fn apply(
                &self,
                _quote: &OrderQuote,
                _solution: &Solution,
                encoded: &EncodedSolution,
                calldata: &mut [u8],
            ) -> Result<(), SolveError> {
                let function_signature = encoded.function_signature();
                let layout = RouterLayout::of(function_signature).expect("a router function");
                let call = RouterCall::decode(function_signature, calldata)?;
                *self.decoded.lock().unwrap() = Some((layout, call));
                Ok(())
            }
        }

        fn split_route() -> crate::types::Route {
            let (a, b) = (make_address(0x01), make_address(0x02));
            let tokens = FxHashMap::from_iter([
                (a.clone(), make_token(a.clone())),
                (b.clone(), make_token(b.clone())),
            ]);
            crate::types::Route::new(
                vec![
                    make_route_swap_addrs(a.clone(), b.clone()).with_split(0.4),
                    make_route_swap_addrs(a, b),
                ],
                tokens,
            )
            .expect("non-empty route")
        }

        fn with_permit2(options: EncodingOptions, encoder: &Encoder) -> EncodingOptions {
            let details = PermitDetails::new(
                Bytes::from(make_address(0x01).as_ref()),
                BigUint::from(1000u64),
                BigUint::from(u64::from(u32::MAX)),
                BigUint::ZERO,
            );
            let spender = encoder
                .router_address()
                .expect("a router")
                .clone();
            options
                .with_transfer_type(UserTransferType::TransferFromPermit2)
                .with_permit(FyndPermitSingle::new(
                    details,
                    spender,
                    BigUint::from(u64::from(u32::MAX)),
                ))
                .with_signature(Bytes::from(vec![0x11; 65]))
        }

        /// The decoder reads back what the encoder wrote, in every layout.
        #[rstest]
        #[case::sequential(false, false, RouterLayout::Sequential)]
        #[case::sequential_permit2(false, true, RouterLayout::SequentialPermit2)]
        #[case::split(true, false, RouterLayout::Split)]
        #[case::split_permit2(true, true, RouterLayout::SplitPermit2)]
        #[tokio::test]
        async fn test_decode_encoded_call(
            #[case] split: bool,
            #[case] permit2: bool,
            #[case] expected_layout: RouterLayout,
        ) {
            let encoder = real_encoder();
            let route = if split {
                split_route()
            } else {
                make_route_with_tokens(&[(make_address(0x01), make_address(0x02))])
            };
            let quote = make_order_quote(990).with_route(route);
            let client_fee = make_client_fee(100);
            let mut options = EncodingOptions::new(0.01).with_client_fee_params(client_fee.clone());
            if permit2 {
                options = with_permit2(options, &encoder);
            }
            let hook = Arc::new(DecodeCall::default());

            let result = encoder
                .encode(vec![quote.clone()], options.with_calldata_hook(hook.clone()))
                .await
                .unwrap();

            assert_eq!(result[0].status(), QuoteStatus::Success, "{:?}", result[0]);
            let (layout, call) = hook
                .decoded
                .lock()
                .unwrap()
                .take()
                .expect("the hook ran");
            let fee_breakdown = result[0].fee_breakdown().unwrap();
            assert_eq!(layout, expected_layout);
            assert_eq!(call.amount_in(), quote.amount_in());
            assert_eq!(call.expected_amount_out(), result[0].amount_out());
            assert_eq!(call.min_amount_out(), fee_breakdown.min_amount_received());
            assert_eq!(call.receiver(), quote.receiver());
            assert_eq!(call.client_fee().receiver(), client_fee.receiver());
            assert_eq!(*call.client_fee().deadline(), BigUint::from(client_fee.deadline()));
            assert_eq!(Some(&keccak256(call.swaps()).0), fee_breakdown.swaps_hash());
        }
    }
}
