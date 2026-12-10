// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{cmp::max, collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use cached::{SizedCache, proc_macro::cached};
use iota_core::authority::AuthorityState;
use iota_json_rpc_api::{
    GovernanceReadApiOpenRpc, GovernanceReadApiServer, JsonRpcMetrics, QUERY_MAX_RESULT_LIMIT,
    error_object_from_rpc,
};
use iota_json_rpc_types::{
    DelegatedStake, DelegatedTimelockedStake, IotaCommittee,
    IotaSystemStateSummary as IotaSystemStateSummarySchema,
    IotaSystemStateSummaryV1 as IotaSystemStateSummaryV1Schema, Stake, StakeStatus,
    TimelockedStake, ValidatorApy, ValidatorApys,
};
use iota_metrics::{spawn_monitored_blocking, spawn_monitored_task};
use iota_open_rpc::Module;
use iota_sdk_move_types::{
    iota_framework::{dynamic_field::Field, object::ID},
    iota_system::{
        staking_pool::{PoolTokenExchangeRate, StakedIota},
        timelocked_staking::TimelockedStakedIota,
        validator_wrapper::Validator,
    },
};
use iota_sdk_types::{Address, ObjectId};
use iota_types::{
    committee::EpochId,
    error::{IotaError, UserInputError},
    iota_serde::BigInt,
    iota_system_state::{
        IotaSystemState, IotaSystemStateTrait,
        iota_system_state_summary::{
            IotaSystemStateSummary, IotaSystemStateSummaryV1, IotaSystemStateSummaryV2,
        },
        validator_summary_from_wrapper,
    },
    object::{Object, ObjectRead},
};
use itertools::Itertools;
use jsonrpsee::{RpcModule, core::RpcResult};
use serde::de::DeserializeOwned;
use statrs::statistics::{Data, Median};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{info, instrument, warn};

use crate::{
    IotaRpcModule, ObjectProvider,
    authority_state::StateRead,
    error::{Error, IotaRpcInputError, RpcInterimResult},
    logger::FutureWithTracing as _,
};

type ValidatorTable = (Address, ObjectId, ObjectId, u64, bool);

/// Maximum number of stake reads that run at once. Each one reads every object
/// the address owns on a thread of the shared blocking pool.
const MAX_CONCURRENT_STAKE_READS: usize = 8;

#[derive(Clone)]
pub struct GovernanceReadApi {
    state: Arc<dyn StateRead>,
    pub metrics: Arc<JsonRpcMetrics>,
    stake_read_permits: Arc<Semaphore>,
}

