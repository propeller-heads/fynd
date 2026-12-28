//! The rules a route with an exclusive leg must follow, and the route output an exclusive leg
//! produces.

use std::sync::{Arc, LazyLock};

use metrics::{counter, gauge};
use num_bigint::BigUint;
use num_traits::{CheckedSub, ToPrimitive};
use rustc_hash::FxHashMap;
use tracing::warn;
use tycho_simulation::tycho_common::models::Address;

use crate::{
    bps,
    derived::TokenGasPrices,
    exclusive_protocol::{protocol_of, SettleContext},
    feed::pyth_report::PythReport,
    types::{Commitment, OrderQuote, SurplusInfo, Swap},
};

/// How the exclusive legs of a route fit the rules for an exclusive route.
///
/// A route has one or more exclusive legs, at any hop, on any branch of a split route. The output
/// of each leg must reach the route's output token, and the swaps after each leg must not loop back
/// to a token already on their path. `pin_commitment` splits the surplus between the legs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExclusiveRouteShape {
    /// Every exclusive leg reaches the route's output token.
    Valid,
    /// The route has no exclusive leg.
    NoExclusiveLeg,
    /// For some exclusive leg, no swap carries its output to the output token, or the swaps after
    /// it loop back to a token already on their path.
    DoesNotReachOutput,
}

/// Whether `swap` is an exclusive leg: it goes through an exclusive component, or through a dual
/// pool priced with a grant.
pub(crate) fn is_exclusive_leg(swap: &Swap) -> bool {
    protocol_of(swap).is_some()
}

/// Whether any swap of `swaps` is an exclusive leg.
pub(crate) fn routes_through_exclusive(swaps: &[Swap]) -> bool {
    swaps.iter().any(is_exclusive_leg)
}

/// The exclusive legs of `quote`'s route, each with the part of the quote's surplus it captures, in
/// the route's output token (see [`pin_commitment`]). The part is `None` when the quote carries no
/// surplus. Empty when the route has no exclusive leg or a leg does not reach the output token.
pub(crate) fn exclusive_leg_captures(quote: &OrderQuote) -> Vec<(&Swap, Option<BigUint>)> {
    let Some(route) = quote.route() else {
        return Vec::new();
    };
    let swaps = route.swaps();
    let Some(legs) = route
        .output_token()
        .and_then(|output_token| exclusive_legs(swaps, &output_token))
    else {
        return Vec::new();
    };
    let parts = quote
        .surplus_amount()
        .map(|surplus| surplus_parts(&legs, surplus));
    legs.iter()
        .enumerate()
        .filter_map(|(i, leg)| {
            let part = parts
                .as_ref()
                .and_then(|parts| parts.get(i).cloned());
            swaps
                .get(leg.index)
                .map(|swap| (swap, part))
        })
        .collect()
}

/// Returns the shape of the exclusive legs of `swaps`, without incrementing metrics.
pub(crate) fn exclusive_route_shape(swaps: &[Swap], output_token: &Address) -> ExclusiveRouteShape {
    match exclusive_legs(swaps, output_token) {
        None => ExclusiveRouteShape::DoesNotReachOutput,
        Some(legs) if legs.is_empty() => ExclusiveRouteShape::NoExclusiveLeg,
        Some(_) => ExclusiveRouteShape::Valid,
    }
}

/// An exclusive leg of a route and the route output it produces.
pub(crate) struct ExclusiveLeg {
    /// The position of the leg in the route's swaps.
    index: usize,
    /// The route output the leg produces, as the exact fraction `(numerator, denominator)` of
    /// [`leg_route_output`]. The numerator is never zero.
    route_output: (BigUint, BigUint),
}

impl ExclusiveLeg {
    /// The route output the leg produces, rounded down: the weight of its part of the surplus and
    /// the base of its default fee. Zero for a leg that produces less than one unit.
    pub(crate) fn rounded_route_output(&self) -> BigUint {
        let (numerator, denominator) = &self.route_output;
        numerator / denominator
    }
}

