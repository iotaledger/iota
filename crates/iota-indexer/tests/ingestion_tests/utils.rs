// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use diesel::connection::BoxableConnection;
use iota_common::random_util::TempDir;
use iota_indexer::{
    errors::{Context, IndexerError},
    ingestion::OperationalLevel,
    insert_or_ignore_into,
    models::{obj_indices::StoredObjectVersion, transactions::TxGlobalOrder},
    schema::tx_global_order,
    store::PgIndexerStore,
    test_utils::DBInitHook,
    transactional_blocking_with_retry,
};
use iota_sdk_types::{
    Address, ObjectId, ObjectReference, OwnedObjectReference, Transaction, TransactionDigest,
    TransactionEffects,
};
use iota_types::{
    effects::TransactionEffectsAPI,
    transaction::{TransactionAPI, TransactionEnvelope},
};
use simulacrum::Simulacrum;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::common::{indexer_wait_for_checkpoint, start_simulacrum_grpc_with_write_indexer};

macro_rules! read_only_blocking {
    ($pool:expr, $query:expr) => {{
        let pool = $pool.clone();
        ::iota_indexer::store::diesel_macro::spawn_blocking_task(move || {
            let mut pg_pool_conn = ::iota_indexer::db::get_pool_connection(&pool)?;
            pg_pool_conn
                .build_transaction()
                .read_only()
                .run($query)
                .map_err(|e| {
                    eprintln!("failed to read from PostgresDB: {e:?}");
                    ::iota_indexer::errors::IndexerError::PostgresRead
                })
        })
        .await
        .expect("failed to join Tokio blocking task")
    }};
}

/// Asserts that `$table` has rows if `$ingested` is `true`, or is empty if it is `false`.
///
/// `$table` is a module of `iota_indexer::schema` in scope at the call site. The macro
/// expands to a future that returns `Result<(), IndexerError>`.
///
/// # Examples
///
/// ```ignore
/// assert_row_count!(&pg_store, events, level.includes(FilteredQueries)).await?;
/// ```
macro_rules! assert_row_count {
    ($pg_store:expr, $table:ident, $ingested:expr) => {
        async {
            use ::diesel::{QueryDsl as _, RunQueryDsl as _};
            use ::iota_indexer::errors::Context as _;

            let table_name = stringify!($table);
            let count = $crate::utils::read_only_blocking!($pg_store.blocking_cp(), |conn| {
                $table::table.count().get_result::<i64>(conn)
            })
            .context(&format!("failed reading {table_name}"))?;
            if $ingested {
                assert!(count > 0, "{table_name} is empty");
            } else {
                assert_eq!(count, 0, "{table_name} is not empty");
            };
            Ok::<(), ::iota_indexer::errors::IndexerError>(())
        }
    };
}

pub(crate) use assert_row_count;
pub(crate) use read_only_blocking;

/// Returns a hook that inserts the `tx_global_order` row of `digest`
/// without sequence numbers, as optimistic indexing does before the
/// checkpoint arrives.
pub(crate) fn emulate_insertion_order_set_earlier_by_optimistic_indexing(
    digest: TransactionDigest,
) -> DBInitHook {
    Box::new(move |pg_store: &PgIndexerStore| {
        transactional_blocking_with_retry!(
            &pg_store.blocking_cp(),
            |conn| {
                let insertable = TxGlobalOrder {
                    tx_digest: digest.bytes().to_vec(),
                    optimistic_sequence_number: None,
                    tx_sequence_number: None,
                };
                insert_or_ignore_into!(tx_global_order::table, insertable, conn);
                Ok::<(), IndexerError>(())
            },
            Duration::from_secs(60)
        )
        .unwrap()
    })
}

struct IndexerHandles {
    /// The spawned task running the indexer writer.
    writer: JoinHandle<Result<(), IndexerError>>,
    /// The cancellation token of the writer task.
    cancel: CancellationToken,
}

