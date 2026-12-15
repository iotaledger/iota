// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use iota_protocol_config::ProtocolConfig;
use iota_sdk_types::{
    Address, DenyRuleSet, DenyRuleSetKind, ObjectId, TransactionDenyRulesUpdate,
    TransactionDenyRulesUpdateV2, deny_switches,
};

use crate::error::{IotaError, IotaResult};

/// Read access to a set of transaction deny rules.
///
/// Implemented by both a validator's local `TransactionDenyConfig` and the
/// consensus-governed [`DenyRuleSetKind`], so the deny checks can run against
/// either source without knowing which one is in effect.
pub trait DenyRuleConfig: Send + Sync {
    /// Whether `address` is denied as a transaction sender or gas sponsor.
    fn is_address_denied(&self, address: &Address) -> bool;
    /// Whether the object `id` is denied as an input or receiving object.
    fn is_object_denied(&self, id: &ObjectId) -> bool;
    /// Whether the package `id` is denied as a (transitive) dependency.
    fn is_package_denied(&self, id: &ObjectId) -> bool;
    /// Whether any address is denied; lets checks skip scanning signers when
    /// there are none.
    fn has_denied_addresses(&self) -> bool;
    /// Whether any object is denied; lets checks skip scanning input and
    /// receiving objects when there are none.
    fn has_denied_objects(&self) -> bool;
    /// Whether any package is denied; lets checks skip resolving package
    /// dependencies (which loads packages from the store) when there are none.
    fn has_denied_packages(&self) -> bool;
    fn package_publish_disabled(&self) -> bool;
    fn package_upgrade_disabled(&self) -> bool;
    fn shared_object_disabled(&self) -> bool;
    fn user_transaction_disabled(&self) -> bool;
    fn receiving_objects_disabled(&self) -> bool;
    /// Whether transactions signed with any Move authenticator are denied,
    /// the built-in one included.
    fn move_authenticator_disabled(&self) -> bool;
    /// Whether `ClaimAccount` transactions are denied.
    fn claim_account_disabled(&self) -> bool;
    /// Whether transactions signed through an account that uses the built-in
    /// authenticator function are denied.
    fn builtin_authenticator_disabled(&self) -> bool;
}

/// The deny switches the protocol version accepts in a deny rule proposal,
/// an update transaction or the on-chain object.
///
/// Every validator reads the same list from the epoch's protocol config, so
/// validators on different releases combine proposals alike.
pub fn supported_deny_switches(protocol_config: &ProtocolConfig) -> &'static [&'static str] {
    if protocol_config.transaction_deny_rules_v2() {
        &deny_switches::V2_SWITCHES
    } else {
        &deny_switches::V1_SWITCHES
    }
}

/// The first switch `switches` names that the protocol version does not
/// accept, if any.
pub fn find_unsupported_deny_switch<'a>(
    switches: impl IntoIterator<Item = &'a String>,
    protocol_config: &ProtocolConfig,
) -> Option<&'a String> {
    let supported = supported_deny_switches(protocol_config);
    switches
        .into_iter()
        .find(|name| !supported.contains(&name.as_str()))
}

/// `rules` in the first version's layout. Fails with
/// [`IotaError::UnsupportedFeature`] if `rules` names a switch other than the
/// six a [`DenyRuleSet`] has fields for.
pub fn deny_rule_set_to_v1(rules: DenyRuleSetKind) -> IotaResult<DenyRuleSet> {
    check_v1_switches(rules.switches())?;
    Ok(deny_rule_set_to_v1_lossy(rules))
}

/// `rules` in the first version's layout, leaving out every switch other than
/// the six a [`DenyRuleSet`] has fields for.
pub fn deny_rule_set_to_v1_lossy(rules: DenyRuleSetKind) -> DenyRuleSet {
    let [
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    ] = v1_switch_values(rules.switches());
    let rules = rules.into_latest();
    DenyRuleSet {
        denied_addresses: rules.denied_addresses,
        denied_objects: rules.denied_objects,
        denied_packages: rules.denied_packages,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    }
}

/// Whether each switch of [`deny_switches::V1_SWITCHES`] is on in `switches`,
/// in that order.
fn v1_switch_values(switches: &BTreeSet<String>) -> [bool; 6] {
    deny_switches::V1_SWITCHES.map(|name| switches.contains(name))
}

