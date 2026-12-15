// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use iota_sdk_types::{
    Address, DenyRuleSet, DenyRuleSetKind, LatestDenyRuleSet, ObjectId, deny_switches,
};
use iota_types::deny_rule_governance::DenyRuleConfig;
use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct TransactionDenyConfig {
    /// A list of object IDs that are not allowed to be accessed/used in
    /// transactions. Note that since this is checked during transaction
    /// signing, only root object ids are supported here (i.e. no
    /// child-objects). Similarly this does not apply to wrapped objects as
    /// they are not directly accessible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    object_deny_list: Vec<ObjectId>,

    /// A list of package object IDs that are not allowed to be called into in
    /// transactions, either directly or indirectly through transitive
    /// dependencies. Note that this does not apply to type arguments.
    /// Also since we only compare the deny list against the upgraded package ID
    /// of each dependency in the used package, when a package ID is denied,
    /// newer versions of that package are still allowed. If we want to deny
    /// the entire upgrade family of a package, we need to explicitly
    /// specify all the package IDs in the deny list. TODO: We could
    /// consider making this more flexible, e.g. whether to check in type args,
    /// whether to block entire upgrade family, whether to allow upgrade and
    /// etc.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    package_deny_list: Vec<ObjectId>,

    /// A list of iota addresses that are not allowed to be used as the sender
    /// or sponsor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    address_deny_list: Vec<Address>,

    /// Whether publishing new packages is disabled.
    #[serde(default)]
    package_publish_disabled: bool,

    /// Whether upgrading existing packages is disabled.
    #[serde(default)]
    package_upgrade_disabled: bool,

    /// Whether usage of shared objects is disabled.
    #[serde(default)]
    shared_object_disabled: bool,

    /// Whether user transactions are disabled (i.e. only system transactions
    /// are allowed). This is essentially a kill switch for transactions
    /// processing to a degree.
    #[serde(default)]
    user_transaction_disabled: bool,

    /// In-memory maps for faster lookup of various lists.
    #[serde(skip)]
    object_deny_set: OnceCell<HashSet<ObjectId>>,

    #[serde(skip)]
    package_deny_set: OnceCell<HashSet<ObjectId>>,

    #[serde(skip)]
    address_deny_set: OnceCell<HashSet<Address>>,

    /// Whether receiving objects transferred to other objects is allowed
    #[serde(default)]
    receiving_objects_disabled: bool,

    /// Whether transactions signed with any `MoveAuthenticator` are disabled,
    /// the built-in one included.
    #[serde(default)]
    move_authenticator_disabled: bool,

    /// Whether `ClaimAccount` transactions are disabled. Addresses already
    /// claimed keep working.
    #[serde(default)]
    claim_account_disabled: bool,

    /// Whether transactions signed through an account that uses the built-in
    /// authenticator function are disabled. Accounts with a custom
    /// authenticator keep working.
    #[serde(default)]
    builtin_authenticator_disabled: bool,
    // TODO: We could consider add a deny list for types that we want to disable public transfer.
    // TODO: We could also consider disable more types of commands, such as transfer, split and
    // etc.
}

impl TransactionDenyConfig {
    pub fn get_object_deny_set(&self) -> &HashSet<ObjectId> {
        self.object_deny_set
            .get_or_init(|| self.object_deny_list.iter().cloned().collect())
    }

    pub fn get_package_deny_set(&self) -> &HashSet<ObjectId> {
        self.package_deny_set
            .get_or_init(|| self.package_deny_list.iter().cloned().collect())
    }

    pub fn get_address_deny_set(&self) -> &HashSet<Address> {
        self.address_deny_set
            .get_or_init(|| self.address_deny_list.iter().cloned().collect())
    }

    pub fn package_publish_disabled(&self) -> bool {
        self.package_publish_disabled
    }

    pub fn package_upgrade_disabled(&self) -> bool {
        self.package_upgrade_disabled
    }

    pub fn shared_object_disabled(&self) -> bool {
        self.shared_object_disabled
    }

    pub fn user_transaction_disabled(&self) -> bool {
        self.user_transaction_disabled
    }

    pub fn receiving_objects_disabled(&self) -> bool {
        self.receiving_objects_disabled
    }

    pub fn move_authenticator_disabled(&self) -> bool {
        self.move_authenticator_disabled
    }

    pub fn claim_account_disabled(&self) -> bool {
        self.claim_account_disabled
    }

    pub fn builtin_authenticator_disabled(&self) -> bool {
        self.builtin_authenticator_disabled
    }

