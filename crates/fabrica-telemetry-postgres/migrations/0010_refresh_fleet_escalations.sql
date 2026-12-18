-- Keep concurrent projection writes from racing the Rust evidence replay.
-- Fleet reads can continue until the refreshed summaries commit.
LOCK TABLE fleet_escalations IN SHARE ROW EXCLUSIVE MODE;
