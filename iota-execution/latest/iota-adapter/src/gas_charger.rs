// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

pub use checked::*;

#[iota_macros::with_checked_arithmetic]
pub mod checked {
    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::{
        GasCostSummary, ObjectData, ObjectId, ObjectReference, TransactionDigest,
    };
    use iota_types::{
        deny_list_v1::CONFIG_SETTING_DYNAMIC_FIELD_SIZE_FOR_GAS,
        error::{ExecutionError, ExecutionErrorKind},
        gas::{IotaGasStatus, deduct_gas},
        gas_model::{tables::GasStatus, units_types::Gas},
        object::MoveStructExt,
    };
    use tracing::trace;

    use crate::{iota_types::gas::IotaGasStatusAPI, temporary_store::TemporaryStore};

    /// Tracks all gas operations for a single transaction.
    /// This is the main entry point for gas accounting.
    /// All the information about gas is stored in this object.
    /// The objective here is two-fold:
    /// 1- Isolate al version info into a single entry point. This file and the
    /// other gas related files are the only one that check for gas
    /// version. 2- Isolate all gas accounting into a single implementation.
    /// Gas objects are not passed around, and they are retrieved from
    /// this instance.
    #[derive(Debug)]
    pub struct GasCharger {
        tx_digest: TransactionDigest,
        #[expect(unused)]
        gas_model_version: u64,
        gas_coins: Vec<ObjectReference>,
        // this is the first gas coin in `gas_coins` and the one that all others will
        // be smashed into. It can be None for system transactions when `gas_coins` is empty.
        smashed_gas_coin: Option<ObjectId>,
        gas_status: IotaGasStatus,
    }

    impl GasCharger {
        pub fn new(
            tx_digest: TransactionDigest,
            gas_coins: Vec<ObjectReference>,
            gas_status: IotaGasStatus,
            protocol_config: &ProtocolConfig,
        ) -> Self {
            let gas_model_version = protocol_config.gas_model_version();
            Self {
                tx_digest,
                gas_model_version,
                gas_coins,
                smashed_gas_coin: None,
                gas_status,
            }
        }

        pub fn new_unmetered(tx_digest: TransactionDigest) -> Self {
            Self {
                tx_digest,
                gas_model_version: 1, // pick any of the latest, it should not matter
                gas_coins: vec![],
                smashed_gas_coin: None,
                gas_status: IotaGasStatus::new_unmetered(),
            }
        }

        // TODO: there is only one caller to this function that should not exist
        // otherwise.       Explore way to remove it.
        pub(crate) fn gas_coins(&self) -> &[ObjectReference] {
            &self.gas_coins
        }

        // Return the logical gas coin for this transactions or None if no gas coin was
        // present (system transactions).
        pub fn gas_coin(&self) -> Option<ObjectId> {
            self.smashed_gas_coin
        }

        pub fn gas_budget(&self) -> u64 {
            self.gas_status.gas_budget()
        }

        pub fn unmetered_storage_rebate(&self) -> u64 {
            self.gas_status.unmetered_storage_rebate()
        }

        pub fn no_charges(&self) -> bool {
            self.gas_status.gas_used() == 0
                && self.gas_status.storage_rebate() == 0
                && self.gas_status.storage_gas_units() == 0
        }

        pub fn is_unmetered(&self) -> bool {
            self.gas_status.is_unmetered()
        }

        pub fn move_gas_status(&self) -> &GasStatus {
            self.gas_status.move_gas_status()
        }

        pub fn move_gas_status_mut(&mut self) -> &mut GasStatus {
            self.gas_status.move_gas_status_mut()
        }

        pub fn into_gas_status(self) -> IotaGasStatus {
            self.gas_status
        }

        /// Runs `f` with the gas left lowered to what `gas_budget` buys, when
        /// given and that is not more, and gives the rest back once `f`
        /// returns. Gas `f` uses stays used. Returns the result of `f` and
        /// whether `gas_budget` bounded the gas `f` could use, also when it
        /// buys exactly the gas left: then running out of gas in `f` means
        /// running out of `gas_budget`, which more gas left would not change.
        pub fn with_gas_limit<T>(
            &mut self,
            gas_budget: Option<u64>,
            f: impl FnOnce(&mut Self) -> T,
        ) -> (T, bool) {
            let Some(gas_budget) = gas_budget else {
                return (f(self), false);
            };
            let taken = self.move_gas_status_mut().limit_gas_left(gas_budget);
            let result = f(self);
            if let Some(taken) = taken {
                self.move_gas_status_mut().add_gas_left(taken);
            }
            (result, taken.is_some())
        }

