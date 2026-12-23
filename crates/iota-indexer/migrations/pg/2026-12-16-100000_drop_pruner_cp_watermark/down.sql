CREATE TABLE pruner_cp_watermark (
    checkpoint_sequence_number  BIGINT       PRIMARY KEY,
    min_tx_sequence_number      BIGINT       NOT NULL,
    max_tx_sequence_number      BIGINT       NOT NULL
);
ALTER TABLE pruner_cp_watermark SET (autovacuum_vacuum_scale_factor=0.01, autovacuum_vacuum_cost_limit=500);

INSERT INTO pruner_cp_watermark (checkpoint_sequence_number, min_tx_sequence_number, max_tx_sequence_number)
SELECT sequence_number, min_tx_sequence_number, max_tx_sequence_number
FROM checkpoints
WHERE min_tx_sequence_number IS NOT NULL AND max_tx_sequence_number IS NOT NULL;

INSERT INTO watermarks (
    entity, current_epoch, max_committed_cp, max_committed_tx, min_available_epoch,
    min_bounds_updated_at_timestamp_ms, lowest_unpruned_key, min_available_tx, min_available_cp
)
SELECT
    'pruner_cp_watermark', current_epoch, max_committed_cp, max_committed_tx, min_available_epoch,
    min_bounds_updated_at_timestamp_ms, lowest_unpruned_key, min_available_tx, min_available_cp
FROM watermarks
WHERE entity = 'checkpoints'
ON CONFLICT (entity) DO NOTHING;