/// Returns the exclusive legs of `swaps`, in route order, with the route output each produces.
///
/// Returns `None` when some exclusive leg does not reach `output_token`: no swap carries its output
/// there, or the swaps after it loop back to a token already on their path. An empty list means
/// the route has no exclusive leg.
pub(crate) fn exclusive_legs(swaps: &[Swap], output_token: &Address) -> Option<Vec<ExclusiveLeg>> {
    let mut legs = Vec::new();
    for (index, swap) in swaps.iter().enumerate() {
        if !is_exclusive_leg(swap) {
            continue;
        }
        let route_output = leg_route_output(swaps, swap, output_token)?;
        if route_output.0 == BigUint::ZERO {
            return None;
        }
        legs.push(ExclusiveLeg { index, route_output });
    }
    Some(legs)
}

/// Returns the route output that `leg`'s output produces, as the fraction
/// `(numerator, denominator)`.
///
/// A leg that outputs `output_token` produces its own output. Otherwise the leg gets the share of
/// its token's route output that its output makes up of all that the later swaps take of the
/// token. This is the average price of the pools after the leg. Returns `None` when the swaps after
/// the leg loop back to a token already on their path.
fn leg_route_output(
    swaps: &[Swap],
    leg: &Swap,
    output_token: &Address,
) -> Option<(BigUint, BigUint)> {
    if leg.token_out() == output_token {
        return Some((leg.amount_out().clone(), BigUint::from(1u8)));
    }
    let consumed = total_amount_in_for_token(swaps, leg.token_out());
    if consumed == BigUint::ZERO {
        return Some((BigUint::ZERO, BigUint::from(1u8)));
    }
    let (numerator, denominator) =
        token_route_output(swaps, leg.token_out(), output_token, &mut Vec::new())?;
    Some((leg.amount_out() * numerator, denominator * consumed))
}

/// Returns the route output that the swaps taking `token` produce from it, as the fraction
/// `(numerator, denominator)`, or `None` if they loop back to a token in `path`.
fn token_route_output(
    swaps: &[Swap],
    token: &Address,
    output_token: &Address,
    path: &mut Vec<Address>,
) -> Option<(BigUint, BigUint)> {
    if path.contains(token) {
        return None;
    }
    path.push(token.clone());

    let mut numerator = BigUint::ZERO;
    let mut denominator = BigUint::from(1u8);
    for swap in swaps
        .iter()
        .filter(|swap| swap.token_in() == token)
    {
        let (swap_numerator, swap_denominator) = if swap.token_out() == output_token {
            (swap.amount_out().clone(), BigUint::from(1u8))
        } else {
            let consumed = total_amount_in_for_token(swaps, swap.token_out());
            let (next_numerator, next_denominator) =
                token_route_output(swaps, swap.token_out(), output_token, path)?;
            (swap.amount_out() * next_numerator, next_denominator * consumed)
        };
        if swap_numerator == BigUint::ZERO {
            continue;
        }
        numerator = numerator * &swap_denominator + swap_numerator * &denominator;
        denominator *= swap_denominator;
    }

    path.pop();
    Some((numerator, denominator))
}

/// Returns how much of `token` the route's swaps take in.
fn total_amount_in_for_token(swaps: &[Swap], token: &Address) -> BigUint {
    swaps
        .iter()
        .filter(|swap| swap.token_in() == token)
        .map(|swap| swap.amount_in())
        .sum()
}

/// Environment variable overriding [`DEFAULT_USER_IMPROVEMENT_SHARE_BPS`].
const ENV_USER_IMPROVEMENT_SHARE_BPS: &str = "EXCLUSIVE_ROUTE_USER_SHARE_BPS";

/// Share of an exclusive route's improvement over the public market that is handed to the user,
/// in basis points of that improvement: `1_000` gives the user a tenth of it.
const DEFAULT_USER_IMPROVEMENT_SHARE_BPS: u32 = 1_000;

/// Wei per whole gas token. The exclusive metrics report whole gas tokens, not wei.
pub(crate) const WEI_PER_GAS_TOKEN: f64 = 1e18;

