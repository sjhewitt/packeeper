-- Some banks give a transaction a new ID, or new text, in a later download.
-- The import then marks the row as a possible duplicate of a transaction that
-- is already in the books, and skips it unless the treasurer says otherwise.
-- The skipped row's key is kept here, so the next import knows the row.
CREATE TABLE bank_ref_aliases (
    id              INTEGER PRIMARY KEY,
    transaction_id  INTEGER NOT NULL REFERENCES transactions (id) ON DELETE CASCADE,
    bank_ref        TEXT NOT NULL,
    import_batch_id INTEGER NOT NULL REFERENCES import_batches (id) ON DELETE CASCADE,
    UNIQUE (transaction_id, bank_ref)
);
CREATE INDEX bank_ref_aliases_ref ON bank_ref_aliases (bank_ref);
CREATE INDEX bank_ref_aliases_batch ON bank_ref_aliases (import_batch_id);

-- Rows that an import skipped as possible duplicates.
ALTER TABLE import_batches ADD COLUMN rows_possible INTEGER NOT NULL DEFAULT 0;
