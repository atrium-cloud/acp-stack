-- The latest plan a session's agent reported, counted by entry status; NULL while the session has none.

ALTER TABLE sessions ADD COLUMN plan_total INTEGER;
ALTER TABLE sessions ADD COLUMN plan_completed INTEGER;
ALTER TABLE sessions ADD COLUMN plan_in_progress INTEGER;