/// The configured user share, parsed from [`ENV_USER_IMPROVEMENT_SHARE_BPS`].
pub(crate) static USER_IMPROVEMENT_SHARE_BPS: LazyLock<u32> =
    LazyLock::new(user_improvement_share_bps_env);

/// Reads the user share from the environment, falling back to
/// [`DEFAULT_USER_IMPROVEMENT_SHARE_BPS`] when the variable is unset or unusable.
fn user_improvement_share_bps_env() -> u32 {
    let Ok(raw) = std::env::var(ENV_USER_IMPROVEMENT_SHARE_BPS) else {
        return DEFAULT_USER_IMPROVEMENT_SHARE_BPS;
    };
    match parse_user_improvement_share_bps(&raw) {
        Some(bps) => bps,
        None => {
            let denominator = bps::DENOMINATOR;
            warn!(
                value = %raw,
                default_bps = DEFAULT_USER_IMPROVEMENT_SHARE_BPS,
                "{ENV_USER_IMPROVEMENT_SHARE_BPS} must be an integer from 0 to \
                 {denominator} basis points; using the default",
            );
            DEFAULT_USER_IMPROVEMENT_SHARE_BPS
        }
    }
}

/// Parses a user share in basis points, rejecting anything above the whole improvement — a share
/// over `10_000` bps would commit more output than the route produces.
fn parse_user_improvement_share_bps(raw: &str) -> Option<u32> {
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|share| *share <= bps::DENOMINATOR)
}

/// Returns the part of `improvement` handed to the user, `user_share_bps` of it.
///
/// Rounded up, so a share that would otherwise round away still moves the price in the user's
/// favour. Never exceeds `improvement`, so the commitment it feeds stays within what the route
/// produces.
fn user_improvement_amount(improvement: &BigUint, user_share_bps: u32) -> BigUint {
    let denominator = BigUint::from(bps::DENOMINATOR);
    (improvement * BigUint::from(user_share_bps) + (&denominator - 1u32)) / denominator
}

/// What a route pays: the amount out, and the amount out net of gas.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteOutput<'a> {
    pub(crate) amount_out: &'a BigUint,
    pub(crate) amount_out_net_gas: &'a BigUint,
}

impl<'a> RouteOutput<'a> {
    pub(crate) fn from_quote(quote: &'a OrderQuote) -> Self {
        Self { amount_out: quote.amount_out(), amount_out_net_gas: quote.amount_out_net_gas() }
    }
}

/// Returns the amount to commit against a successful public route:
/// `max(public_amount_out, required_net + gas)`.
///
/// Returns `None` if the exclusive route fails a gate. It must match the public output net of
/// gas, and it must produce at least the public output. `combine_with_surplus` gives the reason for
/// each bound.
pub(crate) fn matched_commitment(
    public_reference: RouteOutput<'_>,
    exclusive_candidate: RouteOutput<'_>,
    user_share_bps: u32,
) -> Option<BigUint> {
    // The candidate route must match the public reference net-of-gas; anything it produces on
    // top is the improvement, of which the user keeps a share (the user improvement amount).
    let public_net_amount_out = public_reference.amount_out_net_gas;
    if exclusive_candidate.amount_out_net_gas < public_net_amount_out {
        return None;
    }
    let improvement = exclusive_candidate.amount_out_net_gas - public_net_amount_out;
    let required_net_amount_out =
        public_net_amount_out + user_improvement_amount(&improvement, user_share_bps);

    // Exact-in assumption: everything below compares and commits output amounts. For exact-out
    // orders this comparison would have to run on amount_in instead (see function docs).
    // We promise the user at least the public route's output. A private route that produces
    // less can't keep that promise, so we skip it — even when its gas savings make it better net.
    let public_amount_out = public_reference.amount_out;
    if exclusive_candidate.amount_out < public_amount_out {
        return None;
    }

    // Gas the user pays to execute the exclusive route, in output-token terms.
    let gas_cost = exclusive_candidate.amount_out - exclusive_candidate.amount_out_net_gas;
    Some((required_net_amount_out + gas_cost).max(public_amount_out.clone()))
}

