//! Signed Pyth Pro (Lazer) reports, for Curve pools whose policy checks Fynd's swaps against one.
//!
//! A swap through such a pool carries the report Fynd quoted it with, and the executor delivers it
//! to the `PythReportBank` before the swap. [`run_pyth_report_feed`] keeps the newest report of a
//! feed from Pyth's stream, so a quote never waits for a request to Pyth. The parser mirrors the
//! bank's own decoder (`PythReportBank.decode` in `curvefi/pyth-report-bank`), so a report Fynd
//! accepts is one the bank stores, at the price the policy reads.

use std::{
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use alloy::primitives::U256;
use metrics::{counter, gauge};
use pyth_lazer_client::{stream_client::PythLazerStreamClientBuilder, ws_connection::AnyResponse};
use pyth_lazer_protocol::{
    api::{
        Channel, DeliveryFormat, Format, JsonBinaryEncoding, SubscribeRequest, SubscriptionId,
        SubscriptionParams, SubscriptionParamsRepr, WsResponse,
    },
    time::FixedRate,
    PriceFeedId, PriceFeedProperty,
};
use thiserror::Error;
use tracing::{debug, error, warn};
use tycho_simulation::tycho_common::Bytes;

/// Pyth's feed id of the ETH/USD price.
pub(crate) const ETH_USD_FEED_ID: u32 = 2;
/// The channel the bank stores reports of: `fixed_rate@1000ms`.
const BANK_CHANNEL_ID: u8 = 4;
/// Pyth Pro's stream endpoints. Pyth asks clients to connect to all of them: each one goes down
/// briefly during deployments.
const STREAM_ENDPOINTS: [&str; 3] = [
    "wss://pyth-lazer-0.dourolabs.app/v1/stream",
    "wss://pyth-lazer-1.dourolabs.app/v1/stream",
    "wss://pyth-lazer-2.dourolabs.app/v1/stream",
];

/// First bytes of an update in the EVM format.
const EVM_MAGIC: [u8; 4] = [0x2a, 0x22, 0x99, 0x9a];
/// First bytes of an update's payload.
const PAYLOAD_MAGIC: [u8; 4] = [0x93, 0xc7, 0xd3, 0x75];
/// EVM magic (4), signature (65) and payload length (2).
const ENVELOPE_BYTES: usize = 71;
/// Payload magic (4), message time (8), channel (1) and feed count (1).
const HEADER_BYTES: usize = 14;
/// Feed id (4), property count (1), price (1 + 8), exponent (1 + 2), feed update time (1 + 1 + 8).
const FEED_BYTES: usize = 27;
/// The most feeds the bank accepts in one update.
const MAX_FEEDS: usize = 8;
/// The property header of a feed as the bank requires it: three properties, price first.
const PRICE_PROPERTY: [u8; 2] = [0x03, 0x00];
/// The property id of the exponent.
const EXPONENT_PROPERTY: u8 = 0x04;
/// The property id of the feed update time, and its presence flag.
const OBSERVATION_PROPERTY: [u8; 2] = [0x0c, 0x01];

/// A signed Pyth report of one feed, in the EVM format the bank verifies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PythReport {
    price: U256,
    observation_us: u64,
    update: Bytes,
}

