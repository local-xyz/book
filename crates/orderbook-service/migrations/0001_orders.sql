-- The pool uses the dedicated orderbook schema, including for SQLx migration history.
CREATE TABLE orders (
    sequence BIGSERIAL PRIMARY KEY,
    chain_id TEXT NOT NULL,
    exchange BYTEA NOT NULL CHECK (octet_length(exchange) = 20),
    order_hash BYTEA NOT NULL CHECK (octet_length(order_hash) = 32),
    condition_id BYTEA NOT NULL CHECK (octet_length(condition_id) = 31),
    record JSONB NOT NULL,
    UNIQUE (chain_id, exchange, order_hash)
);
CREATE INDEX orders_condition_arrival ON orders (chain_id, exchange, condition_id, sequence);