/// Sets `exclusive_candidate` to `committed_amount_out`. This sets the committed amount on each
/// leg, sets `amount_out` and `amount_out_net_gas`, and attaches the `SurplusInfo`.
///
/// The exclusive components capture all output above the commitment. Each exclusive leg captures
/// a part of the surplus in proportion to the route output it produces, capped at that output.
/// Two legs in sequence both produce the whole route output, so each captures half. Rounding and
/// the cap leave any remainder with the user.
pub(crate) fn pin_commitment(
    exclusive_candidate: &OrderQuote,
    committed_amount_out: BigUint,
    token_prices: Option<&TokenGasPrices>,
) -> OrderQuote {
    let exclusive_route_amount_out = exclusive_candidate.amount_out();
    let exclusive_gas_cost = exclusive_route_amount_out - exclusive_candidate.amount_out_net_gas();
    let surplus_amount = exclusive_route_amount_out - &committed_amount_out;

    record_gas_token_amount(
        "exclusive_fee_amount",
        exclusive_candidate,
        &surplus_amount,
        token_prices,
    );

    let mut surplus_quote = exclusive_candidate.clone();

    // The router pins only routes whose legs all reach the output token.
    let legs = exclusive_candidate
        .route()
        .and_then(|route| exclusive_legs(route.swaps(), &route.output_token()?))
        .unwrap_or_default();

    if let Some(route) = surplus_quote.route_mut() {
        let committed = committed_leg_amounts(route.swaps(), &legs, &surplus_amount);
        let swaps = route.swaps_mut();
        for (leg, committed_swap_amount_out) in legs.iter().zip(committed) {
            if let Some(swap) = swaps.get_mut(leg.index) {
                swap.set_committed_amount_out(committed_swap_amount_out);
            }
        }
    }

    surplus_quote.set_amount_out(committed_amount_out.clone());

    // The user nets the committed amount minus the exclusive route's gas; in matched mode the
    // commitment is built so this is >= the public head's net, keeping the candidate list ranked
    // descending.
    surplus_quote.set_amount_out_net_gas(&committed_amount_out - &exclusive_gas_cost);

    let surplus_info = SurplusInfo::new(surplus_amount, committed_amount_out);
    surplus_quote.with_surplus(surplus_info)
}

/// The committed output of each of `legs`, the exclusive legs of `swaps`, when the route captures
/// `surplus` above its commitment. Each leg captures its part of the surplus (see
/// [`surplus_parts`]) in its own token. A leg past the end of `swaps` commits nothing.
fn committed_leg_amounts(swaps: &[Swap], legs: &[ExclusiveLeg], surplus: &BigUint) -> Vec<BigUint> {
    let parts = surplus_parts(legs, surplus);
    let mut committed = Vec::with_capacity(legs.len());
    for (leg, captured) in legs.iter().zip(parts) {
        let Some(swap) = swaps.get(leg.index) else {
            committed.push(BigUint::ZERO);
            continue;
        };
        // Convert into the leg's own token at the average price of the pools after the leg,
        // rounding down so any error is taken from the protocol, not the user. The user gets at
        // least the committed amount when those pools give less per unit as their input grows. A
        // leg that outputs the route's output token converts at a price of exactly 1.
        let (numerator, denominator) = &leg.route_output;
        let captured_swap_amount_out = &captured * swap.amount_out() * denominator / numerator;
        debug_assert!(
            captured_swap_amount_out <= *swap.amount_out(),
            "captured amount ({captured_swap_amount_out}) must not exceed the leg's output ({})",
            swap.amount_out(),
        );
        committed.push(swap.amount_out() - &captured_swap_amount_out);
    }
    committed
}

/// A commitment after each exclusive leg's protocol priced the leg as it settles on chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settlement {
    /// The route `amount_out` the user gets.
    pub(crate) committed_amount_out: BigUint,
    /// The signed price report each leg was quoted with, by the leg's position in the route.
    pub(crate) price_reports: Vec<(usize, Arc<PythReport>)>,
}