/// Why an update is not a report the bank would store.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum ReportError {
    #[error("update is {0} bytes, too short for its envelope")]
    ShortUpdate(usize),
    #[error("update does not start with the EVM magic")]
    EvmMagic,
    #[error("update is {actual} bytes, its envelope declares {declared}")]
    UpdateLength { declared: usize, actual: usize },
    #[error("payload does not start with the payload magic")]
    PayloadMagic,
    #[error("update has {0} feeds, the bank accepts 1 to {MAX_FEEDS}")]
    FeedCount(usize),
    #[error("payload is {actual} bytes, {feeds} feeds need {expected}")]
    PayloadLength { feeds: usize, expected: usize, actual: usize },
    #[error("feed {0} does not carry price, exponent and feed update time in that order")]
    Properties(u32),
    #[error("feed {0} appears twice")]
    DuplicateFeed(u32),
    #[error(
        "feed {feed_id} was observed at {observation_us} us, after the message at {message_us}"
    )]
    ObservationAfterMessage { feed_id: u32, observation_us: u64, message_us: u64 },
    #[error("update is on channel {actual}, expected {expected}")]
    Channel { expected: u8, actual: u8 },
    #[error("update does not carry feed {0}")]
    MissingFeed(u32),
    #[error("feed {feed_id} has price {mantissa}e{exponent}, which the bank does not store")]
    UnsupportedPrice { feed_id: u32, mantissa: i64, exponent: i16 },
    #[error("update data is not hex: {0}")]
    Hex(String),
}

impl PythReport {
    /// Decodes feed `feed_id` of `update`, a signed update in the EVM format, checking it as the
    /// bank checks a delivery. The signature is not verified: the bank does that on chain.
    ///
    /// # Errors
    /// Returns a [`ReportError`] for an update whose structure the bank rejects, an update on
    /// another channel than `channel_id`, one without `feed_id`, or a price the bank would skip
    /// (a mantissa of 0 or less, or an exponent outside -18 to 0).
    pub(crate) fn from_evm_update(
        update: Bytes,
        feed_id: u32,
        channel_id: u8,
    ) -> Result<Self, ReportError> {
        let bytes = update.as_ref();
        if bytes.len() < ENVELOPE_BYTES {
            return Err(ReportError::ShortUpdate(bytes.len()));
        }
        if bytes[0..4] != EVM_MAGIC {
            return Err(ReportError::EvmMagic);
        }
        let declared = ENVELOPE_BYTES + usize::from(u16::from_be_bytes([bytes[69], bytes[70]]));
        if bytes.len() != declared {
            return Err(ReportError::UpdateLength { declared, actual: bytes.len() });
        }
        let payload = &bytes[ENVELOPE_BYTES..];
        let header = parse_header(payload)?;
        if header.channel_id != channel_id {
            return Err(ReportError::Channel { expected: channel_id, actual: header.channel_id });
        }

        let mut found = None;
        let mut seen_feed_ids = Vec::with_capacity(header.feed_count);
        for feed in payload[HEADER_BYTES..]
            .as_chunks::<FEED_BYTES>()
            .0
        {
            let parsed = parse_feed(feed, header.message_us)?;
            if seen_feed_ids.contains(&parsed.feed_id) {
                return Err(ReportError::DuplicateFeed(parsed.feed_id));
            }
            seen_feed_ids.push(parsed.feed_id);
            if parsed.feed_id == feed_id {
                found = Some(parsed);
            }
        }
        let feed = found.ok_or(ReportError::MissingFeed(feed_id))?;
        let price = scaled_price(feed.feed_id, feed.mantissa, feed.exponent)?;
        Ok(Self { price, observation_us: feed.observation_us, update })
    }

    /// The price, with 18 decimals, as the bank stores it.
    pub(crate) fn price(&self) -> U256 {
        self.price
    }

    /// When Pyth observed the price, in Unix microseconds.
    pub(crate) fn observation_us(&self) -> u64 {
        self.observation_us
    }

    /// The signed update, as the executor delivers it to the bank.
    pub(crate) fn update(&self) -> &Bytes {
        &self.update
    }
}

/// The header of a payload.
struct PayloadHeader {
    message_us: u64,
    channel_id: u8,
    feed_count: usize,
}

