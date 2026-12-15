#!/bin/bash -e
# Copyright (c) 2024 IOTA Stiftung
# SPDX-License-Identifier: Apache-2.0

# verify that git repo is clean
if [[ -n $(git status -s) ]]; then
  echo "Working directory is not clean. Please commit all changes before running this script."
  git status -s
  exit 1
fi

# apply git patch
git apply ./scripts/simtest/config-patch

cargo ci-clippy

# remove the patch
git checkout .