/// Prices each exclusive leg of `swaps` as it settles on chain, given the commitment
/// `committed_amount_out` of a route that pays `candidate`, and lowers the commitment by what the
/// legs pay out below their committed output. A leg whose protocol charges more than the grant fee
/// (a toxic swap through a Curve pool whose policy checks a Pyth report) pays out less.
///
/// Returns `None` when a leg cannot be quoted (no fresh report, a pricing failure), when a leg pays
/// out less on a route with more than one exclusive leg ([`pin_commitment`] would split the
/// shortfall between the legs, not charge it to the leg that pays less), or when the lowered
/// commitment no longer pays `public_reference`: its output, and its output net of gas.
pub(crate) fn settle_commitment(
    swaps: &[Swap],
    output_token: &Address,
    candidate: RouteOutput<'_>,
    public_reference: Option<RouteOutput<'_>>,
    committed_amount_out: BigUint,
    context: &SettleContext,
) -> Option<Settlement> {
    let legs = exclusive_legs(swaps, output_token)?;
    let surplus = candidate
        .amount_out
        .checked_sub(&committed_amount_out)?;
    let committed = committed_leg_amounts(swaps, &legs, &surplus);

    let mut route_shortfall = BigUint::ZERO;
    let mut price_reports = Vec::new();
    for (leg, leg_committed) in legs.iter().zip(committed) {
        let swap = swaps.get(leg.index)?;
        let settlement = match protocol_of(swap)?.settle(swap, &leg_committed, context) {
            Ok(settlement) => settlement,
            Err(refusal) => {
                counter!("exclusive_leg_refused_total", "reason" => refusal.reason()).increment(1);
                warn!(component = swap.component_id(), %refusal, "exclusive leg refused");
                return None;
            }
        };
        if let Some(report) = settlement.report {
            price_reports.push((leg.index, report));
        }
        let Some(swap_shortfall) = leg_committed.checked_sub(&settlement.amount_out) else {
            continue;
        };
        if swap_shortfall == BigUint::ZERO {
            continue;
        }
        counter!("exclusive_leg_pays_less_total").increment(1);
        if legs.len() > 1 {
            return None;
        }
        // Convert into the route's output token at the average price of the pools after the leg,
        // rounding up so the commitment never exceeds what the route pays.
        let (numerator, denominator) = &leg.route_output;
        let scale = denominator * swap.amount_out();
        route_shortfall += (swap_shortfall * numerator + &scale - 1u8) / scale;
    }

    let committed_amount_out = committed_amount_out.checked_sub(&route_shortfall)?;
    if let Some(public_reference) = public_reference {
        let gas_cost = candidate.amount_out - candidate.amount_out_net_gas;
        if committed_amount_out < *public_reference.amount_out ||
            committed_amount_out < public_reference.amount_out_net_gas + &gas_cost
        {
            return None;
        }
    }
    Some(Settlement { committed_amount_out, price_reports })
}

/// Attaches each report of `price_reports` to the swap at its position in `swaps`.
pub(crate) fn attach_price_reports(swaps: &mut [Swap], price_reports: &[(usize, Arc<PythReport>)]) {
    for (index, report) in price_reports {
        if let Some(swap) = swaps.get_mut(*index) {
            swap.set_price_report(Arc::clone(report));
        }
    }
}

/// Splits `surplus` between `legs`, in proportion to the route output each produces, rounded down
/// and capped at that output. A leg below one unit weighs nothing and captures nothing. Rounding
/// and the cap leave any remainder with the user.
fn surplus_parts(legs: &[ExclusiveLeg], surplus: &BigUint) -> Vec<BigUint> {
    let total_leg_output: BigUint = legs
        .iter()
        .map(ExclusiveLeg::rounded_route_output)
        .sum();
    legs.iter()
        .map(|leg| {
            let leg_output = leg.rounded_route_output();
            if total_leg_output == BigUint::ZERO {
                BigUint::ZERO
            } else {
                (surplus * &leg_output / &total_leg_output).min(leg_output)
            }
        })
        .collect()
}