/// The first-version update carrying the same delta and switches as
/// `update`. Fails with [`IotaError::UnsupportedFeature`] if `update` names a
/// switch the first version has no field for.
pub fn transaction_deny_rules_update_to_v1(
    update: TransactionDenyRulesUpdateV2,
) -> IotaResult<TransactionDenyRulesUpdate> {
    check_v1_switches(&update.switches)?;
    Ok(transaction_deny_rules_update_to_v1_lossy(update))
}

/// The first-version update carrying the same delta as `update`, and those of
/// its switches the first version has fields for.
pub fn transaction_deny_rules_update_to_v1_lossy(
    update: TransactionDenyRulesUpdateV2,
) -> TransactionDenyRulesUpdate {
    let [
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
    ] = v1_switch_values(&update.switches);
    TransactionDenyRulesUpdate {
        epoch: update.epoch,
        round: update.round,
        added_addresses: update.added_addresses,
        removed_addresses: update.removed_addresses,
        added_objects: update.added_objects,
        removed_objects: update.removed_objects,
        added_packages: update.added_packages,
        removed_packages: update.removed_packages,
        package_publish_disabled,
        package_upgrade_disabled,
        shared_object_disabled,
        user_transaction_disabled,
        receiving_objects_disabled,
        move_authenticator_disabled,
        deny_rules_obj_initial_shared_version: update.deny_rules_obj_initial_shared_version,
    }
}

/// The switches in `switches` that a [`DenyRuleSet`] has no field for.
pub fn non_v1_deny_switches<'a>(
    switches: impl IntoIterator<Item = &'a String>,
) -> impl Iterator<Item = &'a String> {
    switches
        .into_iter()
        .filter(|name| !deny_switches::V1_SWITCHES.contains(&name.as_str()))
}

fn check_v1_switches(switches: &BTreeSet<String>) -> IotaResult {
    match non_v1_deny_switches(switches).next() {
        Some(switch) => Err(IotaError::UnsupportedFeature {
            error: format!("a DenyRuleSet has no field for the switch {switch:?}"),
        }),
        None => Ok(()),
    }
}

impl DenyRuleConfig for DenyRuleSet {
    fn is_address_denied(&self, address: &Address) -> bool {
        self.denied_addresses.contains(address)
    }

    fn is_object_denied(&self, id: &ObjectId) -> bool {
        self.denied_objects.contains(id)
    }

    fn is_package_denied(&self, id: &ObjectId) -> bool {
        self.denied_packages.contains(id)
    }

    fn has_denied_addresses(&self) -> bool {
        !self.denied_addresses.is_empty()
    }

    fn has_denied_objects(&self) -> bool {
        !self.denied_objects.is_empty()
    }

    fn has_denied_packages(&self) -> bool {
        !self.denied_packages.is_empty()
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
        false
    }

    fn builtin_authenticator_disabled(&self) -> bool {
        false
    }
}

impl DenyRuleConfig for DenyRuleSetKind {
    fn is_address_denied(&self, address: &Address) -> bool {
        self.denied_addresses().contains(address)
    }

    fn is_object_denied(&self, id: &ObjectId) -> bool {
        self.denied_objects().contains(id)
    }

    fn is_package_denied(&self, id: &ObjectId) -> bool {
        self.denied_packages().contains(id)
    }

    fn has_denied_addresses(&self) -> bool {
        !self.denied_addresses().is_empty()
    }

    fn has_denied_objects(&self) -> bool {
        !self.denied_objects().is_empty()
    }

    fn has_denied_packages(&self) -> bool {
        !self.denied_packages().is_empty()
    }

    fn package_publish_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::PACKAGE_PUBLISH_DISABLED)
    }

    fn package_upgrade_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::PACKAGE_UPGRADE_DISABLED)
    }

    fn shared_object_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::SHARED_OBJECT_DISABLED)
    }

    fn user_transaction_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::USER_TRANSACTION_DISABLED)
    }

    fn receiving_objects_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::RECEIVING_OBJECTS_DISABLED)
    }

    fn move_authenticator_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::MOVE_AUTHENTICATOR_DISABLED)
    }

    fn claim_account_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::CLAIM_ACCOUNT_DISABLED)
    }

    fn builtin_authenticator_disabled(&self) -> bool {
        self.switches()
            .contains(deny_switches::BUILTIN_AUTHENTICATOR_DISABLED)
    }
}

