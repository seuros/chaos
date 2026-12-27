CREATE TABLE journal_resume_pages (
    process_id TEXT NOT NULL REFERENCES processes(id) ON DELETE CASCADE,
    first_seq INTEGER NOT NULL CHECK (first_seq >= 0),
    end_seq INTEGER NOT NULL CHECK (end_seq > first_seq),
    body BLOB NOT NULL,
    PRIMARY KEY (process_id, first_seq)
);

CREATE TRIGGER journal_resume_update AFTER UPDATE ON journal_entries
BEGIN
    DELETE FROM journal_resume_pages
    WHERE process_id = OLD.process_id AND first_seq <= OLD.seq AND end_seq > OLD.seq;
END;

CREATE TRIGGER journal_resume_delete AFTER DELETE ON journal_entries
BEGIN
    DELETE FROM journal_resume_pages
    WHERE process_id = OLD.process_id AND first_seq <= OLD.seq AND end_seq > OLD.seq;
END;
