// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    fs::{self, File},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, bail, ensure};
use iota_sdk_types::{Address, ObjectId};
use move_package::{
    lock_file::{self, LockFile, schema::ManagedPackage},
    resolution::resolution_graph::Package,
    source_package::layout::SourcePackageLayout,
};
use move_symbol_pool::Symbol;

pub mod system_package_versions;

const PUBLISHED_AT_MANIFEST_FIELD: &str = "published-at";

pub enum LockCommand {
    Publish,
    Upgrade,
}

#[derive(thiserror::Error, Debug, Clone)]
pub enum PublishedAtError {
    #[error("The 'published-at' field in Move.toml or Move.lock is invalid: {0:?}")]
    Invalid(String),

    #[error("The 'published-at' field is not present in Move.toml or Move.lock")]
    NotPresent,

    #[error(
        "Conflicting 'published-at' addresses between Move.toml -- {id_manifest} -- and \
         Move.lock -- {id_lock}"
    )]
    Conflict {
        id_lock: ObjectId,
        id_manifest: ObjectId,
    },
}

/// Update the `Move.lock` file with automated address management info.
///
/// `chain_identifier` and `env_alias` identify the environment the published
/// address is recorded under; callers resolve them from their wallet context.
/// The `Move.lock` file principally records the published address (i.e.,
/// package ID) of a package under that environment. See the `ManagedPackage`
/// type in the lock file for a complete spec.
///
/// Fails without writing when the entry recorded for `env_alias` cannot be
/// parsed or names a different chain id, or when an upgrade's `version` is not
/// the recorded version plus one.
pub fn update_lock_file_with_package_id(
    chain_identifier: String,
    env_alias: &str,
    command: LockCommand,
    install_dir: Option<PathBuf>,
    lock_file: Option<PathBuf>,
    original_id: ObjectId,
    version: u64,
) -> Result<(), anyhow::Error> {
    let Some(lock_file) = lock_file else {
        bail!(
            "Expected a `Move.lock` file to exist after publishing \
             package, but none found. Consider running `iota move build` to \
             generate the `Move.lock` file in the package directory."
        )
    };
    let install_dir = install_dir.unwrap_or(PathBuf::from("."));

    let recorded = recorded_entry(&lock_file, env_alias)?;
    if let Some(recorded) = &recorded {
        ensure!(
            recorded.chain_id == chain_identifier,
            "Move.lock records chain id {} for environment '{env_alias}', but the RPC node \
             reports chain id {chain_identifier}. If the network was reset, delete the \
             [env.{env_alias}] entry from Move.lock",
            recorded.chain_id
        );
    }
    if let LockCommand::Upgrade = command {
        let previous_version = recorded
            .as_ref()
            .and_then(|recorded| recorded.version.parse::<u64>().ok());
        ensure!(
            previous_version.and_then(|previous| previous.checked_add(1)) == Some(version),
            "Move.lock records published version {} for environment '{env_alias}', but the \
             upgraded package has version {version}",
            recorded
                .as_ref()
                .map_or("none", |recorded| recorded.version.as_str())
        );
    }

    let mut lock = LockFile::from(install_dir, &lock_file)?;
    match command {
        LockCommand::Publish => lock_file::schema::update_managed_address(
            &mut lock,
            env_alias,
            lock_file::schema::ManagedAddressUpdate::Published {
                chain_id: chain_identifier,
                original_id: original_id.to_string(),
            },
        ),
        LockCommand::Upgrade => lock_file::schema::update_managed_address(
            &mut lock,
            env_alias,
            lock_file::schema::ManagedAddressUpdate::Upgraded {
                latest_id: original_id.to_string(),
                version,
            },
        ),
    }?;
    lock.commit(lock_file)?;
    Ok(())
}

fn recorded_entry(lock_file: &Path, env_alias: &str) -> anyhow::Result<Option<ManagedPackage>> {
    let lock: toml::Table = toml::from_str(&fs::read_to_string(lock_file)?)?;
    let Some(entry) = lock.get("env").and_then(|env| env.get(env_alias)) else {
        return Ok(None);
    };
    let entry = entry
        .clone()
        .try_into()
        .with_context(|| format!("Reading the [env.{env_alias}] entry of Move.lock"))?;
    Ok(Some(entry))
}

