//! Curve pools whose `FyndPolicy` grants Fynd a lower fee.
//!
//! The exclusive view comes from `CurveState::exclusive_view` in tycho-simulation, which prices
//! the pool at the policy's minimum fee. A swap through the view needs a grant Fynd signs.

mod grant;

use std::sync::Arc;

use alloy::primitives::{address, Address, U256};
use num_bigint::BigUint;
use tycho_simulation::{
    evm::protocol::curve::CurveState,
    tycho_common::{
        models::{token::Token, Chain},
        simulation::protocol_sim::ProtocolSim,
        Bytes,
    },
};

use crate::{
    encoding::exclusive_swap::ExclusiveSwapSigner,
    exclusive_protocol::{
        DualPool, ExclusiveProtocol, Grantor, LegRefusal, LegSettlement, SettleContext,
    },
    SolveError, Swap,
};

/// The version of a `FyndPolicy` that checks a granted swap against a Pyth report, which is also
/// the EIP-712 domain version of its grants.
const REPORTED_POLICY_VERSION: u64 = 2;

/// USDC on Ethereum, which a policy of version 2 counts as $1 in its coin 0.
const ETHEREUM_USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

/// Curve pools with a `FyndPolicy`. A pool is dual while its policy's controller and router match
/// Fynd's [`Grantor`], its minimum fee is a valid Curve fee, and the policy is not killed.
pub(crate) struct Curve;

impl ExclusiveProtocol for Curve {
    fn owns(&self, swap: &Swap) -> bool {
        as_exclusive_view(swap.protocol_state()).is_some()
    }

    fn sign(
        &self,
        signer: &ExclusiveSwapSigner,
        swap: &Swap,
        taker: &Bytes,
        slippage: f64,
    ) -> Result<Bytes, SolveError> {
        let curve = as_exclusive_view(swap.protocol_state()).ok_or_else(|| {
            SolveError::FailedEncoding(format!(
                "swap through {} is not priced with a Curve grant",
                swap.component_id()
            ))
        })?;
        grant::sign_grant(signer, swap, curve.policy(), taker, slippage)
    }

    /// A leg through a pool whose policy checks a Pyth report pays the fee the policy charges at
    /// the report the order is quoted with: the grant fee that brings its output to `committed`,
    /// or the policy's share of its gain when the swap is toxic. A leg through a policy of
    /// version 1 pays out `committed`, as the grant fee sets it.
    fn settle(
        &self,
        swap: &Swap,
        committed: &BigUint,
        context: &SettleContext,
    ) -> Result<LegSettlement, LegRefusal> {
        let curve = as_exclusive_view(swap.protocol_state()).ok_or_else(|| {
            LegRefusal::Pricing(format!(
                "swap through {} is not priced with a Curve grant",
                swap.component_id()
            ))
        })?;
        if u64::try_from(curve.policy().version()) != Ok(REPORTED_POLICY_VERSION) {
            return Ok(LegSettlement { amount_out: committed.clone(), report: None });
        }
        check_reported_pool_coins(swap)?;
        let report = context
            .pyth_report()
            .ok_or(LegRefusal::NoReport)?;
        let min_fee = grant::min_fee(curve.policy()).ok_or_else(|| {
            LegRefusal::Pricing(format!(
                "Curve policy min_fee {} is above the fee denominator",
                curve.policy().min_fee()
            ))
        })?;
        let grant_fee = grant::derive_grant_fee(swap.amount_out(), committed, min_fee)
            .map_err(|e| LegRefusal::Pricing(e.to_string()))?;
        let quote = curve
            .get_amount_out_with_report(
                swap.amount_in(),
                &address_token(swap, swap.token_in()),
                &address_token(swap, swap.token_out()),
                U256::from(grant_fee),
                report.price(),
            )
            .map_err(|e| LegRefusal::Pricing(e.to_string()))?;
        Ok(LegSettlement {
            amount_out: quote
                .result
                .amount
                .min(committed.clone()),
            report: Some(Arc::clone(report)),
        })
    }
}

