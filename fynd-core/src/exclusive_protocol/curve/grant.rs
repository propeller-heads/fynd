//! Signs the grant that lets a swap through a dual Curve pool pay a lower fee.
//!
//! The pool's exclusive view prices it at the policy's minimum fee, so a swap's simulated output is
//! the most the grant can give. The grant fee brings the output down to the committed amount, and
//! the surplus stays with the pool's LPs.

use alloy::{
    primitives::{Address, B256, U256},
    sol,
    sol_types::{eip712_domain, SolStruct},
};
use num_bigint::BigUint;
use tycho_simulation::{
    evm::protocol::curve::CurvePolicy,
    tycho_common::{models::protocol::ProtocolComponent, Bytes},
};

use super::REPORTED_POLICY_VERSION;
use crate::{
    bps,
    encoding::exclusive_swap::{deadline_after, input_floor_factor_bps, ExclusiveSwapSigner},
    SolveError, Swap,
};

/// Denominator of a Curve fee.
const FEE_DENOMINATOR: u64 = 10_000_000_000;

sol! {
    /// Mirrors the `Grant` struct of Curve's `FyndPolicy` version 1.
    struct Grant {
        address taker;
        uint8 coin_in;
        uint256 min_amount_in;
        uint256 max_amount_in;
        uint256 fee;
        uint64 nonce;
        uint32 deadline;
    }
}

/// The grant of a `FyndPolicy` that checks a granted swap against a Pyth report (version 2).
mod reported {
    alloy::sol! {
        /// Mirrors the `Grant` struct of Curve's `FyndPolicy` version 2: version 1's, with the
        /// observation time of the report Fynd quoted with, in microseconds.
        struct Grant {
            address taker;
            uint8 coin_in;
            uint256 min_amount_in;
            uint256 max_amount_in;
            uint256 fee;
            uint64 nonce;
            uint32 deadline;
            uint64 report_time_us;
        }
    }
}

/// Input the grant allows above the quoted input, in basis points.
///
/// A leg after the first hop swaps whatever the hops before it deliver, so its input drifts with
/// every pool move between quoting and execution, and a tight cap would revert ordinary trades. At
/// 50% the cap still stops a grant being spent at a multiple of the size it was quoted for.
const INPUT_CAP_TOLERANCE_BPS: u32 = 5_000;

/// The policy's `MAX_GRANT_WINDOW`: it rejects a grant whose deadline is more than this many
/// seconds after the block's timestamp.
const POLICY_MAX_GRANT_WINDOW_SECS: u32 = 120;

/// How old a block can be, relative to the signing time, and still accept the grant.
///
/// Takers and solvers simulate or estimate gas on the latest block before they submit, and that
/// block's timestamp is earlier than the signing time. A deadline at the policy's full window
/// would revert every such check.
const BLOCK_AGE_ALLOWANCE_SECS: u32 = 60;

/// How long a grant stays valid after signing.
const GRANT_DEADLINE_WINDOW_SECS: u32 = POLICY_MAX_GRANT_WINDOW_SECS - BLOCK_AGE_ALLOWANCE_SECS;

/// The policy's minimum fee, when it is a valid Curve fee: at most `FEE_DENOMINATOR`.
pub(super) fn min_fee(policy: &CurvePolicy) -> Option<u64> {
    u64::try_from(policy.min_fee())
        .ok()
        .filter(|min_fee| *min_fee <= FEE_DENOMINATOR)
}