pub(crate) struct TestSim {
    pub(crate) inner: Arc<Simulacrum>,
    data_dir: TempDir,
    operational_level: OperationalLevel,
    database_name: String,
    /// Handles on the indexer instance if running.
    indexer: Option<IndexerHandles>,
}

impl TestSim {
    /// Creates a simulacrum in preparation of starting an indexer writer.
    ///
    /// The indexer started through [`Self::start_indexer`] ingests the tables of
    /// `operational_level` into the database `database_name_{operational_level as u8}`.
    pub(crate) fn new(operational_level: OperationalLevel, database_name: &str) -> Self {
        let data_dir = iota_common::tempdir();
        let sim = Simulacrum::new();
        sim.set_data_ingestion_path(data_dir.path().to_path_buf());
        Self {
            inner: Arc::new(sim),
            data_dir,
            operational_level,
            database_name: format!("{database_name}_{}", operational_level as u8),
            indexer: None,
        }
    }

    /// Starts a writer indexer that ingests the checkpoints.
    pub(crate) async fn start_indexer(
        &mut self,
        db_init_hook: Option<DBInitHook>,
    ) -> PgIndexerStore {
        assert!(self.indexer.is_none(), "writer already started");
        self.start_indexer_on_level(db_init_hook, self.operational_level, true)
            .await
    }

    /// Stops the running indexer, and starts a new one on `level` on the same
    /// database.
    ///
    /// The new indexer continues from the checkpoint after the latest one in
    /// the database.
    ///
    /// # Panics
    ///
    /// Panics if no indexer runs.
    pub(crate) async fn restart_indexer(&mut self, level: OperationalLevel) -> PgIndexerStore {
        let indexer = self.indexer.take().expect("an indexer runs");
        indexer.cancel.cancel();
        indexer
            .writer
            .await
            .expect("the indexer task should stop without errors")
            .expect("ingestion shutdown should occur without errors");
        self.start_indexer_on_level(None, level, false).await
    }

    /// Starts a writer indexer on `level` and keeps it as the running indexer.
    ///
    /// The indexer resets the database only if `reset_db` is true.
    async fn start_indexer_on_level(
        &mut self,
        db_init_hook: Option<DBInitHook>,
        level: OperationalLevel,
        reset_db: bool,
    ) -> PgIndexerStore {
        let (_, pg_store, writer, cancel) = start_simulacrum_grpc_with_write_indexer(
            self.inner.clone(),
            self.data_dir.path().to_path_buf(),
            None,
            Some(&self.database_name),
            db_init_hook,
            level,
            reset_db,
        )
        .await;
        self.indexer = Some(IndexerHandles { writer, cancel });
        pg_store
    }

    /// Returns the chain identifier: the digest of the genesis checkpoint.
    pub(crate) fn chain_identifier(&self) -> [u8; 32] {
        self.inner.with_store(|store| {
            *store
                .get_checkpoint_by_sequence_number(0)
                .expect("the genesis checkpoint exists")
                .digest()
                .bytes()
        })
    }

    /// Returns the address of the first account in the keystore.
    pub(crate) fn sender(&self) -> Address {
        self.inner
            .with_keystore(|ks| *ks.accounts().next().unwrap().0)
    }

    /// Returns the reference of a gas coin that the sender owns.
    pub(crate) fn pick_gas(&self) -> ObjectReference {
        let sender = self.sender();
        self.inner.with_store(|s| {
            s.owned_objects(sender)
                .find(|o| o.is_gas_coin())
                .unwrap()
                .object_ref()
        })
    }

    /// Signs `tx` with the key of the sender, executes it, asserts
    /// success and returns the effects.
    pub(crate) fn execute_signed(&self, tx: Transaction) -> TransactionEffects {
        let key = self
            .inner
            .with_keystore(|ks| ks.accounts().next().unwrap().1.clone());
        assert_eq!(tx.sender(), self.sender());
        let tx = TransactionEnvelope::from_data_and_signer(tx, vec![&key]);
        let (effects, err) = self.inner.execute_transaction(tx).unwrap();
        assert!(err.is_none(), "tx failed: {err:?}");
        effects
    }

