-- LLM-868: Postgres migration 0006_search_fold.sql makes full-text search
-- drop combining marks. SQLite's unicode61 tokenizer cannot drop them, so
-- its schema stays as it is. This file keeps the two migration folders in
-- step, as every schema change needs a migration in both.
SELECT 1;
