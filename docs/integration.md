# Relay, Porto, and Book integration review

This document records the earlier review of Better Infra's Relay-backed operator
for the proposed YAML configuration. Book now contains the **Grid Rust order book**,
whose behavior differs: PostgreSQL storage, direct operator transactions, and a
trader-executed LMSR backstop permit. See [the migration review](migration.md) and
[the implemented service](service.md). The request flow below describes Better
Infra, not Book's current settlement path.

## Request flow

1. A trader signs an Exchange order using an EOA key or Porto's account signature
   path. The order and its maker authorization go to the order book service.
2. Better Infra's operator validates and stores orders, matches by condition, and
   records proposed trades. A submission response is not a settlement receipt.
3. It builds Exchange calls, and optionally a binary LMSR pool leg, from the
   operator account. `Exchange.prepare` asks Relay's `wallet_prepareCalls` for
   an intent and quote, then signs the returned digest with the operator key.
4. The prepared bundle is recorded and submitted with `wallet_sendPreparedCalls`.
   Each trade uses a separate account nonce sequence so concurrently prepared
   trades do not compete for the same intent nonce.
5. Relay handles its transaction signing, gas, broadcast, and bundle status.
   The operator polls `wallet_getCallsStatus` and reconciles ambiguous outcomes
   with chain state. A timeout does not release funds as if the trade had failed.

The operator's account intent nonce and Relay's transaction signer's Ethereum
nonce are different. Book should not acquire a copy of Relay's signer mnemonic,
transaction signer count, gas buffer configuration, or fee estimation logic.

## Porto transports

Porto's `Transport.relayProxy` sends `wallet_*`, `account_*`, and `health` to its
Relay transport; other requests go to the configured public chain transport.
`RelayClient.fromPorto` composes those transports for the selected chain.

Better Infra's `Transport.orderbookProxy` sends `orderbook_*` to the operator and
other requests to the node. It can occupy Porto's per-chain public transport:

```text
Porto account / application
  wallet_*, account_*, health  -> Relay
  public chain transport
    orderbook_*               -> Book/operator
    eth_*                     -> chain node

Book/operator settlement intents -> Relay -> account contracts -> Exchange/pool
```

No new `Porto.Config` field is needed for this composition. Book does not replace
the wallet Relay or authenticate users by email; account/email calls remain with
Porto and Relay.

Better Infra also has a separate HTTP proxy on host port 19295. Its current
`docker/proxy/index.ts` routes `wallet_*` and `health` to Relay, `orderbook_*` to
the operator, and everything else to Anvil. **It omits `account_*`.** That HTTP
proxy therefore does not have the same account-RPC routing as Porto's transport.
Use the direct Relay transport for those calls; changing the proxy is outside
this configuration/documentation change.

## Contract requirements

The inspected Exchange contract and SDK use the EIP-712 domain
**`Polymarket CTF Exchange`, version `3`**, with the actual chain ID and Exchange
proxy as domain inputs. Do not rename that signing domain to Book or infer it
from older prose in Grid's order book README.

Exchange gates matching with `OPERATOR_ROLE`, validates signed order limits and
fills, and moves collateral and positions. Its immutable `POSITION_MANAGER`,
`COLLATERAL_TOKEN`, and `COMBINATORIAL_MODULE` bindings must match the configured
addresses. Market resolution belongs to the market/oracle contracts, not Book.

Porto traders use the ERC-1271 path through their account contract; account keys
need the appropriate signature-checker authority for the Exchange. Root-key EOA
signatures are a separate supported path. The SDK's order signing/wrapping
conventions must remain aligned with the deployed account and Exchange contracts.
The operator's own delegated account must also have Exchange operator authority.

For hybrid orders, the reference can match the book and use the condition's binary
pool for the remainder. `routing: "book"` is the default; `routing: "hybrid"` is
explicit and cannot be combined with `postOnly`. Binary pool authorization goes
through the admitted TradingPolicy signer, distinct from the operator. The
policy binds the permit to the pool trade digest, quote, generation, and deadline;
it enforces amount, slippage, lifetime, and cutoff constraints. Its hard maximum
permit lifetime is 60 seconds, and per-pool settings can be stricter. No numerical
policy override belongs in this example configuration.