/// Checks that the pool of `swap` holds USDC then WETH, the pair Fynd's ETH/USD report prices.
///
/// A policy of version 2 values coin 1 in coin 0 at the report's price, so Fynd's ETH/USD report
/// is the right price only for a pool of USDC (the policy counts its coin 0 as $1) then WETH, on
/// Ethereum. Any other pool would check the swap against a wrong price.
fn check_reported_pool_coins(swap: &Swap) -> Result<(), LegRefusal> {
    let component = swap.protocol_component();
    let coins = grant::pool_coins(component).map_err(|e| LegRefusal::Pricing(e.to_string()))?;
    let weth = component
        .chain
        .wrapped_native_token()
        .map(|token| token.address);
    let usdc = Bytes::from(ETHEREUM_USDC.as_slice());
    let priced_by_report =
        component.chain == Chain::Ethereum && weth.is_some_and(|weth| coins == [usdc, weth]);
    if !priced_by_report {
        return Err(LegRefusal::Pricing(format!(
            "the policy of {} checks a report Fynd cannot price: its coins are not USDC then WETH \
             on Ethereum",
            swap.component_id()
        )));
    }
    Ok(())
}

/// A token that carries only `address`: Curve's report quote finds a coin by its address and
/// reads nothing else of the token.
fn address_token(swap: &Swap, address: &Bytes) -> Token {
    Token::new(address, "", 0, 0, &[], swap.protocol_component().chain, 0)
}

impl DualPool for Curve {
    fn build_exclusive_view(&self, state: &dyn ProtocolSim) -> Option<Arc<dyn ProtocolSim>> {
        let curve = state
            .as_any()
            .downcast_ref::<CurveState>()?;
        let view = curve.exclusive_view()?;
        Some(Arc::new(view))
    }

    fn can_grant(&self, state: &dyn ProtocolSim, grantor: &Grantor) -> bool {
        let Some(curve) = state
            .as_any()
            .downcast_ref::<CurveState>()
        else {
            return false;
        };
        let policy = curve.policy();
        policy.controller() == Some(&grantor.controller) &&
            policy.router() == Some(&grantor.router) &&
            !policy.is_killed() &&
            grant::min_fee(policy).is_some()
    }
}

/// The Curve state behind `state` when `state` is a Curve exclusive view. `None` for any other
/// state.
fn as_exclusive_view(state: &dyn ProtocolSim) -> Option<&CurveState> {
    state
        .as_any()
        .downcast_ref::<CurveState>()
        .filter(|curve| curve.is_exclusive_view())
}

/// Curve states with a grant policy, for tests.
#[cfg(test)]
pub(crate) mod test_curve {
    use num_bigint::BigUint;
    use tycho_simulation::{
        evm::protocol::curve::{
            adapter::{build_pool, CurveVariant, RawPoolState},
            CurvePolicy, CurveState, POLICY_ATTRIBUTE, POLICY_CONTROLLER_ATTRIBUTE,
            POLICY_GAIN_SHARE_ATTRIBUTE, POLICY_KILLED_ATTRIBUTE, POLICY_MIN_FEE_ATTRIBUTE,
            POLICY_ROUTER_ATTRIBUTE, POLICY_TOXIC_MARGIN_ATTRIBUTE, POLICY_VERSION_ATTRIBUTE,
        },
        tycho_common::{
            models::{protocol::ProtocolComponent, token::Token, Chain},
            simulation::protocol_sim::ProtocolSim,
            Bytes,
        },
    };

    use crate::{exclusive_protocol::Grantor, Swap};

    /// The policy of a dual pool.
    pub(crate) const POLICY: [u8; 20] = [0xfd; 20];
    /// The controller address that signs grants in tests.
    pub(crate) const CONTROLLER: [u8; 20] = [0xc0; 20];
    /// The router that submits grants in tests.
    pub(crate) const ROUTER: [u8; 20] = [0xd0; 20];

    pub(crate) fn grantor() -> Grantor {
        Grantor { controller: Bytes::from(CONTROLLER), router: Bytes::from(ROUTER) }
    }

    /// A version-1 grant policy with a 1 bp minimum fee, controller `controller`, killed when
    /// `is_killed`.
    pub(crate) fn grant_policy(controller: [u8; 20], is_killed: bool) -> CurvePolicy {
        grant_policy_with_min_fee(controller, is_killed, 1_000_000)
    }

