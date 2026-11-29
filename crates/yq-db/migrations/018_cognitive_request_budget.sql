CREATE TABLE cognitive_daily_request_budget (
    day DATE PRIMARY KEY,
    reserved INTEGER NOT NULL CHECK (reserved BETWEEN 0 AND 10000)
);
