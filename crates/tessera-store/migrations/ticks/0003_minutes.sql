-- Volume-profile minutes a connection served: each minute's volume at each price, by aggressor
-- side, kept per dated contract and trade date as one compressed columnar block per hour, with the
-- spans of time known whole. A minute is kept only inside a span known whole.
CREATE TABLE minute_blocks (
    source     TEXT    NOT NULL,   -- the connection that served the minutes (rithmic-apex)
    instrument TEXT    NOT NULL,   -- the dated contract (NQZ6.CME)
    block      INTEGER NOT NULL,   -- start of the hour the block holds (ns)
    trade_date TEXT    NOT NULL,   -- the session's trade date (YYYY-MM-DD)
    first_t    INTEGER NOT NULL,
    last_t     INTEGER NOT NULL,
    rows       INTEGER NOT NULL,   -- price rows
    data       BLOB    NOT NULL,   -- columnar, zstd
    PRIMARY KEY (source, instrument, block)
) WITHOUT ROWID;

CREATE INDEX minute_blocks_by_date ON minute_blocks (source, instrument, trade_date);

-- Half-open spans [start, end) (ns) whose minutes are all in minute_blocks. Each lies within one
-- trade date; disjoint, merged as written.
CREATE TABLE minute_coverage (
    source     TEXT    NOT NULL,
    instrument TEXT    NOT NULL,
    start      INTEGER NOT NULL,
    end        INTEGER NOT NULL,
    trade_date TEXT    NOT NULL,
    PRIMARY KEY (source, instrument, start)
) WITHOUT ROWID;

CREATE INDEX minute_coverage_by_date ON minute_coverage (source, instrument, trade_date);
