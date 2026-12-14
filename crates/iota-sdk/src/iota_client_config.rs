// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::fmt::{Display, Formatter, Write};

use anyhow::{anyhow, bail};
use getset::{Getters, MutGetters};
use iota_config::Config;
use iota_keys::keystore::{AccountKeystore, Keystore};
use iota_sdk_types::Address;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;

use crate::{
    IOTA_DEVNET_GAS_URL, IOTA_DEVNET_GRAPHQL_URL, IOTA_DEVNET_GRPC_URL, IOTA_DEVNET_URL,
    IOTA_LOCAL_NETWORK_GAS_URL, IOTA_LOCAL_NETWORK_GRAPHQL_URL, IOTA_LOCAL_NETWORK_GRPC_URL,
    IOTA_LOCAL_NETWORK_URL, IOTA_MAINNET_GRAPHQL_URL, IOTA_MAINNET_GRPC_URL, IOTA_MAINNET_URL,
    IOTA_TESTNET_GAS_URL, IOTA_TESTNET_GRAPHQL_URL, IOTA_TESTNET_GRPC_URL, IOTA_TESTNET_URL,
    IotaClient, IotaClientBuilder,
};

/// Configuration for the IOTA client, containing a [`Keystore`] and potentially
/// multiple [`IotaEnv`]s.
#[serde_as]
#[derive(Serialize, Deserialize, Getters, MutGetters)]
#[getset(get = "pub", get_mut = "pub")]
pub struct IotaClientConfig {
    pub(crate) keystore: Keystore,
    pub(crate) envs: Vec<IotaEnv>,
    pub(crate) active_env: Option<String>,
    pub(crate) active_address: Option<Address>,
}

impl IotaClientConfig {
    /// Create a new [`IotaClientConfig`] with the given keystore.
    pub fn new(keystore: impl Into<Keystore>) -> Self {
        let keystore = keystore.into();
        IotaClientConfig {
            envs: Default::default(),
            active_env: None,
            active_address: keystore.addresses().first().copied(),
            keystore,
        }
    }

    /// Set the default [`IotaEnv`]s for mainnet, devnet, testnet, and localnet.
    pub fn with_default_envs(mut self) -> Self {
        // We don't want to set any particular one of the default networks as active.
        self.envs = vec![
            IotaEnv::mainnet(),
            IotaEnv::devnet(),
            IotaEnv::testnet(),
            IotaEnv::localnet(),
        ];
        self
    }

    /// Set the [`IotaEnv`]s.
    pub fn with_envs(mut self, envs: impl IntoIterator<Item = IotaEnv>) -> Self {
        self.set_envs(envs);
        self
    }

    /// Set the [`IotaEnv`]s. Also sets the active env to the first in the list.
    pub fn set_envs(&mut self, envs: impl IntoIterator<Item = IotaEnv>) {
        self.envs = envs.into_iter().collect();
        if let Some(env) = self.envs.first() {
            self.set_active_env(env.alias().clone());
        }
    }

    /// Set the active [`IotaEnv`] by its alias.
    pub fn with_active_env(mut self, env: impl Into<Option<String>>) -> Self {
        self.set_active_env(env);
        self
    }

    /// Set the active [`IotaEnv`] by its alias.
    pub fn set_active_env(&mut self, env: impl Into<Option<String>>) {
        self.active_env = env.into();
    }

    /// Set the active [`Address`].
    pub fn with_active_address(mut self, address: impl Into<Option<Address>>) -> Self {
        self.set_active_address(address);
        self
    }

    /// Set the active [`Address`].
    pub fn set_active_address(&mut self, address: impl Into<Option<Address>>) {
        self.active_address = address.into();
    }

    /// Get an [`IotaEnv`] by its alias.
    pub fn get_env(&self, alias: &str) -> Option<&IotaEnv> {
        self.envs.iter().find(|env| env.alias == alias)
    }