        pub fn summary(&self) -> GasCostSummary {
            self.gas_status.summary()
        }

        /// Sets the first gas coin as the transaction's gas coin without merging
        /// the other gas coins into it, for a transaction that charges nobody.
        /// After this call, `gas_coin` returns its id, so the effects name it
        /// as the gas object.
        pub(crate) fn set_gas_coin_without_smashing(&mut self) {
            self.smashed_gas_coin = self
                .gas_coins
                .first()
                .map(|gas_coin| gas_coin.object_id)
                .filter(|gas_coin_id| *gas_coin_id != ObjectId::ZERO);
        }

        // This function is called when the transaction is about to be executed.
        // It will smash all gas coins into a single one and set the logical gas coin
        // to be the first one in the list.
        // After this call, `gas_coin` will return it id of the gas coin.
        // This function panics if errors are found while operation on the gas coins.
        // Transaction and certificate input checks must have insured that all gas coins
        // are correct.
        pub fn smash_gas(&mut self, temporary_store: &mut TemporaryStore<'_>) {
            let gas_coin_count = self.gas_coins.len();
            if gas_coin_count == 0
                || (gas_coin_count == 1 && self.gas_coins[0].object_id == ObjectId::ZERO)
            {
                return; // self.smashed_gas_coin is None
            }
            // set the first coin to be the transaction only gas coin.
            // All others will be smashed into this one.
            let gas_coin_id = self.gas_coins[0].object_id;
            self.smashed_gas_coin = Some(gas_coin_id);
            if gas_coin_count == 1 {
                return;
            }

            // sum the value of all gas coins
            let new_balance = self
                .gas_coins
                .iter()
                .map(|obj_ref| {
                    let obj = temporary_store.objects().get(&obj_ref.object_id).unwrap();
                    let ObjectData::Struct(move_obj) = &obj.data else {
                        return Err(ExecutionError::invariant_violation(
                            "Provided non-gas coin object as input for gas!",
                        ));
                    };
                    if !move_obj.struct_tag().is_gas_coin() {
                        return Err(ExecutionError::invariant_violation(
                            "Provided non-gas coin object as input for gas!",
                        ));
                    }
                    Ok(move_obj.get_coin_value_unchecked())
                })
                .collect::<Result<Vec<u64>, ExecutionError>>()
                // transaction and certificate input checks must have insured that all gas coins
                // are valid
                .unwrap_or_else(|_| {
                    panic!(
                        "Invariant violation: non-gas coin object as input for gas in txn {}",
                        self.tx_digest
                    )
                })
                .iter()
                .sum();
            let mut primary_gas_object = temporary_store
                .objects()
                .get(&gas_coin_id)
                // unwrap should be safe because we checked that this exists in `self.objects()`
                // above
                .unwrap_or_else(|| {
                    panic!(
                        "Invariant violation: gas coin not found in store in txn {}",
                        self.tx_digest
                    )
                })
                .clone();
            // delete all gas objects except the primary_gas_object
            for gas_coin in &self.gas_coins[1..] {
                debug_assert_ne!(gas_coin.object_id, primary_gas_object.id());
                temporary_store.delete_input_object(&gas_coin.object_id);
            }
            primary_gas_object
                .data
                .as_opt_mut_struct()
                // unwrap should be safe because we checked that the primary gas object was a coin
                // object above.
                .unwrap_or_else(|| {
                    panic!(
                        "Invariant violation: invalid coin object in txn {}",
                        self.tx_digest
                    )
                })
                .set_coin_value_unchecked(new_balance);
            temporary_store.mutate_input_object(primary_gas_object);
        }

        // Gas charging operations
        //

        pub fn track_storage_mutation(
            &mut self,
            object_id: ObjectId,
            new_size: usize,
            storage_rebate: u64,
        ) -> u64 {
            self.gas_status
                .track_storage_mutation(object_id, new_size, storage_rebate)
        }

