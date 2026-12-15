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
# Each test below is looked up by name, without its module path, in the newest
# binary of every test target of iota-e2e-tests, and must be found exactly once.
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

# Prints the newest executable binary of the test target NAME. Cargo puts test
# binaries in <build dir>/simulator/deps (the target dir unless a build dir is
# set), or with the newer build directory layout in
# <build dir>/simulator/build/<package>/<hash>/out.
find_binary() {
  local name="${1//-/_}" f
  while IFS= read -r f; do
    case "$f" in *.d) continue ;; esac
    if [ -x "$f" ]; then
      echo "$f"
      return 0
    fi
  done < <(ls -t "$TARGET_DIR"/simulator/deps/"$name"-* \
    "$BUILD_DIR"/simulator/deps/"$name"-* \
    "$BUILD_DIR"/simulator/build/iota-e2e-tests/*/out/"$name"-* 2>/dev/null)
  return 1
}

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
    if [ "${#missing_targets[@]}" -gt 0 ]; then
      echo "These test targets have no binary: ${missing_targets[*]}"
      echo "Build them first, e.g.: scripts/simtest/cargo-simtest simtest --no-run"
    fi
    if [ "${#unlisted_targets[@]}" -gt 0 ]; then
      echo "These test binaries could not list their tests: ${unlisted_targets[*]}"
    fi
    if [ "${#missing_targets[@]}" -eq 0 ] && [ "${#unlisted_targets[@]}" -eq 0 ]; then
      echo "Check the test name in TESTS in $0."
    fi
  else
    echo "FAIL: more than one test named '$name':"
    echo "$matches"
  fi >&2
  return 1
}

# The test targets of iota-e2e-tests, after the target and build directories.
if ! cargo metadata --no-deps --format-version 1 --manifest-path "$ROOT_DIR/Cargo.toml" \
  >"$WORK_DIR/metadata.json"; then
  echo "FAIL: cargo metadata failed"
  exit 1
fi
if ! metadata=$(python3 -c '
import json, sys
metadata = json.load(open(sys.argv[1]))
print(metadata["target_directory"])
print(metadata.get("build_directory", metadata["target_directory"]))
for package in metadata["packages"]:
    if package["name"] == "iota-e2e-tests":
        for target in package["targets"]:
            if "test" in target["kind"]:
                print(target["name"])
' "$WORK_DIR/metadata.json"); then
  echo "FAIL: could not read the test targets from the cargo metadata"
  exit 1
fi
metadata_lines=()
while IFS= read -r line; do
  metadata_lines+=("$line")
done <<<"$metadata"
TARGET_DIR="${metadata_lines[0]}"
BUILD_DIR="${metadata_lines[1]}"

# Every test of every built test target, as
# "<test target>\t<binary>\t<full test name>" lines.
TESTS_LIST="$WORK_DIR/tests.list"
: >"$TESTS_LIST"
missing_targets=()
unlisted_targets=()
for target in "${metadata_lines[@]:2}"; do
  if ! binary=$(find_binary "$target"); then
    missing_targets+=("$target")
    continue
  fi
  if ! listed=$("$binary" --list --format terse 2>/dev/null); then
    unlisted_targets+=("$target")
    continue
  fi
  while IFS= read -r line; do
    case "$line" in *": test") printf '%s\t%s\t%s\n' "$target" "$binary" "${line%: test}" ;; esac
  done <<<"$listed" >>"$TESTS_LIST"
done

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