/// Sets the `original-published-id` in the Move.lock to the given `id`. This
/// function provides a utility to manipulate the `original-published-id` during
/// a package upgrade. For instance, we require graph resolution to resolve a
/// `0x0` address for module names in the package to-be-upgraded, and the
/// `Move.lock` value can be explicitly set to `0x0` in such cases (and reset
/// otherwise). The function returns the existing `original-published-id`, if
/// any.
pub fn set_package_id(
    package_path: &Path,
    install_dir: Option<PathBuf>,
    chain_id: &String,
    id: Address,
) -> Result<Option<Address>, anyhow::Error> {
    let lock_file_path = package_path.join(SourcePackageLayout::Lock.path());
    let Ok(mut lock_file) = File::open(lock_file_path.clone()) else {
        return Ok(None);
    };
    let managed_package = ManagedPackage::read(&mut lock_file)
        .ok()
        .and_then(|m| m.into_iter().find(|(_, v)| v.chain_id == *chain_id));
    let Some((env, v)) = managed_package else {
        return Ok(None);
    };
    let install_dir = install_dir.unwrap_or(PathBuf::from("."));
    let lock_for_update = LockFile::from(install_dir, &lock_file_path);
    let Ok(mut lock_for_update) = lock_for_update else {
        return Ok(None);
    };
    lock_file::schema::set_original_id(&mut lock_for_update, &env, &id.to_canonical_string(true))?;
    lock_for_update.commit(lock_file_path)?;
    let id = Address::from_str(&v.original_published_id)?;
    Ok(Some(id))
}

/// Find the published on-chain ID in the `Move.lock` or `Move.toml` file.
/// A chain ID of `None` means that we will only try to resolve a published ID
/// from the Move.toml. The published ID is resolved from the `Move.toml` if the
/// Move.lock does not exist. Else, we resolve from the `Move.lock`, where
/// addresses are automatically managed. If conflicting IDs are found in the
/// `Move.lock` vs. `Move.toml`, a "Conflict" error message returns.
pub fn resolve_published_id(
    package: &Package,
    chain_id: Option<String>,
) -> Result<ObjectId, PublishedAtError> {
    // Look up a valid `published-at` in the `Move.toml` first, which we'll
    // return if the Move.lock does not manage addresses.
    let published_id_in_manifest = manifest_published_at(package);

    match published_id_in_manifest {
        Ok(_) | Err(PublishedAtError::NotPresent) => { /* nop */ }
        Err(e) => {
            return Err(e);
        }
    }

    let lock = package.package_path.join(SourcePackageLayout::Lock.path());
    let Ok(mut lock_file) = File::open(lock) else {
        return published_id_in_manifest;
    };

    // Find the environment and ManagedPackage data for this chain_id.
    let id_in_lock_for_chain_id =
        lock_published_at(ManagedPackage::read(&mut lock_file).ok(), chain_id.as_ref());

    match (id_in_lock_for_chain_id, published_id_in_manifest) {
        (Ok(id_lock), Ok(id_manifest)) if id_lock != id_manifest => {
            Err(PublishedAtError::Conflict {
                id_lock,
                id_manifest,
            })
        }

        (Ok(id), _) | (_, Ok(id)) => Ok(id),

        // We return early (above) if we failed to read the ID from the manifest for some reason
        // other than it not being present, so at this point, we can defer to whatever error came
        // from the lock file (Ok case is handled above).
        (from_lock, Err(_)) => from_lock,
    }
}

fn manifest_published_at(package: &Package) -> Result<ObjectId, PublishedAtError> {
    let Some(value) = package
        .source_package
        .package
        .custom_properties
        .get(&Symbol::from(PUBLISHED_AT_MANIFEST_FIELD))
    else {
        return Err(PublishedAtError::NotPresent);
    };

    let id =
        ObjectId::from_str(value.as_str()).map_err(|_| PublishedAtError::Invalid(value.clone()))?;

    if id == ObjectId::ZERO {
        Err(PublishedAtError::NotPresent)
    } else {
        Ok(id)
    }
}