        pub fn reset_storage_cost_and_rebate(&mut self) {
            self.gas_status.reset_storage_cost_and_rebate();
        }

        pub fn charge_publish_package(&mut self, size: usize) -> Result<(), ExecutionError> {
            self.gas_status.charge_publish_package(size)
        }

        pub fn charge_upgrade_package(&mut self, size: usize) -> Result<(), ExecutionError> {
            self.gas_status.charge_publish_package(size)
        }

        /// Charges `units` gas units of computation on top of the gas used.
        /// When the gas left does not cover them, all of it is used and the
        /// charge fails with `InsufficientGas`.
        pub fn charge_computation_units(&mut self, units: u64) -> Result<(), ExecutionError> {
            self.move_gas_status_mut()
                .deduct_gas(Gas::new(units).to_unit())
                .map_err(|_| ExecutionErrorKind::InsufficientGas.into())
        }

        pub fn charge_input_objects(
            &mut self,
            temporary_store: &TemporaryStore<'_>,
        ) -> Result<(), ExecutionError> {
            let objects = temporary_store.objects();
            // TODO: Charge input object count.
            let _object_count = objects.len();
            // Charge bytes read
            let total_size = temporary_store
                .objects()
                .iter()
                // don't charge for loading IOTA Framework or Move stdlib
                .filter(|(id, _)| !id.is_system_package())
                .map(|(_, obj)| obj.object_size_for_gas_metering())
                .sum();
            self.gas_status.charge_storage_read(total_size)
        }

        pub fn charge_coin_transfers(
            &mut self,
            protocol_config: &ProtocolConfig,
            num_non_gas_coin_owners: u64,
        ) -> Result<(), ExecutionError> {
            // times two for the global pause and per-address settings
            // this "overcharges" slightly since it does not check the global pause for each
            // owner but rather each coin type.
            let bytes_read_per_owner = CONFIG_SETTING_DYNAMIC_FIELD_SIZE_FOR_GAS;
            // associate the cost with dynamic field access so that it will increase if/when
            // this cost increases
            let cost_per_byte =
                protocol_config.dynamic_field_borrow_child_object_type_cost_per_byte() as usize;
            let cost_per_owner = bytes_read_per_owner * cost_per_byte;
            let owner_cost = cost_per_owner * (num_non_gas_coin_owners as usize);
            self.gas_status.charge_storage_read(owner_cost)
        }

        /// Resets any mutations, deletions, and events recorded in the store,
        /// as well as any storage costs and rebates, then Re-runs gas
        /// smashing. Effects on store are now as if we were about to begin
        /// execution
        pub fn reset(&mut self, temporary_store: &mut TemporaryStore<'_>) {
            temporary_store.drop_writes();
            self.gas_status.reset_storage_cost_and_rebate();
            self.smash_gas(temporary_store);
        }

        /// Entry point for gas charging.
        /// 1. Compute tx storage gas costs and tx storage rebates, update storage_rebate field of
        /// mutated objects
        /// 2. Deduct computation gas costs and storage costs, credit storage rebates.
        /// The happy path of this function follows (1) + (2) and is fairly
        /// simple. Most of the complexity is in the unhappy paths:
        /// - if execution aborted before calling this function, we have to dump all writes +
        ///   re-smash gas, then charge for storage
        /// - if we run out of gas while charging for storage, we have to dump all writes + re-smash
        ///   gas, then charge for storage again
        pub fn charge_gas<T>(
            &mut self,
            temporary_store: &mut TemporaryStore<'_>,
            execution_result: &mut Result<T, ExecutionError>,
        ) -> GasCostSummary {
            // at this point, we have done *all* charging for computation,
            // but have not yet set the storage rebate or storage gas units
            debug_assert!(self.gas_status.storage_rebate() == 0);
            debug_assert!(self.gas_status.storage_gas_units() == 0);

            if self.smashed_gas_coin.is_some() {
                // bucketize computation cost
                if let Err(err) = self.gas_status.bucketize_computation() {
                    if execution_result.is_ok() {
                        *execution_result = Err(err);
                    }
                }

                // On error we need to dump writes, deletes, etc before charging storage gas
                if execution_result.is_err() {
                    self.reset(temporary_store);
                }
            }

            // compute and collect storage charges
            temporary_store.ensure_active_inputs_mutated();
            temporary_store.collect_storage_and_rebate(self);

            if self.smashed_gas_coin.is_some() {
                #[skip_checked_arithmetic]
                trace!(target: "replay_gas_info", "Gas smashing has occurred for this transaction");
            }

            // system transactions (None smashed_gas_coin)  do not have gas and so do not
            // charge for storage, however they track storage values to check
            // for conservation rules
            if let Some(gas_object_id) = self.smashed_gas_coin {
                self.handle_storage_and_rebate(temporary_store, execution_result);

                let cost_summary = self.gas_status.summary();
                let gas_used = cost_summary.net_gas_usage();

                let mut gas_object = temporary_store.read_object(&gas_object_id).unwrap().clone();
                deduct_gas(&mut gas_object, gas_used);
                #[skip_checked_arithmetic]
                trace!(gas_used, gas_obj_id =? gas_object.id(), gas_obj_ver =? gas_object.version(), "Updated gas object");

                temporary_store.mutate_input_object(gas_object);
                cost_summary
            } else {
                GasCostSummary::default()
            }
        }

