//! Helpers shared by quote simulation and quote logging.

use num_bigint::BigUint;
use num_traits::{CheckedSub, ToPrimitive};

use crate::OrderQuote;

/// How far a simulated amount sits from the post-fee amount the quote promised, in basis points.
///
/// The router returns the output after it takes the router and client fees, so the quote's own
/// `amount_out`, which is the raw swap output, is not the same quantity and would read as a
/// standing fee-sized gap. The baseline is `amount_out` less those same fees. A solution hook may
/// raise `amount_out` above the route's output, and the fees are computed on the raised amount, so
/// the baseline includes the raise.
///
/// A negative value means the simulation returned less than the quote promised. Returns `None`
/// when the quote states no fees, when the quoted amount after fees is zero or below and there is
/// no ratio to take, or when an amount past the range of `f64` saturates the ratio to infinity.
pub(crate) fn deviation_bps(quote: &OrderQuote, simulated_amount_out: &BigUint) -> Option<f64> {
    let fees = quote.fee_breakdown()?;
    let total_fees = fees.router_fee() + fees.client_fee();
    let quoted = quote
        .amount_out()
        .checked_sub(&total_fees)
        .unwrap_or_default();
    deviation_from(&quoted, simulated_amount_out)
}

/// How far a simulated amount sits from what the route alone promised after fees, in basis points.
///
/// A solution hook's raise is in `amount_out` and in the fee breakdown, but not in the route's
/// swaps. When the route's output is below `amount_out`, the baseline is that output less the
/// same share of fees; otherwise it is the baseline of [`deviation_bps`]. A hook's raise is paid
/// only when its payer accepts it, so this figure reads a route that filled as quoted as no
/// deviation whether or not the raise was paid. A paid raise reads as a gain. For an unhooked
/// quote it equals [`deviation_bps`].
///
/// Returns `None` in the same cases as [`deviation_bps`].
pub(crate) fn route_deviation_bps(
    quote: &OrderQuote,
    simulated_amount_out: &BigUint,
) -> Option<f64> {
    let fees = quote.fee_breakdown()?;
    let amount_out = quote.amount_out();
    let after_fees = amount_out
        .checked_sub(&(fees.router_fee() + fees.client_fee()))
        .unwrap_or_default();
    let quoted = match route_output(quote) {
        Some(route_output) if route_output < *amount_out => route_output * &after_fees / amount_out,
        _ => after_fees,
    };
    deviation_from(&quoted, simulated_amount_out)
}

/// What the quote's route delivers in its output token, the token its last swap ends in.
fn route_output(quote: &OrderQuote) -> Option<BigUint> {
    let route = quote.route()?;
    let token_out = route.swaps().last()?.token_out();
    Some(route.amount_out(token_out))
}

/// The deviation of `simulated` from `quoted`, in basis points, or `None` when `quoted` is zero or
/// the ratio is not finite.
fn deviation_from(quoted: &BigUint, simulated: &BigUint) -> Option<f64> {
    if *quoted == BigUint::ZERO {
        return None;
    }
    let quoted = quoted.to_f64()?;
    let simulated = simulated.to_f64()?;
    let deviation = (simulated - quoted) / quoted * 10_000.0;
    deviation
        .is_finite()
        .then_some(deviation)
}

/// Quote fixtures shared by this module's tests and the simulator's.
#[cfg(test)]
pub(crate) mod fixtures {
    use num_bigint::BigUint;

    use crate::OrderQuote;

    /// Router fee the fixture charges, in output-token units.
    pub(super) const FIXTURE_ROUTER_FEE: u64 = 7_000;

    /// Client fee the fixture charges, in output-token units.
    pub(super) const FIXTURE_CLIENT_FEE: u64 = 3_000;

    /// A quote whose raw output sits above `after_fees` by exactly the two fees.
    ///
    /// `max_slippage` is non-zero, so a baseline that used `min_amount_received` on its own would
    /// fail the tests rather than pass them.
    pub(crate) fn quote_with_fees(after_fees: u64) -> OrderQuote {
        let slippage = after_fees / 100;
        let mut quote = quote_without_fees();
        quote.set_amount_out(BigUint::from(after_fees + FIXTURE_ROUTER_FEE + FIXTURE_CLIENT_FEE));
        quote.set_fee_breakdown(crate::FeeBreakdown::new(
            BigUint::from(FIXTURE_ROUTER_FEE),
            BigUint::from(FIXTURE_CLIENT_FEE),
            BigUint::from(slippage),
            BigUint::from(after_fees - slippage),
        ));
        quote
    }