    /// Get the active [`IotaEnv`].
    pub fn get_active_env(&self) -> Result<&IotaEnv, anyhow::Error> {
        self.active_env
            .as_ref()
            .and_then(|alias| self.get_env(alias))
            .ok_or_else(|| {
                anyhow!(
                    "Environment configuration not found for env [{}]",
                    self.active_env.as_deref().unwrap_or("None")
                )
            })
    }

    /// Add an [`IotaEnv`] if there's no env with the same alias already.
    pub fn add_env(&mut self, env: IotaEnv) {
        if self.get_env(&env.alias).is_none() {
            if self
                .active_env
                .as_ref()
                .and_then(|env| self.get_env(env))
                .is_none()
            {
                self.set_active_env(env.alias.clone());
            }
            self.envs.push(env);
        }
    }

    /// Set an [`IotaEnv`]. Replaces any existing env with the same alias.
    pub fn set_env(&mut self, env: IotaEnv) {
        self.envs.retain(|e| e.alias != env.alias);
        self.add_env(env);
    }

    /// Set the gRPC URL of every env that has none but whose RPC URL is the
    /// default one of mainnet, devnet, testnet or localnet.
    ///
    /// Returns the aliases of the envs that were changed.
    pub fn fill_missing_grpc_urls(&mut self) -> Vec<String> {
        self.envs
            .iter_mut()
            .filter_map(|env| env.fill_missing_grpc_url().then(|| env.alias.clone()))
            .collect()
    }
}

/// IOTA environment configuration, containing the RPC URL, and optional
/// GraphQL, gRPC, basic auth and faucet options.
#[derive(Debug, Clone, Serialize, Deserialize, Getters, MutGetters)]
#[getset(get = "pub", get_mut = "pub")]
pub struct IotaEnv {
    pub(crate) alias: String,
    pub(crate) rpc: String,
    pub(crate) graphql: Option<String>,
    /// Optional gRPC URL. Absent from older `client.yaml` files, so it
    /// defaults to `None` on load.
    #[serde(default)]
    pub(crate) grpc: Option<String>,
    /// Basic HTTP access authentication in the format of username:password, if
    /// needed.
    pub(crate) basic_auth: Option<String>,
    pub(crate) faucet: Option<String>,
}

impl IotaEnv {
    /// Create a new [`IotaEnv`] with the given alias and RPC URL such as <https://api.testnet.iota.cafe>.
    pub fn new(alias: impl Into<String>, rpc: impl Into<String>) -> Self {
        Self {
            alias: alias.into(),
            rpc: rpc.into(),
            graphql: None,
            grpc: None,
            basic_auth: None,
            faucet: None,
        }
    }

    /// Set a graphql URL.
    pub fn with_graphql(mut self, graphql: impl Into<Option<String>>) -> Self {
        self.set_graphql(graphql);
        self
    }

    /// Set a graphql URL.
    pub fn set_graphql(&mut self, graphql: impl Into<Option<String>>) {
        self.graphql = graphql.into();
    }

    /// Set a gRPC URL.
    pub fn with_grpc(mut self, grpc: impl Into<Option<String>>) -> Self {
        self.set_grpc(grpc);
        self
    }

    /// Set a gRPC URL.
    pub fn set_grpc(&mut self, grpc: impl Into<Option<String>>) {
        self.grpc = grpc.into();
    }

    /// Set basic authentication information in the format of username:password.
    pub fn with_basic_auth(mut self, basic_auth: impl Into<Option<String>>) -> Self {
        self.set_basic_auth(basic_auth);
        self
    }

    /// Set basic authentication information in the format of username:password.
    pub fn set_basic_auth(&mut self, basic_auth: impl Into<Option<String>>) {
        self.basic_auth = basic_auth.into();
    }

    /// Set a faucet URL such as <https://faucet.testnet.iota.cafe/v1/gas>.
    pub fn with_faucet(mut self, faucet: impl Into<Option<String>>) -> Self {
        self.set_faucet(faucet);
        self
    }

