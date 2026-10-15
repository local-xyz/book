# Contract builds and release compatibility

Book should follow Relay's release-to-contract-pin protocol. Contract source is a
build and test dependency even when the running service needs only ABI bindings
and deployed addresses. The project must be reproducible without another mutable
checkout on the developer's machine.

**Status:** pinned contract submodules and `make contracts` are implemented.
Book has no artifact/binding generator, compatibility lock, integration harness,
or release workflow yet. The checked-in YAML remains a source-derived example,
not an artifact of a tested Book release. Compiling this fixture does not certify
cross-contract or Relay settlement compatibility.

## What Grid's `relay:up` does

Reviewed Grid branch `monorepo-markets` on 2026-10-15, after the `IthacaAccount`
to `GridAccount` rename.

1. Resolve an explicit version, or fetch the latest GitHub Relay release.
2. Update Relay version references in Compose, the playground, and the test launcher.
3. Read `tests/account` from that Relay tag's Git tree. A Git submodule entry records
   the exact contract commit, not just a repository URL or a moving branch.
4. Check out that commit in Grid's `contracts/account`.
5. Run `build:contracts`: compile `contracts/account` with Foundry, extract ABIs into
   TypeScript modules, and run Wagmi generation.
6. Run `build:localnet`: build Grid's `docker/localnet` image, which deploys
   `contracts/account` and the `contracts/upgrades` fixtures (`GridAccountOld` and
   `GridAccountNew`, synthetic domain versions used only by tests) to a fresh Anvil,
   verifies each repository's recorded addresses, and exports the chain state used
   by tests and the playground; then render `docker/relay.yaml` from the recorded
   `deploy/config.toml` addresses.
7. Run `pnpm check`, which currently performs Biome checks with fixes. The script
   itself does not run the SDK integration suite.

For example, Relay `v0.1.0` resolves to source
`1d3f719e96b35152808d636acf5e4b75cd0fd0eb` and pins account contracts at
`b7629795541242d0c7fe7a3d0a315ec09873c6f1`, the revision that renamed the account
contract to `GridAccount` with EIP-712 domain `GridAccount` `0.5.11`. Grid's account
gitlink matches that pin. The release label and the contract commit serve
separate purposes; a service version is not an account EIP-712 domain version.

Relay's `cargo e2e` task compiles `tests/account` and passes its artifact directory
as `TEST_CONTRACTS` to the integration runner. Thus the tag records the source
against which integration compatibility can be tested. Its release workflow builds
a candidate image, saves an Actions image artifact, and publishes a short-commit tag
to `ghcr.io/local-xyz/grid-relay`; it does not run that integration task as a
prerequisite. Release images are published as `ghcr.io/local-xyz/relay:<version>`
and `:latest`. `v0.1.0` was built and published from a maintainer's machine after
testing with Grid, with CI skipped. The release has no attached contract-artifact
assets: Grid rebuilds the pinned sources locally rather than downloading ABIs.

## Book's contract dependency set

Book uses pinned submodules under `tests/`, in the same role as Relay's
`tests/account`. Gitlinks are the source pins; a separate contract release is
not required. Book remains a separate repository outside Grid.

| Path | Repository | Initial commit | Fixture purpose |
| --- | --- | --- | --- |
| `tests/account` | `account-contracts` | `b7629795541242d0c7fe7a3d0a315ec09873c6f1` | `GridAccount` signatures, delegation, account upgrades, Relay settlement; matches Relay `v0.1.0`. |
| `tests/markets` | `market-contracts` | `68ee98850eaa833dee6cb2116325465773c5ef55` | Exchange, collateral, positions, market modules. |
| `tests/oracle` | `oracle-contracts` | `5abb096e6b9b339916855facfb664ac6f555df57` | Market resolution and full-stack fixture prerequisites. |
| `tests/lmsr` | `lmsr-contracts` | `c7c2b3e8600b2d4feb092e85b1d80d8abac14449` | Hybrid execution and TradingPolicy permits. |
| `tests/contracts-std` | `contracts-std` | `d600d6e605c9a7db5685f091ee2610de2e2535a2` | Shared deployment/configuration/funding tooling. Localnet tooling lives in each consumer (Grid `docker/localnet`). |

The four non-account pins come from Better Infra's recorded Git tree. Its account
pin differs, so Book instead uses Relay's pin. These choices establish traceable
inputs; they do not establish a tested Book release.

Nested pins are preserved, not rewritten. In particular, LMSR and oracle pin
market `620c1b205e6620b1984350ae17ad988a86ba9735`, while the top-level market pin
is `68ee98850eaa833dee6cb2116325465773c5ef55`. Between those revisions, market's
tracked changes are deployment records and its contracts-std gitlink. Account
also pins a different contracts-std revision. These differences must be reviewed
when implementing deployment and integration tests; compiling both trees alone
does not prove their deployment behavior is interchangeable.

Run `make contracts-init` to initialize the recursive graph, then `make contracts`
with Foundry v1.8.5 on PATH. The build checks recorded pins and clean checkouts,
then runs each repository's `forge build` plus the dependency mocks/factory that
Relay's account fixture uses. Artifacts remain in each repository's ignored `out/`
directory. It does not deploy contracts, generate bindings, or run Book E2E tests.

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
- Each consumer owns its localnet builder; contracts-std no longer ships one. Grid's
  `docker/localnet/Dockerfile` builds the repositories with a pinned Foundry version,
  then runs each repository's `Deploy`, `Configure`, and `Fund` scripts in dependency
  order (Grid: account, then the `upgrades` fixtures) and its `verify` against the
  recorded addresses. The resulting image contains a chain snapshot; startup loads it.
- The recording mode (`RECORD=1`) updates the deployment records after bytecode or
  address changes. Generation from those records does not itself prove that a
  running chain contains those contracts; deployment verification and integration
  tests do.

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
and `prep/`; Better Infra's build scripts and Grid's `docker/localnet` scripts.
