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
# Usage: check-determinism.sh [package arguments]
#
# The test binaries are those cargo-simtest builds for the given packages, e.g.
# --package iota-e2e-tests, or for the whole workspace without arguments. Pass
# the package arguments, and set the environment (e.g. USE_MOCK_CRYPTO or
# CARGO_PROFILE_SIMULATOR_DEBUG), that the tests were built with: cargo then
# finds the binaries up to date, and builds them again otherwise.
# Each test below is looked up by name, without its module path, in every test
# binary of iota-e2e-tests, and must be found exactly once.
#
# MSIM_TEST_SEED (default 1) selects the seed used for both runs of every test.

set -euo pipefail

TESTS=(
  test_futures_ordered
  test_futures_unordered
  test_select_unbiased
  test_hash_collections
  test_net_determinism
  test_full_node_sync_flood
  test_passive_reconfig_determinism
  test_reconfig_with_committee_change_stress
)
SEED="${MSIM_TEST_SEED:-1}"

ROOT_DIR=$(git rev-parse --show-toplevel)
PACKAGE_DIR="$ROOT_DIR/crates/iota-e2e-tests"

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

# Prints the test target, the binary and the full name of the only test named
# NAME, separated by tabs, or fails if there is no such test or more than one.
find_test() {
  local name="$1" matches count
  matches=$(awk -F '\t' -v name="$name" \
    '$3 == name || substr($3, length($3) - length(name) - 1) == "::" name' \
    "$TESTS_LIST")
  count=$(grep -c . <<<"$matches" || true)
  if [ "$count" -eq 1 ]; then
    echo "$matches"
    return 0
  fi
  if [ "$count" -eq 0 ]; then
    echo "FAIL: no test named '$name' in the test binaries of iota-e2e-tests."
    if [ "${#unlisted_targets[@]}" -gt 0 ]; then
      echo "These test binaries could not list their tests: ${unlisted_targets[*]}"
    else
      echo "Check the test name in TESTS in $0."
    fi
  else
    echo "FAIL: more than one test named '$name':"
    echo "$matches"
  fi >&2
  return 1
}

# The test binaries of iota-e2e-tests, as "<test target>\t<binary>" lines.
# cargo-simtest runs from the workspace root, where cargo without package
# arguments selects the whole workspace rather than the package in the current
# directory. Cargo reports up-to-date binaries as well as those it builds.
CARGO_MESSAGES="$WORK_DIR/cargo-messages.json"
if ! (cd "$ROOT_DIR" && scripts/simtest/cargo-simtest simtest build --tests \
  --message-format json "$@") >"$CARGO_MESSAGES"; then
  echo "FAIL: cargo-simtest could not build the test binaries"
  exit 1
fi
if ! binaries_by_target=$(python3 -c '
import json, os, sys
manifest = os.path.realpath(sys.argv[2])
for line in open(sys.argv[1]):
    if not line.startswith("{"):
        continue
    message = json.loads(line)
    if (
        message.get("reason") == "compiler-artifact"
        and os.path.realpath(message["manifest_path"]) == manifest
        and "test" in message["target"]["kind"]
        and message.get("executable")
    ):
        print(message["target"]["name"] + "\t" + message["executable"])
' "$CARGO_MESSAGES" "$PACKAGE_DIR/Cargo.toml"); then
  echo "FAIL: could not read the test binaries from the cargo messages"
  exit 1
fi
if [ -z "$binaries_by_target" ]; then
  echo "FAIL: cargo-simtest built no test binary of iota-e2e-tests with the arguments: $*"
  exit 1
fi

# Every test of every built test target, as
# "<test target>\t<binary>\t<full test name>" lines.
TESTS_LIST="$WORK_DIR/tests.list"
: >"$TESTS_LIST"
unlisted_targets=()
while IFS=$'\t' read -r target binary; do
  if ! listed=$("$binary" --list --format terse 2>/dev/null </dev/null); then
    unlisted_targets+=("$target")
    continue
  fi
  while IFS= read -r line; do
    case "$line" in *": test") printf '%s\t%s\t%s\n' "$target" "$binary" "${line%: test}" ;; esac
  done <<<"$listed" >>"$TESTS_LIST"
done <<<"$binaries_by_target"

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

# run INDEX RUN BINARY TEST MODULE: runs TEST once and writes its normalized
# output and exit code to the work dir. MODULE is the Rust path of the test's
# module, whose debug logs are kept.
run() {
  local index="$1" run="$2" binary="$3" test="$4" module="$5"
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
      RUST_LOG="iota=debug,$module=debug,info" \
      "$binary" --exact "$test" --test-threads 1 --nocapture
  ) 2>&1 | normalize >"$prefix.log"
  echo "${PIPESTATUS[0]}" >"$prefix.rc"
  set -e
  rm -rf "$prefix-tmp"
}

echo "Determinism check: running ${#TESTS[@]} tests twice in separate processes, MSIM_TEST_SEED=$SEED"

binaries=()
names=()
modules=()
for index in "${!TESTS[@]}"; do
  match=$(find_test "${TESTS[$index]}") || exit 1
  IFS=$'\t' read -r target binary test <<<"$match"
  binaries[index]="$binary"
  names[index]="$test"
  modules[index]="${target//-/_}"
  case "$test" in *::*) modules[index]+="::${test%::*}" ;; esac
done

pids=()
for index in "${!TESTS[@]}"; do
  run "$index" 1 "${binaries[index]}" "${names[index]}" "${modules[index]}" &
  pids+=($!)
  run "$index" 2 "${binaries[index]}" "${names[index]}" "${modules[index]}" &
  pids+=($!)
done
for pid in "${pids[@]}"; do
  wait "$pid"
done

failed=0
for index in "${!TESTS[@]}"; do
  test="${names[index]}"
  log1="$WORK_DIR/run1-$index.log"
  log2="$WORK_DIR/run2-$index.log"
  rc1=$(cat "$WORK_DIR/run1-$index.rc")
  rc2=$(cat "$WORK_DIR/run2-$index.rc")
  label="$test ($(basename "${binaries[index]}"))"

  # A test that fails the same way twice is a failure, not a determinism pass.
  if [ "$rc1" -ne 0 ] || [ "$rc2" -ne 0 ]; then
    echo "FAIL: $label did not pass (exit codes $rc1 and $rc2)."
    for run in 1 2; do
      rc=$rc1 log=$log1
      [ "$run" = 1 ] || { rc=$rc2 log=$log2; }
      [ "$rc" -eq 0 ] && continue
      echo "Output of run $run:"
      tail -n 80 "$log" || true
    done
    failed=1
    continue
  fi
  # Guards against a run that executed nothing, e.g. for an ignored test.
  if ! grep -q 'test result: ok\. 1 passed' "$log1"; then
    echo "FAIL: $label did not run exactly one test; check that it is not ignored."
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
