-- Public trade id (`Trade.id`): keccak256(abi.encode(takerHash, makerHashes,
-- makerFillAmounts, sequence)) over the stored plan, indexed so `getTrades { id }` is one
-- index probe rather than a walk over every settlement.
-- Stop older order book processes before applying this schema change.

-- Nullable only for rows that predate this migration. PostgreSQL has no keccak256, so
-- `OrderBookStorage::connect` fills them from `record` right after migrating, before the
-- service serves a request; every row written since carries its id from insertion.
ALTER TABLE settlements ADD COLUMN trade_id BYTEA
    CHECK (trade_id IS NULL OR octet_length(trade_id) = 32);
CREATE UNIQUE INDEX settlements_trade_id ON settlements (chain_id, exchange, trade_id);