    /// A version-1 grant policy with minimum fee `min_fee`.
    pub(crate) fn grant_policy_with_min_fee(
        controller: [u8; 20],
        is_killed: bool,
        min_fee: u64,
    ) -> CurvePolicy {
        let attributes = [
            (POLICY_ATTRIBUTE, POLICY.to_vec()),
            (POLICY_VERSION_ATTRIBUTE, vec![1]),
            (POLICY_CONTROLLER_ATTRIBUTE, controller.to_vec()),
            (POLICY_ROUTER_ATTRIBUTE, ROUTER.to_vec()),
            (POLICY_KILLED_ATTRIBUTE, vec![u8::from(is_killed)]),
            (POLICY_MIN_FEE_ATTRIBUTE, min_fee.to_be_bytes().to_vec()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), Bytes::from(value)))
        .collect();
        CurvePolicy::from_attributes(&attributes).expect("policy")
    }

    /// A version-2 policy, which checks a granted swap against a Pyth report: a 1 bp minimum fee,
    /// a 95% share of a toxic swap's gain and a 10 bp toxic margin.
    pub(crate) fn report_policy() -> CurvePolicy {
        let attributes = [
            (POLICY_ATTRIBUTE, POLICY.to_vec()),
            (POLICY_VERSION_ATTRIBUTE, vec![2]),
            (POLICY_CONTROLLER_ATTRIBUTE, CONTROLLER.to_vec()),
            (POLICY_ROUTER_ATTRIBUTE, ROUTER.to_vec()),
            (POLICY_KILLED_ATTRIBUTE, vec![0]),
            (POLICY_MIN_FEE_ATTRIBUTE, 1_000_000u64.to_be_bytes().to_vec()),
            (POLICY_GAIN_SHARE_ATTRIBUTE, 9_500_000_000u64.to_be_bytes().to_vec()),
            (POLICY_TOXIC_MARGIN_ATTRIBUTE, 10_000_000u64.to_be_bytes().to_vec()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), Bytes::from(value)))
        .collect();
        CurvePolicy::from_attributes(&attributes).expect("policy")
    }

    /// The pool's price of WETH in USDC with 18 decimals: the ETH/USD price of the recorded Pyth
    /// report (`feed::pyth_report::test_reports`).
    pub(crate) const USDC_WETH_PRICE: u128 = 2_057_178_415_520_000_000_000;

    /// USDC on Ethereum (6 decimals), coin 0 of a [`usdc_weth_state`] pool.
    pub(crate) fn usdc() -> Token {
        let address = Bytes::from(super::ETHEREUM_USDC.as_slice());
        Token::new(&address, "USDC", 6, 0, &[], Chain::Ethereum, 100)
    }

    /// WETH on Ethereum (18 decimals), coin 1 of a [`usdc_weth_state`] pool.
    pub(crate) fn weth() -> Token {
        let address = Chain::Ethereum
            .wrapped_native_token()
            .expect("Ethereum has a wrapped native token")
            .address;
        Token::new(&address, "WETH", 18, 0, &[], Chain::Ethereum, 100)
    }

    /// The Curve component `id` on Ethereum whose `coins` attribute lists `coins` in pool order.
    pub(crate) fn curve_component(id: &str, coins: &[Token]) -> ProtocolComponent {
        let addresses: Vec<String> = coins
            .iter()
            .map(|coin| coin.address.to_string())
            .collect();
        let mut component = ProtocolComponent {
            id: id.to_string(),
            protocol_system: "vm:curve".to_string(),
            chain: Chain::Ethereum,
            tokens: coins
                .iter()
                .map(|coin| coin.address.clone())
                .collect(),
            ..Default::default()
        };
        component.static_attributes.insert(
            "coins".to_string(),
            Bytes::from(serde_json::to_vec(&addresses).expect("serialize coins")),
        );
        component
    }

    /// A balanced TwoCrypto-NG pool of 2,057,178 USDC and 1,000 WETH at [`USDC_WETH_PRICE`], with
    /// `policy`.
    pub(crate) fn usdc_weth_state(policy: CurvePolicy) -> CurveState {
        let parse = |value: &str| value.parse().expect("u256");
        let raw = RawPoolState {
            variant: CurveVariant::TwoCryptoNG,
            balances: vec![parse("2057178415520"), parse("1000000000000000000000")],
            token_decimals: vec![6, 18],
            amp: parse("400000"),
            mid_fee: Some(parse("100000000")),
            out_fee: Some(parse("100000000")),
            fee_gamma: Some(parse("500000000000000")),
            d: Some(parse("4114356831040000000000000")),
            gamma: Some(parse("145000000000000")),
            price_scale: Some(vec![parse(&USDC_WETH_PRICE.to_string())]),
            ..Default::default()
        };
        CurveState::new(
            Bytes::from([8u8; 20]),
            vec![usdc().address, weth().address],
            vec![6, 18],
            CurveVariant::TwoCryptoNG,
            build_pool(&raw).expect("build curve pool"),
            None,
        )
        .with_policy(policy)
    }

    /// A swap of 10,000 USDC for WETH through the exclusive view of a [`usdc_weth_state`] pool
    /// with `policy`, at the output the view quotes.
    pub(crate) fn usdc_weth_swap(policy: CurvePolicy) -> Swap {
        let view = usdc_weth_state(policy)
            .exclusive_view()
            .expect("exclusive view");
        let amount_in = BigUint::from(10_000_000_000u64);
        let amount_out = view
            .get_amount_out(amount_in.clone(), &usdc(), &weth())
            .expect("amount out")
            .amount;
        let component = curve_component("curve", &[usdc(), weth()]);
        Swap::new(
            "curve".to_string(),
            "vm:curve".to_string(),
            usdc().address,
            weth().address,
            amount_in,
            amount_out,
            BigUint::ZERO,
            component,
            Box::new(view),
        )
    }

    /// A TriCrypto pool of the coins `0x01..`, `0x02..` and `0x03..`, with `policy`.
    pub(crate) fn curve_state(policy: CurvePolicy) -> CurveState {
        let parse = |value: &str| value.parse().expect("u256");
        let raw = RawPoolState {
            variant: CurveVariant::TriCryptoNG,
            balances: vec![
                parse("2466241139205"),
                parse("4200057336"),
                parse("1595469030050811720465"),
            ],
            token_decimals: vec![6, 8, 18],
            amp: parse("1707629"),
            mid_fee: Some(parse("3000000")),
            out_fee: Some(parse("30000000")),
            fee_gamma: Some(parse("500000000000000")),
            d: Some(parse("7457948167729606869978625")),
            gamma: Some(parse("11809167828997")),
            price_scale: Some(vec![
                parse("59372627314351316239076"),
                parse("1565715369034455123313"),
            ]),
            ..Default::default()
        };
        CurveState::new(
            Bytes::from([7u8; 20]),
            vec![Bytes::from([1u8; 20]), Bytes::from([2u8; 20]), Bytes::from([3u8; 20])],
            vec![6, 8, 18],
            CurveVariant::TriCryptoNG,
            build_pool(&raw).expect("build curve pool"),
            None,
        )
        .with_policy(policy)
    }

    /// A dual pool whose policy names [`grantor`].
    pub(crate) fn dual_curve_state() -> CurveState {
        curve_state(grant_policy(CONTROLLER, false))
    }
}

