// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{fmt, time::Instant};

use async_trait::async_trait;
use diesel::{
    QueryResult, RunQueryDsl,
    pg::Pg,
    query_builder::{Query, QueryFragment, QueryId},
    query_dsl::LoadQuery,
};
use iota_indexer::{
    read::IndexerReader, run_query_async, run_query_repeatable_async, spawn_read_only_blocking,
};
use tracing::error;

use crate::{config::Limits, data::QueryExecutor, error::Error, metrics::Metrics};

#[derive(Clone)]
pub(crate) struct PgExecutor {
    pub inner: IndexerReader,
    pub limits: Limits,
    pub metrics: Metrics,
    /// Caps how many checkpoints below `latest` a consistent `ledgerView`
    /// can be requested for.
    pub max_available_range: u64,
}

pub(crate) struct PgConnection<'c> {
    max_cost: u32,
    conn: &'c mut diesel::PgConnection,
}

pub(crate) struct ByteaLiteral<'a>(pub &'a [u8]);

impl PgExecutor {
    pub(crate) fn new(
        inner: IndexerReader,
        limits: Limits,
        metrics: Metrics,
        max_available_range: u64,
    ) -> Self {
        Self {
            inner,
            limits,
            metrics,
            max_available_range,
        }
    }
}

#[async_trait]
impl QueryExecutor for PgExecutor {
    type Connection = diesel::PgConnection;
    type Backend = Pg;
    type DbConnection<'c> = PgConnection<'c>;

    async fn execute<T, U, E>(&self, txn: T) -> Result<U, Error>
    where
        T: FnOnce(&mut Self::DbConnection<'_>) -> Result<U, E>,
        E: From<diesel::result::Error> + std::error::Error,
        T: Send + 'static,
        U: Send + 'static,
        E: Send + 'static,
    {
        let max_cost = self.limits.max_db_query_cost;
        let instant = Instant::now();
        let pool = self.inner.get_pool();
        #[allow(unexpected_cfgs)]
        let result = run_query_async!(&pool, move |conn| txn(&mut PgConnection { max_cost, conn }));
        self.metrics
            .observe_db_data(instant.elapsed(), result.is_ok());
        if let Err(e) = &result {
            error!("db query error: {e:?}");
        }
        result.map_err(|e| Error::Internal(e.to_string()))
    }

    async fn execute_repeatable<T, U, E>(&self, txn: T) -> Result<U, Error>
    where
        T: FnOnce(&mut Self::DbConnection<'_>) -> Result<U, E>,
        E: From<diesel::result::Error> + std::error::Error,
        T: Send + 'static,
        U: Send + 'static,
        E: Send + 'static,
    {
        let max_cost = self.limits.max_db_query_cost;
        let instant = Instant::now();
        let pool = self.inner.get_pool();
        #[allow(unexpected_cfgs)]
        let result = run_query_repeatable_async!(&pool, move |conn| txn(&mut PgConnection {
            max_cost,
            conn
        }));
        self.metrics
            .observe_db_data(instant.elapsed(), result.is_ok());
        if let Err(e) = &result {
            error!("db query error: {e:?}");
        }
        result.map_err(|e| Error::Internal(e.to_string()))
    }
}

impl super::DbConnection for PgConnection<'_> {
    type Connection = diesel::PgConnection;
    type Backend = Pg;

    fn result<Q, U>(&mut self, query: impl Fn() -> Q) -> QueryResult<U>
    where
        Q: diesel::query_builder::Query,
        Q: LoadQuery<'static, Self::Connection, U>,
        Q: QueryId + QueryFragment<Self::Backend>,
    {
        query_cost::log(self.conn, self.max_cost, query());
        query().get_result(self.conn)
    }

    fn results<Q, U>(&mut self, query: impl Fn() -> Q) -> QueryResult<Vec<U>>
    where
        Q: diesel::query_builder::Query,
        Q: LoadQuery<'static, Self::Connection, U>,
        Q: QueryId + QueryFragment<Self::Backend>,
    {
        query_cost::log(self.conn, self.max_cost, query());
        query().get_results(self.conn)
    }
}

impl fmt::Display for ByteaLiteral<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'\\x{}'::bytea", hex::encode(self.0))
    }
}

pub(crate) fn bytea_literal(slice: &[u8]) -> ByteaLiteral<'_> {
    ByteaLiteral(slice)
}

