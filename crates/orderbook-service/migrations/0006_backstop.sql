-- LMSR backstop permits: the durable nonce reservation behind every `TradingPolicy` permit
-- the service signs for a residual the book could not fill. A permit reserves nothing on
-- the pool; the trader executes `buy`/`sell` with the `authorization` bytes, and the
-- recovery pass observes the outcome. Rows are inserted under the chain lock in the same
-- transaction as the order they belong to, so a signed permit is never unrecorded.
-- Stop older order book processes before applying this schema change.

-- One permit per (chain, pool, trader, nonce): the pool consumes trader nonces in order,
-- so the primary key is the reservation. Scoped by chain like every other table; the pool
-- address already domain-separates the trade digest, and `policy` is recorded so a stored
-- permit can be verified against the policy that admitted the pool.
CREATE TABLE backstop_permits (
    chain_id TEXT NOT NULL,
    policy BYTEA NOT NULL CHECK (octet_length(policy) = 20),
    pool BYTEA NOT NULL CHECK (octet_length(pool) = 20),
    trader BYTEA NOT NULL CHECK (octet_length(trader) = 20),
    nonce NUMERIC(78,0) NOT NULL CHECK (nonce >= 0 AND nonce <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    -- The taker order the residual came from.
    order_hash BYTEA NOT NULL CHECK (octet_length(order_hash) = 32),
    -- Exact trade terms as signed: collateral in for a buy, position units in for a sell.
    is_buy BOOLEAN NOT NULL,
    outcome SMALLINT NOT NULL CHECK (outcome >= 0 AND outcome <= 255),
    amount NUMERIC(78,0) NOT NULL CHECK (amount > 0 AND amount <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    minimum NUMERIC(78,0) NOT NULL CHECK (minimum >= 0 AND minimum <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    quoted_output NUMERIC(78,0) NOT NULL CHECK (quoted_output >= 0 AND quoted_output <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    -- Unix seconds: the inclusive last execution time, and the pinned block's timestamp.
    deadline BIGINT NOT NULL,
    issued_at BIGINT NOT NULL,
    -- Policy generation and pool epoch the permit was signed under; either advancing on
    -- chain invalidates the permit.
    generation NUMERIC(78,0) NOT NULL CHECK (generation >= 0 AND generation <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    policy_epoch NUMERIC(78,0) NOT NULL CHECK (policy_epoch >= 0 AND policy_epoch <= 115792089237316195423570985008687907853269984665640564039457584007913129639935),
    -- Canonical block every read behind the permit was pinned to.
    block_hash BYTEA NOT NULL CHECK (octet_length(block_hash) = 32),
    -- abi.encode(Permit, signature), passed verbatim to the pool by the trader. (Not named
    -- `authorization`: that is a reserved word in Postgres.)
    encoded_authorization BYTEA NOT NULL CHECK (octet_length(encoded_authorization) > 0),
    -- issued -> consumed (the trader's pool nonce advanced past `nonce`) | expired (a
    -- finalized block passed `deadline`, or the generation or epoch moved on).
    status TEXT NOT NULL CHECK (status IN ('issued', 'consumed', 'expired')),
    -- Operator clock at insert and at the terminal transition (unix seconds).
    recorded_at BIGINT NOT NULL,
    resolved_at BIGINT,
    PRIMARY KEY (chain_id, pool, trader, nonce)
);
-- Admission asks whether a trader already holds an outstanding permit on the pool; the
-- recovery pass walks every outstanding permit. Both only ever see `issued` rows.
CREATE INDEX backstop_permits_issued ON backstop_permits (chain_id, pool, trader)
    WHERE status = 'issued';
-- Permits by the order they were issued for, for diagnostics and tests.
CREATE INDEX backstop_permits_order ON backstop_permits (chain_id, order_hash);
