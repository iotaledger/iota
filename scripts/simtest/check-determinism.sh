#!/bin/bash
# Copyright (c) Mysten Labs, Inc.
# Modifications Copyright (c) 2026 IOTA Stiftung
# SPDX-License-Identifier: Apache-2.0

# Checks that simulator tests are deterministic: runs each test below twice, in
# two separate processes with the same seed, and checks that the log output of
# the two runs is identical.
#
# A process runs at most one simulation, because the simulator keeps per-test
# state in process globals; so each run is its own process.
#
# The test binaries are not built here: build them first, e.g. with
#   scripts/simtest/cargo-simtest simtest --no-run
# The newest matching binary under target/simulator is used.
#
# MSIM_TEST_SEED (default 1) selects the seed used for both runs of every test.

set -euo pipefail

# Test binary of iota-e2e-tests and test name, one pair per line.
TESTS=(
  "simulator_tests test_futures_ordered"
  "simulator_tests test_futures_unordered"
  "simulator_tests test_select_unbiased"
  "simulator_tests test_hash_collections"
  "simulator_tests test_net_determinism"
  "full_node_tests test_full_node_sync_flood"
  "reconfiguration_tests test_passive_reconfig_determinism"
  "reconfiguration_tests test_reconfig_with_committee_change_stress"
)
SEED="${MSIM_TEST_SEED:-1}"

ROOT_DIR=$(git rev-parse --show-toplevel)
PACKAGE_DIR="$ROOT_DIR/crates/iota-e2e-tests"

# Cargo puts test binaries in target/simulator/deps, or with the newer build
# directory layout in target/simulator/build/<package>/<hash>/out.
find_binary() {
  local name="$1" f
  while IFS= read -r f; do
    case "$f" in *.d) continue ;; esac
    if [ -x "$f" ]; then
      echo "$f"
      return 0
    fi
  done < <(ls -t "$ROOT_DIR"/target/simulator/deps/"$name"-* \
    "$ROOT_DIR"/target/simulator/build/iota-e2e-tests/*/out/"$name"-* 2>/dev/null)
  return 1
}

WORK_DIR=$(mktemp -d)
remove_work_dir=1
cleanup() {
  if [ "$remove_work_dir" = 1 ]; then
    rm -rf "$WORK_DIR"
  else
    echo "Logs of both runs are kept in $WORK_DIR"
  fi
}
trap cleanup EXIT

# Reduces a run's output to the content that must match between two processes:
# drops ANSI colors, log timestamps, test durations, temp dir paths (each run has
# its own TMPDIR, and temp file names are random), OS thread ids, socket buffer
# sizes reported by the kernel, and the wall-clock time and thread id that
# RocksDB reports for a held lock.
normalize() {
  sed -E \
    -e 's/\x1b\[[0-9;]*m//g' \
    -e 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z?[[:space:]]*//' \
    -e 's/finished in [0-9]+\.[0-9]+s/finished in DURs/g' \
    -e "s#$WORK_DIR/run[12]-[0-9]+-tmp#TMPDIR#g" \
    -e 's#/tmp/[^ "]*#TMPPATH#g' \
    -e 's#tmp\.[A-Za-z0-9]+#TMP#g' \
    -e 's#\.tmp[A-Za-z0-9]+#TMP#g' \
    -e 's#ThreadId\([0-9]+\)#ThreadId(N)#g' \
    -e 's/(acquire time )[0-9]+( acquiring thread )[0-9]+/\1N\2N/g' \
    -e 's/(expected socket receive buffer size to be at least [0-9]+, got )[0-9]+/\1N/g'
}

# run INDEX RUN BINARY TEST: runs TEST once and writes its normalized output
# and exit code to the work dir.
run() {
  local index="$1" run="$2" binary="$3" test="$4"
  local prefix="$WORK_DIR/run$run-$index"
  mkdir -p "$prefix-tmp"
  # RUST_LOG is set here rather than inherited: CI sets RUST_LOG=error, which
  # leaves almost nothing to compare.
  set +e
  (
    cd "$PACKAGE_DIR"
    CARGO_MANIFEST_DIR="$PACKAGE_DIR" \
      TMPDIR="$prefix-tmp" \
      MSIM_TEST_SEED="$SEED" \
      MSIM_WATCHDOG_TIMEOUT_MS="${MSIM_WATCHDOG_TIMEOUT_MS:-360000}" \
      RUST_LOG="iota=debug,simulator_tests=debug,info" \
      "$binary" --exact "$test" --test-threads 1 --nocapture
  ) 2>&1 | normalize >"$prefix.log"
  echo "${PIPESTATUS[0]}" >"$prefix.rc"
  set -e
  rm -rf "$prefix-tmp"
}

echo "Determinism check: running ${#TESTS[@]} tests twice in separate processes, MSIM_TEST_SEED=$SEED"

pids=()
binaries=()
for index in "${!TESTS[@]}"; do
  read -r name test <<<"${TESTS[$index]}"
  if ! binary=$(find_binary "$name"); then
    echo "FAIL: no executable '$name' test binary under target/simulator."
    echo "Build it first, e.g.: scripts/simtest/cargo-simtest simtest --no-run"
    exit 1
  fi
  binaries[index]="$binary"
  run "$index" 1 "$binary" "$test" &
  pids+=($!)
  run "$index" 2 "$binary" "$test" &
  pids+=($!)
done
for pid in "${pids[@]}"; do
  wait "$pid"
done

failed=0
for index in "${!TESTS[@]}"; do
  read -r name test <<<"${TESTS[$index]}"
  log1="$WORK_DIR/run1-$index.log"
  log2="$WORK_DIR/run2-$index.log"
  rc1=$(cat "$WORK_DIR/run1-$index.rc")
  rc2=$(cat "$WORK_DIR/run2-$index.rc")
  label="$test ($(basename "${binaries[index]}"))"

  # A test that fails the same way twice is a failure, not a determinism pass.
  if [ "$rc1" -ne 0 ] || [ "$rc2" -ne 0 ]; then
    echo "FAIL: $label did not pass (exit codes $rc1 and $rc2). Output of the first run:"
    tail -n 80 "$log1" || true
    failed=1
    continue
  fi
  # Guards against a run that executed nothing, e.g. after a test was renamed.
  if ! grep -q 'test result: ok\. 1 passed' "$log1"; then
    echo "FAIL: $label did not run exactly one test; check the test name."
    failed=1
    continue
  fi
  if ! diff -q "$log1" "$log2" >/dev/null; then
    echo "FAIL: $label produced different output in two runs with the same seed. First differences:"
    diff "$log1" "$log2" | head -n 80 || true
    failed=1
    continue
  fi
  echo "PASS: $label, $(wc -l <"$log1") identical log lines"
done

if [ "$failed" -ne 0 ]; then
  remove_work_dir=0
  exit 1
fi
echo "All ${#TESTS[@]} tests produced identical output in two runs with MSIM_TEST_SEED=$SEED"