impl GovernanceReadApi {
    pub fn new(state: Arc<AuthorityState>, metrics: Arc<JsonRpcMetrics>) -> Self {
        Self {
            state,
            metrics,
            stake_read_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_STAKE_READS)),
        }
    }

    /// The latest system state summary, reporting the validator count limits
    /// and stake thresholds that the protocol config enforces.
    fn latest_system_state_summary(&self) -> Result<IotaSystemStateSummary, Error> {
        let mut summary = self
            .state
            .get_system_state()?
            .into_iota_system_state_summary();
        summary
            .apply_protocol_config_validator_parameters(self.state.get_chain_identifier()?.chain());
        Ok(summary)
    }

    /// Waits until fewer than [`MAX_CONCURRENT_STAKE_READS`] stake reads run.
    async fn acquire_stake_read_permit(&self) -> Result<OwnedSemaphorePermit, Error> {
        self.stake_read_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| Error::Internal(e.into()))
    }

    async fn get_staked_iota(&self, owner: Address) -> Result<Vec<StakedIota>, Error> {
        let state = self.state.clone();
        let permit = self.acquire_stake_read_permit().await?;
        let result = spawn_monitored_blocking!(move || {
            let _permit = permit;
            state.get_staked_iota(owner)
        })
        .await??;

        self.metrics
            .get_stake_iota_result_size
            .observe(result.len() as f64);
        self.metrics
            .get_stake_iota_result_size_total
            .inc_by(result.len() as u64);
        Ok(result)
    }

    async fn get_timelocked_staked_iota(
        &self,
        owner: Address,
    ) -> Result<Vec<TimelockedStakedIota>, Error> {
        let state = self.state.clone();
        let permit = self.acquire_stake_read_permit().await?;
        let result = spawn_monitored_blocking!(move || {
            let _permit = permit;
            state.get_timelocked_staked_iota(owner)
        })
        .await??;

        self.metrics
            .get_stake_iota_result_size
            .observe(result.len() as f64);
        self.metrics
            .get_stake_iota_result_size_total
            .inc_by(result.len() as u64);
        Ok(result)
    }

    async fn get_stakes_by_ids(
        &self,
        staked_iota_ids: Vec<ObjectId>,
    ) -> Result<Vec<DelegatedStake>, Error> {
        if staked_iota_ids.len() > *QUERY_MAX_RESULT_LIMIT {
            Err(IotaRpcInputError::SizeLimitExceeded(
                QUERY_MAX_RESULT_LIMIT.to_string(),
            ))?
        }
        let state = self.state.clone();
        let stakes_read = spawn_monitored_task!(async move {
            staked_iota_ids
                .iter()
                .map(|id| state.get_object_read(id))
                .collect::<Result<Vec<_>, _>>()
        })
        .await??;

        if stakes_read.is_empty() {
            return Ok(vec![]);
        }

        let stakes: Vec<(StakedIota, bool)> = self
            .stakes_with_status(stakes_read.into_iter())
            .await?
            .into_iter()
            .map(|(o, b)| StakedIota::try_from(&o).map(|stake| (stake, b)))
            .collect::<Result<_, _>>()?;

        self.get_delegated_stakes(stakes).await
    }

    async fn get_stakes(&self, owner: Address) -> Result<Vec<DelegatedStake>, Error> {
        let timer = self.metrics.get_stake_iota_latency.start_timer();
        let stakes = self.get_staked_iota(owner).await?;
        if stakes.is_empty() {
            return Ok(vec![]);
        }
        drop(timer);

        let _timer = self.metrics.get_delegated_iota_latency.start_timer();

        let self_clone = self.clone();
        spawn_monitored_task!(
            self_clone.get_delegated_stakes(stakes.into_iter().map(|s| (s, true)).collect())
        )
        .await?
    }

    async fn get_timelocked_stakes_by_ids(
        &self,
        timelocked_staked_iota_ids: Vec<ObjectId>,
    ) -> Result<Vec<DelegatedTimelockedStake>, Error> {
        if timelocked_staked_iota_ids.len() > *QUERY_MAX_RESULT_LIMIT {
            Err(IotaRpcInputError::SizeLimitExceeded(
                QUERY_MAX_RESULT_LIMIT.to_string(),
            ))?
        }
        let state = self.state.clone();
        let stakes_read = spawn_monitored_task!(async move {
            timelocked_staked_iota_ids
                .iter()
                .map(|id| state.get_object_read(id))
                .collect::<Result<Vec<_>, _>>()
        })
        .await??;

        if stakes_read.is_empty() {
            return Ok(vec![]);
        }

        let stakes: Vec<(TimelockedStakedIota, bool)> = self
            .stakes_with_status(stakes_read.into_iter())
            .await?
            .into_iter()
            .map(|(o, b)| TimelockedStakedIota::try_from(&o).map(|stake| (stake, b)))
            .collect::<Result<_, _>>()?;

        self.get_delegated_timelocked_stakes(stakes).await
    }

    async fn get_timelocked_stakes(
        &self,
        owner: Address,
    ) -> Result<Vec<DelegatedTimelockedStake>, Error> {
        let timer = self.metrics.get_stake_iota_latency.start_timer();
        let stakes = self.get_timelocked_staked_iota(owner).await?;
        if stakes.is_empty() {
            return Ok(vec![]);
        }
        drop(timer);

        let _timer = self.metrics.get_delegated_iota_latency.start_timer();

        let self_clone = self.clone();
        spawn_monitored_task!(
            self_clone
                .get_delegated_timelocked_stakes(stakes.into_iter().map(|s| (s, true)).collect())
        )
        .await?
    }

    async fn get_delegated_stakes(
        &self,
        stakes: Vec<(StakedIota, bool)>,
    ) -> Result<Vec<DelegatedStake>, Error> {
        let pools = stakes.into_iter().fold(
            BTreeMap::<_, Vec<_>>::new(),
            |mut pools, (stake, exists)| {
                pools
                    .entry(*stake.pool_id())
                    .or_default()
                    .push((stake, exists));
                pools
            },
        );

        let system_state = self.get_system_state()?;
        let system_state_summary = IotaSystemStateSummaryV2::try_from(
            system_state.clone().into_iota_system_state_summary(),
        )?;

        let rates = exchange_rates(&self.state, system_state_summary.epoch)
            .await?
            .into_iter()
            // Try to find for any candidate validator exchange rate
            .chain(candidate_validators_exchange_rate(&self.state)?)
            // Try to find for any pending validator exchange rate
            .chain(pending_validators_exchange_rate(&self.state)?)
            .map(|rates| (rates.pool_id, rates))
            .collect::<BTreeMap<_, _>>();

        let mut delegated_stakes = vec![];
        for (pool_id, stakes) in pools {
            // Rate table and rate can be null when the pool is not active
            let rate_table = rates.get(&pool_id).ok_or_else(|| {
                IotaRpcInputError::GenericNotFound(format!(
                    "Cannot find rates for staking pool {pool_id}"
                ))
            })?;
            let current_rate = rate_table.rates.first().map(|(_, rate)| rate);

            let mut delegations = vec![];
            for (stake, exists) in stakes {
                let status = stake_status(
                    system_state_summary.epoch,
                    stake.stake_activation_epoch(),
                    stake.principal(),
                    exists,
                    current_rate,
                    rate_table,
                );
                delegations.push(Stake {
                    staked_iota_id: *stake.id(),
                    // TODO: this might change when we implement warm up period.
                    stake_request_epoch: stake.stake_activation_epoch().saturating_sub(1),
                    stake_active_epoch: stake.stake_activation_epoch(),
                    principal: stake.principal(),
                    status,
                })
            }
            delegated_stakes.push(DelegatedStake {
                validator_address: rate_table.address,
                staking_pool: pool_id,
                stakes: delegations,
            })
        }
        Ok(delegated_stakes)
    }

    async fn get_delegated_timelocked_stakes(
        &self,
        stakes: Vec<(TimelockedStakedIota, bool)>,
    ) -> Result<Vec<DelegatedTimelockedStake>, Error> {
        let pools = stakes.into_iter().fold(
            BTreeMap::<_, Vec<_>>::new(),
            |mut pools, (stake, exists)| {
                pools
                    .entry(*stake.staked_iota.pool_id())
                    .or_default()
                    .push((stake, exists));
                pools
            },
        );

        let system_state = self.get_system_state()?;
        let system_state_summary = IotaSystemStateSummaryV2::try_from(
            system_state.clone().into_iota_system_state_summary(),
        )?;

        let rates = exchange_rates(&self.state, system_state_summary.epoch)
            .await?
            .into_iter()
            // Try to find for any candidate validator exchange rate
            .chain(candidate_validators_exchange_rate(&self.state)?)
            // Try to find for any pending validator exchange rate
            .chain(pending_validators_exchange_rate(&self.state)?)
            .map(|rates| (rates.pool_id, rates))
            .collect::<BTreeMap<_, _>>();

        let mut delegated_stakes = vec![];
        for (pool_id, stakes) in pools {
            // Rate table and rate can be null when the pool is not active
            let rate_table = rates.get(&pool_id).ok_or_else(|| {
                IotaRpcInputError::GenericNotFound(format!(
                    "Cannot find rates for staking pool {pool_id}"
                ))
            })?;
            let current_rate = rate_table.rates.first().map(|(_, rate)| rate);

            let mut delegations = vec![];
            for (stake, exists) in stakes {
                let status = stake_status(
                    system_state_summary.epoch,
                    stake.staked_iota.stake_activation_epoch(),
                    stake.staked_iota.principal(),
                    exists,
                    current_rate,
                    rate_table,
                );
                delegations.push(TimelockedStake {
                    timelocked_staked_iota_id: *stake.id(),
                    // TODO: this might change when we implement warm up period.
                    stake_request_epoch: stake
                        .staked_iota
                        .stake_activation_epoch()
                        .saturating_sub(1),
                    stake_active_epoch: stake.staked_iota.stake_activation_epoch(),
                    principal: stake.staked_iota.principal(),
                    status,
                    expiration_timestamp_ms: stake.expiration_timestamp_ms(),
                    label: stake
                        .label
                        .map(String::try_from)
                        .transpose()
                        .map_err(|err| IotaError::ObjectDeserialization {
                            error: format!("TimelockedStakedIota label is not UTF-8: {err}"),
                        })?,
                })
            }
            delegated_stakes.push(DelegatedTimelockedStake {
                validator_address: rate_table.address,
                staking_pool: pool_id,
                stakes: delegations,
            })
        }
        Ok(delegated_stakes)
    }

    async fn stakes_with_status(
        &self,
        iter: impl Iterator<Item = ObjectRead>,
    ) -> Result<Vec<(Object, bool)>, Error> {
        let mut stakes = vec![];

        for stake in iter {
            match stake {
                ObjectRead::Exists(_, o, _) => stakes.push((o, true)),
                ObjectRead::Deleted(object_ref) => {
                    let Some(o) = self
                        .state
                        .find_object_lt_or_eq_version(
                            &object_ref.object_id,
                            &object_ref.version.previous().unwrap(),
                        )
                        .await?
                    else {
                        Err(IotaRpcInputError::UserInput(
                            UserInputError::ObjectNotFound {
                                object_id: object_ref.object_id,
                                version: None,
                            },
                        ))?
                    };
                    stakes.push((o, false));
                }
                ObjectRead::NotExists(id) => Err(IotaRpcInputError::UserInput(
                    UserInputError::ObjectNotFound {
                        object_id: id,
                        version: None,
                    },
                ))?,
            }
        }

        Ok(stakes)
    }

    fn get_system_state(&self) -> Result<IotaSystemState, Error> {
        Ok(self.state.get_system_state()?)
    }
}