    /// Set a faucet URL such as <https://faucet.testnet.iota.cafe/v1/gas>.
    pub fn set_faucet(&mut self, faucet: impl Into<Option<String>>) {
        self.faucet = faucet.into();
    }

    /// Create an [`IotaClient`] with the given request timeout, max
    /// concurrent requests and possible configured basic auth.
    pub async fn create_rpc_client(
        &self,
        request_timeout: impl Into<Option<std::time::Duration>>,
        max_concurrent_requests: impl Into<Option<u64>>,
    ) -> Result<IotaClient, anyhow::Error> {
        let request_timeout = request_timeout.into();
        let max_concurrent_requests = max_concurrent_requests.into();
        let mut builder = IotaClientBuilder::default();

        if let Some(request_timeout) = request_timeout {
            builder = builder.request_timeout(request_timeout);
        }
        if let Some(basic_auth) = &self.basic_auth {
            let fields: Vec<_> = basic_auth.split(':').collect();
            if fields.len() != 2 {
                bail!("Basic auth should be in the format `username:password`");
            }
            builder = builder.basic_auth(fields[0], fields[1]);
        }

        if let Some(max_concurrent_requests) = max_concurrent_requests {
            builder = builder.max_concurrent_requests(max_concurrent_requests as usize);
        }
        Ok(builder.build(&self.rpc).await?)
    }

    /// Create a [`iota_grpc_client::GrpcClient`] for this env's gRPC endpoint.
    ///
    /// Errors if the env has no `grpc` URL configured.
    pub fn create_grpc_client(&self) -> Result<iota_grpc_client::GrpcClient, anyhow::Error> {
        let grpc_url = self.grpc.as_deref().ok_or_else(|| {
            anyhow!(
                "gRPC is not configured for environment [{alias}]. Set the `grpc` URL of this \
                 environment in the client config file, or replace the environment with \
                 `iota client new-env --alias {alias} --rpc {rpc} --grpc <GRPC_URL>`",
                alias = self.alias,
                rpc = self.rpc,
            )
        })?;
        Ok(iota_grpc_client::GrpcClient::new(grpc_url)?)
    }

    /// The default gRPC URL of the known network (mainnet, devnet, testnet or
    /// localnet) whose default RPC URL this env uses, if any.
    pub fn default_grpc_url(&self) -> Option<&'static str> {
        let rpc = self.rpc.trim_end_matches('/');
        [
            (IOTA_MAINNET_URL, IOTA_MAINNET_GRPC_URL),
            (IOTA_DEVNET_URL, IOTA_DEVNET_GRPC_URL),
            (IOTA_TESTNET_URL, IOTA_TESTNET_GRPC_URL),
            (IOTA_LOCAL_NETWORK_URL, IOTA_LOCAL_NETWORK_GRPC_URL),
        ]
        .into_iter()
        .find_map(|(known_rpc, known_grpc)| (rpc == known_rpc).then_some(known_grpc))
    }

    /// Set the gRPC URL to [`Self::default_grpc_url`] if none is set. Returns
    /// whether the URL was set.
    fn fill_missing_grpc_url(&mut self) -> bool {
        if self.grpc.is_some() {
            return false;
        }
        let Some(grpc) = self.default_grpc_url() else {
            return false;
        };
        self.grpc = Some(grpc.to_owned());
        true
    }

    /// Create the env with the default mainnet configuration.
    pub fn mainnet() -> Self {
        Self {
            alias: "mainnet".to_string(),
            rpc: IOTA_MAINNET_URL.into(),
            graphql: Some(IOTA_MAINNET_GRAPHQL_URL.into()),
            grpc: Some(IOTA_MAINNET_GRPC_URL.into()),
            basic_auth: None,
            faucet: None,
        }
    }

    /// Create the env with the default devnet configuration.
    pub fn devnet() -> Self {
        Self {
            alias: "devnet".to_string(),
            rpc: IOTA_DEVNET_URL.into(),
            graphql: Some(IOTA_DEVNET_GRAPHQL_URL.into()),
            grpc: Some(IOTA_DEVNET_GRPC_URL.into()),
            basic_auth: None,
            faucet: Some(IOTA_DEVNET_GAS_URL.into()),
        }
    }

    /// Create the env with the default testnet configuration.
    pub fn testnet() -> Self {
        Self {
            alias: "testnet".to_string(),
            rpc: IOTA_TESTNET_URL.into(),
            graphql: Some(IOTA_TESTNET_GRAPHQL_URL.into()),
            grpc: Some(IOTA_TESTNET_GRPC_URL.into()),
            basic_auth: None,
            faucet: Some(IOTA_TESTNET_GAS_URL.into()),
        }
    }

    /// Create the env with the default localnet configuration.
    pub fn localnet() -> Self {
        Self {
            alias: "localnet".to_string(),
            rpc: IOTA_LOCAL_NETWORK_URL.into(),
            graphql: Some(IOTA_LOCAL_NETWORK_GRAPHQL_URL.into()),
            grpc: Some(IOTA_LOCAL_NETWORK_GRPC_URL.into()),
            basic_auth: None,
            faucet: Some(IOTA_LOCAL_NETWORK_GAS_URL.into()),
        }
    }
}

