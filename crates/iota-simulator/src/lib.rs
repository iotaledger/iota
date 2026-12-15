// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

#[cfg(msim)]
use std::hash::Hasher;
use std::sync::atomic::{AtomicUsize, Ordering};

// Re-export things used by iota-macros
pub use anemo;
pub use anemo_tower;
pub use fastcrypto;
pub use iota_framework;
pub use iota_move_build;
pub use iota_types;
pub use lru;
pub use move_package;
#[cfg(msim)]
pub use msim::*;
pub use telemetry_subscribers;
pub use tempfile;
pub use tower;

#[cfg(msim)]
pub mod configs {
    use std::{collections::HashMap, ops::Range, time::Duration};

    use msim::*;
    use tracing::info;

    fn ms_to_dur(range: Range<u64>) -> Range<Duration> {
        Duration::from_millis(range.start)..Duration::from_millis(range.end)
    }

    /// A network with constant uniform latency.
    pub fn constant_latency_ms(latency: u64) -> SimConfig {
        uniform_latency_ms(latency..(latency + 1))
    }

    /// A network with latency sampled uniformly from a range.
    pub fn uniform_latency_ms(range: Range<u64>) -> SimConfig {
        let range = ms_to_dur(range);
        SimConfig {
            net: NetworkConfig {
                latency: LatencyConfig {
                    default_latency: LatencyDistribution::uniform(range),
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    /// A network with bimodal latency.
    pub fn bimodal_latency_ms(
        // The typical latency.
        baseline: Range<u64>,
        // The exceptional latency.
        degraded: Range<u64>,
        // The frequency (from 0.0 to 1.0) with which the exceptional distribution is sampled.
        degraded_freq: f64,
    ) -> SimConfig {
        let baseline = ms_to_dur(baseline);
        let degraded = ms_to_dur(degraded);
        SimConfig {
            net: NetworkConfig {
                latency: LatencyConfig {
                    default_latency: LatencyDistribution::bimodal(
                        baseline,
                        degraded,
                        degraded_freq,
                    ),
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    /// Select from among a number of configs using the IOTA_SIM_CONFIG env var.
    pub fn env_config(
        // Config to use when IOTA_SIM_CONFIG is not set.
        default: SimConfig,
        // List of (&str, SimConfig) pairs - the SimConfig associated with the value
        // of the IOTA_SIM_CONFIG var is chosen.
        env_configs: impl IntoIterator<Item = (&'static str, SimConfig)>,
    ) -> SimConfig {
        let mut env_configs = HashMap::<&'static str, SimConfig>::from_iter(env_configs);
        if let Ok(env) = std::env::var("IOTA_SIM_CONFIG") {
            if let Some(cfg) = env_configs.remove(env.as_str()) {
                info!("Using test config for IOTA_SIM_CONFIG={}", env);
                cfg
            } else {
                panic!(
                    "No config found for IOTA_SIM_CONFIG={}. Available configs are: {:?}",
                    env,
                    env_configs.keys()
                );
            }
        } else {
            info!("Using default test config");
            default
        }
    }
}

static NODE_COUNT: AtomicUsize = AtomicUsize::new(0);

pub struct NodeLeakDetector(());

impl NodeLeakDetector {
    pub fn new() -> Self {
        NODE_COUNT.fetch_add(1, Ordering::SeqCst);
        Self(())
    }

    pub fn get_current_node_count() -> usize {
        NODE_COUNT.load(Ordering::SeqCst)
    }
}

impl Default for NodeLeakDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NodeLeakDetector {
    fn drop(&mut self) {
        NODE_COUNT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Marks the start of a simulation in this process.
///
/// # Panics
///
/// Panics if a simulation already started in this process. Simulator test
/// state, such as fail points and the node count, is process-wide, so each
/// process must run at most one simulation.
#[cfg(msim)]
pub fn start_only_simulation_in_process() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        let message = "each process must run at most one simulation, because simulator test \
                       state is process-wide: run one test per process (nextest does this; \
                       when running a test binary directly, pass `--exact` and a single test \
                       name) and give `sim_test` a single `SimConfig`";
        // A simulation that failed earlier in this process can leave it without a
        // panic hook, and then the panic message is not printed.
        eprintln!("{message}");
        panic!("{message}");
    }
}

#[cfg(all(test, msim))]
mod tests {
    // The only test in this crate that calls `start_only_simulation_in_process`,
    // whose state is process-wide.
    #[test]
    #[should_panic(expected = "each process must run at most one simulation")]
    fn second_simulation_in_process_panics() {
        super::start_only_simulation_in_process();
        super::start_only_simulation_in_process();
    }
}

#[cfg(not(msim))]
#[macro_export]
macro_rules! return_if_killed {
    () => {};
}

#[cfg(msim)]
pub fn current_simnode_id() -> msim::task::NodeId {
    msim::runtime::NodeHandle::current().id()
}

#[cfg(msim)]
pub mod random {
    use std::{
        collections::HashSet,
        hash::Hash,
        sync::{Mutex, OnceLock, PoisonError},
    };

    use ::rand::{RngExt, SeedableRng, rng, rngs::SmallRng};
    use serde::Serialize;

    use super::*;

    /// Given a value, produce a random probability using the value as a seed,
    /// with an additional seed that is constant for the whole test process.
    pub fn deterministic_probability<T: Hash>(value: T, chance: f32) -> bool {
        // a random seed that is shared by the whole test process, so that equal `value`
        // inputs produce different outputs when the test seed changes
        static SEED: OnceLock<u64> = OnceLock::new();
        let seed = *SEED.get_or_init(|| rng().random());

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        seed.hash(&mut hasher);
        value.hash(&mut hasher);
        let mut rng = SmallRng::seed_from_u64(hasher.finish());
        chance > rng.random_range(0.0..1.0)
    }

    /// Like deterministic_probability, but only returns true once for each
    /// unique value. May eventually consume all memory if there are a large
    /// number of unique, failing values.
    pub fn deterministic_probability_once<T: Hash + Serialize>(value: T, chance: f32) -> bool {
        type FailingValues = HashSet<(msim::task::NodeId, Vec<u8>)>;
        static FAILING_VALUES: Mutex<Option<FailingValues>> = Mutex::new(None);

        let bytes = bcs::to_bytes(&value).unwrap();
        let key = (current_simnode_id(), bytes);

        let mut guard = FAILING_VALUES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let failing_values = guard.get_or_insert_with(HashSet::new);
        if failing_values.contains(&key) {
            false
        } else if deterministic_probability(value, chance) {
            failing_values.insert(key);
            true
        } else {
            false
        }
    }
}
