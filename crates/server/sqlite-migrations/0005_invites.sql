-- Accounts are created with a single-use invite from an administrator. Only a
-- hash of the code is kept, so a copy of the database cannot be used to join.
CREATE TABLE invites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    code_hash BLOB NOT NULL UNIQUE,
    note TEXT NOT NULL DEFAULT '',
    created_by INTEGER REFERENCES authors(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    expires_at TEXT NOT NULL,
    used_by INTEGER REFERENCES authors(id) ON DELETE SET NULL,
    used_at TEXT
);
