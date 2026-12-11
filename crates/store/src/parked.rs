//! What waits for a person or a worktree across restarts (`0024_parked.sql`).

use recur_domain::{UserQuestion, UserQuestionAnswer, WorkspaceStart};
use rusqlite::{OptionalExtension as _, params};

use crate::error::{Result, SqlContext as _, json_err};
use crate::store::Store;

/// A parked question as it was kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParkedQuestion {
    pub question: UserQuestion,
    /// The call it asks to approve: tool, input, tool use.
    pub call: Option<(String, String, String)>,
    pub answer: Option<UserQuestionAnswer>,
}

impl Store {
    pub fn keep_parked(&self, p: &ParkedQuestion) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        let q = &p.question;
        let doc = serde_json::to_string(q).map_err(json_err("parked question"))?;
        let (tool, input, tool_use) = p.call.clone().unwrap_or_default();
        db.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO parked_question
                   (id, workspace_id, doc_json, tool, input, tool_use_id)
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![q.id, q.workspace_id, doc, tool, input, tool_use],
            )
            .bare()
            .map(drop)
        })
    }

    /// A person answered: on disk before the turn begins.
    pub fn answer_parked(&self, id: &str, a: &UserQuestionAnswer) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        let doc = serde_json::to_string(a).map_err(json_err("answer"))?;
        db.durable_tx(|tx| {
            tx.execute(
                "UPDATE parked_question SET answer_json = ? WHERE id = ?",
                params![doc, id],
            )
            .bare()
            .map(drop)
        })
    }

    pub fn drop_parked(&self, id: &str) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        db.with(|c| {
            c.execute("DELETE FROM parked_question WHERE id = ?", [id])
                .bare()
                .map(drop)
        })
    }

    pub fn parked_questions(&self) -> Result<Vec<ParkedQuestion>> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        db.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT workspace_id, doc_json, tool, input, tool_use_id, answer_json
                     FROM parked_question ORDER BY id",
                )
                .bare()?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        (r.get(2)?, r.get(3)?, r.get(4)?),
                        r.get::<_, Option<String>>(5)?,
                    ))
                })
                .bare()?;
            let mut out = Vec::new();
            for row in rows {
                let (workspace_id, doc, call, answer): (_, _, (String, String, String), _) =
                    row.bare()?;
                let question: UserQuestion =
                    serde_json::from_str(&doc).map_err(json_err("parked question"))?;
                let answer = answer.map(|a| serde_json::from_str(&a)).transpose();
                out.push(ParkedQuestion {
                    question: UserQuestion {
                        workspace_id,
                        ..question
                    },
                    call: Some(call).filter(|c| !c.0.is_empty()),
                    answer: answer.map_err(json_err("answer"))?,
                });
            }
            Ok(out)
        })
    }

    /// Keeps what a workspace starts with, unless it was kept before.
    pub fn keep_opening(&self, s: &WorkspaceStart) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        let doc = serde_json::to_string(s).map_err(json_err("opening"))?;
        db.durable_tx(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO workspace_opening (workspace_id, doc_json) VALUES (?, ?)",
                params![s.id, doc],
            )
            .bare()
            .map(drop)
        })
    }

    /// What a workspace starts with, while that was not sent.
    pub fn opening(&self, workspace_id: &str) -> Result<Option<WorkspaceStart>> {
        let Some(db) = &self.db else { return Ok(None) };
        let doc: Option<String> = db.with(|c| {
            c.query_row(
                "SELECT doc_json FROM workspace_opening WHERE workspace_id = ? AND sent = 0",
                [workspace_id],
                |r| r.get(0),
            )
            .optional()
            .bare()
        })?;
        doc.map(|d| serde_json::from_str(&d).map_err(json_err("opening")))
            .transpose()
    }

    /// The workspaces whose first message was not sent yet.
    pub fn unsent_openings(&self) -> Result<Vec<String>> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        db.with(|c| {
            let mut stmt = c
                .prepare("SELECT workspace_id FROM workspace_opening WHERE sent = 0")
                .bare()?;
            let rows = stmt.query_map([], |r| r.get(0)).bare()?;
            rows.map(|r| r.bare()).collect()
        })
    }

    pub fn opening_sent(&self, workspace_id: &str) -> Result<()> {
        let Some(db) = &self.db else { return Ok(()) };
        db.with(|c| {
            c.execute(
                "UPDATE workspace_opening SET sent = 1 WHERE workspace_id = ?",
                [workspace_id],
            )
            .bare()
            .map(drop)
        })
    }

    /// When the next wakeup or schedule of this machine is due, in Unix ms.
    pub fn next_due(&self) -> Result<Option<i64>> {
        let Some(db) = &self.db else { return Ok(None) };
        let due: Option<String> = db.with(|c| {
            c.query_row(
                "SELECT MIN(due) FROM (
                   SELECT MIN(due_at) AS due FROM chat_wakeup
                   UNION ALL
                   SELECT MIN(next_run_at) FROM scheduled_prompt
                     WHERE paused = 0 AND next_run_at IS NOT NULL AND next_run_at != ''
                 )",
                [],
                |r| r.get(0),
            )
            .bare()
        })?;
        due.map(|d| crate::schedules::millis_from_iso(&d))
            .transpose()
    }
}
