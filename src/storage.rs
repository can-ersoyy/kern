use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{EffortLevel, PermissionMode};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub permission_mode: PermissionMode,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageStats {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
}

impl UsageStats {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.thinking_tokens
    }

    pub fn add_assign(&mut self, other: &UsageStats) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.thinking_tokens += other.thinking_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cost_usd += other.cost_usd;
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CooldownRecord {
    pub provider: String,
    pub reason: String,
    pub cooldown_until: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CompactionRecord {
    #[allow(dead_code)]
    pub session_id: String,
    pub up_to_turn_id: i64,
    pub summary: String,
}

#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
}

impl Storage {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("Failed to open SQLite DB at {}", path.display()))?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.migrate()?;
        Ok(store)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                workspace TEXT NOT NULL,
                permission_mode TEXT NOT NULL DEFAULT 'code',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS provider_sessions (
                kern_session_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                native_session_id TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (kern_session_id, provider),
                FOREIGN KEY (kern_session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                provider TEXT,
                model TEXT,
                effort TEXT,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL NOT NULL DEFAULT 0.0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS usage_ledger (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                session_id TEXT,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                thinking_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL NOT NULL DEFAULT 0.0,
                recorded_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_usage_ledger_provider_time
                ON usage_ledger(provider, recorded_at);

            CREATE TABLE IF NOT EXISTS provider_cooldowns (
                provider TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                cooldown_until TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS session_compactions (
                session_id TEXT PRIMARY KEY,
                up_to_turn_id INTEGER NOT NULL,
                summary TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );
            "#,
        )?;
        Ok(())
    }

    pub fn create_session(
        &self,
        title: &str,
        workspace: &str,
        mode: PermissionMode,
    ) -> Result<SessionRecord> {
        let now = Utc::now();
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, workspace, permission_mode, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                title,
                workspace,
                mode.as_str(),
                now.to_rfc3339(),
                now.to_rfc3339()
            ],
        )?;
        Ok(SessionRecord {
            id,
            title: title.to_string(),
            workspace: workspace.to_string(),
            permission_mode: mode,
            created_at: now,
            updated_at: now,
        })
    }

    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, workspace, permission_mode, created_at, updated_at
             FROM sessions ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let mode_str: String = row.get(3)?;
            let created_str: String = row.get(4)?;
            let updated_str: String = row.get(5)?;
            Ok(SessionRecord {
                id: row.get(0)?,
                title: row.get(1)?,
                workspace: row.get(2)?,
                permission_mode: mode_str.parse().unwrap_or(PermissionMode::Code),
                created_at: DateTime::parse_from_rfc3339(&created_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                updated_at: DateTime::parse_from_rfc3339(&updated_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn find_session(&self, query: &str) -> Result<Option<SessionRecord>> {
        let q = query.trim().to_ascii_lowercase();
        let sessions = self.list_sessions(200)?;
        if q.is_empty() || q == "last" || q == "latest" {
            return Ok(sessions.into_iter().next());
        }
        // 1. Exact or prefix ID match
        if let Some(s) = sessions
            .iter()
            .find(|s| s.id.to_ascii_lowercase().starts_with(&q))
        {
            return Ok(Some(s.clone()));
        }
        // 2. Title substring match
        Ok(sessions
            .into_iter()
            .find(|s| s.title.to_ascii_lowercase().contains(&q)))
    }

    pub fn latest_session_for_workspace(&self, workspace: &str) -> Result<Option<SessionRecord>> {
        let sessions = self.list_sessions(200)?;
        Ok(sessions.into_iter().find(|s| s.workspace == workspace))
    }

    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![title, Utc::now().to_rfc3339(), session_id],
        )?;
        Ok(())
    }

    pub fn update_session_mode(&self, session_id: &str, mode: PermissionMode) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET permission_mode = ?1, updated_at = ?2 WHERE id = ?3",
            params![mode.as_str(), Utc::now().to_rfc3339(), session_id],
        )?;
        Ok(())
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
        Ok(())
    }

    pub fn set_native_session_id(
        &self,
        kern_session_id: &str,
        provider: &str,
        native_session_id: &str,
    ) -> Result<()> {
        if native_session_id.trim().is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO provider_sessions (kern_session_id, provider, native_session_id, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(kern_session_id, provider)
             DO UPDATE SET native_session_id = excluded.native_session_id, updated_at = excluded.updated_at",
            params![
                kern_session_id,
                provider,
                native_session_id,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn get_native_session_id(
        &self,
        kern_session_id: &str,
        provider: &str,
    ) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let res = conn
            .query_row(
                "SELECT native_session_id FROM provider_sessions WHERE kern_session_id = ?1 AND provider = ?2",
                params![kern_session_id, provider],
                |row| row.get(0),
            )
            .optional()?;
        Ok(res)
    }

    pub fn clear_native_session_id(&self, kern_session_id: &str, provider: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM provider_sessions WHERE kern_session_id = ?1 AND provider = ?2",
            params![kern_session_id, provider],
        )?;
        Ok(())
    }

    pub fn last_assistant_provider(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let res = conn
            .query_row(
                "SELECT provider FROM turns WHERE session_id = ?1 AND role = 'assistant' AND provider IS NOT NULL ORDER BY id DESC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_turn(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        provider: Option<&str>,
        model: Option<&str>,
        effort: Option<EffortLevel>,
        usage: &UsageStats,
        duration_ms: u64,
    ) -> Result<i64> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO turns (
                session_id, role, content, provider, model, effort,
                input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                session_id,
                role,
                content,
                provider,
                model,
                effort.map(|e| e.as_str()),
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.cache_read_tokens as i64,
                usage.cost_usd,
                duration_ms as i64,
                now
            ],
        )?;
        let id = conn.last_insert_rowid();
        conn.execute(
            "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
            params![now, session_id],
        )?;
        Ok(id)
    }

    pub fn list_turns(&self, session_id: &str) -> Result<Vec<TurnRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, role, content, provider, model, effort,
                    input_tokens, output_tokens, cache_read_tokens, cost_usd, duration_ms, created_at
             FROM turns WHERE session_id = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let created_str: String = row.get(12)?;
            Ok(TurnRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                provider: row.get(4)?,
                model: row.get(5)?,
                effort: row.get(6)?,
                input_tokens: row.get::<_, i64>(7)? as u64,
                output_tokens: row.get::<_, i64>(8)? as u64,
                cache_read_tokens: row.get::<_, i64>(9)? as u64,
                cost_usd: row.get(10)?,
                duration_ms: row.get::<_, i64>(11)? as u64,
                created_at: DateTime::parse_from_rfc3339(&created_str)
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn record_usage(
        &self,
        provider: &str,
        model: &str,
        session_id: Option<&str>,
        usage: &UsageStats,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO usage_ledger (
                provider, model, session_id, input_tokens, output_tokens,
                thinking_tokens, cache_read_tokens, cost_usd, recorded_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                provider,
                model,
                session_id,
                usage.input_tokens as i64,
                usage.output_tokens as i64,
                usage.thinking_tokens as i64,
                usage.cache_read_tokens as i64,
                usage.cost_usd,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn usage_since(&self, provider: &str, since: DateTime<Utc>) -> Result<UsageStats> {
        let conn = self.conn.lock().unwrap();
        let stats = conn.query_row(
            "SELECT
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(thinking_tokens), 0),
                COALESCE(SUM(cache_read_tokens), 0),
                COALESCE(SUM(cost_usd), 0.0)
             FROM usage_ledger
             WHERE provider = ?1 AND recorded_at >= ?2",
            params![provider, since.to_rfc3339()],
            |row| {
                Ok(UsageStats {
                    input_tokens: row.get::<_, i64>(0)? as u64,
                    output_tokens: row.get::<_, i64>(1)? as u64,
                    thinking_tokens: row.get::<_, i64>(2)? as u64,
                    cache_read_tokens: row.get::<_, i64>(3)? as u64,
                    cost_usd: row.get(4)?,
                })
            },
        )?;
        Ok(stats)
    }

    pub fn session_cost(&self, session_id: &str) -> Result<f64> {
        let conn = self.conn.lock().unwrap();
        let cost: f64 = conn.query_row(
            "SELECT COALESCE(SUM(cost_usd), 0.0) FROM usage_ledger WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        Ok(cost)
    }

    pub fn set_cooldown(&self, provider: &str, reason: &str, duration_secs: u64) -> Result<()> {
        let until = Utc::now() + Duration::seconds(duration_secs as i64);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO provider_cooldowns (provider, reason, cooldown_until)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(provider)
             DO UPDATE SET reason = excluded.reason, cooldown_until = excluded.cooldown_until",
            params![provider, reason, until.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn active_cooldown(&self, provider: &str) -> Result<Option<CooldownRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT provider, reason, cooldown_until FROM provider_cooldowns WHERE provider = ?1",
                params![provider],
                |row| {
                    let until_str: String = row.get(2)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        until_str,
                    ))
                },
            )
            .optional()?;
        if let Some((provider, reason, until_str)) = row {
            if let Ok(dt) = DateTime::parse_from_rfc3339(&until_str) {
                let until = dt.with_timezone(&Utc);
                if until > Utc::now() {
                    return Ok(Some(CooldownRecord {
                        provider,
                        reason,
                        cooldown_until: until,
                    }));
                }
            }
        }
        Ok(None)
    }

    pub fn clear_all_native_sessions(&self, kern_session_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "DELETE FROM provider_sessions WHERE kern_session_id = ?1",
            params![kern_session_id],
        )?;
        Ok(())
    }

    pub fn save_compaction(
        &self,
        session_id: &str,
        up_to_turn_id: i64,
        summary: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute(
            "INSERT INTO session_compactions (session_id, up_to_turn_id, summary, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session_id)
             DO UPDATE SET up_to_turn_id = excluded.up_to_turn_id,
                           summary = excluded.summary,
                           updated_at = excluded.updated_at",
            params![session_id, up_to_turn_id, summary, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_compaction(&self, session_id: &str) -> Result<Option<CompactionRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let res = conn
            .query_row(
                "SELECT session_id, up_to_turn_id, summary FROM session_compactions WHERE session_id = ?1",
                params![session_id],
                |row| {
                    Ok(CompactionRecord {
                        session_id: row.get(0)?,
                        up_to_turn_id: row.get(1)?,
                        summary: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(res)
    }

    #[allow(dead_code)]
    pub fn clear_cooldown(&self, provider: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM provider_cooldowns WHERE provider = ?1",
            params![provider],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_turns_usage_and_cooldowns() {
        let db = Storage::open_in_memory().unwrap();
        let session = db
            .create_session("Test session", "/tmp/repo", PermissionMode::Code)
            .unwrap();

        db.set_native_session_id(&session.id, "claude", "claude-uuid-1")
            .unwrap();
        assert_eq!(
            db.get_native_session_id(&session.id, "claude").unwrap(),
            Some("claude-uuid-1".to_string())
        );

        let usage = UsageStats {
            input_tokens: 1200,
            output_tokens: 400,
            thinking_tokens: 100,
            cache_read_tokens: 500,
            cost_usd: 0.015,
        };
        db.append_turn(
            &session.id,
            "assistant",
            "Done!",
            Some("claude"),
            Some("sonnet"),
            Some(EffortLevel::Medium),
            &usage,
            850,
        )
        .unwrap();
        db.record_usage("claude", "sonnet", Some(&session.id), &usage)
            .unwrap();

        assert_eq!(
            db.last_assistant_provider(&session.id).unwrap(),
            Some("claude".to_string())
        );
        let since = Utc::now() - Duration::hours(1);
        let agg = db.usage_since("claude", since).unwrap();
        assert_eq!(agg.input_tokens, 1200);
        assert!((agg.cost_usd - 0.015).abs() < 1e-6);

        db.set_cooldown("agy", "429 rate limited", 120).unwrap();
        assert!(db.active_cooldown("agy").unwrap().is_some());
        db.clear_cooldown("agy").unwrap();
        assert!(db.active_cooldown("agy").unwrap().is_none());
    }
}
