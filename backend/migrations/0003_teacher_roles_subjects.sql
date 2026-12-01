ALTER TABLE admin ADD COLUMN role TEXT NOT NULL DEFAULT 'admin' CHECK(role IN ('admin', 'teacher'));

CREATE TABLE IF NOT EXISTS admin_subject_access (
    admin_id INTEGER NOT NULL REFERENCES admin(id) ON DELETE CASCADE,
    subject_id TEXT NOT NULL REFERENCES subjects(id) ON DELETE CASCADE,
    PRIMARY KEY (admin_id, subject_id)
);

CREATE INDEX IF NOT EXISTS idx_admin_subject_access_subject_id
    ON admin_subject_access (subject_id);