/// Pins the commitment of a post-processed route on `quote`, and records how much the user gains
/// over the route the post-processor started from. See [`pin_commitment`].
pub(crate) fn pin_route_commitment(
    quote: &OrderQuote,
    commitment: &Commitment,
    token_prices: Option<&TokenGasPrices>,
) -> OrderQuote {
    let user_savings = commitment
        .committed_amount_out()
        .checked_sub(commitment.reference_amount_out())
        .unwrap_or_default();
    record_gas_token_amount("exclusive_user_savings_amount", quote, &user_savings, token_prices);
    pin_commitment(
        quote,
        commitment
            .committed_amount_out()
            .clone(),
        token_prices,
    )
}

/// Returns, for each swap of `swaps`, the share of its input that the fees of the exclusive legs
/// upstream took.
///
/// A leg with a committed amount keeps `1 - committed / amount_out` of its output as its fee (see
/// [`pin_commitment`]). Each token carries the share of its amount that the fees upstream took:
/// the average over the swaps that produce it, weighted by their output. A swap gets the share of
/// its input token, so a leg on another branch does not count. The swaps are in execution order,
/// so the swaps that produce a token come before the swaps that take it in.
///
/// The shares of legs in sequence add up instead of multiplying, which puts an input floor built
/// from them a little below the real input.
pub(crate) fn upstream_fee_shares(swaps: &[Swap]) -> Vec<f64> {
    let mut token_shares: FxHashMap<&Address, FeeShare> = FxHashMap::default();
    let mut input_shares = Vec::with_capacity(swaps.len());
    for swap in swaps {
        let input_share = token_shares
            .get(swap.token_in())
            .map_or(0.0, FeeShare::share);
        let own_fee = swap
            .committed_amount_out()
            .map_or(0.0, |committed| fee_fraction(swap.amount_out(), committed));
        token_shares
            .entry(swap.token_out())
            .or_default()
            .add(swap.amount_out(), input_share + own_fee);
        input_shares.push(input_share);
    }
    input_shares
}

/// The part of `amount_out` that a leg committed to `committed` keeps as its fee.
fn fee_fraction(amount_out: &BigUint, committed: &BigUint) -> f64 {
    let (Some(amount_out), Some(committed)) = (amount_out.to_f64(), committed.to_f64()) else {
        return 0.0;
    };
    if committed >= amount_out {
        return 0.0;
    }
    1.0 - committed / amount_out
}

/// The part of a token's amount that the fees of exclusive legs upstream took, summed over the
/// swaps that produce the token.
#[derive(Default)]
struct FeeShare {
    /// Each producing swap's output times its fee share.
    taken: f64,
    /// The producing swaps' output.
    produced: f64,
}

impl FeeShare {
    /// Adds a swap that produces `amount_out` of the token, `fee_share` of which fees took.
    fn add(&mut self, amount_out: &BigUint, fee_share: f64) {
        let amount_out = amount_out.to_f64().unwrap_or(0.0);
        self.taken += amount_out * fee_share;
        self.produced += amount_out;
    }

    /// The share of the token's amount that fees took, averaged over its producing swaps.
    fn share(&self) -> f64 {
        if self.produced > 0.0 {
            self.taken / self.produced
        } else {
            0.0
        }
    }
}

/// Restates an output-token `amount` of `quote` in wei.
///
/// The rate is the derived gas price of the quote's output token, so it does not depend on how the
/// algorithm netted gas off the quote. `None` when there are no prices, the output token has none,
/// or either side of its price is zero.
pub(crate) fn to_gas_token_wei(
    quote: &OrderQuote,
    amount: &BigUint,
    token_prices: Option<&TokenGasPrices>,
) -> Option<BigUint> {
    let output_token = quote.route()?.output_token()?;
    let price = token_prices?.get(&output_token)?;
    if price.numerator == BigUint::ZERO || price.denominator == BigUint::ZERO {
        return None;
    }
    Some(amount * &price.denominator / &price.numerator)
}

