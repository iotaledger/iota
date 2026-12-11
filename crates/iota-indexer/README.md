IOTA Indexer is an off-fullnode service to serve data from the IOTA protocol, including both data directly generated from chain and derivative data.

## Architecture

![enhanced_FN](../../docs/site/static/img/operator/indexer-functions/indexer-arch.png)

> [!NOTE]
>
> - Indexer sync workers require the node to be running as a full node with the gRPC API enabled (`enable_grpc_api: true`)
> - Fullnodes expose read and transaction execution JSON-RPC APIs. Hence, transactions can be executed through fullnodes.
> - Validators expose only read-only JSON-RPC APIs.
> - Indexer instances expose read, write and extended JSON-RPC APIs.

## Database Schema

For more in depth information check the [Database Schema](./schema.md).

## Steps to run an Indexer locally

### Using docker compose (recommended)

See [pg-services-local](../../dev-tools/pg-services-local/README.md), which automatically sets up the Indexer Sync worker and the Indexer RPC worker along with a postgres database and local network.

### Using manual setup

To run an Indexer, a running postgres instance is required.

#### Database setup

You can either spin up the postgres instance as a single service via [docker-compose](../../dev-tools/pg-services-local/README.md) or manually set up it up.
If you choose for manual setup, follow the steps below:

