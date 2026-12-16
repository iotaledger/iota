#!/bin/bash
# Copyright (c) Mysten Labs, Inc.
# Modifications Copyright (c) 2024 IOTA Stiftung
# SPDX-License-Identifier: Apache-2.0

# INPUTS
# If tests timeout on your machine, override the per test watchdog timeout:
MSIM_WATCHDOG_TIMEOUT_MS=${MSIM_WATCHDOG_TIMEOUT_MS:-180000}
# Override the default dir for logs output:
SIMTEST_LOGS_DIR="${SIMTEST_LOGS_DIR:-"$HOME/simtest_logs"}"

echo "Running simulator tests at commit $(git rev-parse HEAD)"
echo "Using MSIM_WATCHDOG_TIMEOUT_MS=${MSIM_WATCHDOG_TIMEOUT_MS} from env var"

# Function to handle SIGINT signal (Ctrl+C)
cleanup() {
    echo "Cleaning up child processes..."
    # Kill all child processes in the process group of the current script
    kill -- "-$$"
    exit 1
}
# Set up the signal handler
trap cleanup SIGINT

if [ -z "$NUM_CPUS" ]; then
  if [ "$(uname -s)" == "Darwin" ];
    then NUM_CPUS="$(sysctl -n hw.ncpu)"; # mac
    else NUM_CPUS=$(cat /proc/cpuinfo | grep processor | wc -l) # ubuntu
  fi
fi

# The determinism check must find the test binaries built with these packages.
PACKAGES=(--package iota-core --package iota-e2e-tests)

# filter out some tests that give spurious failures.
FINAL_TEST_FILTER="(not (test(~batch_verification_tests)))"

# Combine with additional filter if provided
if [ -n "$TEST_FILTER" ]; then
  FINAL_TEST_FILTER="($FINAL_TEST_FILTER) and ($TEST_FILTER)"
fi

# we seed the rng with the current date
DATE=$(date +%s)

MSIM_TEST_SEED=${MSIM_TEST_SEED}
# if MSIM_TEST_SEED is not set, use the current date as a seed
if [ -z "$MSIM_TEST_SEED" ]; then
  MSIM_TEST_SEED="$DATE"
fi

LOG_DIR="${SIMTEST_LOGS_DIR}/${DATE}"
LOG_FILE="$LOG_DIR/log"

# create the log directory if it doesn't exist
mkdir -p "$LOG_DIR"

# Number of seeds to run every test with: seeds MSIM_TEST_SEED, MSIM_TEST_SEED + 1, ...
# (wrapping around at the u64 maximum)
# A process runs at most one simulation, so every seed is a separate test run.
: ${TEST_NUM:=1}

echo ""
echo "================================================"
echo "Running e2e simtests with $TEST_NUM seeds"
echo "================================================"
date
echo "Using MSIM_TEST_SEED=${MSIM_TEST_SEED}, TEST_NUM=${TEST_NUM}, TEST_FILTER=${FINAL_TEST_FILTER}, logging to $LOG_DIR"

# Seeds are u64 values, which bash arithmetic cannot hold, so compute them in Python.
SEEDS=$(python3 -c '
import sys
seed, num = sys.argv[1], sys.argv[2]
if not (seed.isdigit() and int(seed) < 2**64):
    sys.exit(f"MSIM_TEST_SEED must be a decimal u64, got {seed!r}")
if not (num.isdigit() and int(num) > 0):
    sys.exit(f"TEST_NUM must be a positive integer, got {num!r}")
print(*((int(seed) + i) % 2**64 for i in range(int(num))))
' "$MSIM_TEST_SEED" "$TEST_NUM") || exit 1

ITERATION=0
for SEED in $SEEDS; do
  ITERATION=$((ITERATION + 1))
  echo ""
  echo "Running seed $ITERATION of $TEST_NUM: MSIM_TEST_SEED=$SEED, logging to $LOG_FILE-$SEED"

  # Each run already spreads the tests over all CPUs.
  MSIM_TEST_SEED=${SEED} \
  MSIM_WATCHDOG_TIMEOUT_MS=${MSIM_WATCHDOG_TIMEOUT_MS} \
  scripts/simtest/cargo-simtest simtest \
    --color always \
    --test-threads "$NUM_CPUS" \
    "${PACKAGES[@]}" \
    --profile simtestnightly \
    -E "$FINAL_TEST_FILTER" 2>&1 | tee "$LOG_FILE-$SEED"
done

echo ""
echo "==========================="
echo "Running determinism check"
echo "==========================="
date

# Runs a few tests twice in separate processes and compares their output.
echo "Using MSIM_TEST_SEED=${MSIM_TEST_SEED}, logging to $LOG_DIR/determinism-log"
MSIM_TEST_SEED=${MSIM_TEST_SEED} \
scripts/simtest/check-determinism.sh "${PACKAGES[@]}" 2>&1 | tee "$LOG_DIR/determinism-log"

echo ""
echo "============================================="
echo "All tests completed, checking for failures..."
echo "============================================="
date

grep -EqHn 'TIMEOUT|FAIL' "$LOG_DIR"/*

# if grep found no failures exit now
[ $? -eq 1 ] && echo "No test failures detected" && exit 0

echo "Failures detected, printing logs..."

# read all filenames in $LOG_DIR that contain the string "FAIL" into a bash array
# and print the line number and filename for each
readarray -t FAILED_LOG_FILES < <(grep -El 'TIMEOUT|FAIL' "$LOG_DIR"/*)

# iterate over the array and print the contents of each file
for LOG_FILE in "${FAILED_LOG_FILES[@]}"; do
  echo ""
  echo "=============================="
  echo "Failure detected in $LOG_FILE:"
  echo "=============================="
  cat "$LOG_FILE"
done

exit 1