/// Records an output-token `amount` under `metric`, in whole gas tokens.
///
/// Output-token base units are not summable across tokens, so a total over them means nothing. The
/// rate is the derived gas price of the quote's output token. An amount with no rate increments
/// `exclusive_unpriced_output_total`; a zero would read as "captured nothing".
pub(crate) fn record_gas_token_amount(
    metric: &'static str,
    quote: &OrderQuote,
    amount: &BigUint,
    token_prices: Option<&TokenGasPrices>,
) {
    let Some(gas_token_wei) = to_gas_token_wei(quote, amount, token_prices) else {
        counter!("exclusive_unpriced_output_total").increment(1);
        return;
    };
    gauge!(metric).increment(gas_token_wei.to_f64().unwrap_or(0.0) / WEI_PER_GAS_TOKEN);
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::algorithm::test_utils::{addr, component, MockProtocolSim};

    #[rstest]
    #[case::zero("0", Some(0))]
    #[case::whole_improvement("10000", Some(10_000))]
    #[case::padded(" 2500 ", Some(2_500))]
    #[case::above_whole_improvement("10001", None)]
    #[case::negative("-1", None)]
    #[case::fractional("0.5", None)]
    #[case::empty("", None)]
    fn test_parse_user_improvement_share_bps(#[case] raw: &str, #[case] expected: Option<u32>) {
        assert_eq!(parse_user_improvement_share_bps(raw), expected);
    }

    /// A swap from `token_in` to `token_out` that outputs `amount_out`, committed to `committed`
    /// when it is an exclusive leg.
    fn swap(token_in: u8, token_out: u8, amount_out: u64, committed: Option<u64>) -> Swap {
        let mut swap = Swap::new(
            format!("pool-{token_in}-{token_out}"),
            "uniswap_v2".to_string(),
            addr(token_in),
            addr(token_out),
            BigUint::from(1_000u64),
            BigUint::from(amount_out),
            BigUint::ZERO,
            component(&format!("pool-{token_in}-{token_out}"), &[]),
            Box::new(MockProtocolSim::default()),
        );
        if let Some(committed) = committed {
            swap.set_committed_amount_out(BigUint::from(committed));
        }
        swap
    }

    /// Exclusive legs keep 1% or 2% of their output as their fee. Expected: the share of each
    /// swap's input that the fees upstream took.
    #[rstest]
    #[case::single_leg(vec![swap(0x01, 0x02, 1000, Some(990))], vec![0.0])]
    #[case::legs_in_sequence(
        vec![swap(0x01, 0x02, 1000, Some(990)), swap(0x02, 0x03, 1000, Some(990))],
        vec![0.0, 0.01]
    )]
    #[case::fees_add_up_through_a_public_pool(
        vec![
            swap(0x01, 0x02, 1000, Some(990)),
            swap(0x02, 0x03, 1000, Some(980)),
            swap(0x03, 0x04, 1000, None),
            swap(0x04, 0x05, 1000, Some(990)),
        ],
        vec![0.0, 0.01, 0.03, 0.03]
    )]
    #[case::legs_on_parallel_branches(
        vec![
            swap(0x01, 0x03, 300, Some(297)),
            swap(0x01, 0x02, 700, None),
            swap(0x02, 0x03, 700, Some(693)),
        ],
        vec![0.0, 0.0, 0.0]
    )]
    // 0x02 comes 300 from a leg that kept 1% and 700 from a public pool.
    #[case::leg_after_a_merge(
        vec![
            swap(0x01, 0x02, 300, Some(297)),
            swap(0x01, 0x02, 700, None),
            swap(0x02, 0x03, 1000, Some(990)),
        ],
        vec![0.0, 0.0, 0.003]
    )]
    fn test_upstream_fee_shares(#[case] swaps: Vec<Swap>, #[case] expected: Vec<f64>) {
        let shares = upstream_fee_shares(&swaps);

        assert_eq!(shares.len(), expected.len());
        for (share, expected) in shares.iter().zip(expected) {
            assert!((share - expected).abs() < 1e-9, "shares {shares:?}");
        }
    }

    mod settle {
        use alloy::primitives::U256;
        use tycho_simulation::tycho_common::simulation::protocol_sim::ProtocolSim;

        use super::*;
        use crate::{
            exclusive_protocol::test_curve::{
                report_policy, usdc, usdc_weth_state, usdc_weth_swap, weth, USDC_WETH_PRICE,
            },
            feed::pyth_report::test_reports::eth_report,
        };

        /// The context with the recorded ETH/USD report at `price` (18 decimals).
        fn context_at(price: u128) -> SettleContext {
            SettleContext::new(Some(eth_report(U256::from(price))))
        }

        /// A route of one swap of USDC for WETH through a pool whose policy checks a report, the
        /// output it pays at the pool's minimum fee, and a commitment 10 bp below that.
        fn reported_route() -> (Vec<Swap>, BigUint, BigUint) {
            let swap = usdc_weth_swap(report_policy());
            let amount_out = swap.amount_out().clone();
            let committed = &amount_out * 9_990u32 / 10_000u32;
            (vec![swap], amount_out, committed)
        }

        fn settle(
            swaps: &[Swap],
            amount_out: &BigUint,
            public_reference: Option<&BigUint>,
            committed: BigUint,
            context: &SettleContext,
        ) -> Option<Settlement> {
            settle_commitment(
                swaps,
                &weth().address,
                RouteOutput { amount_out, amount_out_net_gas: amount_out },
                public_reference.map(|reference| RouteOutput {
                    amount_out: reference,
                    amount_out_net_gas: reference,
                }),
                committed,
                context,
            )
        }

        #[test]
        fn test_settle_commitment_non_toxic() {
            let (swaps, amount_out, committed) = reported_route();
            let context = context_at(USDC_WETH_PRICE);

            let settlement =
                settle(&swaps, &amount_out, None, committed.clone(), &context).expect("settlement");

            assert_eq!(settlement.committed_amount_out, committed);
            let report = context
                .pyth_report()
                .expect("report")
                .clone();
            assert_eq!(settlement.price_reports, vec![(0, report)]);
        }

        #[test]
        fn test_settle_commitment_toxic() {
            let (swaps, amount_out, committed) = reported_route();
            let context = context_at(USDC_WETH_PRICE / 100 * 105);
            let swap = &swaps[0];
            let leg = crate::exclusive_protocol::protocol_of(swap)
                .expect("exclusive leg")
                .settle(swap, &committed, &context)
                .expect("leg settlement");

            let settlement =
                settle(&swaps, &amount_out, None, committed.clone(), &context).expect("settlement");

            assert!(leg.amount_out < committed);
            assert_eq!(settlement.committed_amount_out, leg.amount_out);
        }

        #[test]
        fn test_settle_commitment_toxic_below_public() {
            let (swaps, amount_out, committed) = reported_route();
            let context = context_at(USDC_WETH_PRICE / 100 * 105);
            let public = &amount_out * 9_900u32 / 10_000u32;

            let settlement = settle(&swaps, &amount_out, Some(&public), committed, &context);

            assert_eq!(settlement, None);
        }

        #[test]
        fn test_settle_commitment_without_report() {
            let (swaps, amount_out, committed) = reported_route();

            let settlement =
                settle(&swaps, &amount_out, None, committed, &SettleContext::default());

            assert_eq!(settlement, None);
        }

        #[test]
        fn test_settle_commitment_toxic_leg_among_several() {
            // USDC to WETH and back through the same pool: at a report 5% above the pool's price
            // the first leg is toxic, and the route has a second exclusive leg.
            let first = usdc_weth_swap(report_policy());
            let view = usdc_weth_state(report_policy())
                .exclusive_view()
                .expect("exclusive view");
            let back_out = view
                .get_amount_out(first.amount_out().clone(), &weth(), &usdc())
                .expect("amount out")
                .amount;
            let second = Swap::new(
                "curve".to_string(),
                "vm:curve".to_string(),
                weth().address,
                usdc().address,
                first.amount_out().clone(),
                back_out.clone(),
                BigUint::ZERO,
                first.protocol_component().clone(),
                Box::new(view),
            );
            let committed = &back_out * 9_990u32 / 10_000u32;

            let settlement = settle_commitment(
                &[first, second],
                &usdc().address,
                RouteOutput { amount_out: &back_out, amount_out_net_gas: &back_out },
                None,
                committed,
                &context_at(USDC_WETH_PRICE / 100 * 105),
            );

            assert_eq!(settlement, None);
        }
    }
}
