-- Plans have no engine-local sequence. Transaction and request hashes identify settlement.
-- Stop older order book processes before applying this schema change.
UPDATE settlements SET record = record #- '{plan,id}' WHERE record->'plan' ? 'id';