        fn handle_storage_and_rebate<T>(
            &mut self,
            temporary_store: &mut TemporaryStore<'_>,
            execution_result: &mut Result<T, ExecutionError>,
        ) {
            if let Err(err) = self.gas_status.charge_storage_and_rebate() {
                // we run out of gas charging storage, reset and try charging for storage again.
                // Input objects are touched and so they have a storage cost
                self.reset(temporary_store);
                temporary_store.ensure_active_inputs_mutated();
                temporary_store.collect_storage_and_rebate(self);
                if let Err(err) = self.gas_status.charge_storage_and_rebate() {
                    // we run out of gas attempting to charge for the input objects exclusively,
                    // deal with this edge case by not charging for storage
                    self.reset(temporary_store);
                    self.gas_status.adjust_computation_on_out_of_gas();
                    temporary_store.ensure_active_inputs_mutated();
                    temporary_store.collect_rebate(self);
                    if execution_result.is_ok() {
                        *execution_result = Err(err);
                    }
                } else if execution_result.is_ok() {
                    *execution_result = Err(err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use iota_protocol_config::ProtocolConfig;
    use iota_sdk_types::TransactionDigest;
    use iota_types::{error::ExecutionErrorKind, gas::IotaGasStatus, gas_model::units_types::Gas};
    use move_binary_format::errors::PartialVMResult;
    use move_core_types::{gas_algebra::InternalGas, vm_status::StatusCode};

    use super::GasCharger;

    const GAS_PRICE: u64 = 1000;

    /// A metered charger with `units` gas units left at [`GAS_PRICE`].
    fn gas_charger(units: u64) -> GasCharger {
        let config = ProtocolConfig::get_for_max_version_UNSAFE();
        let gas_status = IotaGasStatus::new(units * GAS_PRICE, GAS_PRICE, GAS_PRICE, &config)
            .expect("the reference gas price is within the gas price bounds");
        GasCharger::new(TransactionDigest::ZERO, vec![], gas_status, &config)
    }

    /// Charges `units` gas units.
    fn charge(gas_charger: &mut GasCharger, units: u64) -> PartialVMResult<()> {
        let gas: InternalGas = Gas::new(units).to_unit();
        gas_charger.move_gas_status_mut().deduct_gas(gas)
    }

    fn remaining_gas(gas_charger: &GasCharger) -> Gas {
        gas_charger.move_gas_status().remaining_gas()
    }

    /// Without a budget, `f` runs on all the gas left, and the gas is not
    /// reported as bounded.
    #[test]
    fn with_gas_limit_runs_on_all_the_gas_left_without_a_budget() {
        let mut gas_charger = gas_charger(100);

        let (seen, bounded) = gas_charger.with_gas_limit(None, |gas_charger| {
            let seen = remaining_gas(gas_charger);
            charge(gas_charger, 10).expect("100 gas units cover 10");
            seen
        });

        assert_eq!(seen, Gas::new(100));
        assert!(!bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(90));
    }

    /// With a budget below the gas left, `f` runs on what the budget buys, and
    /// the rest is there again once it returns, less what `f` used.
    #[test]
    fn with_gas_limit_runs_on_a_budget_below_the_gas_left_and_gives_the_rest_back() {
        let mut gas_charger = gas_charger(100);

        let (seen, bounded) = gas_charger.with_gas_limit(Some(30 * GAS_PRICE), |gas_charger| {
            let seen = remaining_gas(gas_charger);
            charge(gas_charger, 10).expect("the limit covers 10 gas units");
            seen
        });

        assert_eq!(seen, Gas::new(30));
        assert!(bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(90));
        assert_eq!(gas_charger.move_gas_status().gas_used_pre_gas_price(), 10);
    }

    /// A budget that buys exactly the gas left bounds the gas `f` can use, as
    /// a smaller one does, so the gas is reported as bounded.
    #[test]
    fn with_gas_limit_reports_a_budget_that_buys_exactly_the_gas_left_as_bounding() {
        let mut gas_charger = gas_charger(100);

        let (seen, bounded) = gas_charger.with_gas_limit(Some(100 * GAS_PRICE), |gas_charger| {
            remaining_gas(gas_charger)
        });

        assert_eq!(seen, Gas::new(100));
        assert!(bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(100));
    }

    /// A budget that buys more than the gas left leaves the gas left as it is,
    /// so the gas is not reported as bounded.
    #[test]
    fn with_gas_limit_ignores_a_budget_that_buys_more_than_the_gas_left() {
        let mut gas_charger = gas_charger(100);

        let (seen, bounded) = gas_charger.with_gas_limit(Some(101 * GAS_PRICE), |gas_charger| {
            remaining_gas(gas_charger)
        });

        assert_eq!(seen, Gas::new(100));
        assert!(!bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(100));
    }

    /// When `f` runs out of the budget, the whole budget is used and the rest
    /// is there again, though it would have covered the charge.
    #[test]
    fn with_gas_limit_uses_the_whole_budget_when_f_runs_out_of_it() {
        let mut gas_charger = gas_charger(100);

        let (result, bounded) =
            gas_charger.with_gas_limit(Some(30 * GAS_PRICE), |gas_charger| charge(gas_charger, 31));

        let error = result.expect_err("a charge above the limit must fail");
        assert_eq!(error.major_status(), StatusCode::OUT_OF_GAS);
        assert!(bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(70));
        assert_eq!(gas_charger.move_gas_status().gas_used_pre_gas_price(), 30);
    }

    /// With a budget below one gas unit, `f` has no gas, and the gas left is
    /// all there again once it returns.
    #[test]
    fn with_gas_limit_leaves_no_gas_for_a_budget_below_one_gas_unit() {
        let mut gas_charger = gas_charger(100);

        let (result, bounded) =
            gas_charger.with_gas_limit(Some(GAS_PRICE - 1), |gas_charger| charge(gas_charger, 1));

        let error = result.expect_err("no gas must be left under the limit");
        assert_eq!(error.major_status(), StatusCode::OUT_OF_GAS);
        assert!(bounded);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(100));
    }

    /// Computation units charged on their own add to the gas used, and a
    /// charge above the gas left uses all of it and fails.
    #[test]
    fn charge_computation_units_adds_to_the_gas_used_up_to_the_gas_left() {
        let mut gas_charger = gas_charger(100);
        charge(&mut gas_charger, 10).expect("100 gas units cover 10");

        gas_charger
            .charge_computation_units(30)
            .expect("90 gas units left cover 30");
        assert_eq!(gas_charger.move_gas_status().gas_used_pre_gas_price(), 40);

        let error = gas_charger
            .charge_computation_units(61)
            .expect_err("60 gas units left cannot cover 61");
        assert_eq!(error.kind(), &ExecutionErrorKind::InsufficientGas);
        assert_eq!(remaining_gas(&gas_charger), Gas::new(0));
        assert_eq!(gas_charger.move_gas_status().gas_used_pre_gas_price(), 100);
    }

    /// An unmetered charger is not limited, so the gas is not reported as
    /// bounded, not even by a budget of zero.
    #[test]
    fn with_gas_limit_does_not_bound_an_unmetered_charger() {
        let mut gas_charger = GasCharger::new_unmetered(TransactionDigest::ZERO);

        let (result, bounded) =
            gas_charger.with_gas_limit(Some(0), |gas_charger| charge(gas_charger, 10));

        result.expect("an unmetered charger charges nothing");
        assert!(!bounded);
    }
}