#[async_trait]
impl GovernanceReadApiServer for GovernanceReadApi {
    #[instrument(skip(self, staked_iota_ids), fields(staked_iota_ids = staked_iota_ids.iter().map(|id| id.to_string()).collect::<Vec<String>>().join(", ")))]
    async fn get_stakes_by_ids(
        &self,
        staked_iota_ids: Vec<ObjectId>,
    ) -> RpcResult<Vec<DelegatedStake>> {
        self.get_stakes_by_ids(staked_iota_ids).trace().await
    }

    #[instrument(skip(self, owner), fields(owner = %owner))]
    async fn get_stakes(&self, owner: Address) -> RpcResult<Vec<DelegatedStake>> {
        self.get_stakes(owner).trace().await
    }

    #[instrument(skip(self, timelocked_staked_iota_ids), fields(timelocked_staked_iota_ids = timelocked_staked_iota_ids.iter().map(|id| id.to_string()).collect::<Vec<String>>().join(", ")))]
    async fn get_timelocked_stakes_by_ids(
        &self,
        timelocked_staked_iota_ids: Vec<ObjectId>,
    ) -> RpcResult<Vec<DelegatedTimelockedStake>> {
        self.get_timelocked_stakes_by_ids(timelocked_staked_iota_ids)
            .trace()
            .await
    }

    #[instrument(skip(self, owner), fields(owner = %owner))]
    async fn get_timelocked_stakes(
        &self,
        owner: Address,
    ) -> RpcResult<Vec<DelegatedTimelockedStake>> {
        self.get_timelocked_stakes(owner).trace().await
    }