1. Install a local [Postgres server](https://www.postgresql.org/download) and start it.

2. Install [Diesel](https://diesel.rs/):

`cargo install diesel_cli --no-default-features --features postgres`

3. Make sure you are in the `iota/crates/iota-indexer` directory and run the following command to create the database:

```sh
diesel setup --database-url="postgres://postgres:postgrespw@localhost/iota_indexer"
```

This command will create a database with the name `iota_indexer` to store the indexed data.
Per default, the user is `postgres` and the password is `postgrespw`.

In case the database already exists, you can run the following command to reset the database:

```sh
diesel database reset --database-url="postgres://postgres:postgrespw@localhost/iota_indexer"
```

#### Indexer setup

You can spin up an Indexer through the `iota-localnet start` subcommand which creates a simple local network or as a standalone service that connects to an existing fullnode.

To run the indexer as a standalone service with an existing fullnode, follow the steps below.

#### Standalone Indexer setup

- to run the indexer as a writer (Sync worker), which pulls data from a fullnode and writes data to the database

```sh
cargo run --bin iota-indexer -- --db-url "postgres://postgres:postgrespw@localhost/iota_indexer" indexer --remote-store-url "http://0.0.0.0:50051" --reset-db
```

- to run indexer as a reader which exposes a JSON RPC service with following [APIs](https://docs.iota.org/iota-api-ref).

```sh
cargo run --bin iota-indexer -- --db-url "postgres://postgres:postgrespw@localhost/iota_indexer" json-rpc-service --rpc-client-url "http://0.0.0.0:9000" --rpc-address "0.0.0.0:9124"
```

Then the JSON RPC can be accessed like this:

```sh
curl http://localhost:9124 \
--header 'content-type: application/json' \
--data '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "iota_getChainIdentifier"
}'
```

> [!NOTE]
> To have a fully functional indexer that serves data via the JSON RPC interface at `--rpc-address`, you need to run both the writer (sync worker) instance to populate the database with data from the fullnode and the reader (RPC server worker) instance to expose the API. Running only the reader will not provide data unless the database has been populated by a writer.

More available flags can be found in this [file](https://github.com/iotaledger/iota/blob/develop/crates/iota-indexer/src/lib.rs).

The indexer defines four operational levels as a stack of predefined configurations that select which tables will be ingested from the network. A lower level ingests fewer tables, so the writer can keep up with a higher rate of checkpoints. The tradeoff is that the reader services cannot support the queries that use the disabled tables of the chosen level.

The default level is `combined-event-filters`, which ingests all the tables and supports all the queries. The other levels are described in the following table, where each row lists the queries that the level adds to the queries of the lower levels.

| Level                              | JSON-RPC                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | GraphQL                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `basic`                            | Transaction execution and dry run. Lookups by key: object by ID, transaction by digest, checkpoint, epoch, protocol config, chain identifier. Transaction queries with no filter and by checkpoint, with `queryTransactionBlocks`. The events of one transaction, with `getEvents`. Coin and balance reads, Move module and type metadata, staking and system state. Transaction building. Paged queries on live objects, in the order of object ID, with no consistent view. | The same execution and lookups by key. Transaction queries with no filter, by checkpoint, and by transaction digests. The events of one transaction, through the effects of that transaction. Paged queries on live objects, in the order of object ID and then version, with no consistent view: each page reads the latest version of the objects. Thus an object that changes between two pages can appear on both pages, and an object that is created between two pages can appear on no page. Reads of an object at a specific version, if that version is still live. |
| `objects-history`                  | Lookups by key of past object versions.                                                                                                                                                                                                                                                                                                                                                                                                                                       | The same lookups of past object versions. Consistent views: all the fields of a response read the state at one checkpoint, and all the pages of a query read the same checkpoint.                                                                                                                                                                                                                                                                                                                                                                                            |
| `filtered-queries`                 | Filtered transaction queries: by sender, recipient, input object, changed object, package, module, function, and kind. `queryEvents` with each supported filter: transaction digest, sender, emitting package, emitting module, event type, and module of the event type.                                                                                                                                                                                                     | Filtered transaction queries, as in JSON-RPC. Event queries with no filter and by transaction digest.                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `combined-event-filters` (default) | No other queries.                                                                                                                                                                                                                                                                                                                                                                                                                                                             | Event queries with any filter other than the transaction digest alone.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |

To set the operational level upon start set the `--operational-level` option

```sh
iota-indexer \
  --db-url <DATABASE_URL> \
  indexer \
  --remote-store-url <REMOTE_STORE_URL> \
  --operational-level <basic|objects-history|filtered-queries|combined-event-filters>
```

For the effects on the reader services and the caveats of a level change, see [Operational levels](../../docs/content/operator/extended-data-services/iota-indexer.mdx#operational-levels) in the operator docs.

### Pruning

The indexer supports automatic pruning of historical data to control database size. Pruning removes old data based on epoch-based retention policies.

#### Configuration

Pruning is configured via the `--pruning-config-path` flag, which points to a TOML file:

```sh
cargo run --bin iota-indexer -- --db-url "postgres://postgres:postgrespw@localhost/iota_indexer" indexer --remote-store-url "http://0.0.0.0:50051" --pruning-config-path /path/to/pruning.toml
```

The TOML file specifies a default retention policy (in epochs) and optional per-table overrides:

```toml
# Default retention for all prunable tables (in epochs)
epochs_to_keep = 10

# Per-table overrides (snake_case, must match prunable table names)
[overrides]
transactions = 5
events = 5
tx_senders = 3
```

> [!NOTE]
> All retention values must be greater than 0.

#### Default behavior

- If no pruning configuration is provided, pruning is disabled.
- All prunable tables default to the `epochs_to_keep` value from the config; per-table overrides replace the default.

#### How pruning works

When an epoch boundary is crossed, retention policies are evaluated and lower bounds for each table are updated in the `watermarks` table. Actual data deletion is delayed by 2 hours after the lower bound update to protect in-flight reads from losing data mid-query. It is expected that there will be a delay before pruning effects become visible.

#### Prunable tables

When pruning is enabled, the following tables are subject to pruning:

| Strategy                                          | Tables                                                                           |
| ------------------------------------------------- | -------------------------------------------------------------------------------- |
| **Epoch partition** (drop partition)              | `transactions`, `events`                                                         |
| **By checkpoint** (DELETE)                        | `checkpoints`, `pruner_cp_watermark`                                             |
| **By transaction** (DELETE)                       | `event_*` (7 index tables), `tx_*` (10 index tables including `tx_global_order`) |
| **By global sequence number** (DELETE with LIMIT) | `optimistic_transactions`                                                        |

### Restore from a formal snapshot

The indexer can initialize its database from a formal snapshot of the network instead of ingesting every checkpoint from genesis. A formal snapshot is a minimal, cryptographically verifiable capture of the end-of-epoch object state. Full nodes bootstrap from the same snapshots.

For a target epoch, restoring the indexer involves downloading the snapshot, verifying it against the committee chain, and writing the live object state plus the epoch, protocol, and other data derived from it (display, packages, object-version mapping).

The `restore` command exposes `run` and `available-epochs`:

```sh
iota-indexer restore --network <mainnet|testnet|devnet> run [OPTIONS]
      --staging-path <STAGING_PATH>   Local directory to stage the downloaded MANIFEST and .ref files
      --genesis-path <GENESIS_PATH>   Path to the genesis blob used to verify the snapshot
      --epoch <EPOCH>                 Epoch to download [default: latest available]
      --num-parallel-downloads <N>    Parallel downloads [default: host available parallelism]
```

`--genesis-path` is the network's genesis blob: the trusted resource the committee chain is verified against, and the snapshot is in turn verified against that committee chain.

To list the epochs for which a formal snapshot is available:

```sh
# epochs are returned as a sorted JSON array, newest first
iota-indexer restore --network <mainnet|testnet|devnet> available-epochs [| jq .[i] ] # i: 0,1,2,...
```

When the restore finishes it leaves the database at the target epoch's final checkpoint, and the prunable history tables only start populating from the checkpoints that follow the restore point. So, when configuring a retention policy, the restore epoch must sit at least a full retention window behind the tip. For example, to keep 30 epochs of data, restore from an epoch about 30 epochs behind the tip.

> [!WARNING]
> Like `--reset-db`, `restore` drops every table and re-applies all migrations before restoring. Run it only against a database you intend to rebuild or initialize, since it affects any reader sharing the same database.

### Backfilling of data

Sometimes when the schema changes (e.g. adding a new table or column), backfilling may be required to populate historical data.
The CLI provides a `run-backfill` command to facilitate this process:

```sh
Usage: iota-indexer run-backfill [OPTIONS] <START> <END> <COMMAND>

Commands:
  sql        Run a SQL backfill
  ingestion  Run a backfill driven by the ingestion engine
  help       Print this message or the help of the given subcommand(s)

Arguments:
  <START>  Start of the range to backfill, inclusive. It can be a checkpoint number or an epoch or any other identifier that
           can be used to slice the backfill range
  <END>    End of the range to backfill, inclusive

Options:
      --max-concurrency <MAX_CONCURRENCY>  Maximum number of concurrent tasks to run [default: 10]
      --chunk-size <CHUNK_SIZE>            Size of the data chunks processed per task [default: 1000]
  -h, --help                               Print help
```

It supports following backfill options:

- `sql`: Executes a SQL statement directly against the database in chunks, filtering on a specified column (typically a sequence number). Conflict resolution is handled automatically with `ON CONFLICT DO NOTHING`.
- `ingestion`: Fetches and buffers checkpoint data from a provided ingestion source, then slices the buffered checkpoint data into chunks to backfill the database. It needs a checkpoint source, at least one of:
  - `--remote-store-url` pointing at a fullnode gRPC endpoint (e.g. `http://0.0.0.0:50051`).
  - `--remote-store-url` pointing at a historical checkpoint store hosting batched checkpoint files (e.g. `https://checkpoints.mainnet.iota.cafe/ingestion/historical`).
  - `--data-ingestion-path` pointing at a local directory containing checkpoint (`.chk`) files.

  Optionally a live checkpoint store (`--live-checkpoints-store-url`) that serves the latest checkpoints not yet in the historical archive. Combine it with a historical `--remote-store-url` when the backfill range reaches the network tip.

#### Backfill job: `tx-wrapped-or-deleted-objects`

This job backfills the `tx_wrapped_or_deleted_objects` table, which indexes transactions that either wrapped or deleted given objects.
Replace `<START>` and `<END>` with the desired checkpoint range to backfill (e.g., `0` `10000`, both inclusive), and `<REMOTE_STORE_URL>` with the fullnode gRPC URL or historical checkpoint store URL used to fetch checkpoint data.

#### Backfill job: `object-changes-unwrapped`

This job backfills the information about unwrapped objects to the `transactions` table.
Replace `<START>` and `<END>` with the desired checkpoint range to backfill (e.g., `0` `10000`, both inclusive), and `<REMOTE_STORE_URL>` with the fullnode gRPC URL or historical checkpoint store URL used to fetch checkpoint data.

```sh
cargo run --bin iota-indexer -- --database-url <DATABASE_URL> run-backfill <START> <END> ingestion tx-wrapped-or-deleted-objects --remote-store-url <REMOTE_STORE_URL>
```

#### Error Handling

If any errors occur during the backfill, the error log will indicate the exact chunk (`{start}`-`{end}`) where the failure occurred. To prevent data gaps, you can restart the backfill from the calculated restart point:

`restart_from = failed_chunk_start - (max_concurrency * chunk_size)`

This ensures any unprocessed chunks are covered also in the worst-case, preventing data gaps.

### DB reset

To wipe the database, make sure you are in the `iota/crates/iota-indexer` directory and run following command. In case of schema changes in `.sql` files, this will also update corresponding `schema.rs` file:

```sh
diesel database reset --database-url="postgres://postgres:postgrespw@localhost/iota_indexer"
```

### CLI Reference

To view help information:

```sh
cargo run --bin iota-indexer -- help
```

### Experimental Features

#### Historic Fallback (REST KV Store)

The indexer supports an experimental historic fallback feature via the `--fallback-kv-url` flag.
This feature allows the indexer to fall back to a REST KV store for historical data when it's not available in the primary database.
It depends on the API served by the `iota-rest-kv` crate, which is still being finalized and subject to change.

> [!WARNING]
> This is an experimental feature and is subject to change without notice.

### Running tests

To run the tests, a running postgres instance is required.

```sh
docker run --name iota-indexer-tests -e POSTGRES_PASSWORD=postgrespw -e POSTGRES_USER=postgres -e POSTGRES_DB=iota_indexer -d -p 5432:5432 postgres
```

The crate provides following tests currently:

- unit tests for DB models (objects, events) which test the conversion between the database representation and the Rust representation of the objects and events.
- unit tests for the DB query filters, which test the conversion of filters to the correct SQL queries.
- integration tests (see [ingestion_tests](tests/ingestion_tests/)) to make sure the indexer correctly indexes transaction data from a full node by comparing the data in the database with the data received from the fullnode.
- rpc tests (see [rpc-tests](tests/rpc-tests/main.rs))

> [!NOTE]
> rpc tests which relies on postgres for every test it applies migrations, we need to run tests sequentially to avoid errors

```sh
# run tests requiring only postgres integration
cargo test --features pg_integration
# run rpc tests with shared runtime
cargo test --profile simulator --features shared_test_runtime
```

> [!NOTE]
> CI runs the rpc tests with cargo's test profile instead of the `simulator` profile, so it can reuse the build of the other workspace tests. The test profile is not optimized, so waits in CI take longer than in a local run with the command above. If an rpc test times out only in CI, the wait may need a longer timeout.

For a better testing experience is possible to use [nextest](https://nexte.st/)

> [!NOTE]
> rpc tests which rely on a shared runtime are not supported with `nextest`
>
> This is because `cargo nextest` process-per-test execution model makes extremely difficult to share state and resources between tests.
>
> On the other hand `cargo test` does not run tests in separate processes by default. This means that tests can share state and resources.

```sh
# run tests requiring only postgres integration
cargo nextest run --features pg_integration
```