/// Parses and checks the header of `payload`, including that the feeds fill the rest exactly.
fn parse_header(payload: &[u8]) -> Result<PayloadHeader, ReportError> {
    if payload.len() < HEADER_BYTES || payload[0..4] != PAYLOAD_MAGIC {
        return Err(ReportError::PayloadMagic);
    }
    let message_us = u64::from_be_bytes(read_array(payload, 4));
    let channel_id = payload[12];
    let feed_count = usize::from(payload[13]);
    if !(1..=MAX_FEEDS).contains(&feed_count) {
        return Err(ReportError::FeedCount(feed_count));
    }
    let expected = HEADER_BYTES + feed_count * FEED_BYTES;
    if payload.len() != expected {
        return Err(ReportError::PayloadLength {
            feeds: feed_count,
            expected,
            actual: payload.len(),
        });
    }
    Ok(PayloadHeader { message_us, channel_id, feed_count })
}

/// One feed of a payload, before its price is scaled.
struct ParsedFeed {
    feed_id: u32,
    mantissa: i64,
    exponent: i16,
    observation_us: u64,
}

/// Parses and checks `feed`, exactly [`FEED_BYTES`] long, of a payload sent at `message_us`.
fn parse_feed(feed: &[u8], message_us: u64) -> Result<ParsedFeed, ReportError> {
    let feed_id = u32::from_be_bytes(read_array(feed, 0));
    if feed[4..6] != PRICE_PROPERTY ||
        feed[14] != EXPONENT_PROPERTY ||
        feed[17..19] != OBSERVATION_PROPERTY
    {
        return Err(ReportError::Properties(feed_id));
    }
    let observation_us = u64::from_be_bytes(read_array(feed, 19));
    if observation_us > message_us {
        return Err(ReportError::ObservationAfterMessage { feed_id, observation_us, message_us });
    }
    Ok(ParsedFeed {
        feed_id,
        mantissa: i64::from_be_bytes(read_array(feed, 6)),
        exponent: i16::from_be_bytes(read_array(feed, 15)),
        observation_us,
    })
}

/// The `N` bytes of `bytes` from `offset`. The callers check the length first.
fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    let mut array = [0; N];
    array.copy_from_slice(&bytes[offset..offset + N]);
    array
}

/// `mantissa * 10^exponent` with 18 decimals, as the bank scales it.
fn scaled_price(feed_id: u32, mantissa: i64, exponent: i16) -> Result<U256, ReportError> {
    let unsupported = || ReportError::UnsupportedPrice { feed_id, mantissa, exponent };
    let mantissa = u64::try_from(mantissa)
        .ok()
        .filter(|mantissa| *mantissa > 0)
        .ok_or_else(unsupported)?;
    let decimals = u8::try_from(18 + i32::from(exponent))
        .ok()
        .filter(|decimals| *decimals <= 18)
        .ok_or_else(unsupported)?;
    Ok(U256::from(mantissa) * U256::from(10u64).pow(U256::from(decimals)))
}

/// The newest report of one feed, shared between the stream and the quotes.
#[derive(Clone, Debug, Default)]
pub(crate) struct LatestPythReport(Arc<RwLock<Option<Arc<PythReport>>>>);

impl LatestPythReport {
    /// Keeps `report` if it is newer than the report held. Returns whether it was kept.
    pub(crate) fn offer(&self, report: PythReport) -> bool {
        let mut latest = self
            .0
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if latest
            .as_ref()
            .is_some_and(|held| held.observation_us >= report.observation_us)
        {
            return false;
        }
        *latest = Some(Arc::new(report));
        true
    }

    /// The report held, when it was observed at most `max_age` before `now_us` (Unix
    /// microseconds). `None` without a report or with an older one.
    pub(crate) fn fresh(&self, now_us: u64, max_age: Duration) -> Option<Arc<PythReport>> {
        let latest = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let max_age_us = u64::try_from(max_age.as_micros()).unwrap_or(u64::MAX);
        latest
            .as_ref()
            .filter(|report| now_us.saturating_sub(report.observation_us) <= max_age_us)
            .cloned()
    }
}

