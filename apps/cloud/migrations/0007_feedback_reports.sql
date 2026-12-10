CREATE TABLE feedback_reports (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  at TEXT NOT NULL
);
CREATE INDEX feedback_reports_by_user ON feedback_reports (user_id, at DESC);