#[cfg(test)]
mod tests {
    use tycho_simulation::evm::protocol::curve::CurvePolicy;

    use super::{test_curve::*, *};
    use crate::{
        algorithm::test_utils::MockProtocolSim, feed::pyth_report::test_reports::eth_report,
    };

    /// The output of `swap` with 10 bp of it kept as fee: what a grant commits the leg to.
    fn committed(swap: &Swap) -> BigUint {
        swap.amount_out() * 9_990u32 / 10_000u32
    }

    /// The settle context with the recorded ETH/USD report at `price` (18 decimals).
    fn context_at(price: u128) -> SettleContext {
        SettleContext::new(Some(eth_report(U256::from(price))))
    }

    #[test]
    fn test_report_policy_view_gas() {
        // The commitment covers the gas the route quotes, so the exclusive view of a pool whose
        // policy checks a report must quote the delivery of the report with the grant: 39,874
        // and 50,000 gas.
        let state = usdc_weth_state(report_policy());
        let view = state
            .exclusive_view()
            .expect("exclusive view");
        let gas = |state: &CurveState| {
            state
                .get_amount_out(BigUint::from(10_000_000_000u64), &usdc(), &weth())
                .expect("amount out")
                .gas
        };

        assert_eq!(gas(&view) - gas(&state), BigUint::from(89_874u32));
    }