/// Why the report feed stopped.
#[derive(Debug, Error)]
pub(crate) enum PythFeedError {
    #[error("could not start the Pyth Pro stream: {0}")]
    Start(String),
    #[error("could not subscribe to Pyth feed {feed_id}: {reason}")]
    Subscribe { feed_id: u32, reason: String },
    #[error("the Pyth Pro stream closed")]
    Closed,
}

/// Streams the reports of `feed_id` from Pyth Pro on the bank's channel and keeps the newest one in
/// `latest`. Runs until the stream closes. The client keeps a connection to each endpoint,
/// reconnects and resubscribes a dropped one, and drops the duplicates the connections deliver.
///
/// # Errors
/// Returns a [`PythFeedError`] when the stream cannot start or subscribe, or once it closes.
pub(crate) async fn run_pyth_report_feed(
    api_key: String,
    feed_id: u32,
    latest: LatestPythReport,
) -> Result<(), PythFeedError> {
    let endpoints = STREAM_ENDPOINTS
        .iter()
        .map(|endpoint| endpoint.parse())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| PythFeedError::Start(format!("invalid endpoint: {e}")))?;
    let mut client = PythLazerStreamClientBuilder::new(api_key)
        .with_endpoints(endpoints)
        .with_num_connections(STREAM_ENDPOINTS.len())
        .build()
        .map_err(|e| PythFeedError::Start(e.to_string()))?;
    let mut responses = client
        .start()
        .await
        .map_err(|e| PythFeedError::Start(e.to_string()))?;
    client
        .subscribe(subscribe_request(feed_id)?)
        .await
        .map_err(|e| PythFeedError::Subscribe { feed_id, reason: e.to_string() })?;

    while let Some(response) = responses.recv().await {
        handle_response(response, feed_id, &latest);
    }
    Err(PythFeedError::Closed)
}

/// The environment variable that holds the Pyth Pro API key. Unset or empty, no report stream runs,
/// and Fynd routes no swap through a pool whose policy needs a report.
pub(crate) const ENV_PYTH_API_KEY: &str = "PYTH_PRO_API_KEY";

/// The stream of ETH/USD reports, ready to run. Holds the API key, so it implements no `Debug`.
pub(crate) struct PythReportFeed {
    api_key: String,
    latest: LatestPythReport,
}

impl PythReportFeed {
    /// The stream that keeps `latest` current, when [`ENV_PYTH_API_KEY`] is set and not empty.
    pub(crate) fn from_env(latest: LatestPythReport) -> Option<Self> {
        let api_key = std::env::var(ENV_PYTH_API_KEY)
            .ok()
            .filter(|key| !key.is_empty())?;
        Some(Self { api_key, latest })
    }

    /// Runs the stream until it stops, and logs why it stopped.
    pub(crate) async fn run(self) {
        if let Err(error) = run_pyth_report_feed(self.api_key, ETH_USD_FEED_ID, self.latest).await {
            counter!("pyth_report_feed_failures_total").increment(1);
            error!(
                %error,
                "Pyth report feed stopped; swaps through pools that need a report are not routed"
            );
        }
    }
}

/// The subscription to `feed_id` on the bank's channel, with exactly the properties the bank
/// decodes, in its order: Pyth writes them in the order requested.
fn subscribe_request(feed_id: u32) -> Result<SubscribeRequest, PythFeedError> {
    let params = SubscriptionParams::new(SubscriptionParamsRepr {
        price_feed_ids: Some(vec![PriceFeedId(feed_id)]),
        symbols: None,
        properties: vec![
            PriceFeedProperty::Price,
            PriceFeedProperty::Exponent,
            PriceFeedProperty::FeedUpdateTimestamp,
        ],
        formats: vec![Format::Evm],
        delivery_format: DeliveryFormat::Json,
        json_binary_encoding: JsonBinaryEncoding::Hex,
        parsed: false,
        channel: Channel::FixedRate(FixedRate::RATE_1000_MS),
        ignore_invalid_feeds: false,
    })
    .map_err(|reason| PythFeedError::Subscribe { feed_id, reason: reason.to_string() })?;
    Ok(SubscribeRequest { subscription_id: SubscriptionId(u64::from(feed_id)), params })
}

