#!/usr/bin/env python3
# Copyright (c) 2026 IOTA Stiftung
# SPDX-License-Identifier: Apache-2.0

"""Fails when a minimum SDK client version of the node has to be raised.

The gRPC and GraphQL services each tell their clients the lowest version of
the SDK client crate they support:

- `IOTA_SDK_GRPC_CLIENT_VERSION_MIN` in
  crates/iota-grpc-server/src/constants.rs, for `iota-sdk-grpc-client`;
- `IOTA_SDK_GRAPHQL_CLIENT_VERSION_MIN` in
  crates/iota-graphql-rpc/src/server/version.rs, for `iota-sdk-graphql-client`.

A client at that version must be able to decode every BCS value the node
sends, so the value has to be raised when the `iota-sdk-types` the node is
built against changes its BCS schema, the `bcs-schema.abnf` file of that
crate.

For each constant, two copies of that file are compared:

- the one of the `iota-sdk-types` release in Cargo.lock;
- the one of the oldest `iota-sdk-types` release that the published client at
  the version of the constant accepts, taken from its dependency requirement.

The check fails when they differ, and also when a constant names a client
version that is not on crates.io. The constant has to be raised when its
`iota-sdk-types` is the older of the two, and lowered, or Cargo.lock updated,
when it is the newer one.

Only a crates.io release of `iota-sdk-types` is checked. While Cargo.lock pins
it to a commit of iota-rust-sdk or to a local path, there may be no client
release to name yet, so the check passes; it applies again once a release is
pinned.

With `--fix`, a constant that has to be raised is set to the oldest client
release that covers the BCS schema of the node, and so is the value of its
response header in the test snapshots that record it. Nothing else is fixed: a
constant is never lowered.

Usage: ./scripts/check_min_iota_sdk_client_version.py [--fix]
"""

import argparse
import difflib
import functools
import io
import json
import re
import subprocess
import sys
import tarfile
import time
import tomllib
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LOCKFILE = ROOT / "Cargo.lock"


@dataclass(frozen=True)
class Minimum:
    """A constant holding the lowest version of an SDK client crate that a
    service of the node supports."""

    constant: str
    # Relative to the repository root.
    file: str
    client_crate: str
    # The response header the service sends the value in.
    header: str


MINIMUMS = [
    Minimum(
        "IOTA_SDK_GRPC_CLIENT_VERSION_MIN",
        "crates/iota-grpc-server/src/constants.rs",
        "iota-sdk-grpc-client",
        "x-iota-sdk-grpc-client-version-min",
    ),
    Minimum(
        "IOTA_SDK_GRAPHQL_CLIENT_VERSION_MIN",
        "crates/iota-graphql-rpc/src/server/version.rs",
        "iota-sdk-graphql-client",
        "x-iota-sdk-graphql-client-version-min",
    ),
]

TYPES_CRATE = "iota-sdk-types"
SCHEMA = "bcs-schema.abnf"

CRATES_IO = "https://static.crates.io/crates"
CRATES_IO_INDEX = "https://index.crates.io"
# How Cargo.lock names crates.io as the source of a package.
CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
USER_AGENT = "iota/scripts/check_min_iota_sdk_client_version.py"

# A requirement with a lower bound, such as `1.0.0-rc.2`, `^1.2` or `>=1`.
REQUIREMENT = re.compile(
    r"\s*(?:\^|=|~|>=)?\s*(\d+)(?:\.(\d+))?(?:\.(\d+))?(-[0-9A-Za-z.-]+)?\s*"
)
MAX_DIFF_LINES = 80


def fail(message: str):
    sys.exit(f"error: {message}")


def fetch(url: str, missing: tuple[int, ...] = (404,)) -> bytes | None:
    """The content at `url`, or `None` when the server answers with one of the
    `missing` statuses."""
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            if error.code in missing:
                return None
            last_error = error
        except urllib.error.URLError as error:
            last_error = error
        time.sleep(2 * (attempt + 1))
    fail(f"could not download {url}: {last_error}")


@functools.cache
def published_versions(crate: str) -> dict[str, bool]:
    """The versions of `crate` listed in the crates.io index, and whether each
    one is yanked."""
    name = crate.lower()
    if len(name) <= 2:
        directory = str(len(name))
    elif len(name) == 3:
        directory = f"3/{name[0]}"
    else:
        directory = f"{name[:2]}/{name[2:4]}"
    index = fetch(f"{CRATES_IO_INDEX}/{directory}/{name}")
    if index is None:
        return {}
    releases = [json.loads(line) for line in index.decode().splitlines() if line]
    return {release["vers"]: release["yanked"] for release in releases}


@functools.cache
def crate_file(crate: str, version: str, path: str) -> str | None:
    """A file of a crates.io release, or `None` when the release does not
    exist."""
    url = f"{CRATES_IO}/{crate}/{crate}-{version}.crate"
    # static.crates.io has answered 403 as well as 404 for a file that does
    # not exist, so the index decides whether a refused download is a missing
    # release.
    archive = fetch(url, missing=(403, 404))
    if archive is None:
        if version in published_versions(crate):
            fail(
                f"{crate} {version} is on crates.io, but {url} could not be "
                "downloaded"
            )
        return None
    with tarfile.open(fileobj=io.BytesIO(archive), mode="r:gz") as tar:
        try:
            member = tar.extractfile(f"{crate}-{version}/{path}")
        except KeyError:
            member = None
        if member is None:
            fail(f"{crate} {version} on crates.io does not contain {path}")
        return member.read().decode()