impl Display for IotaEnv {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut writer = String::new();
        writeln!(writer, "Active environment: {}", self.alias)?;
        write!(writer, "RPC URL: {}", self.rpc)?;
        if let Some(graphql) = &self.graphql {
            writeln!(writer)?;
            write!(writer, "GraphQL URL: {graphql}")?;
        }
        if let Some(grpc) = &self.grpc {
            writeln!(writer)?;
            write!(writer, "gRPC URL: {grpc}")?;
        }
        if let Some(basic_auth) = &self.basic_auth {
            writeln!(writer)?;
            write!(writer, "Basic Auth: {basic_auth}")?;
        }
        if let Some(faucet) = &self.faucet {
            writeln!(writer)?;
            write!(writer, "Faucet URL: {faucet}")?;
        }
        write!(f, "{writer}")
    }
}

impl Config for IotaClientConfig {}

impl Display for IotaClientConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut writer = String::new();

        writeln!(
            writer,
            "Managed addresses: {}",
            self.keystore.addresses().len()
        )?;
        write!(writer, "Active address: ")?;
        match self.active_address {
            Some(r) => writeln!(writer, "{r}")?,
            None => writeln!(writer, "None")?,
        };
        writeln!(writer, "{}", self.keystore)?;
        if let Ok(env) = self.get_active_env() {
            write!(writer, "{env}")?;
        }
        write!(f, "{writer}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_missing_grpc_urls_for_known_networks() {
        let mut devnet = IotaEnv::devnet();
        devnet.set_grpc(None);
        let mut testnet = IotaEnv::new("my-testnet", format!("{IOTA_TESTNET_URL}/"));
        testnet.set_grpc(None);
        let custom = IotaEnv::new("custom", "https://example.com");
        let mainnet = IotaEnv::mainnet().with_grpc("https://my-grpc.example.com".to_owned());

        let mut config = IotaClientConfig::new(iota_keys::keystore::InMemKeystore::default())
            .with_envs([devnet, testnet, custom, mainnet]);

        assert_eq!(config.fill_missing_grpc_urls(), ["devnet", "my-testnet"]);
        assert_eq!(
            config.get_env("devnet").unwrap().grpc().as_deref(),
            Some(IOTA_DEVNET_GRPC_URL)
        );
        assert_eq!(
            config.get_env("my-testnet").unwrap().grpc().as_deref(),
            Some(IOTA_TESTNET_GRPC_URL)
        );
        assert_eq!(config.get_env("custom").unwrap().grpc(), &None);
        assert_eq!(
            config.get_env("mainnet").unwrap().grpc().as_deref(),
            Some("https://my-grpc.example.com")
        );
        assert!(config.fill_missing_grpc_urls().is_empty());
    }
}