/// Keeps the report a stream update carries, and logs the other responses.
fn handle_response(response: AnyResponse, feed_id: u32, latest: &LatestPythReport) {
    let update = match response {
        AnyResponse::Json(WsResponse::StreamUpdated(update)) => update,
        AnyResponse::Json(WsResponse::Subscribed(_)) => {
            debug!(feed_id, "subscribed to the Pyth report stream");
            return;
        }
        AnyResponse::Json(other) => {
            warn!(feed_id, response = ?other, "unexpected response from the Pyth report stream");
            return;
        }
        AnyResponse::Binary(_) => {
            warn!(feed_id, "binary update from the Pyth report stream, which asked for JSON");
            return;
        }
    };
    let Some(evm) = update.payload.evm else {
        counter!("pyth_report_rejected_total", "reason" => "no_evm_payload").increment(1);
        warn!(feed_id, "Pyth stream update without an EVM payload");
        return;
    };
    let report = alloy::hex::decode(&evm.data)
        .map_err(|e| ReportError::Hex(e.to_string()))
        .and_then(|bytes| {
            PythReport::from_evm_update(Bytes::from(bytes), feed_id, BANK_CHANNEL_ID)
        });
    match report {
        Ok(report) => {
            let observation_us = report.observation_us;
            if latest.offer(report) {
                let lag_ms = chrono::Utc::now().timestamp_micros() - observation_us as i64;
                gauge!("pyth_report_lag_ms").set(lag_ms as f64 / 1000.0);
            }
        }
        Err(error) => {
            counter!("pyth_report_rejected_total", "reason" => "malformed").increment(1);
            warn!(feed_id, %error, "Pyth stream update the bank would not store");
        }
    }
}

/// Signed Pyth reports for tests.
#[cfg(test)]
pub(crate) mod test_reports {
    use std::sync::Arc;

    use alloy::primitives::U256;
    use tycho_simulation::tycho_common::Bytes;

    use super::{LatestPythReport, PythReport, BANK_CHANNEL_ID, ETH_USD_FEED_ID};

    /// A BTC/USD (feed 1) and ETH/USD (feed 2) update on channel 4, signed by Pyth and recorded in
    /// `curvefi/pyth-report-bank` (`tests/fixtures/btc_eth_usd.json`). Pyth's own parse: BTC
    /// 7385842700888e-8, ETH 205717841552e-8, both observed at 1794348561000000 us.
    pub(crate) const RECORDED_UPDATE: &str = "2a22999a960277502dd63229b12e7296bd0e353a02928ae3cac8c2644fe97c3cfb4087a900184df9f57a8cdd2053867d917baf6cb15d0fd3b22315043a8c40d3a3d6d2be00004493c7d37500065ff35494e6400402000000010300000006b7a687d25804fff80c0100065ff35494e6400000000203000000002fe5bd269004fff80c0100065ff35494e640";
    pub(crate) const RECORDED_OBSERVATION_US: u64 = 1_794_348_561_000_000;

    /// The recorded ETH/USD report, with its price set to `price` (18 decimals). Only the parsed
    /// price changes: the signed update stays the recorded one.
    pub(crate) fn eth_report(price: U256) -> Arc<PythReport> {
        let update = Bytes::from(alloy::hex::decode(RECORDED_UPDATE).expect("hex"));
        let report =
            PythReport::from_evm_update(update, ETH_USD_FEED_ID, BANK_CHANNEL_ID).expect("report");
        Arc::new(PythReport { price, ..report })
    }

