-- Slack: an order is for its shares. A buy filled below its limit gets its shares for less
-- collateral than it offered; the book gives the difference up with the settlement, but the
-- Exchange still counts it (it has nothing to fill it with). Slack is tracked apart from the
-- fill so the book's `remaining` is what the order still wants at its limit while the chain's
-- remaining stays `remaining + reserved + slack`. A sell never has slack.
-- Stop older order book processes before applying this schema change.

-- Slack a settlement's taker gives up, next to the fill it reserves. Per settlement: it
-- stands while the settlement is unresolved or confirmed, and comes back when the
-- settlement fails (the reservation row goes with it). Makers always record zero.
ALTER TABLE settlement_order_reservations ADD COLUMN slack NUMERIC(78,0) NOT NULL DEFAULT 0
    CHECK (slack >= 0 AND slack <= 115792089237316195423570985008687907853269984665640564039457584007913129639935);

-- Slack of confirmed settlements, applied at finality like `settled_amount`; reset with it
-- on resubmission.
ALTER TABLE orders ADD COLUMN slack_amount NUMERIC(78,0) NOT NULL DEFAULT 0
    CHECK (slack_amount >= 0 AND slack_amount <= 115792089237316195423570985008687907853269984665640564039457584007913129639935);