#[cfg(test)]
mod tests {
    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::{
        Address, DenyRuleSet, DenyRuleSetKind, LatestDenyRuleSet, ObjectId,
        TransactionDenyRulesUpdateV2, deny_switches,
    };

    use crate::deny_rule_governance::{
        DenyRuleConfig, deny_rule_set_to_v1, deny_rule_set_to_v1_lossy,
        find_unsupported_deny_switch, non_v1_deny_switches, supported_deny_switches,
        transaction_deny_rules_update_to_v1, transaction_deny_rules_update_to_v1_lossy,
    };

    fn sample_rule_set() -> DenyRuleSet {
        DenyRuleSet {
            denied_addresses: [Address::new([1u8; 32]), Address::new([2u8; 32])]
                .into_iter()
                .collect(),
            denied_objects: [ObjectId::new([3u8; 32])].into_iter().collect(),
            denied_packages: [ObjectId::new([4u8; 32])].into_iter().collect(),
            package_publish_disabled: true,
            package_upgrade_disabled: false,
            shared_object_disabled: true,
            user_transaction_disabled: false,
            receiving_objects_disabled: true,
            move_authenticator_disabled: false,
        }
    }

    #[test]
    fn deny_rule_config_reflects_set_contents() {
        let rules = sample_rule_set();

        assert!(rules.is_address_denied(&Address::new([1u8; 32])));
        assert!(!rules.is_address_denied(&Address::new([9u8; 32])));
        assert!(rules.is_object_denied(&ObjectId::new([3u8; 32])));
        assert!(!rules.is_object_denied(&ObjectId::new([9u8; 32])));
        assert!(rules.is_package_denied(&ObjectId::new([4u8; 32])));
        assert!(!rules.is_package_denied(&ObjectId::new([9u8; 32])));

        assert!(rules.has_denied_addresses());
        assert!(rules.has_denied_objects());
        assert!(rules.has_denied_packages());

        assert!(rules.package_publish_disabled());
        assert!(!rules.package_upgrade_disabled());
        assert!(rules.shared_object_disabled());
        assert!(!rules.user_transaction_disabled());
        assert!(rules.receiving_objects_disabled());
        assert!(!rules.move_authenticator_disabled());
        assert!(!rules.claim_account_disabled());
        assert!(!rules.builtin_authenticator_disabled());
    }

    /// A rule set converted to the second version reports the same switches,
    /// and the two new ones off.
    #[test]
    fn deny_rule_set_v2_reports_the_switches_it_names() {
        let v1 = sample_rule_set();
        let v2 = DenyRuleSetKind::from(v1.clone());
        assert_eq!(v2.package_publish_disabled(), v1.package_publish_disabled());
        assert_eq!(v2.package_upgrade_disabled(), v1.package_upgrade_disabled());
        assert_eq!(v2.shared_object_disabled(), v1.shared_object_disabled());
        assert_eq!(
            v2.user_transaction_disabled(),
            v1.user_transaction_disabled()
        );
        assert_eq!(
            v2.receiving_objects_disabled(),
            v1.receiving_objects_disabled()
        );
        assert_eq!(
            v2.move_authenticator_disabled(),
            v1.move_authenticator_disabled()
        );
        assert!(!v2.claim_account_disabled());
        assert!(!v2.builtin_authenticator_disabled());

        let mut latest = v2.into_latest();
        latest
            .switches
            .insert(deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned());
        latest
            .switches
            .insert(deny_switches::BUILTIN_AUTHENTICATOR_DISABLED.to_owned());
        let v2 = DenyRuleSetKind::from(latest);
        assert!(v2.claim_account_disabled());
        assert!(v2.builtin_authenticator_disabled());
        assert!(v2.is_address_denied(&Address::new([1u8; 32])));
    }