def released_schema(version: str) -> str:
    schema = crate_file(TYPES_CRATE, version, SCHEMA)
    if schema is None:
        fail(f"{TYPES_CRATE} {version} is not on crates.io")
    return schema


def version_key(version: str) -> tuple:
    """A key that orders versions as semantic versioning does."""
    core, _, pre_release = version.partition("+")[0].partition("-")
    # A release is newer than its pre-releases, and a numeric pre-release
    # identifier is older than an alphanumeric one.
    identifiers = [
        (0, int(identifier), "") if identifier.isdigit() else (1, 0, identifier)
        for identifier in pre_release.split(".")
        if identifier
    ]
    return (
        [int(number) for number in core.split(".")],
        0 if pre_release else 1,
        identifiers,
    )


def node_schemas(lockfile: Path) -> list[tuple[str, str]]:
    """The version and the BCS schema of every crates.io release of
    `iota-sdk-types` the node resolves to. A package from any other source is
    reported and left out."""
    packages = [
        package
        for package in tomllib.loads(lockfile.read_text())["package"]
        if package["name"] == TYPES_CRATE
    ]
    if not packages:
        fail(f"{TYPES_CRATE} is not in {lockfile.name}")
    schemas = []
    for package in packages:
        version, source = package["version"], package.get("source")
        if source == CRATES_IO_SOURCE:
            schemas.append((version, released_schema(version)))
        else:
            print(
                f"{TYPES_CRATE} {version} comes from {source or 'a local path'}, "
                "not from crates.io — not checked"
            )
    return schemas


def oldest_types_version(client_crate: str, client_version: str) -> str | None:
    """The oldest `iota-sdk-types` version the published client accepts, or
    `None` when that client version is not on crates.io."""
    manifest = crate_file(client_crate, client_version, "Cargo.toml")
    if manifest is None:
        return None
    dependencies = tomllib.loads(manifest).get("dependencies", {})
    for key, dependency in dependencies.items():
        if isinstance(dependency, str):
            dependency = {"version": dependency}
        if dependency.get("package", key) != TYPES_CRATE:
            continue
        requirement = dependency.get("version", "")
        match = REQUIREMENT.fullmatch(requirement)
        if match is None:
            fail(
                f"{client_crate} {client_version} requires {TYPES_CRATE} "
                f"`{requirement}`, which has no oldest version this check can read"
            )
        major, minor, patch, pre_release = match.groups()
        return f"{major}.{minor or 0}.{patch or 0}{pre_release or ''}"
    fail(f"{client_crate} {client_version} does not depend on {TYPES_CRATE}")


def locked_client_version(lockfile: Path, client_crate: str) -> str | None:
    """The crates.io version of the client in Cargo.lock, if it has one."""
    for package in tomllib.loads(lockfile.read_text())["package"]:
        if package["name"] == client_crate and package.get("source") == CRATES_IO_SOURCE:
            return package["version"]
    return None


def covering_locked_client(
    lockfile: Path, client_crate: str, node_schema: str
) -> str | None:
    """The version of the client in Cargo.lock, if it covers `node_schema`."""
    locked = locked_client_version(lockfile, client_crate)
    if locked is None:
        return None
    types_version = oldest_types_version(client_crate, locked)
    if types_version is None or released_schema(types_version) != node_schema:
        return None
    return locked


def oldest_covering_client(
    lockfile: Path, client_crate: str, current: str, node_schema: str
) -> str | None:
    """The oldest release of the client newer than `current` that covers
    `node_schema`, as does every release from it up to the one in Cargo.lock.
    `None` when the one in Cargo.lock does not cover it."""
    locked = locked_client_version(lockfile, client_crate)
    if locked is None:
        return None
    candidates = sorted(
        (
            version
            for version, yanked in published_versions(client_crate).items()
            if not yanked
            and version_key(current) < version_key(version) <= version_key(locked)
        ),
        key=version_key,
        reverse=True,
    )
    oldest = None
    for version in candidates:
        types_version = oldest_types_version(client_crate, version)
        if types_version is None or released_schema(types_version) != node_schema:
            break
        oldest = version
    return oldest


def advice_to_raise(
    lockfile: Path, minimum: Minimum, current: str, node_schema: str
) -> str:
    """What to raise the constant to so that `node_schema` is covered."""
    client_crate = minimum.client_crate
    oldest = oldest_covering_client(lockfile, client_crate, current, node_schema)
    if oldest is None:
        return (
            f"No {client_crate} release found that covers it. Release the "
            f"client from iota-rust-sdk first, then set {minimum.constant} to "
            "that release."
        )
    return (
        f"{client_crate} {oldest} is the oldest release that covers it. Run "
        f"this script with --fix to set {minimum.constant} to it."
    )