    /// A [`LatestPythReport`] holding the recorded ETH/USD report at `price`, observed now, so a
    /// quote takes it as fresh.
    pub(crate) fn latest_eth_report(price: U256) -> LatestPythReport {
        let observation_us =
            u64::try_from(chrono::Utc::now().timestamp_micros()).expect("time after 1970");
        let latest = LatestPythReport::default();
        latest.offer(PythReport { observation_us, ..(*eth_report(price)).clone() });
        latest
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{test_reports::*, *};

    fn recorded_update() -> Vec<u8> {
        alloy::hex::decode(RECORDED_UPDATE).expect("hex")
    }

    fn report(update: Vec<u8>, feed_id: u32) -> Result<PythReport, ReportError> {
        PythReport::from_evm_update(Bytes::from(update), feed_id, BANK_CHANNEL_ID)
    }

    #[rstest]
    #[case::eth(ETH_USD_FEED_ID, "2057178415520000000000")]
    #[case::btc(1, "73858427008880000000000")]
    fn test_from_evm_update(#[case] feed_id: u32, #[case] price: &str) {
        let report = report(recorded_update(), feed_id).expect("report");

        assert_eq!(report.price(), price.parse::<U256>().expect("price"));
        assert_eq!(report.observation_us(), RECORDED_OBSERVATION_US);
        assert_eq!(report.update().as_ref(), recorded_update().as_slice());
    }

    /// The recorded update with the byte at `offset` replaced by `value`.
    fn patched(offset: usize, value: u8) -> Vec<u8> {
        let mut update = recorded_update();
        update[offset] = value;
        update
    }

    /// Offset of the first feed (BTC) in the recorded update.
    const FIRST_FEED: usize = ENVELOPE_BYTES + HEADER_BYTES;
    /// Offset of the second feed (ETH) in the recorded update.
    const SECOND_FEED: usize = FIRST_FEED + FEED_BYTES;

    #[rstest]
    #[case::short(recorded_update()[..70].to_vec(), ReportError::ShortUpdate(70))]
    #[case::evm_magic(patched(0, 0), ReportError::EvmMagic)]
    #[case::trailing_byte(
        [recorded_update(), vec![0]].concat(),
        ReportError::UpdateLength { declared: 139, actual: 140 }
    )]
    #[case::payload_magic(patched(ENVELOPE_BYTES, 0), ReportError::PayloadMagic)]
    #[case::wrong_channel(
        patched(ENVELOPE_BYTES + 12, 3),
        ReportError::Channel { expected: 4, actual: 3 }
    )]
    #[case::no_feeds(patched(ENVELOPE_BYTES + 13, 0), ReportError::FeedCount(0))]
    #[case::feed_count_mismatch(
        patched(ENVELOPE_BYTES + 13, 1),
        ReportError::PayloadLength { feeds: 1, expected: 41, actual: 68 }
    )]
    #[case::properties(patched(SECOND_FEED + 14, 0x05), ReportError::Properties(2))]
    #[case::duplicate_feed(patched(SECOND_FEED + 3, 1), ReportError::DuplicateFeed(1))]
    #[case::exponent_below_range(
        patched(SECOND_FEED + 16, 0x01),
        ReportError::UnsupportedPrice { feed_id: 2, mantissa: 205717841552, exponent: -255 }
    )]
    fn test_from_evm_update_rejected(#[case] update: Vec<u8>, #[case] expected: ReportError) {
        assert_eq!(report(update, ETH_USD_FEED_ID), Err(expected));
    }

    #[test]
    fn test_from_evm_update_negative_price() {
        // The ETH feed's mantissa with its sign bit set.
        let result = report(patched(SECOND_FEED + 6, 0xff), ETH_USD_FEED_ID);

        assert!(
            matches!(
                result,
                Err(ReportError::UnsupportedPrice { feed_id: 2, mantissa, exponent: -8 })
                    if mantissa < 0
            ),
            "got {result:?}"
        );
    }

    #[test]
    fn test_from_evm_update_missing_feed() {
        assert_eq!(report(recorded_update(), 3), Err(ReportError::MissingFeed(3)));
    }

    #[test]
    fn test_from_evm_update_observation_after_message() {
        // The ETH feed's observation time, one microsecond after the message time.
        let mut update = recorded_update();
        let observation = &mut update[SECOND_FEED + 19..SECOND_FEED + 27];
        observation.copy_from_slice(&(RECORDED_OBSERVATION_US + 1).to_be_bytes());

        assert_eq!(
            report(update, ETH_USD_FEED_ID),
            Err(ReportError::ObservationAfterMessage {
                feed_id: 2,
                observation_us: RECORDED_OBSERVATION_US + 1,
                message_us: RECORDED_OBSERVATION_US,
            })
        );
    }

    /// The recorded ETH report with its observation time set to `observation_us`.
    fn report_observed_at(observation_us: u64) -> PythReport {
        let report = report(recorded_update(), ETH_USD_FEED_ID).expect("report");
        PythReport { observation_us, ..report }
    }

    #[test]
    fn test_latest_report_offer() {
        let latest = LatestPythReport::default();

        assert!(latest.offer(report_observed_at(2_000)));
        assert!(!latest.offer(report_observed_at(1_000)));
        assert!(!latest.offer(report_observed_at(2_000)));
        assert!(latest.offer(report_observed_at(3_000)));

        let held = latest
            .fresh(3_000, Duration::ZERO)
            .expect("report");
        assert_eq!(held.observation_us(), 3_000);
    }

    #[rstest]
    #[case::fresh(5_000_000, true)]
    #[case::at_max_age(6_000_000, true)]
    #[case::too_old(6_000_001, false)]
    fn test_latest_report_fresh(#[case] now_us: u64, #[case] expected: bool) {
        let latest = LatestPythReport::default();
        latest.offer(report_observed_at(1_000_000));

        let fresh = latest.fresh(now_us, Duration::from_secs(5));

        assert_eq!(fresh.is_some(), expected);
    }

    #[test]
    fn test_latest_report_fresh_without_report() {
        assert!(LatestPythReport::default()
            .fresh(0, Duration::from_secs(5))
            .is_none());
    }

    #[tokio::test]
    #[ignore = "Requires PYTH_PRO_API_KEY and network access to Pyth Pro"]
    async fn test_run_pyth_report_feed_live() {
        let api_key = std::env::var("PYTH_PRO_API_KEY").expect("PYTH_PRO_API_KEY");
        let latest = LatestPythReport::default();
        let feed = tokio::spawn(run_pyth_report_feed(api_key, ETH_USD_FEED_ID, latest.clone()));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let report = loop {
            let now_us = u64::try_from(chrono::Utc::now().timestamp_micros()).expect("time");
            if let Some(report) = latest.fresh(now_us, Duration::from_secs(5)) {
                break report;
            }
            assert!(!feed.is_finished(), "feed stopped: {:?}", feed.await);
            assert!(tokio::time::Instant::now() < deadline, "no fresh report within 20 s");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        feed.abort();

        assert!(report.price() > U256::ZERO);
        let reparsed =
            PythReport::from_evm_update(report.update().clone(), ETH_USD_FEED_ID, BANK_CHANNEL_ID)
                .expect("reparse");
        assert_eq!(reparsed, *report);
    }

    #[test]
    fn test_subscribe_request() {
        let request = subscribe_request(ETH_USD_FEED_ID).expect("request");

        let json = serde_json::to_value(&request).expect("serialize");

        assert_eq!(
            json,
            serde_json::json!({
                "subscriptionId": 2,
                "priceFeedIds": [2],
                "symbols": null,
                "properties": ["price", "exponent", "feedUpdateTimestamp"],
                "formats": ["evm"],
                "deliveryFormat": "json",
                "jsonBinaryEncoding": "hex",
                "parsed": false,
                "channel": "fixed_rate@1000ms",
                "ignoreInvalidFeeds": false,
            })
        );
    }
}
