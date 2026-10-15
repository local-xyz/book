-- Asynchronous settlement lifecycle: orders carry a status, settlements pass through
-- pending -> mined -> confirmed | reverted, and both share one event sequence.
-- Stop older order book processes before applying this schema change.

-- Shared event sequence across orders and trades (Better Infra `sequence`).
CREATE SEQUENCE IF NOT EXISTS events_seq;
SELECT setval('events_seq', GREATEST(
    (SELECT COALESCE(MAX(sequence), 0) FROM orders),
    (SELECT COALESCE(MAX(sequence), 0) FROM settlements),
    1));
ALTER TABLE orders ALTER COLUMN sequence SET DEFAULT nextval('events_seq');
ALTER TABLE settlements ALTER COLUMN sequence SET DEFAULT nextval('events_seq');

-- Order lifecycle. `record` is the serialized `OrderRecord`: snake_case keys with the
-- camelCase `SignedOrder` under `order`.
ALTER TABLE orders ADD COLUMN status TEXT NOT NULL DEFAULT 'live'
    CHECK (status IN ('live', 'matched', 'cancelled', 'expired', 'invalid'));
ALTER TABLE orders ADD COLUMN maker BYTEA GENERATED ALWAYS AS
    (decode(substr(record->'order'->>'maker', 3), 'hex')) STORED;
ALTER TABLE orders ADD COLUMN expiration BIGINT GENERATED ALWAYS AS
    ((record->>'expiration')::bigint) STORED;
CREATE INDEX orders_maker ON orders (chain_id, exchange, maker, sequence);
CREATE INDEX orders_status ON orders (chain_id, exchange, status, sequence);
CREATE INDEX orders_expiration ON orders (chain_id, exchange, expiration)
    WHERE status = 'live' AND expiration IS NOT NULL;

-- Settlement lifecycle: pending | retrying -> mined -> confirmed | reverted. `retrying`
-- is an unmined settlement whose current envelope is a fee-bumped replacement.
ALTER TABLE settlements DROP CONSTRAINT settlements_status_check;
ALTER TABLE settlements ADD CONSTRAINT settlements_status_check
    CHECK (status IN ('pending', 'retrying', 'mined', 'confirmed', 'reverted'));
-- Mined settlements no longer block the Exchange; only unmined transactions do.
DROP INDEX settlements_pending_exchange;
-- Admission allows a bounded number of UNMINED transactions per operator (consecutive
-- nonces, exact-bytes rebroadcast), and recovery must be able to return a mined settlement
-- to 'pending' after a reorg while later ones are unmined, so the bound is enforced by
-- admission under the chain lock, not here.
DROP INDEX settlements_pending_operator;

-- Submission is the commitment; there is no client attempt identifier.
ALTER TABLE settlements DROP COLUMN request_id;

-- Operator nonce, previously only inside the record.
ALTER TABLE settlements ADD COLUMN nonce BIGINT;
UPDATE settlements SET nonce = (record->>'nonce')::bigint;
ALTER TABLE settlements ALTER COLUMN nonce SET NOT NULL;

-- Condition: the first 31 bytes of the taker's position identifier (`Order` is snake_case
-- and `U256` serializes as a 0x-prefixed hexadecimal quantity without leading zeros).
ALTER TABLE settlements ADD COLUMN condition_id BYTEA;
UPDATE settlements SET condition_id = substring(
    decode(lpad(ltrim(record->'plan'->'taker'->'order'->>'token_id', '0x'), 64, '0'), 'hex')
    from 1 for 31);
ALTER TABLE settlements ALTER COLUMN condition_id SET NOT NULL;
ALTER TABLE settlements ADD CONSTRAINT settlements_condition_id_check
    CHECK (octet_length(condition_id) = 31);
CREATE INDEX settlements_condition ON settlements (chain_id, exchange, condition_id, sequence);
CREATE INDEX settlements_operator_unresolved ON settlements (chain_id, operator, nonce)
    WHERE status IN ('pending', 'retrying', 'mined');

-- Every order read sums its unresolved reservations by order hash; the primary key leads
-- with settlement_id and cannot serve that lookup. (Asset reservations already have
-- settlement_asset_reservations_asset on (owner, token, token_id) from 0002.)
CREATE INDEX IF NOT EXISTS settlement_order_reservations_order_hash
    ON settlement_order_reservations (order_hash);

-- Parties are never deleted; they drive getTrades filters by account and order hash.
CREATE TABLE settlement_parties (
    settlement_id BIGINT NOT NULL REFERENCES settlements(sequence),
    order_hash BYTEA NOT NULL CHECK (octet_length(order_hash) = 32),
    account BYTEA NOT NULL CHECK (octet_length(account) = 20),
    PRIMARY KEY (settlement_id, order_hash)
);
CREATE INDEX settlement_parties_account ON settlement_parties (account, settlement_id);
CREATE INDEX settlement_parties_order ON settlement_parties (order_hash, settlement_id);
-- Backfill taker parties for existing rows. Maker parties cannot be recovered because
-- older plans did not record maker addresses.
INSERT INTO settlement_parties (settlement_id, order_hash, account)
SELECT sequence,
       decode(substr(record->'plan'->'taker'->'order'->>'id', 3), 'hex'),
       decode(substr(record->'plan'->'taker'->'order'->>'maker', 3), 'hex')
FROM settlements
WHERE record->'plan'->'taker'->'order'->>'id' IS NOT NULL
  AND record->'plan'->'taker'->'order'->>'maker' IS NOT NULL;

-- Every signed envelope of a settlement: attempt 0 is the bytes committed at admission and
-- each fee bump adds the next attempt with the same calldata and nonce. Any envelope may be
-- the one included on chain, so lookups by transaction hash resolve through this table.
-- `settlements.transaction_hash` and `settlements.raw_transaction` follow the current
-- envelope: the latest bump while unmined, the included one once a receipt is recorded.
CREATE TABLE settlement_envelopes (
    settlement_id BIGINT NOT NULL REFERENCES settlements(sequence),
    attempt INT NOT NULL CHECK (attempt >= 0),
    transaction_hash BYTEA NOT NULL UNIQUE CHECK (octet_length(transaction_hash) = 32),
    raw_transaction BYTEA NOT NULL CHECK (octet_length(raw_transaction) > 0),
    max_fee_per_gas NUMERIC(78,0) NOT NULL CHECK (max_fee_per_gas >= 0),
    max_priority_fee_per_gas NUMERIC(78,0) NOT NULL CHECK (max_priority_fee_per_gas >= 0),
    gas_limit BIGINT NOT NULL CHECK (gas_limit >= 0),
    created_at BIGINT NOT NULL,
    broadcast_attempts INT NOT NULL DEFAULT 0,
    last_broadcast_at BIGINT,
    PRIMARY KEY (settlement_id, attempt)
);
-- Existing settlements have exactly one envelope. Legacy rows did not record fees or the
-- gas limit, so those are backfilled as zero; the bytes and hash are preserved verbatim.
INSERT INTO settlement_envelopes (settlement_id, attempt, transaction_hash, raw_transaction,
    max_fee_per_gas, max_priority_fee_per_gas, gas_limit, created_at)
SELECT sequence, 0, transaction_hash, raw_transaction, 0, 0, 0,
       COALESCE((record->>'committed_at')::bigint, 0)
FROM settlements;
