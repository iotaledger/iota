# Prometheus and Grafana monitoring for `iota-private-network`

This docker-compose configuration allows launching instances of the Prometheus and Grafana applications for monitoring of locally deployed `iota-private-network`.

In order to run this monitoring setup, you first need to have `iota-private-network` setup running, because it creates the network that Prometheus and Grafana join.

To deploy the setup, simply run `docker compose up -d`.

## P-COOL dashboards

- `IOTA Fullnode` and `IOTA Transaction Driver` use `transaction_driver_*` and
  `validator_client_*` metrics. The transaction driver dashboard keeps the
  `quorum-driver-dashboard.json` filename and `iota-quorum-driver` UID so saved links
  keep working.
- `IOTA Validators v2` includes attestation verdicts, concurrency and backpressure,
  post-consensus validation, soft locks, current and final validator scores, and
  validator v2 gRPC traffic. Its datasource and network variables resolve from the
  available options on load instead of saving a deployment-specific selection.
  Select the desired Prometheus/Mimir datasource and network when several exist.
- Some panels need metrics hidden by the default metric-group levels. Set
  `metrics.groups.transactions`, `metrics.groups.authority`, and
  `metrics.groups.checkpoints` to `debug` in the node configuration to expose the
  metrics used by these dashboards. Default exposure of the fullnode P-COOL metrics
  is tracked in [#14022](https://github.com/iotaledger/iota/issues/14022).
- Per-method validator v2 gRPC panels require
  [#14021](https://github.com/iotaledger/iota/issues/14021). Without that fix, those
  calls are labeled `method="SPAM"`; they must not be presented as a particular v2
  method. Response-header latency and whole-stream completion latency are shown
  separately; the completion histogram covers the entire authority listener and
  has no method label.

These files are provisioned by the local Docker Compose setup. Deployment
provisioning and live-dashboard changes in
`iotaledger/grafana-dashboards-provisioning` are managed separately.

## Span tracing with Tempo

This setup also includes a Tempo instance for span tracing. The IOTA nodes are configured to send spans to the Tempo instance, which can be visualized in Grafana.

Take care of the ports alignment in `tempo.yaml` and `docker-compose.yaml`. The default ports are `4317` for gRPC and `4318` for HTTP.

To navigate to the Tempo UI, open Grafana and go to "Data Sources". Select "Explore" in Tempo block and you can start querying spans.
<img src="./grafana-datasources-tempo.png" width="100%"/>

## Examining prometheus snapshots

1. Extract the snapshot tarball

```bash
tar czf prometheus-backup.tar.gz /path/to/extracted/snapshot
```

2. export the `SNAPSHOT_DIR_PATH` environment variable to point to the extracted snapshot directory

```bash
export SNAPSHOT_DIR_PATH=/path/to/extracted/snapshot
```

3. Run the following command to start a local grafana and prometheus instance with the snapshot

```bash
docker compose -f docker-compose.prom-snapshot.yaml up -d
```

4. Access grafana at `http://localhost:3000`

5. Remove the local grafana and prometheus instance after use

```bash
docker compose -f docker-compose.prom-snapshot.yaml down
```