/// Signs a grant for `swap` through a dual Curve pool under `policy`, and returns it packed as the
/// swap's `user_data`. A policy of version 2 checks the swap against a Pyth report: its grant
/// signs the observation time of the report `swap` was quoted with, and `user_data` carries that
/// time and the signed report after the grant, for the executor to deliver.
///
/// `taker` is the account that calls the router; the executor accepts the grant when `taker` is
/// the router's caller or `tx.origin`. The grant's input band is the swap's input scaled down by
/// `slippage` and up by `INPUT_CAP_TOLERANCE_BPS`, and its fee brings the output at the policy's
/// minimum fee down to the swap's committed amount. It expires `GRANT_DEADLINE_WINDOW_SECS` after
/// signing.
///
/// `user_data` is `taker(20) | min_amount_in(32) | max_amount_in(32) | fee(32) | nonce(8) |
/// deadline(4) | signature(65)`, followed for a policy of version 2 by `report_time_us(8) |
/// report`.
///
/// # Errors
/// Errors if `swap` has no committed amount, the policy is of version 2 and `swap` has no report,
/// the policy's `min_fee` is above `FEE_DENOMINATOR`, the policy has no address, the taker or
/// policy is not a 20-byte address, the pool's `coins` attribute is missing, malformed or does not
/// hold `swap`'s input token, an amount overflows `U256`, the nonce counter is exhausted, or
/// signing fails.
pub(super) fn sign_grant(
    signer: &ExclusiveSwapSigner,
    swap: &Swap,
    policy: &CurvePolicy,
    taker: &Bytes,
    slippage: f64,
) -> Result<Bytes, SolveError> {
    let committed = swap
        .committed_amount_out()
        .ok_or_else(|| {
            SolveError::FailedEncoding("Curve grant leg is missing committed_amount_out".into())
        })?;
    let min_fee = min_fee(policy).ok_or_else(|| {
        SolveError::FailedEncoding(format!(
            "Curve policy min_fee {} is above the fee denominator {FEE_DENOMINATOR}",
            policy.min_fee()
        ))
    })?;
    let scale_input = |factor_bps: u32| {
        to_u256(&bps::scale_truncating(swap.amount_in(), factor_bps), "grant input amount")
    };
    let grant = Grant {
        taker: to_address(taker, "taker")?,
        coin_in: find_coin_index(swap.protocol_component(), swap.token_in())?,
        min_amount_in: scale_input(input_floor_factor_bps(slippage))?,
        max_amount_in: scale_input(bps::DENOMINATOR.saturating_add(INPUT_CAP_TOLERANCE_BPS))?,
        fee: U256::from(derive_grant_fee(swap.amount_out(), committed, min_fee)?),
        nonce: signer.next_nonce()?,
        deadline: deadline_after(GRANT_DEADLINE_WINDOW_SECS)?,
    };
    let policy_address = policy
        .address()
        .ok_or_else(|| SolveError::FailedEncoding("Curve pool has no policy".into()))?;
    let policy_address = to_address(policy_address, "policy")?;

    let mut user_data = Vec::with_capacity(20 + 32 * 3 + 8 + 4 + 65);
    user_data.extend_from_slice(grant.taker.as_slice());
    user_data.extend_from_slice(&grant.min_amount_in.to_be_bytes::<32>());
    user_data.extend_from_slice(&grant.max_amount_in.to_be_bytes::<32>());
    user_data.extend_from_slice(&grant.fee.to_be_bytes::<32>());
    user_data.extend_from_slice(&grant.nonce.to_be_bytes());
    user_data.extend_from_slice(&grant.deadline.to_be_bytes());

    if u64::try_from(policy.version()) != Ok(REPORTED_POLICY_VERSION) {
        let digest = grant_digest(&grant, signer.chain_id(), policy_address);
        user_data.extend_from_slice(&signer.sign_hash(&digest)?.as_bytes());
        return Ok(Bytes::from(user_data));
    }

    let report = swap.price_report().ok_or_else(|| {
        SolveError::FailedEncoding(format!(
            "Curve leg through {} needs the Pyth report it was quoted with, and has none",
            swap.component_id()
        ))
    })?;
    let report_time_us = report.observation_us();
    let digest = reported_grant_digest(
        &with_report_time(grant, report_time_us),
        signer.chain_id(),
        policy_address,
    );
    user_data.extend_from_slice(&signer.sign_hash(&digest)?.as_bytes());
    user_data.extend_from_slice(&report_time_us.to_be_bytes());
    user_data.extend_from_slice(report.update());
    Ok(Bytes::from(user_data))
}