    #[instrument(skip(self))]
    async fn get_committee_info(&self, epoch: Option<BigInt<u64>>) -> RpcResult<IotaCommittee> {
        async move {
            self.state
                .get_or_latest_committee(epoch)
                .map(|committee| committee.into())
                .map_err(Error::from)
        }
        .trace()
        .await
    }

    #[instrument(skip(self))]
    async fn get_latest_iota_system_state_v2(&self) -> RpcResult<IotaSystemStateSummarySchema> {
        async move { Ok(self.latest_system_state_summary()?.try_into()?) }
            .trace()
            .await
    }

    #[instrument(skip(self))]
    async fn get_latest_iota_system_state(&self) -> RpcResult<IotaSystemStateSummaryV1Schema> {
        async move {
            Ok(IotaSystemStateSummaryV1::try_from(self.latest_system_state_summary()?)?.into())
        }
        .trace()
        .await
    }

    #[instrument(skip(self))]
    async fn get_reference_gas_price(&self) -> RpcResult<BigInt<u64>> {
        async move {
            let epoch_store = self.state.load_epoch_store_one_call_per_task();
            Ok(epoch_store.reference_gas_price().into())
        }
        .trace()
        .await
    }

    #[instrument(skip(self))]
    async fn get_validators_apy(&self) -> RpcResult<ValidatorApys> {
        info!("get_validator_apy");
        let system_state_summary = self.get_latest_iota_system_state().await?;

        let exchange_rate_table = exchange_rates(&self.state, system_state_summary.epoch)
            .await
            .map_err(|e| error_object_from_rpc(e.into()))?;

        let apys = calculate_apys(exchange_rate_table);

        Ok(ValidatorApys {
            apys,
            epoch: system_state_summary.epoch,
        })
    }
}

pub fn calculate_apys(exchange_rate_table: Vec<ValidatorExchangeRates>) -> Vec<ValidatorApy> {
    let mut apys = vec![];

    for rates in exchange_rate_table.into_iter().filter(|r| r.active) {
        let exchange_rates = rates.rates.iter().map(|(_, rate)| rate);

        let mean_apy = mean_apy_from_exchange_rates(exchange_rates);
        apys.push(ValidatorApy {
            address: rates.address,
            apy: mean_apy,
        });
    }
    apys
}

/// Calculate the APY using a 7-epoch moving average.
///
/// Returns the Mean by default, but falls back to the Median if outliers are
/// detected. Outliers are defined as any APY > `MAX_VALID_APY` (100%) or if the
/// trailing 8th epoch exchange rate is missing. This fallback protects against
/// skewed results caused by large staking events or the spikes seen after
/// missing exchange rates.
pub fn mean_apy_from_exchange_rates<'er>(
    exchange_rates: impl DoubleEndedIterator<Item = &'er PoolTokenExchangeRate> + Clone,
) -> f64 {
    // We set this value after observing the APY of validators in mainnet.
    const MAX_VALID_APY: f64 = 1.00;
    const SAMPLES: usize = 7;

    let rates = exchange_rates.clone().dropping(1);
    let rates_next = exchange_rates.dropping_back(1);

    let mut apys = rates
        .zip(rates_next)
        .take(SAMPLES + 1)
        .map(|(er, er_next)| calculate_apy(er, er_next))
        .collect::<Vec<_>>();

    // Return 0.0 if there is no data OR if any APY is negative
    if apys.is_empty() || apys.iter().any(|&apy| apy < 0.0) {
        return 0.0;
    }
    // If any single epoch has outliers (that is APY > MAX_VALID_APY or exchange
    // rate for epoch e-8 is missing), we switch to Median. Otherwise, we use
    // the standard Mean.
    let has_outlier = apys.get(SAMPLES).is_some_and(|&apy| apy <= 0.0)
        || apys.iter().any(|&apy| apy > MAX_VALID_APY);

    apys.truncate(SAMPLES);

    if has_outlier {
        Data::new(apys).median()
    } else {
        let sum: f64 = apys.iter().sum();
        sum / SAMPLES as f64
    }
}

/// APY magnitudes below this threshold are treated as exactly zero.
const APY_DUST_THRESHOLD: f64 = 1e-9;

/// Calculate the APY from the exchange rate of two consecutive epochs
/// (`er` is the older epoch, `er_next` the newer one).
///
/// The formula used is `APY_e = (er.rate - er_next.rate) / er_next.rate * 365`.
fn calculate_apy(er: &PoolTokenExchangeRate, er_next: &PoolTokenExchangeRate) -> f64 {
    let apy = ((er.rate() - er_next.rate()) / er_next.rate()) * 365.0;
    if apy.abs() < APY_DUST_THRESHOLD {
        0.0
    } else {
        apy
    }
}

fn stake_status(
    epoch: u64,
    activation_epoch: u64,
    principal: u64,
    exists: bool,
    current_rate: Option<&PoolTokenExchangeRate>,
    rate_table: &ValidatorExchangeRates,
) -> StakeStatus {
    if !exists {
        StakeStatus::Unstaked
    } else if epoch >= activation_epoch {
        // TODO: use dev_inspect to call a move function to get the estimated reward
        let estimated_reward = if let Some(current_rate) = current_rate {
            let stake_rate = rate_table
                .rates
                .iter()
                .find_map(|(epoch, rate)| (*epoch == activation_epoch).then(|| rate.clone()))
                .unwrap_or_default();
            let estimated_reward =
                ((stake_rate.rate() / current_rate.rate()) - 1.0) * principal as f64;
            max(0, estimated_reward.round() as u64)
        } else {
            0
        };
        StakeStatus::Active { estimated_reward }
    } else {
        StakeStatus::Pending
    }
}

