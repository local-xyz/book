# Book

An order book service scaffold for LocalProtocol, intended to expose the
`orderbook_*` JSON-RPC interface used by the Better Infra SDK and settle matches
through Porto and [Relay](https://github.com/local-xyz/relay).

**Status:** only the Rust project scaffold exists. `book.example.yaml` specifies
configuration for the intended service; there is no YAML loader, HTTP server,
matching engine, storage implementation, or settlement worker in this repository
yet. The binary currently exits immediately.

## Running

### Prerequisites

The reference deployment in `localxyz-better-infra` is configured to provide:

- A chain with the account, market, oracle, and LMSR contracts deployed and seeded.
- Relay connected to that same chain, with the account contracts and fee tokens configured.
- An operator account authorized by `Exchange.isOperator` and delegated to the account proxy.
- Funded trader accounts with collateral/position approvals for the Exchange.
- For hybrid routing, funded and active binary LMSR pools and a separate policy signing key.
- Writable storage for an append-only event log whose lifetime matches the chain state.

The reference operator requires `eth_simulateV1` at its chain endpoint. Relay has
its own chain requirements; see [Relay's prerequisites](https://github.com/local-xyz/relay#prerequisites).

### Configuration

See [`book.example.yaml`](book.example.yaml) for the local single-chain example
and [configuration notes](docs/configuration.md) for every field and its source.
It follows Relay's `server` and `chains` layout, with Book-specific contract,
storage, and settlement inputs. Local endpoints and addresses come from Better
Infra's Compose and contract deployment files. A read-only check found that the
running local snapshot does not have code at those recorded contract addresses;
see the [verification limits](docs/integration.md#verification-limits).

Prepare an ignored local copy:

```sh
cp book.example.yaml book.yaml
```

This does not start a service. No `--config`, `--config-only`, or environment
configuration flags are implemented in Book yet. The intended convention is a
`book.yaml` file for public configuration and injected environment variables for
signing keys, following Relay's separation of settings and secrets.

### Porto integration

Porto signs account calls and routes `wallet_*` and `account_*` requests to Relay.
Better Infra layers an order book transport into the public chain transport so
`orderbook_*` requests reach its operator. Ordinary chain reads still reach the
node. The operator matches signed orders, builds settlement calls, and submits
signed intents through Relay; Relay handles transaction gas and broadcast.

See [the integration review](docs/integration.md) for the request flow, contract
requirements, and differences from Grid's existing Rust order book service.

## Testing

The scaffold can be built and checked with the pinned Rust toolchain:

```sh
make build
make fmt-check
make lint
```

`make test` is available, but there are no application tests yet. A successful
build does not establish order submission, configuration loading, or settlement.

## Contract builds and releases

Book follows Relay's `tests/account` pattern: contract sources are Git submodules
under `tests/`, pinned to exact commits. Account matches Relay `v0.1.0`; markets,
oracle, LMSR, and shared deployment tooling start from Better Infra's recorded
pins. These are build inputs, not a certified settlement-compatible release set.

```sh
git clone https://github.com/local-xyz/book.git
cd book
# For an existing checkout:
make contracts-init
# Install Foundry v1.8.5 and put its binaries on PATH first.
make contracts
```

`make contracts` builds each repository with its own Foundry configuration and
writes artifacts into `tests/<repository>/out/`. It rejects changed or uninitialized
pins and local contract edits. Private repositories require GitHub read access.
`make contracts-init` uses HTTPS for nested GitHub SSH URLs without changing your
Git configuration or the upstream files. Initialization does not advance pins to
remote branches. Preserve local edits before updating submodules.

The ordinary Rust/Docker build does not compile contracts. No separate contract
artifact releases are required. Book still has no binding generator, deployment
harness, settlement tests, or release automation. See [the contract release
protocol](docs/contract-releases.md) for the selected pins and update procedure.

## Deploying

The Dockerfile builds the `book` executable with the `release` profile by default.
It currently packages the same empty entry point and is not a runnable service.
There is no Book image publishing workflow or deployed Book endpoint yet.

When the runtime is implemented, use the container endpoints in the configuration
notes, bind the server to `0.0.0.0`, inject signing keys separately, and retain
storage with the corresponding chain state. Contract addresses must be generated
from that environment's deployment files; the example addresses are local only.

## License

MIT OR Apache-2.0; see [LICENSE-MIT](LICENSE-MIT) and
[LICENSE-APACHE](LICENSE-APACHE). The project scaffold retains the copied upstream
license notices.