/// The grant of a policy of version 2 with `grant`'s terms, signing `report_time_us`.
fn with_report_time(grant: Grant, report_time_us: u64) -> reported::Grant {
    let Grant { taker, coin_in, min_amount_in, max_amount_in, fee, nonce, deadline } = grant;
    reported::Grant {
        taker,
        coin_in,
        min_amount_in,
        max_amount_in,
        fee,
        nonce,
        deadline,
        report_time_us,
    }
}

/// The highest fee that still pays out `committed`, given the output `gross` at `min_fee`. Never
/// below `min_fee`, which the policy enforces. `min_fee` must be at most `FEE_DENOMINATOR`.
///
/// # Errors
/// Errors if the fee does not fit in a `u64`, which a `min_fee` within the denominator rules out.
pub(super) fn derive_grant_fee(
    gross: &BigUint,
    committed: &BigUint,
    min_fee: u64,
) -> Result<u64, SolveError> {
    if committed >= gross {
        return Ok(min_fee);
    }
    // The output scales with `FEE_DENOMINATOR - fee`, so the fee may rise until the output falls
    // to `committed`. Rounding the kept share up rounds the fee down.
    let kept_share = committed * (FEE_DENOMINATOR - min_fee);
    let kept = (kept_share + gross - 1u32) / gross;
    let fee = BigUint::from(FEE_DENOMINATOR) - kept;
    u64::try_from(&fee)
        .map_err(|_| SolveError::FailedEncoding(format!("Curve grant fee {fee} overflows u64")))
}

/// The pool's coins in pool order, from its `coins` attribute.
///
/// # Errors
/// Errors if the attribute is missing or is not a JSON list of addresses.
pub(super) fn pool_coins(component: &ProtocolComponent) -> Result<Vec<Bytes>, SolveError> {
    let coins = component
        .static_attributes
        .get("coins")
        .ok_or_else(|| SolveError::FailedEncoding("Curve pool has no coins attribute".into()))?;
    serde_json::from_slice(coins)
        .map_err(|e| SolveError::FailedEncoding(format!("invalid Curve coins attribute: {e}")))
}

/// Finds `token`'s index in the pool's `coins` attribute.
fn find_coin_index(component: &ProtocolComponent, token: &Bytes) -> Result<u8, SolveError> {
    let index = pool_coins(component)?
        .iter()
        .position(|coin| coin == token)
        .ok_or_else(|| {
            SolveError::FailedEncoding(format!("Curve pool coins do not hold token {token}"))
        })?;
    u8::try_from(index).map_err(|_| {
        SolveError::FailedEncoding(format!("Curve coin index {index} does not fit in u8"))
    })
}

/// The EIP-712 hash a policy of version 1 recovers the controller from.
fn grant_digest(grant: &Grant, chain_id: u64, policy: Address) -> B256 {
    let domain = eip712_domain! {
        name: "FyndPolicy",
        version: "1",
        chain_id: chain_id,
        verifying_contract: policy,
    };
    grant.eip712_signing_hash(&domain)
}

/// The EIP-712 hash a policy of version 2 recovers the controller from. Its EIP-712 domain version
/// is `"2"`, the policy version ([`REPORTED_POLICY_VERSION`]).
fn reported_grant_digest(grant: &reported::Grant, chain_id: u64, policy: Address) -> B256 {
    let domain = eip712_domain! {
        name: "FyndPolicy",
        version: "2",
        chain_id: chain_id,
        verifying_contract: policy,
    };
    grant.eip712_signing_hash(&domain)
}

fn to_u256(amount: &BigUint, what: &str) -> Result<U256, SolveError> {
    let bytes = amount.to_bytes_be();
    if bytes.len() > 32 {
        return Err(SolveError::FailedEncoding(format!("{what} overflows U256")));
    }
    Ok(U256::from_be_slice(&bytes))
}

