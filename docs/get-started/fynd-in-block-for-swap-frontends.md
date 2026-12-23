---
description: >-
  Send your users' Fynd swaps through Fynd InBlock. Change the destination and
  the approval address. The swap calldata stays the same.
---

# For Swap Frontends

## What you change

Fynd InBlock works today for swaps on Ethereum Mainnet that you quote with Fynd. To go live, you do four things:

1. **Allowlist.** Add the Fynd InBlock router (`FyndJITRouter`) to your allowed contracts, if you keep such a list.
2. **Destination.** Send the swap to `FyndJITRouter`, not to the Fynd router (`TychoRouterV3`).
3. **Approval.** Users approve `FyndJITRouter`, not `TychoRouterV3`, for the input token.
4. **Gas limit.** Add 41,000 gas to your gas estimate, so that a better route has enough gas.

The swap calldata and your quote flow stay the same. You don't deploy a contract.

| Contract | Ethereum Mainnet address |
| -------- | ------------------------ |
| `FyndJITRouter` | `0x7e67f82476bb4bd4c5078F63e5a588dFD9CDD91E` |

Keep `TychoRouterV3` on your allowlist too, so that you can [switch back](#switch-back).

### What you get

* **More swaps that go through.** If prices move and the quoted route can no longer give the minimum output, a better route can still give it.
* **Your fee on each swap.** You get the same fee when a better route executes.
* **The same minimum output for your users.** The contract enforces it on both routes.

### What is supported

| Swap | Through Fynd InBlock |
| ---- | -------------------- |
| Quoted by the hosted Fynd API or your own Fynd server, on Ethereum Mainnet | Yes |
| Built for the router of a different aggregator, such as 0x or KyberSwap | No. Send it to that router, as you do now. |
| Funded from a Fynd router vault (`use_vaults_funds`) | No. Send it to `TychoRouterV3`. |
| On a different chain | Not yet. Send it to that chain's `TychoRouterV3`. |

## How a swap executes

<figure><picture><source srcset="../.gitbook/assets/inblock-block-building-dark.png" media="(prefers-color-scheme: dark)"><img src="../.gitbook/assets/inblock-block-building-light.png" alt="The builder stores a better route right before the swap, and FyndJITRouter executes it"></picture><figcaption><p>How a swap executes through Fynd InBlock</p></figcaption></figure>

A block builder that runs Fynd InBlock looks for a better route at the position of the swap in the block. If it finds one, it stores the route right before the swap, and `FyndJITRouter` executes that route. If not, `FyndJITRouter` executes the quoted route. Both routes settle through `TychoRouterV3`.

A swap can be improved only in a block from a builder that runs Fynd InBlock. Titan is the first. In other blocks, the quoted route executes. If you send transactions through a private RPC, check that it forwards them to Titan.

## Go live

### 1. Get a quote

Request a quote with `encoding_options`, as described in the [hosted API guide](hosted-api.md#4-encode-and-approve). Set `sender` to the address that calls `FyndJITRouter`: the user, or your contract if the swap goes through it.

### 2. Set the destination

Choose one option.

**Option A: the API sets the destination.** Ask the Fynd team on [Telegram](https://t.me/tanay_j) to turn on Fynd InBlock for your API key. Then `transaction.to` in each Ethereum quote is `FyndJITRouter`. We recommend this option, because Fynd then prepares every route for `FyndJITRouter`.

If you run your own Fynd server, start it with [`--jit-router-address`](../guides/server-configuration.md) and send the header `x-jit-router: true` with each quote request.

**Option B: you set the destination.** Use this option to start without the Fynd team. Replace `transaction.to` with the `FyndJITRouter` address. Don't change `data` or `value`.

```typescript
const FYND_JIT_ROUTER = '0x7e67f82476bb4bd4c5078F63e5a588dFD9CDD91E';

const { transaction } = quote.orders[0];
const tx = { to: FYND_JIT_ROUTER, data: transaction.data, value: BigInt(transaction.value) };
```

With option B, simulate each swap before the user signs it. Some keys can use liquidity that is signed for one caller, and such a route reverts when you change the destination. If the simulation reverts and the approval is in place, send the original transaction to `TychoRouterV3`.

### 3. Approve the destination

The user approves the address in `to` for the input token. An approval for `TychoRouterV3` doesn't apply to `FyndJITRouter`.

* **ERC-20 approval:** call `approve(to, amount)` on the input token.
* **Permit2:** set `spender` to `to` in the permit. The token approval for the Permit2 contract doesn't change.
* **Native ETH:** no approval.

Read the address from the transaction that you send, not from `/v1/info`.

### 4. Set the gas limit

Call `eth_estimateGas` on the final transaction and **add 41,000 gas**.

```typescript
const estimate = await publicClient.estimateGas({ account: user, ...tx });
const gas = estimate + 41_000n;
```

{% hint style="warning" %}
**Don't use the estimate alone.** The estimate covers the quoted route, because no better route is stored yet. A better route needs more gas. If the gas runs out, the whole swap reverts, and the quoted route doesn't execute. The Fynd clients also use `eth_estimateGas` by default, so set the gas limit yourself there too.
{% endhint %}

The user doesn't pay for gas that the swap doesn't use.

### 5. Check a swap

Send a small swap first. Then look at the transaction logs:

* **`FyndSubstitutionSettled` from `FyndJITRouter`:** a better route executed. The topic is `0x8ffe32f2319be8e248e6bbc123fb6783a7c3f4dfc5189aabc6f2ab790e051cdc`.
* **No such event:** the quoted route executed. This is the usual result, and your integration is correct.

## Your fee

[Client fees](../guides/client-fees.md) work the same way. You get the same fee when a better route executes, as a balance in the Fynd router.

* **Sign for `TychoRouterV3`.** Use `router_address` from `/v1/info` as the EIP-712 `verifyingContract`, not `FyndJITRouter`.
* **If your fee receiver is a contract** that checks signatures with ERC-1271, it must accept calls from both `TychoRouterV3` and `FyndJITRouter`. If it accepts only `TychoRouterV3`, swaps execute, but never with a better route.

If your own contract takes a fee from the output after the swap, nothing changes.

## Where the money comes from

If a better route gives more than the user is due, the extra output is the surplus. The surplus pays the builder and Fynd. If there is no better route, nobody gets a share.

| Party   | When the quoted route executes | When a better route executes |
| ------- | ------------------------------ | ---------------------------- |
| User    | The output of the quoted route, up to the quoted amount | The same rule. The extra output is surplus. |
| You     | Your fee | Your fee |
| Builder | Nothing | A share of the surplus |
| Fynd    | Output above the quoted amount, if any | The rest of the surplus |

The user pays no fee for a better route. The user pays more gas than for a direct call to `TychoRouterV3`: about 28k more when the quoted route executes, and about 68k more when a better route executes.

## Protections for your users

* **Minimum output.** The contract enforces the `minAmountOut` of the quote on both routes.
* **Output of the quoted route.** The solver proposes a route only if it calculates that the user gets at least as much as from the quoted route at the same position. This check is off-chain. The contract enforces the minimum output.
* **Fallback.** If the better route fails and gas is left, the contract executes the quoted route.
* **One swap, one block.** A stored route applies only to a swap with the same sender, tokens, amounts and receiver, in the same block.

### Known limits

Input tokens that take a fee on each transfer don't work.

## Switch back

To stop using Fynd InBlock, send the swap to `TychoRouterV3` (`router_address` in `/v1/info`). The user needs an approval for that router. With option A, also ask the Fynd team to turn off Fynd InBlock for your key.

Fynd can pause `FyndJITRouter` in an emergency. Swaps through it then revert. Call `paused()` on `FyndJITRouter` before you build a transaction, and use `TychoRouterV3` while it returns `true`.

## Questions

**What do my users see?** They approve one new address for each input token. The rest of the swap looks the same.

**Do I need the Fynd team to go live?** Not with option B. With option A, the team turns on your API key.

**Can my own contract call `FyndJITRouter`?** Yes. Your contract is then the `sender` of the quote, holds the input tokens and approves `FyndJITRouter`.

**Can I use it for quotes from other aggregators?** No. `FyndJITRouter` accepts only calldata for `TychoRouterV3`.

## Get help

Contact the Fynd team on [Telegram](https://t.me/tanay_j).
