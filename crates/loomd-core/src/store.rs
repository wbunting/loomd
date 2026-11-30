use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{CoreError, Result};

/// Metadata for a persisted `loomd` session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    pub cwd: String,
    pub native_session_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Individual conversation turn/message persisted in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub provider: String,
    pub model: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// SQLite-backed session & transcript store enabling `--resume`, `--continue`, and `/handoff`.
pub struct SessionStore {
    conn: Connection,
}

impl SessionStore {
    /// Open or create the SQLite session database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// Open an in-memory SQLite store (useful for tests or ephemeral sessions).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            r"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                cwd TEXT NOT NULL,
                native_session_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                created_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id, id);
            CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);
            ",
        )?;
        Ok(())
    }

    pub fn create_session(
        &self,
        title: &str,
        provider: &str,
        model: Option<&str>,
        cwd: &str,
        native_session_id: Option<&str>,
    ) -> Result<SessionRecord> {
        let now = Utc::now();
        let id = Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO sessions (id, title, provider, model, cwd, native_session_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                title,
                provider,
                model,
                cwd,
                native_session_id,
                now.to_rfc3339(),
                now.to_rfc3339()
            ],
        )?;
        Ok(SessionRecord {
            id,
            title: title.to_owned(),
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
            cwd: cwd.to_owned(),
            native_session_id: native_session_id.map(str::to_owned),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn update_session_runtime(
        &self,
        session_id: &str,
        provider: &str,
        model: Option<&str>,
        native_session_id: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE sessions
             SET provider = ?2,
                 model = COALESCE(?3, model),
                 native_session_id = CASE WHEN provider != ?2 OR ?2 = 'auto' THEN ?4 ELSE COALESCE(?4, native_session_id) END,
                 updated_at = ?5
             WHERE id = ?1",
            params![session_id, provider, model, native_session_id, now],
        )?;
        Ok(())
    }

    pub fn set_native_session_id(
        &self,
        session_id: &str,
        native_session_id: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE sessions SET native_session_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![session_id, native_session_id, now],
        )?;
        Ok(())
    }

    pub fn rename_session(&self, session_id: &str, title: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![session_id, title, now],
        )?;
        Ok(())
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        provider: &str,
        model: Option<&str>,
    ) -> Result<i64> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO messages (session_id, role, content, provider, model, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![session_id, role, content, provider, model, now],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now],
        )?;
        Ok(id)
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, title, provider, model, cwd, native_session_id, created_at, updated_at
                 FROM sessions WHERE id = ?1 OR id LIKE ?2 LIMIT 1",
                params![id, format!("{id}%")],
                row_to_session,
            )
            .optional()?;
        Ok(row)
    }

    pub fn latest_session(&self, cwd: Option<&str>) -> Result<Option<SessionRecord>> {
        let row = if let Some(dir) = cwd {
            self.conn
                .query_row(
                    "SELECT id, title, provider, model, cwd, native_session_id, created_at, updated_at
                     FROM sessions WHERE cwd = ?1 ORDER BY updated_at DESC LIMIT 1",
                    params![dir],
                    row_to_session,
                )
                .optional()?
        } else {
            self.conn
                .query_row(
                    "SELECT id, title, provider, model, cwd, native_session_id, created_at, updated_at
                     FROM sessions ORDER BY updated_at DESC LIMIT 1",
                    [],
                    row_to_session,
                )
                .optional()?
        };
        Ok(row)
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, provider, model, cwd, native_session_id, created_at, updated_at
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![limit_i64], row_to_session)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_messages(&self, session_id: &str) -> Result<Vec<SessionMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, role, content, provider, model, created_at
             FROM messages WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                let ts: String = row.get(6)?;
                Ok(SessionMessage {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    provider: row.get(4)?,
                    model: row.get(5)?,
                    created_at: DateTime::parse_from_rfc3339(&ts)
                        .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<bool> {
        let count = self
            .conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
        Ok(count > 0)
    }

    /// Synthesize a structured handoff context block so another provider can seamlessly
    /// continue a conversation started on a different CLI harness.
    pub fn build_handoff_context(&self, session_id: &str, max_chars: usize) -> Result<String> {
        let session = self
            .get_session(session_id)?
            .ok_or_else(|| CoreError::SessionNotFound(session_id.to_owned()))?;
        let messages = self.get_messages(&session.id)?;

        let mut body = String::new();
        for msg in &messages {
            let role = msg.role.to_ascii_uppercase();
            let entry = format!("[{role} ({})]\n{}\n\n", msg.provider, msg.content.trim());
            body.push_str(&entry);
        }

        // Keep the tail if transcript exceeds budget so the freshest context survives.
        let transcript = if body.len() > max_chars {
            let cut = body.len().saturating_sub(max_chars);
            let boundary = body.ceil_char_boundary(cut);
            format!("[...earlier turns truncated...]\n{}", &body[boundary..])
        } else {
            body
        };

        Ok(format!(
            "<loomd_handoff session_id=\"{}\" previous_provider=\"{}\" cwd=\"{}\">\n\
             The user switched providers mid-conversation. Below is the exact prior transcript.\n\
             Continue naturally from this context without repeating prior answers.\n\n\
             {transcript}\
             </loomd_handoff>",
            session.id, session.provider, session.cwd
        ))
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let created_raw: String = row.get(6)?;
    let updated_raw: String = row.get(7)?;
    Ok(SessionRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        provider: row.get(2)?,
        model: row.get(3)?,
        cwd: row.get(4)?,
        native_session_id: row.get(5)?,
        created_at: DateTime::parse_from_rfc3339(&created_raw)
            .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
        updated_at: DateTime::parse_from_rfc3339(&updated_raw)
            .map_or_else(|_| Utc::now(), |dt| dt.with_timezone(&Utc)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_lifecycle_and_handoff() {
        let store = SessionStore::open_in_memory().unwrap();
        let sess = store
            .create_session("Test session", "pi", Some("gpt-6.1-sol"), "/tmp", None)
            .unwrap();
        store
            .append_message(&sess.id, "user", "Secret token is PINEAPPLE-42", "pi", None)
            .unwrap();
        store
            .append_message(&sess.id, "assistant", "Noted PINEAPPLE-42.", "pi", None)
            .unwrap();

        let fetched = store.get_session(&sess.id[..8]).unwrap().unwrap();
        assert_eq!(fetched.id, sess.id);

        let msgs = store.get_messages(&sess.id).unwrap();
        assert_eq!(msgs.len(), 2);

        let handoff = store.build_handoff_context(&sess.id, 4000).unwrap();
        assert!(handoff.contains("PINEAPPLE-42"));
        assert!(handoff.contains("previous_provider=\"pi\""));
    }
}
