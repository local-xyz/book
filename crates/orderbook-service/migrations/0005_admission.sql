-- Admission facts: maker-wide commitment columns on orders, maker-bound cancel tombstones,
-- and an operator nonce index spanning every settlement status.
-- Stop older order book processes before applying this schema change.

-- A 0x-prefixed hexadecimal quantity (how `U256` serializes inside the JSONB record) as a
-- NUMERIC, so generated columns can expose record amounts to SQL arithmetic. Strict: NULL
-- in, NULL out. Anything that is not hexadecimal raises, so a corrupt record fails the
-- migration instead of being counted as zero.
CREATE OR REPLACE FUNCTION orderbook_hex_to_numeric(hex TEXT) RETURNS NUMERIC
LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
    digits TEXT := lower(CASE WHEN left(hex, 2) = '0x' THEN substr(hex, 3) ELSE hex END);
    result NUMERIC := 0;
    digit INT;
    i INT;
BEGIN
    IF digits = '' THEN
        RAISE EXCEPTION 'empty hexadecimal quantity';
    END IF;
    FOR i IN 1..length(digits) LOOP
        digit := position(substr(digits, i, 1) IN '0123456789abcdef') - 1;
        IF digit < 0 THEN
            RAISE EXCEPTION 'invalid hexadecimal quantity: %', hex;
        END IF;
        result := result * 16 + digit;
    END LOOP;
    RETURN result;
END $$;

-- Maker-wide commitment (`committed_asset`): which asset a live order gives and how much
-- of it is still unfilled. `record->'order'` is the camelCase `SignedOrder` (`side` is
-- `"buy"` or `"sell"`, `tokenId` a hex quantity); `remaining_at_validation` is a snake_case
-- `OrderRecord` field. Generated columns backfill every existing row and follow the
-- reopen `UPDATE ... SET record` without new bind parameters.
ALTER TABLE orders ADD COLUMN side TEXT GENERATED ALWAYS AS
    (record->'order'->>'side') STORED;
ALTER TABLE orders ADD COLUMN token_id BYTEA GENERATED ALWAYS AS
    (decode(lpad(substr(record->'order'->>'tokenId', 3), 64, '0'), 'hex')) STORED;
ALTER TABLE orders ADD COLUMN remaining_at_validation NUMERIC(78,0) GENERATED ALWAYS AS
    (orderbook_hex_to_numeric(record->>'remaining_at_validation')) STORED;
-- A buy gives collateral (no token id predicate); a sell gives one position.
CREATE INDEX orders_maker_live ON orders (chain_id, exchange, maker, side, token_id)
    WHERE status = 'live';

-- A signed `cancelOrders` naming a hash this book has never accepted. The Exchange has no
-- maker-side cancel, so without this anyone holding the signed order could submit it after
-- the maker tried to cancel it. Bound to the maker: a stranger's cancel cannot block the
-- real maker. Scoped like `orders`, because the hash is domain-separated by chain and
-- Exchange. Rows are never deleted.
CREATE TABLE order_tombstones (
    chain_id TEXT NOT NULL,
    exchange BYTEA NOT NULL CHECK (octet_length(exchange) = 20),
    order_hash BYTEA NOT NULL CHECK (octet_length(order_hash) = 32),
    maker BYTEA NOT NULL CHECK (octet_length(maker) = 20),
    recorded_at BIGINT NOT NULL,
    PRIMARY KEY (chain_id, exchange, order_hash, maker)
);

-- Nonce assignment reads the operator's highest stored nonce over every status (any stored
-- nonce is consumed or will be); `settlements_operator_unresolved` from 0004 only covers
-- unresolved rows.
CREATE INDEX settlements_operator_nonce ON settlements (chain_id, operator, nonce);
