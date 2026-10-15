-- Signed transactions are committed before broadcast, and remain pending until final proof.
CREATE TABLE settlements (
    sequence BIGSERIAL PRIMARY KEY,
    chain_id TEXT NOT NULL,
    exchange BYTEA NOT NULL CHECK (octet_length(exchange) = 20),
    operator BYTEA NOT NULL CHECK (octet_length(operator) = 20),
    request_id BYTEA NOT NULL CHECK (octet_length(request_id) = 32),
    transaction_hash BYTEA NOT NULL CHECK (octet_length(transaction_hash) = 32),
    taker_order_hash BYTEA NOT NULL CHECK (octet_length(taker_order_hash) = 32),
    status TEXT NOT NULL CHECK (status IN ('pending', 'confirmed', 'reverted')),
    record JSONB NOT NULL,
    raw_transaction BYTEA NOT NULL CHECK (octet_length(raw_transaction) > 0),
    UNIQUE (chain_id, exchange, transaction_hash),
    UNIQUE (chain_id, exchange, request_id)
);
CREATE UNIQUE INDEX settlements_pending_operator ON settlements (chain_id, operator)
    WHERE status = 'pending';
CREATE UNIQUE INDEX settlements_pending_exchange ON settlements (chain_id, exchange)
    WHERE status = 'pending';
CREATE INDEX settlements_taker ON settlements (chain_id, exchange, taker_order_hash, sequence DESC);

CREATE TABLE settlement_order_reservations (
    settlement_id BIGINT NOT NULL REFERENCES settlements(sequence),
    order_hash BYTEA NOT NULL CHECK (octet_length(order_hash) = 32),
    amount NUMERIC(78,0) NOT NULL CHECK (amount > 0 AND amount <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    PRIMARY KEY (settlement_id, order_hash)
);
CREATE TABLE settlement_asset_reservations (
    settlement_id BIGINT NOT NULL REFERENCES settlements(sequence),
    owner BYTEA NOT NULL CHECK (octet_length(owner) = 20),
    token BYTEA NOT NULL CHECK (octet_length(token) = 20),
    -- Empty bytes identify fungible collateral; a 32-byte value identifies a position.
    token_id BYTEA NOT NULL CHECK (octet_length(token_id) IN (0, 32)),
    amount NUMERIC(78,0) NOT NULL CHECK (amount > 0 AND amount <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    PRIMARY KEY (settlement_id, owner, token, token_id)
);
CREATE INDEX settlement_asset_reservations_asset ON settlement_asset_reservations (owner, token, token_id);
ALTER TABLE orders ADD COLUMN settled_amount NUMERIC(78,0) NOT NULL DEFAULT 0
    CHECK (settled_amount >= 0 AND settled_amount <= 115792089237316195423570985008687907853269984665640564039457584007913129639935);