    #[test]
    fn test_settle_policy_v1() {
        let swap = usdc_weth_swap(grant_policy(CONTROLLER, false));

        let settlement = Curve
            .settle(&swap, &committed(&swap), &context_at(USDC_WETH_PRICE))
            .expect("settlement");

        assert_eq!(settlement, LegSettlement { amount_out: committed(&swap), report: None });
    }

    #[test]
    fn test_settle_coins_not_priced_by_report() {
        // The same pool's swap, but listed as a WETH/USDC pool: the ETH/USD report would price it
        // the wrong way round.
        let swap = usdc_weth_swap(report_policy());
        let swap = Swap::new(
            swap.component_id().to_string(),
            swap.protocol().to_string(),
            swap.token_in().clone(),
            swap.token_out().clone(),
            swap.amount_in().clone(),
            swap.amount_out().clone(),
            swap.gas_estimate().clone(),
            curve_component("curve", &[weth(), usdc()]),
            swap.protocol_state().clone_box(),
        );

        let result = Curve.settle(&swap, &committed(&swap), &context_at(USDC_WETH_PRICE));

        assert!(
            matches!(&result, Err(LegRefusal::Pricing(message)) if message.contains("USDC then WETH")),
            "got {result:?}"
        );
    }

    #[test]
    fn test_settle_without_report() {
        let swap = usdc_weth_swap(report_policy());

        let result = Curve.settle(&swap, &committed(&swap), &SettleContext::default());

        assert!(matches!(result, Err(LegRefusal::NoReport)), "got {result:?}");
    }

    #[test]
    fn test_settle_non_toxic() {
        let swap = usdc_weth_swap(report_policy());
        let context = context_at(USDC_WETH_PRICE);

        let settlement = Curve
            .settle(&swap, &committed(&swap), &context)
            .expect("settlement");

        assert_eq!(settlement.amount_out, committed(&swap));
        assert_eq!(settlement.report.as_ref(), context.pyth_report());
    }

    #[test]
    fn test_settle_toxic() {
        // WETH is worth 5% more at the report than at the pool's price: the LPs lose about 4.8% on
        // the swap, so the policy charges 95% of that gain instead of the 10 bp grant fee.
        let swap = usdc_weth_swap(report_policy());
        let context = context_at(USDC_WETH_PRICE / 100 * 105);

        let settlement = Curve
            .settle(&swap, &committed(&swap), &context)
            .expect("settlement");

        let paid_share = &settlement.amount_out * 10_000u32 / swap.amount_out();
        assert!(
            (BigUint::from(9_530u32)..BigUint::from(9_560u32)).contains(&paid_share),
            "leg pays {paid_share} bp of its output"
        );
        assert_eq!(settlement.report.as_ref(), context.pyth_report());
    }

    #[rstest::rstest]
    #[case::dual(grant_policy(CONTROLLER, false), true)]
    #[case::other_controller(grant_policy([0xee; 20], false), false)]
    #[case::killed(grant_policy(CONTROLLER, true), false)]
    #[case::min_fee_above_denominator(
        grant_policy_with_min_fee(CONTROLLER, false, 10_000_000_001),
        false
    )]
    #[case::no_policy(CurvePolicy::default(), false)]
    fn test_can_grant(#[case] policy: CurvePolicy, #[case] expected: bool) {
        assert_eq!(Curve.can_grant(&curve_state(policy), &grantor()), expected);
        assert!(!Curve.can_grant(&MockProtocolSim::default(), &grantor()));
    }

    #[test]
    fn test_build_exclusive_view() {
        let view = Curve
            .build_exclusive_view(&dual_curve_state())
            .expect("supported policy");

        assert!(as_exclusive_view(view.as_ref()).is_some());
        assert!(as_exclusive_view(&dual_curve_state()).is_none());
        assert!(Curve
            .build_exclusive_view(&curve_state(CurvePolicy::default()))
            .is_none());
    }
}