    /// The full-state deny rule set equivalent of this config, for
    /// announcing it as a deny rule proposal.
    pub fn to_deny_rule_set(&self) -> DenyRuleSetKind {
        let switches = [
            (
                deny_switches::PACKAGE_PUBLISH_DISABLED,
                self.package_publish_disabled,
            ),
            (
                deny_switches::PACKAGE_UPGRADE_DISABLED,
                self.package_upgrade_disabled,
            ),
            (
                deny_switches::SHARED_OBJECT_DISABLED,
                self.shared_object_disabled,
            ),
            (
                deny_switches::USER_TRANSACTION_DISABLED,
                self.user_transaction_disabled,
            ),
            (
                deny_switches::RECEIVING_OBJECTS_DISABLED,
                self.receiving_objects_disabled,
            ),
            (
                deny_switches::MOVE_AUTHENTICATOR_DISABLED,
                self.move_authenticator_disabled,
            ),
            (
                deny_switches::CLAIM_ACCOUNT_DISABLED,
                self.claim_account_disabled,
            ),
            (
                deny_switches::BUILTIN_AUTHENTICATOR_DISABLED,
                self.builtin_authenticator_disabled,
            ),
        ];
        LatestDenyRuleSet {
            denied_addresses: self.address_deny_list.iter().copied().collect(),
            denied_objects: self.object_deny_list.iter().copied().collect(),
            denied_packages: self.package_deny_list.iter().copied().collect(),
            switches: switches
                .into_iter()
                .filter(|(_, on)| *on)
                .map(|(name, _)| name.to_owned())
                .collect(),
        }
        .into()
    }

    /// The first-version [`DenyRuleSet`] equivalent of this config, for
    /// announcing it as a deny rule proposal before
    /// `transaction_deny_rules_v2`. The switches added later have no field
    /// in it and are left out.
    pub fn to_deny_rule_set_v1(&self) -> DenyRuleSet {
        DenyRuleSet {
            denied_addresses: self.address_deny_list.iter().copied().collect(),
            denied_objects: self.object_deny_list.iter().copied().collect(),
            denied_packages: self.package_deny_list.iter().copied().collect(),
            package_publish_disabled: self.package_publish_disabled,
            package_upgrade_disabled: self.package_upgrade_disabled,
            shared_object_disabled: self.shared_object_disabled,
            user_transaction_disabled: self.user_transaction_disabled,
            receiving_objects_disabled: self.receiving_objects_disabled,
            move_authenticator_disabled: self.move_authenticator_disabled,
        }
    }
}

#[derive(Default)]
pub struct TransactionDenyConfigBuilder {
    config: TransactionDenyConfig,
}

impl TransactionDenyConfigBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn build(self) -> TransactionDenyConfig {
        self.config
    }

    pub fn disable_user_transaction(mut self) -> Self {
        self.config.user_transaction_disabled = true;
        self
    }

    pub fn disable_shared_object_transaction(mut self) -> Self {
        self.config.shared_object_disabled = true;
        self
    }

    pub fn disable_package_publish(mut self) -> Self {
        self.config.package_publish_disabled = true;
        self
    }

    pub fn disable_package_upgrade(mut self) -> Self {
        self.config.package_upgrade_disabled = true;
        self
    }

    pub fn disable_receiving_objects(mut self) -> Self {
        self.config.receiving_objects_disabled = true;
        self
    }

    pub fn add_denied_object(mut self, id: ObjectId) -> Self {
        self.config.object_deny_list.push(id);
        self
    }

    pub fn add_denied_address(mut self, address: Address) -> Self {
        self.config.address_deny_list.push(address);
        self
    }

    pub fn add_denied_package(mut self, id: ObjectId) -> Self {
        self.config.package_deny_list.push(id);
        self
    }

    pub fn disable_move_authenticator(mut self) -> Self {
        self.config.move_authenticator_disabled = true;
        self
    }

    pub fn disable_claim_account(mut self) -> Self {
        self.config.claim_account_disabled = true;
        self
    }

    pub fn disable_builtin_authenticator(mut self) -> Self {
        self.config.builtin_authenticator_disabled = true;
        self
    }
}

impl DenyRuleConfig for TransactionDenyConfig {
    fn is_address_denied(&self, address: &Address) -> bool {
        self.get_address_deny_set().contains(address)
    }

    fn is_object_denied(&self, id: &ObjectId) -> bool {
        self.get_object_deny_set().contains(id)
    }

    fn is_package_denied(&self, id: &ObjectId) -> bool {
        self.get_package_deny_set().contains(id)
    }

    fn has_denied_addresses(&self) -> bool {
        !self.address_deny_list.is_empty()
    }

    fn has_denied_objects(&self) -> bool {
        !self.object_deny_list.is_empty()
    }

    fn has_denied_packages(&self) -> bool {
        !self.package_deny_list.is_empty()
    }

    fn package_publish_disabled(&self) -> bool {
        self.package_publish_disabled
    }

    fn package_upgrade_disabled(&self) -> bool {
        self.package_upgrade_disabled
    }

    fn shared_object_disabled(&self) -> bool {
        self.shared_object_disabled
    }

    fn user_transaction_disabled(&self) -> bool {
        self.user_transaction_disabled
    }

    fn receiving_objects_disabled(&self) -> bool {
        self.receiving_objects_disabled
    }

    fn move_authenticator_disabled(&self) -> bool {
        self.move_authenticator_disabled
    }

    fn claim_account_disabled(&self) -> bool {
        self.claim_account_disabled
    }

    fn builtin_authenticator_disabled(&self) -> bool {
        self.builtin_authenticator_disabled
    }
}

