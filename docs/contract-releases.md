# Contract builds and release compatibility

Book should follow Relay's release-to-contract-pin protocol. Contract source is a
build and test dependency even when the running service needs only ABI bindings
and deployed addresses. The project must be reproducible without another mutable
checkout on the developer's machine.

**Status:** Book now includes Grid's order book code, pinned source submodules,
contract builds, ABI checks, and a PostgreSQL/Anvil integration harness. The Rust
interfaces remain handwritten `alloy::sol!` declarations checked against the
built ABIs; there is no binding generator. A release workflow exists
(`.github/workflows/release.yml`): a `v*` tag publishes `ghcr.io/local-xyz/book`
with the tag, `latest`, and the short commit. The YAML remains
an unimplemented Relay-backed proposal; the current service uses CLI/environment
configuration and direct operator transactions. See [the migration](migration.md).

## What Grid's `relay:up` does

Reviewed Grid branch `compare/porto-src` at
`2cca4e065eb586ba5884391049f3afb0cf729a0f` on 2026-10-15. This is a different Grid
checkout state from the earlier integration review.

1. Resolve an explicit version, or fetch the latest GitHub Relay release.
2. Update Relay version references in Compose, the playground, and the test launcher.
3. Read `tests/account` from that Relay tag's Git tree. A Git submodule entry records
   the exact contract commit, not just a repository URL or a moving branch.
4. Check out that commit in Grid's `contracts/account`.
5. Run `build:contracts`: generate old/new account upgrade fixtures, compile with
   Foundry, extract ABI and creation bytecode into TypeScript modules, and run
   Wagmi generation. The synthetic fixture versions are test inputs, not releases.
6. Run `build:anvil-state`: deploy those artifacts to a fresh Anvil, write the test
   address registry, and dump the chain state used by tests and the playground.
7. Run `pnpm check`, which currently performs Biome checks with fixes. The script
   itself does not run the SDK integration suite.

For example, Relay `v0.1.1` resolves to source
`0bf9eb7dd8cb42cb94709ea0f9c5de2b9b1ad15f` and pins account contracts at
`b026a6a3e877e8110e1e36c57f63dbd5d5b154e6`. Grid's account gitlink at the reviewed
revision matches that pin. The release label and the contract commit serve
separate purposes; a service version is not an account EIP-712 domain version.

Relay's `cargo e2e` task compiles `tests/account` and passes its artifact directory
as `TEST_CONTRACTS` to the integration runner. Thus the tag records the source
against which integration compatibility can be tested. Its current release
workflow builds a candidate image, saves an Actions image artifact, and publishes
a short-commit tag. It does not run that integration task as a prerequisite.
GitHub release `v0.1.1` currently has no attached contract-artifact assets: Grid
rebuilds the pinned sources locally rather than downloading ABIs from the release.

## Book's contract dependency set

Book uses pinned submodules under `tests/`, in the same role as Relay's
`tests/account`. Gitlinks are the source pins; a separate contract release is
not required. Book remains a separate repository outside Grid.

| Path | Repository | Pinned commit | Fixture purpose |
| --- | --- | --- | --- |
| `tests/account` | `account-contracts` | `7211d01ba594c90bddc5baee7230733955171605` | Porto signatures, delegation, account upgrades, Relay settlement. |
| `tests/markets` | `market-contracts` | `cc411518a57f960fd5b2994c54a4f50a977e06a5` | Exchange, collateral, positions, market modules. |
| `tests/oracle` | `oracle-contracts` | `f23674b84a863c234803feca84aecaa17fae71b5` | Market resolution and full-stack fixture prerequisites. |
| `tests/lmsr` | `lmsr-contracts` | `378eb5c58eb7ad414255fbdac67ebd67511c4429` | Hybrid execution and TradingPolicy permits. |
| `tests/contracts-std` | `contracts-std` | `d600d6e605c9a7db5685f091ee2610de2e2535a2` | Shared deployment/configuration/funding and localnet tooling. |

`git submodule status` is the authority; the table is refreshed from it when the
pins move.

The four non-account pins come from Better Infra's recorded Git tree. Its account
pin differs, so Book instead uses Relay's pin. These choices establish traceable
inputs; they do not establish a tested Book release.

Nested pins are preserved, not rewritten. In particular, LMSR and oracle pin
market `24508559910071a2c85bb3262b3ea56f14fa4d8b`, while the top-level market pin
is `cc411518a57f960fd5b2994c54a4f50a977e06a5`. Between those revisions, market's
tracked changes are its deployment scripts and records, and the MarketRegistry
and its tests. Account
also pins a different contracts-std revision. These differences must be reviewed
when implementing deployment and integration tests; compiling both trees alone
does not prove their deployment behavior is interchangeable.

Run `make contracts-init` to initialize the recursive graph, then `make contracts`
with Foundry v1.8.5 on PATH. The build checks recorded pins and clean checkouts,
then runs each repository's `forge build` plus the dependency mocks/factory that
Relay's account fixture uses. Artifacts remain in each repository's ignored `out/`
directory. It does not deploy contracts or generate bindings. `make test-abi` compares the
Rust interfaces with these artifacts; `make test-integration` deploys the test
fixture and exercises the service against PostgreSQL and Anvil.

