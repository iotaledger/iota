# IOTA gRPC API

This crate implements a gRPC API for IOTA. Clients can subscribe to real-time data streams, enabling low-latency access to on-chain data as it is produced.

## Field Masks

Many endpoints support [field masks](https://protobuf.dev/reference/protobuf/google.protobuf/#field-mask) via an optional `read_mask` parameter. A field mask lets clients specify exactly which fields to include in the response, reducing bandwidth and processing overhead. When no field mask is provided, all fields are returned by default.

Endpoints that support field masks are marked with **[FM]** below.

## Features

The gRPC API provides the following services:

### Ledger Service

- `GetHealth`: Check node health with optional latency threshold.
- `GetServiceInfo`: Query service state (chain ID, epoch, checkpoint height, etc.).
- `GetObjects` **[FM]**: Stream objects by reference.
- `GetTransactions` **[FM]**: Stream transactions by digest.
- `GetCheckpoint` **[FM]**: Stream checkpoint data by sequence number, digest, or latest, with transaction and event filtering.
- `StreamCheckpoints` **[FM]**: Stream checkpoints with filtering and progress reporting.
- `GetEpoch` **[FM]**: Query epoch information.

### Transaction Execution Service

- `ExecuteTransactions` **[FM]**: Execute a batch of transactions sequentially, with per-item error handling and configurable checkpoint inclusion waiting.
- `SimulateTransactions` **[FM]**: Simulate a batch of transactions (with suggested gas price), with per-item error handling and configurable checkpoint inclusion waiting.
- `ViewFunctionCalls` **[FM]**: Call a batch of `#[view]` Move functions and return their values, without producing on-chain effects, with per-item error handling.

### State Service

- `ListDynamicFields` **[FM]**: List dynamic fields owned by a parent object with pagination.
- `ListOwnedObjects` **[FM]**: List objects owned by an address with optional type filtering and pagination.
- `GetCoinInfo`: Get coin metadata, treasury cap, and regulated coin metadata.
- `ListSmartAccountsByKey` **[FM]**: List the SmartAccounts a public key is attached to, with pagination.

### Move Package Service

- `ListPackageVersions`: List all versions of a Move package with pagination.

## Usage

The `iota-grpc-server` crate implements the gRPC services. The `iota-node` crate integrates and starts this gRPC server if `enable-grpc-api` is set to `true` and `grpc-api-config` is configured.

Shared gRPC clients are provided by the [`iota-sdk-grpc-client`](https://github.com/iotaledger/iota-rust-sdk/tree/develop/crates/iota-sdk-grpc-client) crate in the [iota-rust-sdk](https://github.com/iotaledger/iota-rust-sdk):

- `Client`: Factory for creating service-specific clients (`ledger_service_client()`, `execution_service_client()`, `state_service_client()`, `move_package_service_client()`).

These clients should be used by downstream consumers to ensure all consumers use the same, up-to-date protocol and data model.

**Configuration Example:**

```yaml
# In your node config file (e.g., fullnode.yaml)
enable-grpc-api: true
grpc-api-config:
  address: "0.0.0.0:50051"
  broadcast-buffer-size: 100
  max-message-size-bytes: 134217728
  max-json-move-value-size: 1048576
  max-execute-transaction-batch-size: 20
  max-simulate-transaction-batch-size: 20
  max-view-function-call-batch-size: 20
  max-checkpoint-inclusion-timeout-ms: 60000
```

`ListOwnedObjects` and `ListDynamicFields` read all pages of one query from the same snapshot of the node's indexes, so the set of entries does not change while the node indexes new checkpoints. The page token names the snapshot. The JSON-RPC `getOwnedObjects`, `getCoins` and `getAllCoins` do the same, so the settings live outside `grpc-api-config`:

```yaml
rpc-indexes-config:
  page-snapshots:
    # How long a snapshot is kept after a page that had a next page. 0 turns snapshots off.
    idle-timeout-ms: 10000
    # How long a snapshot is kept at most, however often it is used (at most 10 minutes).
    max-lifetime-ms: 300000
    # How many snapshots are kept at most. Beyond that, new queries read the current state. 0 turns snapshots off.
    max-snapshots: 4096
```

A snapshot is kept only once a page is followed by another one. Each snapshot keeps RocksDB from compacting away the index rows overwritten or deleted since it was taken, and keeps the object versions they name from being pruned, so longer limits cost disk space and can delay pruning by up to `max-lifetime-ms`. A page whose snapshot is gone reads from a new snapshot of the latest checkpoint. Objects on later pages are the versions as of the first page's checkpoint, so a client that has changed its objects since, for example by merging coins, should start a new query without a page token to get their latest versions.

`ListDynamicFields` takes only the field ids from the snapshot. A page whose read mask asks for more than `parent` and `field_id` reads each field's object at its latest version, and skips fields removed since the first page, which a page that asks only for `parent` and `field_id` still lists.

**Client Example:**

```rust
use iota_sdk_grpc_client::Client;

// Connect to gRPC node
let client = Client::new("http://localhost:50051").await?;

// Get a service-specific client
let mut ledger = client.ledger_service_client();
let mut execution = client.execution_service_client();
let mut state = client.state_service_client();
let mut packages = client.move_package_service_client();
```

Proto definitions are in the [`iota-sdk-grpc-types`](https://github.com/iotaledger/iota-rust-sdk/tree/develop/crates/iota-sdk-grpc-types/proto/iota/grpc/v1) crate in the [iota-rust-sdk](https://github.com/iotaledger/iota-rust-sdk).
