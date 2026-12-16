-- The latest plan a session's agent reported, counted by entry status; NULL while the session has none.

ALTER TABLE sessions ADD COLUMN plan_total integer;
ALTER TABLE sessions ADD COLUMN plan_completed integer;
ALTER TABLE sessions ADD COLUMN plan_in_progress integer;
