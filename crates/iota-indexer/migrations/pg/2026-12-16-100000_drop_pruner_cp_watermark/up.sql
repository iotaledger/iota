DROP TABLE IF EXISTS pruner_cp_watermark;
DELETE FROM watermarks WHERE entity = 'pruner_cp_watermark';