/// Support for calculating estimated query cost using EXPLAIN and then logging
/// it.
mod query_cost {
    use diesel::{PgConnection, QueryResult, query_builder::AstPass, sql_types::Text};
    use serde_json::Value;
    use tap::{TapFallible, TapOptional};
    use tracing::{debug, info, warn};

    use super::*;

    #[derive(Debug, Clone, Copy, QueryId)]
    struct Explained<Q> {
        query: Q,
    }

    impl<Q: Query> Query for Explained<Q> {
        type SqlType = Text;
    }

    impl<Q> RunQueryDsl<PgConnection> for Explained<Q> {}

    impl<Q: QueryFragment<Pg>> QueryFragment<Pg> for Explained<Q> {
        fn walk_ast<'b>(&'b self, mut out: AstPass<'_, 'b, Pg>) -> QueryResult<()> {
            out.push_sql("EXPLAIN (FORMAT JSON) ");
            self.query.walk_ast(out.reborrow())?;
            Ok(())
        }
    }

    /// Run `EXPLAIN` on the `query`, and log the estimated cost.
    pub(crate) fn log<Q>(conn: &mut PgConnection, max_db_query_cost: u32, query: Q)
    where
        Q: Query + QueryId + QueryFragment<Pg> + RunQueryDsl<PgConnection>,
    {
        debug!("Estimating: {}", diesel::debug_query(&query).to_string());

        let Some(cost) = explain(conn, query) else {
            warn!("Failed to extract cost from EXPLAIN.");
            return;
        };

        if cost > max_db_query_cost as f64 {
            warn!(cost, max_db_query_cost, exceeds = true, "Estimated cost");
        } else {
            info!(cost, max_db_query_cost, exceeds = false, "Estimated cost");
        }
    }

    pub(crate) fn explain<Q>(conn: &mut PgConnection, query: Q) -> Option<f64>
    where
        Q: Query + QueryId + QueryFragment<Pg> + RunQueryDsl<PgConnection>,
    {
        let result: String = Explained { query }
            .get_result(conn)
            .tap_err(|e| warn!("Failed to run EXPLAIN: {e}"))
            .ok()?;

        let parsed = serde_json::from_str(&result)
            .tap_err(|e| warn!("Failed to parse EXPLAIN result: {e}"))
            .ok()?;

        extract_cost(&parsed).tap_none(|| warn!("Failed to extract cost from EXPLAIN"))
    }

    fn extract_cost(parsed: &Value) -> Option<f64> {
        parsed.get(0)?.get("Plan")?.get("Total Cost")?.as_f64()
    }
}

#[cfg(all(test, feature = "pg_integration"))]
mod tests {
    use diesel::QueryDsl;
    use iota_framework::BuiltInFramework;
    use iota_indexer::{
        db::{ConnectionPoolConfig, get_pool_connection, new_connection_pool, reset_database},
        models::objects::StoredObject,
        schema::objects,
        test_utils::TestDatabase,
        types::IndexedObject,
    };

    use super::*;
    use crate::test_infra::cluster::test_connection_config;

    #[test]
    fn test_query_cost() {
        let connection_config = test_connection_config();
        TestDatabase::new(connection_config.db_url()).recreate();
        let connection_pool_config = ConnectionPoolConfig {
            pool_size: connection_config.db_pool_size,
            ..Default::default()
        };
        let pool = new_connection_pool(&connection_config.db_url, &connection_pool_config).unwrap();
        let mut conn = get_pool_connection(&pool).unwrap();
        reset_database(&mut conn).unwrap();

        let objects: Vec<StoredObject> = BuiltInFramework::iter_system_packages()
            .map(|pkg| IndexedObject::from_object(Some(1), pkg.genesis_object(), None).into())
            .collect();

        let expect = objects.len();
        let actual = diesel::insert_into(objects::dsl::objects)
            .values(objects)
            .execute(&mut conn)
            .unwrap();

        assert_eq!(expect, actual, "Failed to write objects");

        use objects::dsl;
        let query_one = dsl::objects.select(dsl::objects.star()).limit(1);
        let query_all = dsl::objects.select(dsl::objects.star());

        // Test estimating query costs
        let cost_one = query_cost::explain(&mut conn, query_one).unwrap();
        let cost_all = query_cost::explain(&mut conn, query_all).unwrap();

        assert!(
            cost_one < cost_all,
            "cost_one = {cost_one} >= {cost_all} = cost_all"
        );
    }
}