## Two existing implementations

| Concern | Better Infra TypeScript operator (earlier proposal) | Grid Rust order book (now imported into Book) |
| --- | --- | --- |
| Configuration | Environment plus generated contract registry | CLI/environment; not this YAML |
| Persistence | Synced JSONL event log | PostgreSQL order/settlement ledger |
| Settlement | Operator account intents submitted through Relay | Locally signed transactions submitted to chain RPC |
| Hybrid interface | `routing: "hybrid"`; operator executes the pool leg | `backstop` on `fak`; returns a permit for the trader to execute |
| Local listener | Container 9300, published as 19395 | Default 8548 |

These share concepts and method names but are not interchangeable protocols or
configuration schemas. This example follows Better Infra's relay-backed operator;
it does not silently combine its keys and log with Grid's database, fee-bumping,
and direct-transaction settings.

## Source record

Reviewed on 2026-10-15. Paths below are relative to each repository root; Better
Infra is the local checkout at `Documents/GitHub/localxyz-better-infra`.

| Source | Revision and relevant files |
| --- | --- |
| `local-xyz/relay` | `0bf9eb7dd8cb42cb94709ea0f9c5de2b9b1ad15f`: `relay.example.yaml`, `src/config.rs`, `src/cli.rs`, `src/rpc/relay.rs`, `README.md`. |
| `local-xyz/porto` | `e56eb695f345c59d99fe3b1b6200946dd63ad63b`: `src/core/Transport.ts`, `src/viem/RelayClient.ts`, `src/viem/RelayActions.ts`. |
| Better Infra (`Palette-Labs-Inc/localxyz`) | HEAD `2feafdaa25976c40638244b0d93936b67da1ad06`, **with local edits**: `compose.yaml`, `docker/operator/{Config,index,Exchange,Operator,Pool,Storage,Server}.ts`, `docker/proxy/index.ts`, `src/core/Transport.ts`, `src/viem/ExchangeOrders.ts`, `src/core/internal/orderbook/schema/rpc.ts`, `docker/anvil/seed.sh`. |
| Better Infra account contracts | `7fb89953d1699e5d9e8f855dfc3ba548db662c30`; inspect the deployed account revision when porting signatures. Relay's own test-contract pin may differ. |
| Better Infra market contracts | `68ee98850eaa833dee6cb2116325465773c5ef55`: `deploy/config.toml`, `src/exchange/Exchange.sol`, `src/exchange/OrderStructs.sol`. |
| Better Infra LMSR contracts | `c7c2b3e8600b2d4feb092e85b1d80d8abac14449`: `deploy/config.toml`, `src/TradingPolicy.sol`, `src/BinaryLmsr.sol`. |
| Grid | HEAD `3dee56ff178c2468d96097536e56be1b85299e79`: `bin/orderbook/src/cli.rs`, `crates/orderbook-service/src/{config,operator}.rs`, `bin/orderbook/README.md`. |

The working-tree observations are not a claim that all local changes are committed
at those revisions. No source or running service in those repositories was changed.

## Verification limits

The YAML values are checked against the deployment files, and its syntax and field
shape are checked separately. This is not a runtime validation: Book has no parser.

A read-only check of `http://127.0.0.1:18595` returned chain ID 31337. The recorded
Exchange, PositionManager, collateral, combinatorial module, TradingPolicy, and
all three pools had **no deployed code** at the addresses in the current files.
The operator address did contain an EIP-7702 delegation, but that alone does not
establish Exchange authorization or a working deployment. `isOperator` could not
be evaluated because the recorded Exchange had no code.

Reconcile the running snapshot with the current deployment files before attempting
an integration run. This change neither rebuilds Better Infra nor asserts that
its running stack matches these inputs. Full compatibility still needs order
signing, submission, settlement, cancellation, restart/replay, and hybrid-routing
tests after the Book runtime exists.