#[cfg(test)]
mod tests {
    use iota_sdk_types::{Address, DenyRuleSet, DenyRuleSetKind, ObjectId};

    use super::{DenyRuleConfig, TransactionDenyConfig, TransactionDenyConfigBuilder};

    #[test]
    fn trait_impl_reflects_config() {
        let addr = Address::new([1u8; 32]);
        let obj = ObjectId::new([2u8; 32]);
        let pkg = ObjectId::new([3u8; 32]);
        let config = TransactionDenyConfigBuilder::new()
            .add_denied_address(addr)
            .add_denied_object(obj)
            .add_denied_package(pkg)
            .disable_user_transaction()
            .disable_shared_object_transaction()
            .disable_move_authenticator()
            .disable_claim_account()
            .build();

        // Exercise the trait via dynamic dispatch, exactly as the deny checks do.
        let deny: &dyn DenyRuleConfig = &config;
        assert!(deny.is_address_denied(&addr));
        assert!(!deny.is_address_denied(&Address::new([9u8; 32])));
        assert!(deny.is_object_denied(&obj));
        assert!(!deny.is_object_denied(&ObjectId::new([9u8; 32])));
        assert!(deny.is_package_denied(&pkg));
        assert!(deny.has_denied_addresses());
        assert!(deny.has_denied_objects());
        assert!(deny.has_denied_packages());
        assert!(deny.user_transaction_disabled());
        assert!(deny.shared_object_disabled());
        assert!(deny.move_authenticator_disabled());
        assert!(!deny.package_publish_disabled());
        assert!(!deny.package_upgrade_disabled());
        assert!(!deny.receiving_objects_disabled());
        assert!(deny.claim_account_disabled());
        assert!(!deny.builtin_authenticator_disabled());

        let empty: &dyn DenyRuleConfig = &TransactionDenyConfig::default();
        assert!(!empty.has_denied_addresses());
        assert!(!empty.has_denied_objects());
        assert!(!empty.has_denied_packages());
    }

    #[test]
    fn to_deny_rule_set_round_trips_lists_and_switches() {
        let addr = Address::new([1u8; 32]);
        let obj = ObjectId::new([2u8; 32]);
        let pkg = ObjectId::new([3u8; 32]);
        let rules = TransactionDenyConfigBuilder::new()
            .add_denied_address(addr)
            .add_denied_object(obj)
            .add_denied_package(pkg)
            .build()
            .to_deny_rule_set();
        assert_eq!(*rules.denied_addresses(), [addr].into());
        assert_eq!(*rules.denied_objects(), [obj].into());
        assert_eq!(*rules.denied_packages(), [pkg].into());

        // One switch per config, so each setter is pinned to its name.
        type Setter = fn(TransactionDenyConfigBuilder) -> TransactionDenyConfigBuilder;
        let switches: [(&str, Setter); 8] = [
            (
                "package_publish_disabled",
                TransactionDenyConfigBuilder::disable_package_publish,
            ),
            (
                "package_upgrade_disabled",
                TransactionDenyConfigBuilder::disable_package_upgrade,
            ),
            (
                "shared_object_disabled",
                TransactionDenyConfigBuilder::disable_shared_object_transaction,
            ),
            (
                "user_transaction_disabled",
                TransactionDenyConfigBuilder::disable_user_transaction,
            ),
            (
                "receiving_objects_disabled",
                TransactionDenyConfigBuilder::disable_receiving_objects,
            ),
            (
                "move_authenticator_disabled",
                TransactionDenyConfigBuilder::disable_move_authenticator,
            ),
            (
                "claim_account_disabled",
                TransactionDenyConfigBuilder::disable_claim_account,
            ),
            (
                "builtin_authenticator_disabled",
                TransactionDenyConfigBuilder::disable_builtin_authenticator,
            ),
        ];
        for (name, set) in switches {
            let rules = set(TransactionDenyConfigBuilder::new())
                .build()
                .to_deny_rule_set();
            assert_eq!(*rules.switches(), [name.to_owned()].into(), "set {name}");
        }

        // An empty config produces the default (nothing denied) set — the node
        // uses this to decide whether to submit a proposal at all.
        assert_eq!(
            TransactionDenyConfig::default().to_deny_rule_set(),
            DenyRuleSetKind::default()
        );
    }

    /// The first-version set holds the same lists and first-version switches
    /// as the full set, and leaves out the switches added later.
    #[test]
    fn to_deny_rule_set_v1_leaves_out_later_switches() {
        let addr = Address::new([1u8; 32]);
        let config = TransactionDenyConfigBuilder::new()
            .add_denied_address(addr)
            .disable_package_upgrade()
            .disable_move_authenticator()
            .disable_claim_account()
            .disable_builtin_authenticator()
            .build();
        assert_eq!(
            config.to_deny_rule_set_v1(),
            DenyRuleSet {
                denied_addresses: [addr].into(),
                package_upgrade_disabled: true,
                move_authenticator_disabled: true,
                ..Default::default()
            }
        );
    }
}
