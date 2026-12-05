-- LLM-868: full-text search ignores combining marks, such as the marks
-- stacked on `Z̷a̶l̸g̵o`. search_fold() composes the text (NFC), so a letter
-- with an accent of its own stays one letter, as before, and then drops
-- the marks that are left. The tsvector and the query both go through it,
-- so `Zalgo` finds `Z̷a̶l̸g̵o`. The ranges match is_combining_mark() in
-- store/issues.rs.
CREATE FUNCTION search_fold(t TEXT) RETURNS TEXT LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN regexp_replace(
        normalize(t, NFC),
        '[̀-ͯ᪰-᫿᷀-᷿⃐-⃿︠-︯]', '', 'g');

-- Rebuilds the column and its index from the stored text.
ALTER TABLE search_fts DROP COLUMN tsv;
ALTER TABLE search_fts ADD COLUMN tsv tsvector GENERATED ALWAYS AS (
    setweight(to_tsvector('simple', search_fold(title)), 'A')
        || setweight(to_tsvector('simple', search_fold(body)), 'B')
) STORED;
CREATE INDEX search_fts_tsv ON search_fts USING gin (tsv);