    /// The same quote before encoding computes its fees.
    pub(super) fn quote_without_fees() -> OrderQuote {
        OrderQuote::new(
            "test-order".to_string(),
            crate::QuoteStatus::Success,
            BigUint::from(1_000u64),
            BigUint::from(1_000_000u64),
            BigUint::from(50_000u64),
            BigUint::from(1_000_000u64),
            crate::BlockInfo::new(1, "0x1".to_string(), 1),
            "test_algorithm".to_string(),
            tycho_simulation::tycho_common::Bytes::from(vec![0xAA; 20]),
            tycho_simulation::tycho_common::Bytes::from(vec![0xAA; 20]),
            "1".to_string(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{fixtures::*, *};

    #[test]
    fn test_deviation_bps_simulated_below_quote() {
        let deviation = deviation_bps(&quote_with_fees(1_000_000), &BigUint::from(999_000u64))
            .expect("a quote carrying fees has a baseline");

        assert!((deviation - -10.0).abs() < 1e-9, "got {deviation}");
    }

    #[test]
    fn test_deviation_bps_simulated_above_quote() {
        let deviation = deviation_bps(&quote_with_fees(1_000_000), &BigUint::from(1_001_000u64))
            .expect("a quote carrying fees has a baseline");

        assert!((deviation - 10.0).abs() < 1e-9, "got {deviation}");
    }

    /// The router returns the output after it takes its fees, so the baseline must be the quoted
    /// amount less those fees. Comparing against the raw `amount_out` would read this as a
    /// shortfall the size of the fee.
    #[test]
    fn test_deviation_bps_excludes_the_router_fee_from_the_baseline() {
        let quote = quote_with_fees(1_000_000);
        let fees = quote
            .fee_breakdown()
            .expect("the quote carries fees");
        let after_fees = quote.amount_out() - fees.router_fee() - fees.client_fee();

        let deviation =
            deviation_bps(&quote, &after_fees).expect("a quote carrying fees has a baseline");

        assert!(
            deviation.abs() < 1e-9,
            "a simulation matching the post-fee quote is not a deviation"
        );
        assert!(after_fees < *quote.amount_out(), "the baseline sits below the raw swap output");
    }

    #[test]
    fn test_deviation_bps_without_a_fee_breakdown() {
        assert_eq!(deviation_bps(&quote_without_fees(), &BigUint::from(1_000u64)), None);
    }

    #[rstest::rstest]
    #[case::fees_equal_amount_out(FIXTURE_ROUTER_FEE + FIXTURE_CLIENT_FEE)]
    #[case::fees_above_amount_out(FIXTURE_ROUTER_FEE)]
    fn test_deviation_bps_zero_quoted_amount(#[case] amount_out: u64) {
        let mut quote = quote_with_fees(1_000_000);
        quote.set_amount_out(BigUint::from(amount_out));

        assert_eq!(deviation_bps(&quote, &BigUint::from(1_000u64)), None);
    }

    /// A route whose swaps output 990, which a solution hook raised to 1,000. The encoder computes
    /// the fees and the floor on the raised amount: 10 in fees leaves 990, of which 1% is slippage.
    fn raised_quote() -> OrderQuote {
        use crate::simulation::pamm_overrides::fixtures::{pool_swap, route};

        let mut quote = quote_without_fees().with_route(route(vec![pool_swap("0x01")]));
        quote.set_amount_out(BigUint::from(1_000u64));
        quote.set_fee_breakdown(crate::FeeBreakdown::new(
            BigUint::from(6u64),
            BigUint::from(4u64),
            BigUint::from(9u64),
            BigUint::from(981u64),
        ));
        quote
    }

    /// A simulation that pays the raised amount less fees has no deviation.
    #[test]
    fn test_deviation_bps_raised_quote() {
        let deviation = deviation_bps(&raised_quote(), &BigUint::from(990u64))
            .expect("a quote carrying fees has a baseline");

        assert!(deviation.abs() < 1e-9, "got {deviation}");
    }

    /// The route baseline is the route's 990 less the same 1% share of fees, 980: an unpaid raise
    /// reads as no deviation, and a paid one as a gain.
    #[rstest::rstest]
    #[case::raise_unpaid(980, 0.0)]
    #[case::raise_paid(990, 10.0 / 980.0 * 10_000.0)]
    fn test_route_deviation_bps_raised_quote(#[case] simulated: u64, #[case] expected: f64) {
        let deviation = route_deviation_bps(&raised_quote(), &BigUint::from(simulated))
            .expect("a quote carrying fees has a baseline");

        assert!((deviation - expected).abs() < 1e-9, "got {deviation}");
    }

    /// A quote below its route's output, as an exclusive route commits to, carries no raise: the
    /// route baseline is the quote's own.
    #[test]
    fn test_route_deviation_bps_quote_below_its_route() {
        let mut quote = raised_quote();
        quote.set_amount_out(BigUint::from(900u64));
        let simulated = BigUint::from(885u64);

        assert_eq!(route_deviation_bps(&quote, &simulated), deviation_bps(&quote, &simulated));
    }

    #[test]
    fn test_route_deviation_bps_unhooked_quote() {
        let quote = quote_with_fees(1_000_000);
        let simulated = BigUint::from(999_000u64);

        assert_eq!(route_deviation_bps(&quote, &simulated), deviation_bps(&quote, &simulated));
    }

    /// An amount past `f64` saturates to infinity rather than failing to convert, so the ratio is
    /// rejected on being non-finite. Recording it would put `inf` in the histogram.
    #[test]
    fn test_deviation_bps_amount_beyond_f64() {
        let huge = BigUint::from(1u8) << 2_000;

        assert_eq!(deviation_bps(&quote_with_fees(1_000_000), &huge), None);
    }
}