Do not advance all repositories to `main` independently. Book's account pin must
match the tested Relay release's account pin unless an explicitly tested
compatibility exception is recorded. Changes to pins must be committed as Book
gitlink changes together with the associated regenerated outputs and tests.

## Artifact production

Use each contract repository's own `foundry.toml` and deployment scripts. Better
Infra already provides the full-stack pattern:

- `scripts/build:contracts.ts` builds the repositories and extracts a named ABI
  catalogue from Foundry artifacts. Its generated SDK modules contain ABIs, not
  deployment bytecode; this differs from the reviewed Grid account-only generator.
- `scripts/build:deployments.ts` reads recorded `deploy/config.toml` addresses and
  emits the chain/contract registry, test addresses, and Relay configuration.
- `contracts-std/localnet/Dockerfile` builds the repositories with a pinned Foundry
  version, then runs their `Deploy`, `Configure`, and `Fund` scripts in dependency
  order: account, market, oracle, LMSR. A consumer fixture seeds the deployed stack.
  The resulting image contains a chain snapshot; startup loads that snapshot.
- The localnet recording mode updates the deployment records after bytecode/address
  changes. Generation from those records does not itself prove that a running
  chain contains those contracts; deployment verification and integration tests do.

For Book, generate ABI bindings, local addresses, and runnable test configuration
from the same pinned input set. Keep the human-facing example/template separate
from environment-specific generated configuration. The test snapshot or localnet
image must be rebuilt when the contract set changes, together with its associated
Book event log. Retain creation/runtime bytecode and compiler settings as build
artifacts so deployed code and address predictions can be checked.

## Protocol when contracts change

1. **Change and test contracts in their owning repository.** Review ABI, bytecode,
   signature-domain, and deployment-address changes. The account repository's
   version-check workflow compares artifacts and can bump EIP-712 domain versions;
   it is not a universal versioning rule for Exchange or TradingPolicy. Their
   domain changes need their own compatibility review and tests.
2. **Select a compatible set in Book.** Update the relevant submodule pins and
   selected Relay release together. Pin Foundry, compiler configuration, and the
   localnet image inputs. Make the old and new pins visible in the same review.
3. **Rebuild generated outputs and deployment records.** Regenerate bindings,
   addresses, Relay/Book test configuration, and fresh chain fixtures. CI must
   reject committed generated outputs that differ from clean regeneration.
4. **Test the exact set.** Run contract tests, ABI/binding checks, and Book/Porto
   end-to-end tests against the selected Relay image: signing, placement, matching,
   cancellation, hybrid fills, account upgrades, and restart/reconciliation.
   Build success or a process health response is not settlement compatibility.
5. **Publish one traceable Book release.** Associate the Book source commit and
   immutable image digest with the Relay source/digest, full contract commits,
   toolchain versions, and generated-artifact checksums. Record a machine-readable
   compatibility manifest with the release. Consumers can rebuild from the source
   pins; publishing an artifact bundle is optional. Contract changes do
   not become a tested release merely by moving an image tag.
6. **Update consumers from that release record.** A future Grid `book:up` command
   should resolve the Book release, read its source pins and compatibility record,
   compare shared contract and Relay pins, rebuild the consumer fixtures, and run
   tests. Verify checksums if optional published artifacts are consumed.
   If its account pin conflicts with Grid's Relay pin, stop for a coordinated
   upgrade instead of silently replacing one service's contracts with the other's.

The release manifest is the compatibility record; a versioned YAML file alone is
not one. Runtime deployments must separately verify the environment's chain ID,
contract addresses, code, and role/policy bindings. A local Anvil deployment
record is not a production deployment record.

## Improve the updater rather than copy its failure modes

The reviewed `relay:up` edits version files before checking the contract tree,
does not require every replacement to match, catches contract/build failures
without setting a failing exit status, and ignores the final `pnpm check` status.
It also removes `lib` and restores tracked files inside the contract checkout.
Those operations are inappropriate as a silent cleanup of a developer's edits.
The playground currently has no matching version literal, so that replacement
can already be a no-op.

Book's updater should validate the complete release first, reject dirty affected
checkouts, preserve developer work, check every subprocess result, and stage
outputs before installing them as a coherent update. It should fail on missing
artifacts, unknown pins, unexpected generated differences, or unsuccessful tests.
Never infer an artifact's identity from “the latest workflow run.”

Several current Grid workflows also refer to files/layouts absent from the
reviewed branch (for example `scripts/check-generated-contracts.sh` and a root
`contracts/foundry.toml`). Their intended checks should inform Book's gates, but
copying their YAML is not enough to provide working verification.

Sources: Grid `scripts/relay:up.ts`, `scripts/{prebuild:contracts,postbuild:contracts,build:anvil-state}.ts`,
`wagmi.config.ts`, `test/{globalSetup.ts,src/anvil.ts,src/relay.ts}`, and the generated-contracts,
contracts, and test workflows; Relay `.gitmodules`, `tools/xtask/src/main.rs`, and
`.github/workflows/release.yml`; account-contracts `.github/workflows/version-check.yaml`
and `prep/`; Better Infra's build scripts and contracts-std localnet scripts.