    /// Executes a transfer of a new coin to a random address and asserts
    /// success.
    ///
    /// Returns the transaction, its effects, and the reference of the
    /// coin that it creates.
    pub(crate) fn execute_transfer(
        &self,
    ) -> (TransactionEnvelope, TransactionEffects, ObjectReference) {
        let (transaction, _) = self.inner.transfer_txn(Address::random());
        let (effects, err) = self.inner.execute_transaction(transaction.clone()).unwrap();
        assert!(err.is_none(), "tx failed: {err:?}");
        let created = effects.created();
        assert_eq!(
            created.len(),
            1,
            "transfer_txn should create exactly 1 coin"
        );
        let created_coin = *created[0].reference();
        (transaction, effects, created_coin)
    }

    /// Executes a transfer and returns the rows that it must add to
    /// `objects_version` at checkpoint `cp`.
    pub(crate) fn execute_transfer_version_rows(&self, cp: i64) -> [StoredObjectVersion; 2] {
        let (tx, effects, coin) = self.execute_transfer();
        let gas = find_object_ref(
            effects
                .mutated()
                .iter()
                .map(OwnedObjectReference::reference),
            tx.gas()[0].object_id,
        );
        [gas, coin].map(|r| StoredObjectVersion {
            object_id: r.object_id.as_bytes().to_vec(),
            object_version: r.version.as_u64() as i64,
            cp_sequence_number: cp,
        })
    }
}

/// Starts an indexer that has ingested a simulated genesis checkpoint.
pub(crate) async fn start_indexer_at_genesis(
    level: OperationalLevel,
    database_name: &str,
) -> PgIndexerStore {
    let mut sim = TestSim::new(level, database_name);
    let pg_store = sim.start_indexer(None).await;
    indexer_wait_for_checkpoint(&pg_store, 0).await;
    pg_store
}

/// A trait for ingestion tests that need non-trivial setup or assertion.
pub(crate) trait IngestionTest {
    /// The lowest level that ingests the tables of the test.
    const MIN_LEVEL: OperationalLevel = OperationalLevel::Basic;

    /// Any values produced through the setup phase to compare against the database.
    type ExpectedState;

    /// Sets up the test fixtures.
    ///
    /// Typically creates a [`TestSim`] on `level` with the database `database_name`, executes
    /// transactions, starts the indexer and constructs any state to compare against the database.
    async fn setup(
        &self,
        level: OperationalLevel,
        database_name: &str,
    ) -> (PgIndexerStore, Self::ExpectedState);

    /// Verifies the database tables, using also the given expected state if any.
    async fn assert_ingested(
        &self,
        pg_store: &PgIndexerStore,
        state: Self::ExpectedState,
    ) -> Result<(), IndexerError>;

    /// Verifies that the tables of the test are empty.
    ///
    /// # Panics
    ///
    /// The default panics. A test with `MIN_LEVEL` above `Basic` must override it.
    async fn assert_not_ingested(&self, _pg_store: &PgIndexerStore) -> Result<(), IndexerError> {
        unimplemented!("a test with MIN_LEVEL above Basic must override assert_not_ingested")
    }

    /// Runs the test on `level`, using `database_name` as the test database.
    async fn run(&self, level: OperationalLevel, database_name: &str) -> Result<(), IndexerError> {
        let (pg_store, state) = self.setup(level, database_name).await;
        if level.includes(Self::MIN_LEVEL) {
            self.assert_ingested(&pg_store, state).await
        } else {
            self.assert_not_ingested(&pg_store).await
        }
    }
}

/// Returns the reference of the object `id` in `refs`.
pub(crate) fn find_object_ref<'a>(
    refs: impl IntoIterator<Item = &'a ObjectReference>,
    id: ObjectId,
) -> ObjectReference {
    *refs
        .into_iter()
        .find(|r| r.object_id == id)
        .unwrap_or_else(|| panic!("object {id:?} not found"))
}
