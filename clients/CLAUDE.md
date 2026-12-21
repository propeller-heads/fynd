# Clients

HTTP clients for the Fynd RPC API. Both clients wrap the same OpenAPI spec (`clients/openapi.json`)
and provide typed quote/health interfaces.

| Client | Location | Package | Language ecosystem |
|---|---|---|---|
| [Rust](#rust-client) | `clients/rust/` | `fynd-client` (Cargo workspace member) | reqwest + alloy |
| [TypeScript](#typescript-client) | `clients/typescript/` | `@kayibal/fynd-client` (pnpm workspace) | fetch + viem |

## OpenAPI Spec

`clients/openapi.json` is the single source of truth for the wire format. Generated from Rust
types via `cargo run --features fynd-rpc/experimental -- openapi` (what
`./scripts/update-openapi.sh` runs). CI checks for drift.

When adding/changing RPC endpoints: update Rust types → run `./scripts/update-openapi.sh` →
both clients pick up changes (Rust via `fynd-rpc-types`, TypeScript via `openapi-typescript`
codegen).

---

## Rust Client

Crate name: `fynd-client` (workspace member at `clients/rust/`).

### Module Map

| File | Purpose |
|---|---|
| `client.rs` | `FyndClient` + `FyndClientBuilder`. Quote, sign, execute flow. Retry with exponential backoff |
| `types.rs` | Client-side types (`Order`, `Quote`, `QuoteParams`, `HealthStatus`, etc.) — independent from wire DTOs |
| `mapping.rs` | Converts between client types and `fynd-rpc-types` wire DTOs |
| `signing.rs` | EIP-712 signing: `SwapPayload`, `FyndPayload`, `SignedSwap`, `ExecutionReceipt`, `TxReceipt`, `SignedApproval` |
| `error.rs` | `FyndError` with `ErrorCode` enum and `is_retryable()` classification |

### Key Types

**`FyndClientBuilder`**
```rust
FyndClientBuilder::new(fynd_url)
    .with_rpc_url(rpc_url)  // required for swap_payload / execute_swap; omit for quote-only
    .build()
    .await?
// or for quote-only use:
FyndClientBuilder::new(fynd_url).build_quote_only()?
```

Against the hosted gateway (`fynd-api.propellerheads.xyz`), add auth and per-chain routing:

```rust
FyndClientBuilder::new("https://fynd-api.propellerheads.xyz")
    .with_api_key(tycho_api_key)  // sent as the raw `Authorization` header value (no `Bearer` prefix)
    .with_chain("base")           // routes to /v1/base/quote instead of /v1/quote
    .build_quote_only()?
```

Both are opt-in; omitting them keeps the unauthenticated, unprefixed paths that self-hosted
Fynd serves. `with_chain` accepts `ethereum`, `base`, `arbitrum`, `bsc`, `polygon`, `unichain`,
`robinhood`, `arc` and rejects anything else at build time. It also determines the `chain_id` used for
signing when building via `build_quote_only` (no RPC node to ask); `build` cross-checks the slug
against the chain the RPC node reports and errors on a mismatch.

**`FyndClient`**
- `quote(params: QuoteParams) -> Result<Quote, FyndError>` — request a swap quote
- `batch_quote(params: BatchQuoteParams) -> Result<Vec<Quote>, FyndError>` — request multiple quotes in one call
- `health() -> Result<HealthStatus, FyndError>` — check solver health
- `info() -> Result<InstanceInfo, FyndError>` — fetch static instance metadata (cached)
- `swap_payload(quote: Quote, hints: &SigningHints) -> Result<SwapPayload, FyndError>` — build the
  unsigned transaction for a quote. The caller signs `SwapPayload::signing_hash` and pairs the
  two with `SignedSwap::assemble`
- `execute_swap(order: SignedSwap, options: &ExecutionOptions) -> Result<ExecutionReceipt, FyndError>`
  — submit the swap on-chain (or dry-run it via `ExecutionOptions::dry_run`)
- `approval(params: ApprovalParams) -> Result<Option<SignedApproval>, FyndError>` — build and sign an ERC-20 approval if needed
- `execute_approval(approval: SignedApproval) -> Result<TxReceipt, FyndError>` — broadcast a signed approval

**`RetryConfig`** — Exponential backoff for transient failures. Default: 3 attempts, 100ms initial, 2s max.

**`StorageOverrides`** — Dry-run execution with simulated ERC-20 balances/approvals (storage slot
overrides for `eth_call`).

**`SimulationOverrides`** — `Swap::simulation_overrides()` on a pAMM swap whose state carried them:
`block_number`, `block_timestamp` and `accounts` as alloy's `StateOverride`. A malformed set is
dropped with a warning and never fails the quote. The dry run does not apply them; the TypeScript
client maps them to `Swap.simulationOverrides`, with `accounts` in viem's `StateOverride` shape.
`Route::simulation_overrides()` (TypeScript: `mergeSimulationOverrides(route.swaps)`, in
`simulation-overrides.ts`) merges a route's pAMM swaps into one set by the rules of core
`pamm_overrides::collect`: union per account and slot, the newer block's value winning a conflict,
route order within one block, the newest block with its timestamp.

**`ApprovalParams`** — `new(token, allowance_check: AllowanceCheck)` where `AllowanceCheck` is
`Skip` (always build approval) or `AtLeast(BigUint)` (check current allowance first; skip if
sufficient).

**Client fee** — send `ClientFeeParams` unsigned with the quote request (`ClientFeeParams::zero`
for a zero fee), then sign `ClientFeeParams::eip712_signing_hash` (it takes the quote's
`FeeBreakdown::swaps_hash`) and patch the signature into the calldata with
`Quote::with_client_fee_signature`. The TypeScript client follows the same flow in
`client-fee.ts` / `signing.ts`.

**`BatchQuoteParams`**, **`PriceGuardConfig`** — exported from the crate root alongside other
client types (`Quote`, `Order`, `QuoteParams`, etc.).

### Backend Kind

Every `Quote` carries a `BackendKind`. The response mapping always sets `BackendKind::Fynd`;
`BackendKind::Turbine` exists but `swap_payload` rejects it as not yet implemented.

---

## TypeScript Client

For full details, see [`.claude/knowledge/typescript.md`](../.claude/knowledge/typescript.md).

pnpm workspace at `clients/typescript/` with three packages: `client`, `examples/tutorial` and
`examples/swap-client-fee`.

- **`@kayibal/fynd-client`** (`client/`) — Typed HTTP client: `FyndClient`, signing, Permit2, error types.
  Contains `schema.d.ts` (generated by `scripts/update-openapi.sh`; do not edit manually) and
  `autogen.ts` (a hand-maintained wrapper over `openapi-fetch`).

Hosted-gateway equivalents of the Rust builder options are `FyndClientOptions.apiKey` and
`.chain`, plus `.headers` for arbitrary headers. Chain routing is implemented as an
`openapi-fetch` middleware that rewrites `/v1/…` to `/v1/{chain}/…`, so call sites stay typed
against the generated schema literals. `createFyndClient` and the `Middleware` type are
re-exported from the package root for callers that want to add their own middleware.

### Build & Test

```bash
pnpm --dir clients/typescript install --frozen-lockfile
pnpm --dir clients/typescript --filter @kayibal/fynd-client run typecheck
pnpm --dir clients/typescript --filter @kayibal/fynd-client run lint
pnpm --dir clients/typescript --filter @kayibal/fynd-client run test
```