    /// A [`DenyRuleSet`] goes through [`DenyRuleSetKind`] and back unchanged.
    /// A set naming a switch the first version has no field for does not
    /// convert back, except by leaving that switch out.
    #[test]
    fn deny_rule_set_converts_back_from_v2() {
        let v1 = sample_rule_set();
        assert_eq!(deny_rule_set_to_v1(v1.clone().into()), Ok(v1.clone()));
        for (i, name) in deny_switches::V1_SWITCHES.into_iter().enumerate() {
            let mut v2 = LatestDenyRuleSet::default();
            v2.switches.insert(name.to_owned());
            let switches = deny_rule_set_to_v1(v2.into()).unwrap();
            let on = [
                switches.package_publish_disabled,
                switches.package_upgrade_disabled,
                switches.shared_object_disabled,
                switches.user_transaction_disabled,
                switches.receiving_objects_disabled,
                switches.move_authenticator_disabled,
            ];
            assert_eq!(on.iter().filter(|on| **on).count(), 1, "{name}");
            assert!(on[i], "{name}");
        }

        let mut v2 = DenyRuleSetKind::from(v1.clone()).into_latest();
        v2.switches
            .insert(deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned());
        let v2 = DenyRuleSetKind::from(v2);
        assert_eq!(
            non_v1_deny_switches(v2.switches()).collect::<Vec<_>>(),
            [deny_switches::CLAIM_ACCOUNT_DISABLED]
        );
        assert!(matches!(
            deny_rule_set_to_v1(v2.clone()),
            Err(crate::error::IotaError::UnsupportedFeature { error })
                if error.contains(deny_switches::CLAIM_ACCOUNT_DISABLED)
        ));
        assert_eq!(deny_rule_set_to_v1_lossy(v2), v1);
    }

    /// An update naming a switch the first version has no field for does not
    /// convert to a first-version update, except by leaving that switch out;
    /// the delta is kept either way.
    #[test]
    fn transaction_deny_rules_update_converts_back_from_v2() {
        let update = TransactionDenyRulesUpdateV2 {
            epoch: 1,
            round: 42,
            added_addresses: [Address::new([1u8; 32])].into(),
            removed_addresses: Default::default(),
            added_objects: Default::default(),
            removed_objects: [ObjectId::new([2u8; 32])].into(),
            added_packages: Default::default(),
            removed_packages: Default::default(),
            switches: [
                deny_switches::USER_TRANSACTION_DISABLED,
                deny_switches::CLAIM_ACCOUNT_DISABLED,
            ]
            .map(String::from)
            .into(),
            deny_rules_obj_initial_shared_version: 7.into(),
        };
        assert!(matches!(
            transaction_deny_rules_update_to_v1(update.clone()),
            Err(crate::error::IotaError::UnsupportedFeature { error })
                if error.contains(deny_switches::CLAIM_ACCOUNT_DISABLED)
        ));

        let v1 = transaction_deny_rules_update_to_v1_lossy(update.clone());
        assert_eq!(v1.added_addresses, update.added_addresses);
        assert_eq!(v1.removed_objects, update.removed_objects);
        assert!(v1.user_transaction_disabled);
        assert!(!v1.package_publish_disabled);
        assert_eq!(
            v1.deny_rules_obj_initial_shared_version,
            update.deny_rules_obj_initial_shared_version
        );

        let mut update = update;
        update
            .switches
            .remove(deny_switches::CLAIM_ACCOUNT_DISABLED);
        assert_eq!(transaction_deny_rules_update_to_v1(update), Ok(v1));
    }

    /// The protocol version decides which switch names are accepted.
    #[test]
    fn supported_deny_switches_follow_the_protocol_flag() {
        let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
        config.set_enable_pcool_flow_for_testing(true);
        let claim = deny_switches::CLAIM_ACCOUNT_DISABLED.to_owned();
        let user = deny_switches::USER_TRANSACTION_DISABLED.to_owned();
        let unknown = "no_such_switch".to_owned();

        config.set_transaction_deny_rules_v2_for_testing(false);
        assert_eq!(
            supported_deny_switches(&config),
            &deny_switches::V1_SWITCHES
        );
        assert_eq!(find_unsupported_deny_switch([&user], &config), None);
        assert_eq!(
            find_unsupported_deny_switch([&user, &claim], &config),
            Some(&claim)
        );

        config.set_transaction_deny_rules_v2_for_testing(true);
        assert_eq!(find_unsupported_deny_switch([&user, &claim], &config), None);
        assert_eq!(
            find_unsupported_deny_switch([&claim, &unknown], &config),
            Some(&unknown)
        );
    }

    /// An empty set denies nothing.
    #[test]
    fn empty_deny_rule_set_denies_nothing() {
        let rules = DenyRuleSet::default();
        assert!(!rules.is_address_denied(&Address::new([1u8; 32])));
        assert!(!rules.is_object_denied(&ObjectId::new([1u8; 32])));
        assert!(!rules.has_denied_addresses());
        assert!(!rules.has_denied_objects());
        assert!(!rules.has_denied_packages());
        assert!(!rules.user_transaction_disabled());
    }
}
