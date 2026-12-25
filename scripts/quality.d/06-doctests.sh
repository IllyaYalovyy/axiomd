#!/usr/bin/env bash
# --all-targets in the main gate excludes Rust documentation tests.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/../.."
cargo test --workspace --doc --all-features
