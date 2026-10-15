#!/usr/bin/env bash
# Build the pinned integration contracts without changing their checkouts.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

if ! command -v forge >/dev/null 2>&1; then
    echo 'Foundry v1.8.5 is required. Install it and add its bin directory to PATH.' >&2
    exit 1
fi
if [[ "$(forge --version | head -n 1)" != 'forge Version: 1.8.5' ]]; then
    echo 'Use Foundry v1.8.5 to build the Book contract fixture.' >&2
    exit 1
fi

status=$(git submodule status --recursive)
if [[ -z "$status" || "$status" =~ (^|$'\n')[-+U] ]]; then
    echo 'Contract submodules must be initialized at their recorded commits.' >&2
    echo 'Run make contracts-init; preserve any local contract edits first.' >&2
    exit 1
fi

for repo in account markets oracle lmsr contracts-std; do
    if [[ -n "$(git -C "tests/$repo" status --porcelain)" ]]; then
        echo "tests/$repo has local changes; commit contract changes upstream and update the pin first." >&2
        exit 1
    fi
done

for repo in account markets oracle lmsr contracts-std; do
    echo "Building tests/$repo"
    (cd "tests/$repo" && forge build)
done

# Relay's account integration fixture also deploys these dependency contracts.
(
    cd tests/account
    forge build lib/solady/test/utils/mocks/MockERC20.sol
    forge build lib/solady/test/utils/mocks/MockERC721.sol
    forge build lib/solady/src/utils/ERC1967Factory.sol
)