fn lock_published_at(
    lock: Option<HashMap<String, ManagedPackage>>,
    chain_id: Option<&String>,
) -> Result<ObjectId, PublishedAtError> {
    let (Some(lock), Some(chain_id)) = (lock, chain_id) else {
        return Err(PublishedAtError::NotPresent);
    };

    let managed_package = lock
        .into_values()
        .find(|v| v.chain_id == *chain_id)
        .ok_or(PublishedAtError::NotPresent)?;

    let id = ObjectId::from_str(managed_package.latest_published_id.as_str())
        .map_err(|_| PublishedAtError::Invalid(managed_package.latest_published_id.clone()))?;

    if id == ObjectId::ZERO {
        Err(PublishedAtError::NotPresent)
    } else {
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: &str = r#"[env.localnet]
chain-id = "aaaaaaaa"
original-published-id = "0x1"
latest-published-id = "0x1"
published-version = "2"
"#;

    fn update(
        lock: &str,
        command: LockCommand,
        env_alias: &str,
        chain_id: &str,
        version: u64,
    ) -> (anyhow::Result<()>, String) {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("Move.lock");
        fs::write(&lock_path, lock).unwrap();
        let result = update_lock_file_with_package_id(
            chain_id.to_string(),
            env_alias,
            command,
            Some(dir.path().to_path_buf()),
            Some(lock_path.clone()),
            ObjectId::from_str("0x2").unwrap(),
            version,
        );
        (result, fs::read_to_string(lock_path).unwrap())
    }

    fn entry(lock: &str, env_alias: &str) -> ManagedPackage {
        ManagedPackage::read(&mut lock.as_bytes())
            .unwrap()
            .remove(env_alias)
            .unwrap()
    }

    #[test]
    fn publish_keeps_a_different_recorded_chain_id() {
        let (result, lock) = update(RECORDED, LockCommand::Publish, "localnet", "bbbbbbbb", 1);
        assert!(result.is_err());
        assert_eq!(lock, RECORDED);
    }

    #[test]
    fn publish_on_the_recorded_chain_replaces_the_entry() {
        let (result, lock) = update(RECORDED, LockCommand::Publish, "localnet", "aaaaaaaa", 1);
        result.unwrap();
        let entry = entry(&lock, "localnet");
        let id = ObjectId::from_str("0x2").unwrap().to_string();
        assert_eq!(entry.chain_id, "aaaaaaaa");
        assert_eq!(entry.original_published_id, id);
        assert_eq!(entry.latest_published_id, id);
        assert_eq!(entry.version, "1");
    }

    #[test]
    fn first_publish_adds_an_entry() {
        let (result, lock) = update("", LockCommand::Publish, "localnet", "aaaaaaaa", 1);
        result.unwrap();
        assert_eq!(entry(&lock, "localnet").chain_id, "aaaaaaaa");
    }

    #[test]
    fn publish_ignores_the_entries_of_other_environments() {
        let (result, lock) = update(RECORDED, LockCommand::Publish, "testnet", "bbbbbbbb", 1);
        result.unwrap();
        assert_eq!(entry(&lock, "testnet").chain_id, "bbbbbbbb");
        assert_eq!(entry(&lock, "localnet").chain_id, "aaaaaaaa");
    }

    #[test]
    fn unparsable_entry_is_an_error() {
        let lock = "[env.localnet]\nchain-id = \"aaaaaaaa\"\n";
        let (result, after) = update(lock, LockCommand::Publish, "localnet", "bbbbbbbb", 1);
        assert!(result.is_err());
        assert_eq!(after, lock);
    }

    #[test]
    fn upgrade_keeps_a_different_recorded_chain_id() {
        let (result, lock) = update(RECORDED, LockCommand::Upgrade, "localnet", "bbbbbbbb", 3);
        assert!(result.is_err());
        assert_eq!(lock, RECORDED);
    }

    #[test]
    fn upgrade_requires_the_next_version() {
        for version in [1, 2, 4] {
            let (result, lock) = update(
                RECORDED,
                LockCommand::Upgrade,
                "localnet",
                "aaaaaaaa",
                version,
            );
            assert!(result.is_err(), "version {version}");
            assert_eq!(lock, RECORDED);
        }

        let (result, lock) = update(RECORDED, LockCommand::Upgrade, "localnet", "aaaaaaaa", 3);
        result.unwrap();
        let entry = entry(&lock, "localnet");
        assert_eq!(entry.original_published_id, "0x1");
        assert_eq!(
            entry.latest_published_id,
            ObjectId::from_str("0x2").unwrap().to_string()
        );
        assert_eq!(entry.version, "3");
    }

    #[test]
    fn upgrade_without_an_entry_is_an_error() {
        let (result, lock) = update("", LockCommand::Upgrade, "localnet", "aaaaaaaa", 2);
        assert!(result.is_err());
        assert_eq!(lock, "");
    }
}
