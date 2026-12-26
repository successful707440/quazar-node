-- Aya proposes; citizens of status order execution (ст. 5.8).
CREATE TABLE IF NOT EXISTS aya_proposals (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    article TEXT,
    status TEXT NOT NULL,
    proposer TEXT NOT NULL,
    orders_for INT NOT NULL DEFAULT 0,
    threshold INT NOT NULL,
    ordered_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS aya_proposal_orders (
    proposal_id TEXT NOT NULL REFERENCES aya_proposals(id) ON DELETE CASCADE,
    citizen_id TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (proposal_id, citizen_id)
);

CREATE INDEX IF NOT EXISTS idx_aya_proposals_status ON aya_proposals (status);