/// Cached exchange rates for validators for the given epoch, the cache size is
/// 1, it will be cleared when the epoch changes. rates are in descending order
/// by epoch.
#[cached(
    type = "SizedCache<EpochId, Vec<ValidatorExchangeRates>>",
    create = "{ SizedCache::with_size(1) }",
    convert = "{ _current_epoch }",
    result = true
)]
async fn exchange_rates(
    state: &Arc<dyn StateRead>,
    _current_epoch: EpochId,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    Ok(active_validators_exchange_rates(state)?
        .into_iter()
        .chain(inactive_validators_exchange_rates(state)?.into_iter())
        .collect())
}

// `cached` keeps results by the input key -- `current_epoch`.
// `exchange_rates` is not a pure function, has effects via `state`
// which `cached` is not aware of.
// In normal node operation this does not create issues.
// In tests that run several different networks the latter calls
// will get incorrect/outdated cached results.
// This function allows to clear `cached` cache for `exchange_rates`.
#[cfg(msim)]
pub async fn clear_exchange_rates_cache_for_testing() {
    use cached::Cached;
    if let Some(mutex) = ::cached::once_cell::sync::Lazy::get(&EXCHANGE_RATES) {
        let mut cache = mutex.lock().await;
        cache.cache_clear();
    }
}