def advice_to_lower(
    lockfile: Path, minimum: Minimum, node_schema: str, types_version: str
) -> str:
    """What to do when the constant names a client newer than the node."""
    client_crate = minimum.client_crate
    locked = covering_locked_client(lockfile, client_crate, node_schema)
    lower = f"Lower {minimum.constant} to a release that this check accepts"
    if locked is not None:
        lower += f", such as {client_crate} {locked} from Cargo.lock"
    return f"{lower}, or update {TYPES_CRATE} in Cargo.lock to {types_version}."


def schema_diff(old: str, new: str, old_name: str, new_name: str) -> str:
    lines = list(
        difflib.unified_diff(
            old.splitlines(), new.splitlines(), old_name, new_name, lineterm=""
        )
    )
    if len(lines) > MAX_DIFF_LINES:
        hidden = len(lines) - MAX_DIFF_LINES
        lines = lines[:MAX_DIFF_LINES] + [f"... {hidden} more lines"]
    return "\n".join(lines)


def update_snapshots(minimum: Minimum, old: str, new: str):
    """Replaces the value of the header of `minimum` in the test snapshots
    that record it."""
    old_entry, new_entry = (
        f'"{minimum.header}": "{version}"' for version in (old, new)
    )
    grep = subprocess.run(
        ["git", "grep", "-lzF", old_entry, "--", "*.snap"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    # git grep exits with 1 when no file matches.
    if grep.returncode not in (0, 1):
        fail(f"could not search the test snapshots: {grep.stderr.strip()}")
    for path in filter(None, grep.stdout.split("\0")):
        snapshot = ROOT / path
        snapshot.write_text(snapshot.read_text().replace(old_entry, new_entry))
        print(f"{minimum.constant}: raised from {old} to {new} in {path}")


def check(
    minimum: Minimum, node: list[tuple[str, str]], fix: bool = False
) -> list[str]:
    """The reasons the constant of `minimum` has to change, given the BCS
    schemas of the node. With `fix`, a constant that has to be raised is
    raised first, and the reasons are those that remain."""
    constant, client_crate = minimum.constant, minimum.client_crate
    file = ROOT / minimum.file
    # The value of the constant alone, so that a substitution replaces it.
    pattern = rf'(?<=const {re.escape(constant)}: &str = ")[^"]+(?=";)'
    match = re.search(pattern, file.read_text())
    if match is None:
        fail(f"{constant} not found in {minimum.file}")
    version = match.group()

    types_version = oldest_types_version(client_crate, version)
    if types_version is None:
        return [
            f"{constant} in {minimum.file} is {version}, but {client_crate} "
            f"{version} is not on crates.io"
        ]
    types_name = f"{TYPES_CRATE} {types_version}"
    types_schema = released_schema(types_version)

    errors = []
    for node_version, node_schema in node:
        node_name = f"{TYPES_CRATE} {node_version}"
        if node_schema == types_schema:
            print(
                f"{constant} {version}: the BCS schema of its {types_name} "
                f"matches the node's {node_name} — OK"
            )
            continue
        diff = schema_diff(types_schema, node_schema, types_name, node_name)
        if version_key(types_version) > version_key(node_version):
            errors.append(
                f"{constant} has to be lowered in {minimum.file}, or "
                f"{TYPES_CRATE} updated in Cargo.lock.\n"
                f"It is {version}, and {client_crate} {version} needs at least "
                f"{types_name}, which is newer than the node's {node_name} and "
                f"has a different BCS schema:\n{diff}\n"
                "The node would turn away older clients that can decode what "
                "it sends.\n"
                + advice_to_lower(LOCKFILE, minimum, node_schema, types_version)
            )
            continue
        oldest = fix and oldest_covering_client(
            LOCKFILE, client_crate, version, node_schema
        )
        if oldest:
            file.write_text(re.sub(pattern, oldest, file.read_text(), count=1))
            print(f"{constant}: raised from {version} to {oldest} in {minimum.file}")
            update_snapshots(minimum, version, oldest)
            return check(minimum, node)
        errors.append(
            f"{constant} has to be raised in {minimum.file}.\n"
            f"It is {version}, and {client_crate} {version} accepts "
            f"{types_name}, whose BCS schema differs from the node's "
            f"{node_name}:\n{diff}\n"
            "Such a client cannot decode everything this node sends.\n"
            + advice_to_raise(LOCKFILE, minimum, version, node_schema)
        )
    return errors


def main():
    parser = argparse.ArgumentParser(
        description="Fails when a minimum SDK client version of the node has "
        "to be raised."
    )
    parser.add_argument(
        "--fix",
        action="store_true",
        help="raise each constant that has to be to the oldest client release "
        "that covers the BCS schema of the node",
    )
    fix = parser.parse_args().fix

    node = node_schemas(LOCKFILE)
    if not node:
        return
    errors = [error for minimum in MINIMUMS for error in check(minimum, node, fix)]
    if errors:
        fail("\n\nerror: ".join(errors))


if __name__ == "__main__":
    main()