fn to_address(bytes: &Bytes, what: &str) -> Result<Address, SolveError> {
    Address::try_from(bytes.as_ref())
        .map_err(|_| SolveError::FailedEncoding(format!("{what} is not a 20-byte address")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use alloy::{primitives::keccak256, signers::local::PrivateKeySigner};
    use rstest::rstest;

    use super::*;
    use crate::feed::pyth_report::test_reports::eth_report;

    #[test]
    fn test_grant_eip712_type() {
        assert_eq!(
            Grant::eip712_encode_type(),
            "Grant(address taker,uint8 coin_in,uint256 min_amount_in,uint256 max_amount_in,\
             uint256 fee,uint64 nonce,uint32 deadline)"
        );
    }

    #[rstest]
    #[case::no_surplus(1_000, 1_000, 1_000_000, 1_000_000)]
    #[case::committed_above_gross(1_000, 1_001, 1_000_000, 1_000_000)]
    #[case::one_percent_surplus(1_000_000, 990_000, 0, 100_000_000)]
    #[case::surplus_above_min_fee(1_000_000, 990_000, 1_000_000, 100_990_000)]
    fn test_derive_grant_fee(
        #[case] gross: u64,
        #[case] committed: u64,
        #[case] min_fee: u64,
        #[case] expected: u64,
    ) {
        let fee = derive_grant_fee(&BigUint::from(gross), &BigUint::from(committed), min_fee)
            .expect("fee fits in u64");

        assert_eq!(fee, expected);
    }

    /// The taker's output at the grant fee is at least the committed amount, less one unit of
    /// rounding.
    #[rstest]
    #[case(123_456_789, 120_000_000, 1_000_000)]
    #[case(10_u64.pow(18), 9 * 10_u64.pow(17), 3_000_000)]
    fn test_derive_grant_fee_paid_output(
        #[case] gross: u64,
        #[case] committed: u64,
        #[case] min_fee: u64,
    ) {
        let fee = derive_grant_fee(&BigUint::from(gross), &BigUint::from(committed), min_fee)
            .expect("fee fits in u64");
        let raw = BigUint::from(gross) * FEE_DENOMINATOR / (FEE_DENOMINATOR - min_fee);
        let paid = raw * (FEE_DENOMINATOR - fee) / FEE_DENOMINATOR;

        assert!(paid >= BigUint::from(committed) - 1u32, "paid {paid} below {committed}");
    }

    /// `grant_digest` matches a digest hashed by hand from the policy's typehash string and EIP-712
    /// domain fields.
    #[test]
    fn test_grant_digest() {
        let policy = Address::repeat_byte(0xfd);
        let grant = Grant {
            taker: Address::repeat_byte(0xaa),
            coin_in: 1,
            min_amount_in: U256::from(10),
            max_amount_in: U256::from(20),
            fee: U256::from(30),
            nonce: 7,
            deadline: 1_000,
        };
        let word = |value: U256| value.to_be_bytes::<32>();
        let domain_separator = keccak256(
            [
                keccak256(
                    "EIP712Domain(string name,string version,uint256 chainId,\
                     address verifyingContract)",
                )
                .0,
                keccak256("FyndPolicy").0,
                keccak256("1").0,
                word(U256::from(1)),
                B256::left_padding_from(policy.as_slice()).0,
            ]
            .concat(),
        );
        let struct_hash = keccak256(
            [
                keccak256(
                    "Grant(address taker,uint8 coin_in,uint256 min_amount_in,\
                     uint256 max_amount_in,uint256 fee,uint64 nonce,uint32 deadline)",
                )
                .0,
                B256::left_padding_from(grant.taker.as_slice()).0,
                word(U256::from(1)),
                word(U256::from(10)),
                word(U256::from(20)),
                word(U256::from(30)),
                word(U256::from(7)),
                word(U256::from(1_000)),
            ]
            .concat(),
        );
        let expected = keccak256([&[0x19, 0x01][..], &domain_separator.0, &struct_hash.0].concat());

        assert_eq!(grant_digest(&grant, 1, policy), expected);
    }

    const SIGNER_KEY: &str = "0x4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318";

    /// A swap of 1_000 of `0x01..` for 990 of `0x02..`, committed to 980, through a pool whose
    /// coins are `0x02..` then `0x01..`.
    fn grant_swap() -> Swap {
        let mut component = ProtocolComponent::default();
        component.static_attributes.insert(
            "coins".to_string(),
            Bytes::from(br#"["0x0202020202020202020202020202020202020202","0x0101010101010101010101010101010101010101"]"#.to_vec()),
        );
        let mut swap = Swap::new(
            "curve".to_string(),
            "vm:curve".to_string(),
            Bytes::from([0x01; 20]),
            Bytes::from([0x02; 20]),
            BigUint::from(1_000u32),
            BigUint::from(990u32),
            BigUint::ZERO,
            component,
            Box::new(crate::algorithm::test_utils::MockProtocolSim::default()),
        );
        swap.set_committed_amount_out(BigUint::from(980u32));
        swap
    }

    fn grant_policy() -> CurvePolicy {
        crate::exclusive_protocol::test_curve::grant_policy([0xc0; 20], false)
    }

    #[test]
    fn test_sign_grant() {
        let key: PrivateKeySigner = SIGNER_KEY.parse().expect("key");
        let signer = ExclusiveSwapSigner::new(key.clone(), 1, 3, 120, Address::repeat_byte(0x77));
        let taker = Bytes::from([0xaa; 20]);
        let swap = grant_swap();
        let policy = grant_policy();

        let user_data = sign_grant(&signer, &swap, &policy, &taker, 0.01).expect("signed");

        let word = |range: std::ops::Range<usize>| U256::from_be_slice(&user_data[range]);
        let deadline = u32::from_be_bytes(
            user_data[124..128]
                .try_into()
                .expect("4 bytes"),
        );
        let expected = Grant {
            taker: Address::repeat_byte(0xaa),
            coin_in: 1,
            min_amount_in: U256::from(990),
            max_amount_in: U256::from(1_500),
            fee: U256::from(
                derive_grant_fee(&BigUint::from(990u32), &BigUint::from(980u32), 1_000_000)
                    .expect("fee"),
            ),
            nonce: 3 << 32,
            deadline,
        };
        assert_eq!(user_data.len(), 193);
        assert_eq!(&user_data[..20], expected.taker.as_slice());
        assert_eq!(word(20..52), expected.min_amount_in);
        assert_eq!(word(52..84), expected.max_amount_in);
        assert_eq!(word(84..116), expected.fee);
        assert_eq!(&user_data[116..124], &expected.nonce.to_be_bytes());
        let digest = grant_digest(&expected, 1, Address::repeat_byte(0xfd));
        let signature =
            alloy::primitives::Signature::try_from(&user_data[128..]).expect("signature");
        assert_eq!(
            signature
                .recover_address_from_prehash(&digest)
                .expect("recover"),
            key.address()
        );
    }

    #[test]
    fn test_reported_grant_eip712_type() {
        // FyndPolicy v2's GRANT_TYPEHASH.
        assert_eq!(
            reported::Grant::eip712_encode_type(),
            "Grant(address taker,uint8 coin_in,uint256 min_amount_in,uint256 max_amount_in,\
             uint256 fee,uint64 nonce,uint32 deadline,uint64 report_time_us)"
        );
    }

    #[test]
    fn test_sign_grant_with_report() {
        let key: PrivateKeySigner = SIGNER_KEY.parse().expect("key");
        let signer = ExclusiveSwapSigner::new(key.clone(), 1, 3, 120, Address::repeat_byte(0x77));
        let report = eth_report(U256::from(2_000u64) * U256::from(10u64).pow(U256::from(18u64)));
        let mut swap = grant_swap();
        swap.set_price_report(Arc::clone(&report));
        let policy = crate::exclusive_protocol::test_curve::report_policy();

        let user_data =
            sign_grant(&signer, &swap, &policy, &Bytes::from([0xaa; 20]), 0.01).expect("signed");

        assert_eq!(user_data.len(), 193 + 8 + report.update().len());
        assert_eq!(&user_data[193..201], &report.observation_us().to_be_bytes());
        assert_eq!(&user_data[201..], report.update().as_ref());
        let deadline = u32::from_be_bytes(
            user_data[124..128]
                .try_into()
                .expect("4 bytes"),
        );
        let expected = reported::Grant {
            taker: Address::repeat_byte(0xaa),
            coin_in: 1,
            min_amount_in: U256::from(990),
            max_amount_in: U256::from(1_500),
            fee: U256::from_be_slice(&user_data[84..116]),
            nonce: 3 << 32,
            deadline,
            report_time_us: report.observation_us(),
        };
        let digest = reported_grant_digest(&expected, 1, Address::repeat_byte(0xfd));
        let signature =
            alloy::primitives::Signature::try_from(&user_data[128..193]).expect("signature");
        assert_eq!(
            signature
                .recover_address_from_prehash(&digest)
                .expect("recover"),
            key.address()
        );
    }

    #[test]
    fn test_sign_grant_with_report_missing() {
        let key: PrivateKeySigner = SIGNER_KEY.parse().expect("key");
        let signer = ExclusiveSwapSigner::new(key, 1, 3, 120, Address::repeat_byte(0x77));
        let policy = crate::exclusive_protocol::test_curve::report_policy();

        let result = sign_grant(&signer, &grant_swap(), &policy, &Bytes::from([0xaa; 20]), 0.01);

        assert!(
            matches!(&result, Err(SolveError::FailedEncoding(message)) if message.contains("Pyth report")),
            "got {result:?}"
        );
    }

    #[test]
    fn test_sign_grant_min_fee_above_denominator() {
        let key: PrivateKeySigner = SIGNER_KEY.parse().expect("key");
        let signer = ExclusiveSwapSigner::new(key, 1, 3, 120, Address::repeat_byte(0x77));
        let policy = crate::exclusive_protocol::test_curve::grant_policy_with_min_fee(
            [0xc0; 20],
            false,
            FEE_DENOMINATOR + 1,
        );

        let result = sign_grant(&signer, &grant_swap(), &policy, &Bytes::from([0xaa; 20]), 0.01);

        assert!(matches!(result, Err(SolveError::FailedEncoding(_))));
    }

    /// The policy accepts the grant on a block up to `BLOCK_AGE_ALLOWANCE_SECS` older than the
    /// signing time, and the grant has not expired at signing.
    #[test]
    fn test_sign_grant_deadline() {
        let now = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_secs()
        };
        let key: PrivateKeySigner = SIGNER_KEY.parse().expect("key");
        let signer = ExclusiveSwapSigner::new(key, 1, 3, 120, Address::repeat_byte(0x77));

        let before = now();
        let user_data =
            sign_grant(&signer, &grant_swap(), &grant_policy(), &Bytes::from([0xaa; 20]), 0.01)
                .expect("signed");
        let after = now();

        let deadline = u64::from(u32::from_be_bytes(
            user_data[124..128]
                .try_into()
                .expect("4 bytes"),
        ));
        let oldest_block = before - u64::from(BLOCK_AGE_ALLOWANCE_SECS);
        assert!(
            deadline <= oldest_block + u64::from(POLICY_MAX_GRANT_WINDOW_SECS),
            "deadline {deadline} is past the policy window of a block at {oldest_block}"
        );
        assert!(deadline >= after, "deadline {deadline} expired at signing ({after})");
    }
}