/// Get validator exchange rates
fn validator_exchange_rates(
    state: &Arc<dyn StateRead>,
    tables: Vec<ValidatorTable>,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    if tables.is_empty() {
        return Ok(vec![]);
    };

    let mut exchange_rates = vec![];
    // Get exchange rates for each validator
    for (address, pool_id, exchange_rates_id, exchange_rates_size, active) in tables {
        let mut rates = state
            .get_dynamic_field_objects(exchange_rates_id, exchange_rates_size as usize)?
            .into_iter()
            .filter_map(|(object_id, object)| {
                if object.is_none() {
                    // The table's size says how many rates exist, so a row
                    // that no longer resolves skews the APY inputs.
                    warn!(?object_id, "an exchange-rate table entry did not resolve");
                }
                object
            })
            .map(|object| {
                let field: Field<EpochId, PoolTokenExchangeRate> = decode_field(&object)?;
                Ok::<_, IotaError>((field.name, field.value))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Rates for some epochs might be missing due to safe mode, we need to backfill
        // them.
        rates = backfill_rates(rates);

        exchange_rates.push(ValidatorExchangeRates {
            address,
            pool_id,
            active,
            rates,
        });
    }

    Ok(exchange_rates)
}

/// Check for validators in the `Active` state and get its exchange rate
fn active_validators_exchange_rates(
    state: &Arc<dyn StateRead>,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    let system_state_summary = IotaSystemStateSummaryV2::try_from(
        state.get_system_state()?.into_iota_system_state_summary(),
    )?;

    let tables = system_state_summary
        .active_validators
        .into_iter()
        .map(|validator| {
            (
                validator.iota_address,
                validator.staking_pool_id,
                validator.exchange_rates_id,
                validator.exchange_rates_size,
                true,
            )
        })
        .collect();

    validator_exchange_rates(state, tables)
}

/// Check for validators in the `Inactive` state and get its exchange rate
fn inactive_validators_exchange_rates(
    state: &Arc<dyn StateRead>,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    let system_state_summary = IotaSystemStateSummaryV2::try_from(
        state.get_system_state()?.into_iota_system_state_summary(),
    )?;

    let tables = validator_summary_from_system_state::<ID>(
        state,
        system_state_summary.inactive_pools_id,
        system_state_summary.inactive_pools_size,
        Some(system_state_summary.protocol_version),
    )?;

    validator_exchange_rates(state, tables)
}

/// Check for validators in the `Pending` state and get its exchange rate. For
/// these validators, their exchange rates should not be cached as their state
/// can occur during an epoch or across multiple ones. In contrast, exchange
/// rates for `Active` and `Inactive` validators can be cached, as their state
/// changes only at epoch change.
fn pending_validators_exchange_rate(
    state: &Arc<dyn StateRead>,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    let system_state = state.get_system_state()?;
    let object_store = state.get_object_store();

    // Try to find for any pending active validator
    let tables = system_state
        .get_pending_active_validators(object_store)?
        .into_iter()
        .map(|pending_active_validator| {
            (
                pending_active_validator.iota_address,
                pending_active_validator.staking_pool_id,
                pending_active_validator.exchange_rates_id,
                pending_active_validator.exchange_rates_size,
                false,
            )
        })
        .collect::<Vec<ValidatorTable>>();

    validator_exchange_rates(state, tables)
}

/// Check for validators in the `Candidate` state and get its exchange rate. For
/// these validators, their exchange rates should not be cached as their state
/// can occur during an epoch or across multiple ones. In contrast, exchange
/// rates for `Active` and `Inactive` validators can be cached, as their state
/// changes only at epoch change.
fn candidate_validators_exchange_rate(
    state: &Arc<dyn StateRead>,
) -> RpcInterimResult<Vec<ValidatorExchangeRates>> {
    let system_state_summary = IotaSystemStateSummaryV2::try_from(
        state.get_system_state()?.into_iota_system_state_summary(),
    )?;

    // From validator_candidates_id table get validator info using as key its
    // Address
    let tables = validator_summary_from_system_state::<Address>(
        state,
        system_state_summary.validator_candidates_id,
        system_state_summary.validator_candidates_size,
        Some(system_state_summary.protocol_version),
    )?;

    validator_exchange_rates(state, tables)
}

/// Fetches validator status information from `StateRead`.
///
/// This makes sense for validators not included in `IotaSystemStateSummary`.
/// `IotaSystemStateSummary` only contains information about `Active`
/// validators. To retrieve information about `Inactive`, `Candidate`, and
/// `Pending` validators, we need to access dynamic fields within specific
/// Move tables.
///
/// To retrieve validator status information, this function utilizes the
/// corresponding `table_id` (an `ObjectId` value) and a `limit` to specify the
/// number of records to fetch. Both the `table_id` and `limit` can be obtained
/// from `IotaSystemStateSummary` in the caller. `K` is the type of the table's
/// keys.
///
/// # Example
///
/// ```text
/// // Get inactive validators
/// let system_state_summary = state.get_system_state()?.into_iota_system_state_summary();
/// let _ = validator_summary_from_system_state::<ID>(
///     state,
///     // ID of the object that maps from a staking pool ID to the inactive validator that has that pool as its staking pool.
///     system_state_summary.inactive_pools_id,
///     // Number of inactive staking pools.
///     system_state_summary.inactive_pools_size,
///     Some(system_state_summary.protocol_version),
/// ).unwrap();
/// ```
///
/// # Example
///
/// ```text
/// // Get candidate validators
/// let system_state_summary = state.get_system_state()?.into_iota_system_state_summary();
/// let _ = validator_summary_from_system_state::<Address>(
///     state,
///     // ID of the object that stores preactive validators, mapping their addresses to their Validator structs
///     system_state_summary.validator_candidates_id,
///     // Number of preactive validators
///     system_state_summary.validator_candidates_size,
///     Some(system_state_summary.protocol_version),
/// ).unwrap();
/// ```
fn validator_summary_from_system_state<K: DeserializeOwned>(
    state: &Arc<dyn StateRead>,
    table_id: ObjectId,
    limit: u64,
    protocol_version: Option<u64>,
) -> RpcInterimResult<Vec<ValidatorTable>> {
    let object_store = state.get_object_store();

    state
        .get_dynamic_field_objects(table_id, limit as usize)?
        .into_iter()
        .filter_map(|(object_id, object)| {
            if object.is_none() {
                // The table's size says how many validators exist, so a row
                // that no longer resolves silently shortens the result.
                warn!(?object_id, "a validator table entry did not resolve");
            }
            object
        })
        .map(|object| {
            let field: Field<K, Validator> = decode_field(&object)?;
            let validator_summary = validator_summary_from_wrapper(
                object_store.as_ref(),
                field.value,
                protocol_version,
            )?;

            Ok((
                validator_summary.iota_address,
                validator_summary.staking_pool_id,
                validator_summary.exchange_rates_id,
                validator_summary.exchange_rates_size,
                false,
            ))
        })
        .collect()
}

/// Decodes a table entry's `Field` object.
fn decode_field<K: DeserializeOwned, V: DeserializeOwned>(
    object: &Object,
) -> Result<Field<K, V>, IotaError> {
    let move_object = object.data.as_opt_struct().ok_or_else(|| {
        IotaError::DynamicFieldRead(format!(
            "Dynamic field {:?} is not a Move object",
            object.id()
        ))
    })?;
    bcs::from_bytes(move_object.contents()).map_err(|e| IotaError::DynamicFieldRead(e.to_string()))
}

#[derive(Clone, Debug)]
pub struct ValidatorExchangeRates {
    pub address: Address,
    pub pool_id: ObjectId,
    pub active: bool,
    pub rates: Vec<(EpochId, PoolTokenExchangeRate)>,
}

/// Backfill missing rates for some epochs due to safe mode. If a rate is
/// missing for epoch e, we will use the rate for epoch e-1 to fill it. Rates
/// returned are in descending order by epoch.
fn backfill_rates(
    mut rates: Vec<(EpochId, PoolTokenExchangeRate)>,
) -> Vec<(EpochId, PoolTokenExchangeRate)> {
    if rates.is_empty() {
        return rates;
    }
    // ensure epochs are processed in increasing order
    rates.sort_unstable_by_key(|(epoch_id, _)| *epoch_id);

    // Check if there are any gaps in the epochs
    let (min_epoch, _) = rates.first().expect("rates should not be empty");
    let (max_epoch, _) = rates.last().expect("rates should not be empty");
    let expected_len = (max_epoch - min_epoch + 1) as usize;
    let current_len = rates.len();

    // Only perform backfilling if there are gaps
    if current_len == expected_len {
        rates.reverse();
        return rates;
    }

    let mut filled_rates: Vec<(EpochId, PoolTokenExchangeRate)> = Vec::with_capacity(expected_len);
    let mut missing_rates = Vec::with_capacity(expected_len - current_len);
    for (epoch_id, rate) in rates {
        // fill gaps between the last processed epoch and the current one
        if let Some((prev_epoch_id, prev_rate)) = filled_rates.last() {
            for missing_epoch_id in prev_epoch_id + 1..epoch_id {
                missing_rates.push((missing_epoch_id, prev_rate.clone()));
            }
        };

        // append any missing_rates before adding the current epoch.
        // if empty, nothing gets appended.
        // if not empty, it will be empty afterwards because it was moved into
        // filled_rates
        filled_rates.append(&mut missing_rates);
        filled_rates.push((epoch_id, rate));
    }
    filled_rates.reverse();
    filled_rates
}

impl IotaRpcModule for GovernanceReadApi {
    fn rpc(self) -> RpcModule<Self> {
        self.into_rpc()
    }

    fn rpc_doc_module() -> Module {
        GovernanceReadApiOpenRpc::module_doc()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use jsonrpsee::types::error::INVALID_PARAMS_CODE;
    use serde::Deserialize;

    use super::*;
    use crate::authority_state::MockStateRead;

    /// An API whose state answers every object read with `NotExists` and
    /// counts the reads in `reads`.
    fn api_counting_object_reads(reads: Arc<AtomicUsize>) -> GovernanceReadApi {
        let mut state = MockStateRead::new();
        state.expect_get_object_read().returning(move |id| {
            reads.fetch_add(1, Ordering::Relaxed);
            Ok(ObjectRead::NotExists(*id))
        });
        GovernanceReadApi {
            state: Arc::new(state),
            metrics: Arc::new(JsonRpcMetrics::new_for_tests()),
            stake_read_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_STAKE_READS)),
        }
    }

    fn random_ids(count: usize) -> Vec<ObjectId> {
        std::iter::repeat_with(ObjectId::random)
            .take(count)
            .collect()
    }

    fn size_limit_exceeded_msg() -> String {
        IotaRpcInputError::SizeLimitExceeded(QUERY_MAX_RESULT_LIMIT.to_string()).to_string()
    }

    fn object_not_found_msg(id: ObjectId) -> String {
        IotaRpcInputError::UserInput(UserInputError::ObjectNotFound {
            object_id: id,
            version: None,
        })
        .to_string()
    }

    #[tokio::test]
    async fn stakes_by_ids_rejects_more_ids_than_the_limit_before_reading() {
        let reads = Arc::new(AtomicUsize::new(0));
        let api = api_counting_object_reads(reads.clone());

        let err = GovernanceReadApiServer::get_stakes_by_ids(
            &api,
            random_ids(*QUERY_MAX_RESULT_LIMIT + 1),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), INVALID_PARAMS_CODE);
        assert_eq!(err.message(), size_limit_exceeded_msg());
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn timelocked_stakes_by_ids_rejects_more_ids_than_the_limit_before_reading() {
        let reads = Arc::new(AtomicUsize::new(0));
        let api = api_counting_object_reads(reads.clone());

        let err = GovernanceReadApiServer::get_timelocked_stakes_by_ids(
            &api,
            random_ids(*QUERY_MAX_RESULT_LIMIT + 1),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), INVALID_PARAMS_CODE);
        assert_eq!(err.message(), size_limit_exceeded_msg());
        assert_eq!(reads.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn stakes_and_timelocked_stakes_by_ids_read_every_id_at_the_limit() {
        let reads = Arc::new(AtomicUsize::new(0));
        let api = api_counting_object_reads(reads.clone());

        let ids = random_ids(*QUERY_MAX_RESULT_LIMIT);
        let err = GovernanceReadApiServer::get_stakes_by_ids(&api, ids.clone())
            .await
            .unwrap_err();
        assert_eq!(err.message(), object_not_found_msg(ids[0]));
        assert_eq!(reads.load(Ordering::Relaxed), *QUERY_MAX_RESULT_LIMIT);

        let ids = random_ids(*QUERY_MAX_RESULT_LIMIT);
        let err = GovernanceReadApiServer::get_timelocked_stakes_by_ids(&api, ids.clone())
            .await
            .unwrap_err();
        assert_eq!(err.message(), object_not_found_msg(ids[0]));
        assert_eq!(reads.load(Ordering::Relaxed), 2 * *QUERY_MAX_RESULT_LIMIT);
    }

    fn rates_fixture(path: &str) -> BTreeMap<String, Vec<(u64, PoolTokenExchangeRate)>> {
        #[derive(Deserialize)]
        struct RawRate {
            iota_amount: u64,
            pool_token_amount: u64,
        }

        let file = std::fs::File::open(path).unwrap();
        let rates: BTreeMap<String, Vec<(u64, RawRate)>> = serde_json::from_reader(file).unwrap();
        rates
            .into_iter()
            .map(|(validator, rates)| {
                let rates = rates
                    .into_iter()
                    .map(|(epoch, rate)| {
                        (
                            epoch,
                            PoolTokenExchangeRate {
                                iota_amount: rate.iota_amount,
                                pool_token_amount: rate.pool_token_amount,
                            },
                        )
                    })
                    .collect();
                (validator, rates)
            })
            .collect()
    }

    #[test]
    fn calculate_apys_with_outliers() {
        let rates = rates_fixture("src/unit_tests/data/validator_exchange_rate/rates-test.json");

        let mut address_map = BTreeMap::new();

        let exchange_rates = rates
            .into_iter()
            .map(|(validator, rates_vec)| {
                let address = Address::random();
                address_map.insert(address, validator);
                ValidatorExchangeRates {
                    address,
                    pool_id: ObjectId::random(),
                    active: true,
                    rates: backfill_rates(rates_vec),
                }
            })
            .collect();

        let apys = calculate_apys(exchange_rates);

        for apy in &apys {
            println!("{}: {}", address_map[&apy.address], apy.apy);
            assert!(apy.apy < 0.15)
        }
    }

    #[test]
    fn calculate_apys_without_outliers() {
        let rates = rates_fixture("src/unit_tests/data/validator_exchange_rate/rates-feb26.json");

        let mut address_map = BTreeMap::new();

        let exchange_rates = rates
            .into_iter()
            .map(|(validator, rates_vec)| {
                let address = Address::random();
                address_map.insert(address, validator);
                ValidatorExchangeRates {
                    address,
                    pool_id: ObjectId::random(),
                    active: true,
                    rates: backfill_rates(rates_vec),
                }
            })
            .collect();

        let apys = calculate_apys(exchange_rates);

        for apy in &apys {
            println!("{}: {}", address_map[&apy.address], apy.apy);
            assert!(apy.apy < 0.15)
        }
    }

    #[test]
    fn calculate_apy_is_not_negative_for_zero_reward_epoch() {
        // Real mainnet exchange rates for two validators transitioning from
        // epoch 381 to 382, an epoch in which they earned no rewards. The rate is
        // therefore unchanged up to integer-truncation dust, so `calculate_apy`
        // must report an effectively-zero APY (within
        // `[0, APY_DUST_THRESHOLD)`).
        let cases = [
            (
                (48_913_429_030_426_080u64, 43_331_127_650_932_384u64),
                (48_641_042_011_532_656u64, 43_089_827_114_043_304u64),
            ),
            (
                (33_370_417_056_337_732u64, 29_578_114_234_284_444u64),
                (33_370_374_157_145_896u64, 29_578_076_210_270_704u64),
            ),
        ];

        for ((i_old, t_old), (i_new, t_new)) in cases {
            let er = PoolTokenExchangeRate::new(i_old, t_old);
            let er_next = PoolTokenExchangeRate::new(i_new, t_new);
            let apy = calculate_apy(&er, &er_next);
            assert!(
                (0.0..APY_DUST_THRESHOLD).contains(&apy),
                "expected an effectively-zero, non-negative APY, got {apy}"
            );
        }
    }

    #[test]
    fn test_backfill_rates_empty() {
        let rates = vec![];
        assert_eq!(backfill_rates(rates), vec![]);
    }

    #[test]
    fn test_backfill_rates_no_gaps() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rate2 = PoolTokenExchangeRate::new(200, 220);
        let rate3 = PoolTokenExchangeRate::new(300, 330);
        let rates = vec![(2, rate2.clone()), (3, rate3.clone()), (1, rate1.clone())];

        let expected: Vec<(u64, PoolTokenExchangeRate)> = vec![(3, rate3), (2, rate2), (1, rate1)];
        assert_eq!(backfill_rates(rates), expected);
    }

    #[test]
    fn test_backfill_single_rate() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rates = vec![(1, rate1.clone())];
        let expected = vec![(1, rate1)];
        assert_eq!(backfill_rates(rates), expected);
    }

    #[test]
    fn test_backfill_rates_with_gaps() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rate3 = PoolTokenExchangeRate::new(300, 330);
        let rate5 = PoolTokenExchangeRate::new(500, 550);
        let rates = vec![(3, rate3.clone()), (1, rate1.clone()), (5, rate5.clone())];

        let expected = vec![
            (5, rate5),
            (4, rate3.clone()),
            (3, rate3),
            (2, rate1.clone()),
            (1, rate1),
        ];
        assert_eq!(backfill_rates(rates), expected);
    }

    #[test]
    fn test_backfill_rates_missing_middle_epoch() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rate3 = PoolTokenExchangeRate::new(300, 330);
        let rates = vec![(1, rate1.clone()), (3, rate3.clone())];
        let expected = vec![(3, rate3), (2, rate1.clone()), (1, rate1)];
        assert_eq!(backfill_rates(rates), expected);
    }

    #[test]
    fn test_backfill_rates_missing_middle_epochs() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rate4 = PoolTokenExchangeRate::new(400, 440);
        let rates = vec![(1, rate1.clone()), (4, rate4.clone())];
        let expected = vec![
            (4, rate4),
            (3, rate1.clone()),
            (2, rate1.clone()),
            (1, rate1),
        ];
        assert_eq!(backfill_rates(rates), expected);
    }

    #[test]
    fn test_backfill_rates_unordered_input() {
        let rate1 = PoolTokenExchangeRate::new(100, 100);
        let rate3 = PoolTokenExchangeRate::new(300, 330);
        let rate4 = PoolTokenExchangeRate::new(400, 440);
        let rates = vec![(3, rate3.clone()), (1, rate1.clone()), (4, rate4.clone())];
        let expected = vec![(4, rate4), (3, rate3), (2, rate1.clone()), (1, rate1)];
        assert_eq!(backfill_rates(rates), expected);
    }
}
