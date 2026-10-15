# Book configuration

The implemented service was migrated from Grid and uses CLI/environment settings,
PostgreSQL storage, and direct operator transactions. See [the runtime reference](service.md)
for its accepted configuration. The YAML described below is a retained proposal
for the earlier Relay-backed design; it is not loaded by the binary.

`book.example.yaml` is a **configuration specification**, not a schema accepted
by the current binary. Its names follow Relay's snake_case YAML style. Values
come from Better Infra's operator and deployment configuration unless explicitly
identified below as new configuration surface.

A release-grade configuration must be generated from the contract pins and
verified deployment records described in the [contract release protocol](contract-releases.md).
This initial source-derived example is not a substitute for that build/test chain.

## Field mapping

`chains.anvil` names the one chain served by this example. The map follows Relay's
layout; it does not promise multichain matching or settlement. Initially use one
chain, one operator, and one log per process.

| YAML field | Reference input or behavior |
| --- | --- |
| `server.address` | New explicit bind setting, following Relay; loopback for a host process. Better Infra's Bun server currently configures only its port. |
| `server.port` | `PORT=9300` in Better Infra's operator container. |
| `storage.path` | `STATE_PATH`; the reference value is `/state/operator.jsonl`. The example uses `./data/book.jsonl` for a future host-run Book. |
| `chains.anvil.chain_id` | `CHAIN_ID=31337`. Startup must compare it with `eth_chainId`. |
| `chains.anvil.endpoint` | `ANVIL_URL`, reached at host port 18595. |
| `chains.anvil.relay.endpoint` | `RELAY_URL`, reached at host port 19195. |
| `chains.anvil.relay.fee_token` | `FEE_TOKEN`; zero address means native ETH and must be accepted by Relay. |
| `chains.anvil.contracts.exchange` | Market deployment `anvil.address.exchange_deployed`. |
| `chains.anvil.contracts.position_manager` | Market deployment `anvil.address.positions_deployed`. |
| `chains.anvil.contracts.collateral_token` | Market deployment `anvil.address.collateral_deployed`, not the underlying USDC address. |
| `chains.anvil.contracts.combinatorial_module` | Market deployment `anvil.address.combinatorial_deployed`. |
| `chains.anvil.operator.address` | Market deployment `exchange_operator`: expected address of the separately supplied operator key. |
| `chains.anvil.lmsr.policy` | LMSR deployment `policy_deployed`: expected policy binding for these managed pools. |
| `chains.anvil.lmsr.signer` | LMSR deployment `signer`: expected address of the separate policy key. |
| `chains.anvil.lmsr.pools` | LMSR deployment `pools_deployed`, currently three binary pools. |
| `settlement.timeout_ms` | `SETTLE_TIMEOUT_MS=30000`; Better Infra's reconciler runs every quarter of this interval. |
| `settlement.polling_interval_ms` | The operator entry point currently passes `pollingInterval: 1000`. |

Better Infra currently reads contract and pool addresses from its generated SDK
registry (`Contracts.getContracts(chain.id)`), not YAML. Making these explicit in
Book is a proposed configuration boundary. The expected public operator, policy,
and signer addresses make those bindings reviewable; they do not configure roles
or change contracts on chain.

## Local endpoints

| Service | From the host | Inside Better Infra's Compose network |
| --- | --- | --- |
| Chain RPC | `http://127.0.0.1:18595` | `http://anvil:8545` |
| Relay | `http://127.0.0.1:19195` | `http://relay:9119` |
| Existing operator | `http://127.0.0.1:19395` | `http://operator:9300` |
| Existing combined HTTP proxy | `http://127.0.0.1:19295` | `http://proxy:9200` |

The example's future host-run Book listens on port 9300, so it can coexist with
the operator published on 19395. A client must explicitly select Book's endpoint
when it is implemented; adding this file does not redirect any existing client.
Within a container, loopback means that container. Switch the chain/relay URLs to
the network addresses above and set `server.address: "0.0.0.0"` only when attaching
Book to that network. There is no Book Compose service in this repository yet.

## Secrets and contract checks

Keep private keys out of YAML and committed files. The reference operator requires
`OPERATOR_PRIVATE_KEY` and `LMSR_SIGNER_PRIVATE_KEY`; those names are the proposed
environment inputs for Book too, but Book does not read them yet. No YAML variable
interpolation or CLI/environment/file precedence has been implemented.

The operator key must resolve to `operator.address`, hold the Exchange operator
role, and be delegated to the same account proxy Relay uses. It signs settlement
intents; it is not Relay's transaction signer. The reference seed script installs
that delegation. Its collateral float and allowances support the hybrid pool leg;
these are separate from Relay's native gas funding and accepted intent fee token.

The LMSR key resolves to `lmsr.signer`. For managed pools, `policySigner()` and
`admission()` bind to TradingPolicy, whose admitted `settings(pool).signer` names
the permit signer. Read permit lifetime, slippage, amount limits, generation, and
pool cutoff from the contracts. Do not make local YAML values override those
limits. The reference operator warns on a signer mismatch and does not obtain
usable authorization for that pool; a paused, closed, or unfunded pool cannot
supply an executable backstop quote.

All example addresses are the recorded local deployment, not a mainnet or staging
configuration. Verify deployed code and Exchange immutable bindings before using
a regenerated deployment. Account 19 (operator) and account 9 (policy signer) are
public Anvil identities; inject appropriate independent keys for hosted services.

## Persistence and recovery

The reference stores wire-encoded events in an append-only JSONL file, syncs before
publishing transitions, and replays it before accepting requests. A missing file
starts empty; a truncated final line is dropped; other corruption prevents start.
Book will need to implement this behavior before it can reuse that log format.

The example's relative path is resolved from the process working directory. The
runtime must create its parent directory and make it writable. In a persistent
deployment retain the log on persistent storage. For a disposable Anvil snapshot,
reset the associated log when the chain is reset: Better Infra intentionally keeps
`/state/operator.jsonl` in the container filesystem so it does not outlive that
stack's snapshot. A process restart and a chain reset are different events.

A settlement timeout hands work to reconciliation; it is not proof that the
transaction failed. Preserve the prepared intent, bundle ID, and trade state
before broadcast and reconcile uncertain outcomes before releasing reservations.
The reference drains for up to 30 seconds; Compose allows 45 seconds before kill.

## Relay settings that do not belong here

Relay owns its account-contract addresses, signer mnemonic, transaction nonce and
gas handling, price feeds, fee token registry, and email/account RPC configuration.
Book only needs a Relay endpoint and its selected fee token. An Exchange collateral
token is not automatically a Relay fee token. No CoinGecko settings, account email
keys, signer pool, or Relay gas buffers are copied into this example.

Relay's root example currently puts `num_signers` under `transactions`; the Rust
configuration reads it under each chain's `signers`. That unrelated stale example
is not a Book setting. Similarly, no metrics listener or SQL database is specified:
Better Infra's reference uses a JSONL log and has no separate metrics listener.
