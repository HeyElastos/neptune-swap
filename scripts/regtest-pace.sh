#!/bin/sh
# Paces the local regtest node (scripts/regtest-node.sh) to about one block every
# few seconds: its own miner finds a block every ~100 ms, while a node admits a
# transaction only if it was built at most 3 blocks behind the tip, and a wallet
# needs seconds to prove a payment. Runs until stopped.
#   scripts/regtest-pace.sh [seconds between blocks]   default 15
set -eu
cd "$(dirname "$0")/.."
CLI="vendor/neptune-core/target/release/neptune-cli --port 9798"
EVERY="${1:-15}"
$CLI pause-miner >/dev/null
while :; do
  sleep "$EVERY"
  $CLI restart-miner >/dev/null
  sleep 0.1
  $CLI pause-miner >/dev/null
done
