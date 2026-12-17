---
description: Store better routes for Fynd InBlock swaps in the blocks you build as a block builder or an L2 sequencer. Earn a share of the surplus.
---

# Fynd InBlock for Block Builders and Sequencers

## Quickstart

To start, contact the Fynd team on [Telegram](https://t.me/tanay_j). The technical description of integrating your builder/sequencer process with the JIT-solver process is in the [fynd-inblock-builder-protocol](https://github.com/propeller-heads/fynd-inblock-builder-protocol) repository.

## What Fynd InBlock gives you

Fynd InBlock finds a better route for a swap at the position where the swap executes in your block. You put one transaction in front of the swap, and you get a share of the extra output that the better route gives.

When you run Fynd InBlock next to your builder or sequencer, you get:

* **A share of the surplus** on each swap where Fynd InBlock replaces the route. Fynd pays it in ETH.
* **Your gas back.** Your share covers at least the gas of your transaction, if the surplus is large enough.
* **Full control.** You decide which transactions go into your block. Fynd sends you an unsigned transaction, and you can leave it out.
* **No change to how you build blocks.** You add one transaction before each swap that Fynd InBlock can improve.

The user always gets at least the output of the original route.

## How a swap executes

<figure><picture><source srcset="../.gitbook/assets/inblock-block-building-dark.png" media="(prefers-color-scheme: dark)"><img src="../.gitbook/assets/inblock-block-building-light.png" alt="The builder or sequencer stores a better route right before the swap, and the Fynd InBlock router executes it"></picture><figcaption><p>How a swap executes through Fynd InBlock</p></figcaption></figure>

The user sends the swap to the Fynd InBlock router (`FyndJITRouter` contract). While you build the block, you ask the Fynd InBlock solver for a better route at the position of the swap. If the solver finds one, it returns a transaction that stores the route (the frontrun). You sign the frontrun and place it right before the swap.

When the swap executes, the Fynd InBlock router executes the stored route through the Fynd router (`TychoRouterV3` contract), and pays your share. If a route isn't stored, or the stored route fails, the router executes the original route as sent.

## Where the money comes from

<figure><picture><source srcset="../.gitbook/assets/inblock-builders-split-dark.png" media="(prefers-color-scheme: dark)"><img src="../.gitbook/assets/inblock-builders-split-light.png" alt="On a replaced swap, the surplus pays you, the aggregator and Fynd"></picture><figcaption><p>Who gets what on each path (not to scale)</p></figcaption></figure>

Fynd InBlock pays all shares from the surplus, the extra output of the better route. The user doesn't pay any fee for a replacement. If there isn't a better route, there isn't a surplus, and nobody gets a share.

| Party      | When the original route executes | When Fynd InBlock replaces the route    |
| ---------- | -------------------------------- | --------------------------------------- |
| User       | The output of the original route | At least the output of the original route |
| API client | Its integrator fee               | The same fee, if Fynd InBlock knows it  |
| Aggregator | Its router fees                  | A share of the surplus                  |
| You        | Nothing                          | A share of the surplus, in ETH          |
| Fynd       | Nothing                          | The rest of the surplus                 |

You pay the gas of each frontrun that you put in your block. The size of your share is a part of your agreement with Fynd.

### How Fynd InBlock measures your share

Your share is a percentage of the surplus. Fynd InBlock measures the surplus against the output of the original route at the top of the block, not at the position of the swap. So you can't increase your share by moving the swap to a position where the original route gives less.

The surplus doesn't include the market drift. The drift is the extra output that the original route gets because prices moved after the user signed the swap. The better route didn't make it, so it doesn't pay you.

If your share is less than the estimated gas of the frontrun, the router increases it to cover the gas. It never pays you more than the surplus.

The router pays your share to `block.coinbase` of the block. On request, Fynd can send the shares of your fee recipient to a different address.

## Integration steps

### Onboarding

1. Get the Fynd InBlock solver (`fynd-jit-solver`) from the Fynd team. Run it as a separate process that your builder or sequencer connects to over a Unix socket or a TCP port. Or run it in the same process.
2. Make a new account (EOA) for this integration only. It signs each frontrun. Send its address to the Fynd team. Fynd never sees the key.
3. Fynd gives the account the builder role (`BUILDER_ROLE`) on the Fynd InBlock router. Sequencers get the same role. Until then, the frontruns revert.
4. Fund the account. It pays the gas of each frontrun that you put in your block.

To change the key, send the new address to the Fynd team. Fynd gives the builder role to the new account, then removes it from the old account.

### For each swap

1. **Find the swaps.** Simulate the transactions with observations on (see below). A transaction contains a Fynd InBlock swap if its simulation emits `FyndOrderObserved` from the Fynd InBlock router. This also finds swaps that other contracts send to the router.
2. **Simulate the swap two times, with observations on.** First, simulate the transaction alone at the top of the block. Then, simulate it after the transactions you intend to place before it. Use the number of the block that you build.
3. **Ask the solver.** Send a solve request with your partial block in execution order. The swap's transaction is the last one, with the logs of the second simulation. Add the logs of the first simulation, and the chain state as it would be right before the swap transaction.
4. **Sign the frontrun.** If the solver finds a better route, it returns an unsigned frontrun. Sign it with your account. Put it directly before the swap.
5. **Check that it pays.** Simulate the frontrun and the swap together. The `FyndSubstitutionSettled` event shows your share. If the share doesn't cover the gas of the frontrun, don't include the frontrun.
6. **Report the inclusion.** When a frontrun lands on chain, tell the solver. It then estimates the gas of the next frontruns more accurately.

To turn observations on, override the state of the Fynd InBlock router in your simulations: set storage slot 7 to the word `1`. On chain, observations are off, so the block that you build doesn't emit these events.

### Requirements for your builder or sequencer

| You must | Reason |
| -------- | ------ |
| Put the frontrun directly before the swap, in the same block. | If the chain state changes between the frontrun and the swap, the new route might no longer be optimal. |
| Sign the frontrun with the account that has the builder role. | Only accounts with the builder role can store routes. |
| Simulate the swap with observations on, at the top of the block and after the transactions you intend to place before it. | The solver needs both simulations to find the swap and to calculate the output of the original route. |
| Send the chain state as it would be right before the swap transaction. | The solver finds the better route on this state. Without it, the solver refuses the request. |
| Restart the solver when it stops. | The solver stops when its market data stops. Run it under a supervisor. |

## Protections for users and for you

* **Minimum output.** The user always gets at least the minimum output of the swap. The contract checks this on each swap.
* **Output of the original route.** The solver returns a frontrun only if the user gets at least as much as from the original route at the same position.
* **Fallback.** If the stored route fails, the contract executes the original route as sent.
* **One swap, one block.** A stored route applies only to its own swap in its own block. It can't change other swaps, or the same swap in a later block.
* **Your decision.** The solver never signs a transaction. You decide which frontruns go into your block.
* **Limited builder role.** An account with the builder role can't send the output to a different address, or give the user less than the minimum output.
* **Visible upgrades.** Only a timelock can upgrade the Fynd InBlock router. You can see each upgrade before it executes. The router address doesn't change.
* **Fast stop.** In an emergency, Fynd stops all solvers at the next block, and then pauses the router. You don't have to change anything.

### Known limits

* The router pays your share from its ETH balance. If this balance is empty, the better route still executes, but you don't get a share. Your simulation shows this.
* If the address that gets your share doesn't accept ETH, you don't get the share.
* The router estimates the gas of the frontrun. The estimate isn't exact.
* The frontrun doesn't have a priority fee. The solver estimates its cost at the base fee of the block.

## Questions

**Do I have to change how I build blocks?** No. You add one transaction before each swap that Fynd InBlock can improve.

**Who pays the gas of the frontrun?** You do, from the account with the builder role. Your share covers at least this gas, if the surplus is large enough.

**What if the frontrun doesn't pay for itself?** Don't include it. The swap then executes the original route as sent.

**Where does Fynd send my share?** To `block.coinbase` of your block, or to the address that you agreed with Fynd.

**What happens when Fynd upgrades the router?** The router address stays the same. If an upgrade needs a new solver, Fynd tells you. An old solver stops sending frontruns for a route format that it doesn't know.

**Which chains are supported?** Ethereum Mainnet only, for now.
