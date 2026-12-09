//! A workspace's rows out of and into a save, its id, and who owns it (`docs/places.md`).
//!
//! An export reads one snapshot of recur.db on a connection of its own, so it waits for nobody
//! and nobody waits for it. It hands out named chunks of JSON lines; a chunk closes by its own
//! content, so rows appended to a table leave the chunks before them as they were. An import is
//! one transaction.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use recur_domain::{
    Agent, Escalation, FeedItem, InboxItem, Place, Pr, PrSource, Released, Workspace,
};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, Transaction, params};
use serde_json::{Map, Value, json};

use crate::db::{
    Db, ESCALATION_KEY_SEP, load_doc_rows, load_findings_of, upsert_doc_tx, upsert_escalation_tx,
};
use crate::error::{Error, Result, SqlContext as _, json_err};
use crate::sessions::delete_session_tx;
use crate::store::{State, Store, escalation_key, inbox_targets_workspace};

const CHUNK_ROWS: usize = 64;
const CHUNK_BYTES: usize = 1 << 20;

/// Who owns a workspace here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    pub generation: i64,
    /// Another machine.
    pub released: Option<Released>,
    /// The save that was true when it changed hands.
    pub digest: String,
}

impl Owner {
    fn state(&self) -> &'static str {
        match &self.released {
            None => "owner",
            Some(r) if r.lost => "lost",
            Some(_) => "released",
        }
    }
}

pub(crate) fn stamp(owners: &BTreeMap<String, Owner>, w: &mut Workspace) {
    let o = owners.get(&w.id);
    w.generation = o.map_or(0, |o| o.generation);
    w.released = o.and_then(|o| o.released.clone());
}

/// Stamps one of the state's workspaces.
pub(crate) fn stamp_at(s: &mut State, i: usize) {
    let State {
        owners, workspaces, ..
    } = s;
    stamp(owners, &mut workspaces[i]);
}

pub(crate) fn load_owners(c: &Connection) -> Result<BTreeMap<String, Owner>> {
    let ctx = || "query workspace_owner".to_owned();
    let mut stmt = c
        .prepare(
            "SELECT workspace_id, generation, state, place_machine, place_name, digest,
				CAST(ROUND((julianday(changed_at) - 2440587.5) * 86400000) AS INTEGER)
			FROM workspace_owner",
        )
        .ctx(ctx)?;
    let rows = stmt
        .query_map([], |r| {
            let state: String = r.get(2)?;
            let released = Released {
                to: Place {
                    machine: r.get(3)?,
                    name: r.get(4)?,
                },
                at: r.get(6)?,
                lost: state == "lost",
            };
            Ok((
                r.get::<_, String>(0)?,
                Owner {
                    generation: r.get(1)?,
                    released: (state != "owner").then_some(released),
                    digest: r.get(5)?,
                },
            ))
        })
        .ctx(ctx)?;
    rows.map(|r| r.ctx(ctx)).collect()
}

fn set_owner_tx(c: &Connection, id: &str, o: &Owner) -> Result<()> {
    let to = o.released.as_ref().map(|r| &r.to);
    let at = o
        .released
        .as_ref()
        .map_or_else(|| Utc::now().timestamp_millis(), |r| r.at);
    c.execute(
        "INSERT INTO workspace_owner (workspace_id, generation, state, place_machine, place_name, digest, changed_at)
		VALUES (?,?,?,?,?,?,?)
		ON CONFLICT(workspace_id) DO UPDATE SET generation=excluded.generation, state=excluded.state,
			place_machine=excluded.place_machine, place_name=excluded.place_name,
			digest=excluded.digest, changed_at=excluded.changed_at",
        params![
            id,
            o.generation,
            o.state(),
            to.map_or("", |p| p.machine.as_str()),
            to.map_or("", |p| p.name.as_str()),
            o.digest,
            crate::schedules::iso_from_millis(at),
        ],
    )
    .ctx(|| format!("set owner of {id:?}"))?;
    Ok(())
}

impl Db {
    /// [`Db::tx`] whose commit survives a power cut: another machine may act on it at once.
    pub(crate) fn durable_tx<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        self.with(|c| {
            c.execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")
                .bare()?;
            let done = (|| {
                let tx = c.transaction().bare()?;
                let out = f(&tx)?;
                tx.commit().bare()?;
                Ok(out)
            })();
            let _ = c.execute_batch("PRAGMA fullfsync=OFF;");
            done
        })
    }
}

/// Where an imported workspace goes.
#[derive(Debug, Clone, Default)]
pub struct ImportTarget {
    pub workspace_id: String,
    pub project_id: String,
    pub worktree_path: String,
    pub port: i64,
    pub generation: i64,
    pub digest: String,
}

type Emit<'a> = dyn FnMut(&str, &[u8]) -> std::io::Result<()> + 'a;

struct Chunks<'a, 'b> {
    emit: &'a mut Emit<'b>,
    prefix: String,
    n: usize,
    rows: usize,
    buf: Vec<u8>,
}

impl<'a, 'b> Chunks<'a, 'b> {
    fn new(emit: &'a mut Emit<'b>, prefix: &str) -> Self {
        Self {
            emit,
            prefix: prefix.to_owned(),
            n: 0,
            rows: 0,
            buf: Vec::new(),
        }
    }

    fn push(&mut self, line: &str) -> Result<()> {
        self.buf.extend_from_slice(line.as_bytes());
        self.buf.push(b'\n');
        self.rows += 1;
        if self.rows >= CHUNK_ROWS || self.buf.len() >= CHUNK_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        (self.emit)(&format!("{}/{:06}", self.prefix, self.n), &self.buf).map_err(|source| {
            Error::Io {
                context: "write save".into(),
                source,
            }
        })?;
        self.n += 1;
        self.rows = 0;
        self.buf.clear();
        Ok(())
    }
}

type Row = Map<String, Value>;

fn rows(
    c: &Connection,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
    mut f: impl FnMut(Row) -> Result<()>,
) -> Result<()> {
    let ctx = || format!("save: {sql}");
    let mut stmt = c.prepare_cached(sql).ctx(ctx)?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mut q = stmt.query(args).ctx(ctx)?;
    while let Some(r) = q.next().ctx(ctx)? {
        let mut m = Map::new();
        for (i, n) in names.iter().enumerate() {
            let v = match r.get_ref(i).ctx(ctx)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(_) => return Err(Error::msg(format!("save: {n} is a blob"))),
            };
            m.insert(n.clone(), v);
        }
        f(m)?;
    }
    Ok(())
}

/// Inserts the columns this database has.
fn insert(c: &Connection, table: &str, row: &Row) -> Result<()> {
    let ctx = || format!("import {table}");
    let known = columns(c, table)?;
    let mut cols = Vec::new();
    let mut vals: Vec<SqlValue> = Vec::new();
    for (k, v) in row {
        if !known.contains(k) {
            continue;
        }
        cols.push(k.as_str());
        vals.push(match v {
            Value::Null => SqlValue::Null,
            Value::Number(n) => match n.as_i64() {
                Some(i) => SqlValue::Integer(i),
                None => SqlValue::Real(n.as_f64().unwrap_or_default()),
            },
            Value::String(s) => SqlValue::Text(s.clone()),
            other => return Err(Error::msg(format!("import {table}: {k} is {other}"))),
        });
    }
    let marks = vec!["?"; cols.len()].join(",");
    c.prepare_cached(&format!(
        "INSERT INTO {table} ({}) VALUES ({marks})",
        cols.join(",")
    ))
    .ctx(ctx)?
    .execute(rusqlite::params_from_iter(vals))
    .ctx(ctx)?;
    Ok(())
}

fn columns(c: &Connection, table: &str) -> Result<BTreeSet<String>> {
    let ctx = || format!("columns of {table}");
    let mut stmt = c
        .prepare_cached(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .ctx(ctx)?;
    let names = stmt.query_map([], |r| r.get(0)).ctx(ctx)?;
    names.map(|n| n.ctx(ctx)).collect()
}

fn s<'a>(row: &'a Row, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or_default()
}

fn set(row: &mut Row, k: &str, v: impl Into<Value>) {
    row.insert(k.to_owned(), v.into());
}

fn to_line(v: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(v).map_err(json_err("save"))
}

/// Tables whose rows carry `workspace_id` and nothing else of this machine, with their order.
const PLAIN: [(&str, &str, &str); 4] = [
    ("workspace_merge", "*", "id"),
    ("chat_wakeup", "*", "chat"),
    ("events", "agent_id, type, payload_json, ts", "id"),
    ("findings", "*", "sort, id"),
];

impl Store {
    /// Who owns the workspace, also after its rows are gone. `None` = an owner at generation 0,
    /// or an id this machine never had.
    pub fn owner(&self, id: &str) -> Option<Owner> {
        self.state.read().owners.get(id).cloned()
    }

    /// Records an owner so that it survives a power cut, then shows it.
    pub fn set_owner(&self, id: &str, o: Owner) -> Result<()> {
        let mut st = self.state.write();
        if let Some(db) = &self.db {
            db.durable_tx(|tx| set_owner_tx(tx, id, &o))?;
        }
        st.owners.insert(id.to_owned(), o);
        if let Some(i) = st.workspaces.iter().position(|w| w.id == id) {
            stamp_at(&mut st, i);
        }
        Ok(())
    }

    /// Hands out the workspace's rows as named chunks, in one snapshot. `paths` rewrites what is
    /// this machine's in a JSON line; `ids` does that and the workspace's id.
    pub fn export_workspace(
        &self,
        id: &str,
        paths: &dyn Fn(&str) -> String,
        ids: &dyn Fn(&str) -> String,
        emit: &mut Emit<'_>,
    ) -> Result<()> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::msg("a save needs a database"))?;
        let c = Connection::open_with_flags(db.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ctx(|| "open for save".into())?;
        c.busy_timeout(std::time::Duration::from_secs(5)).bare()?;
        c.execute_batch("BEGIN").bare()?;
        export(&c, id, paths, ids, emit)
    }

    /// Puts an exported workspace into the database, all of it or nothing, and shows it. Rows a
    /// copy of it still has here are replaced.
    pub fn import_workspace(
        &self,
        t: &ImportTarget,
        names: &[String],
        read: &dyn Fn(&str) -> Result<String>,
    ) -> Result<Workspace> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::msg("an import needs a database"))?;
        {
            let _sessions = self.session_mu.lock();
            db.durable_tx(|tx| import(tx, t, names, read))?;
        }
        self.load_workspace(&t.workspace_id)?
            .ok_or_else(|| Error::msg("the imported workspace is gone"))
    }

    /// Whether [`Store::import_workspace`] would work, changing nothing.
    pub fn check_import(
        &self,
        t: &ImportTarget,
        names: &[String],
        read: &dyn Fn(&str) -> Result<String>,
    ) -> Result<()> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::msg("an import needs a database"))?;
        let _sessions = self.session_mu.lock();
        db.with(|c| import(&c.transaction().bare()?, t, names, read))
    }

    /// Reads one workspace's rows into the working set.
    pub fn load_workspace(&self, id: &str) -> Result<Option<Workspace>> {
        let Some(db) = &self.db else {
            return Ok(self.workspace(id));
        };
        let mut st = self.state.write();
        db.with(|c| {
            let doc: Option<String> = c
                .query_row("SELECT doc_json FROM workspaces WHERE id = ?", [id], |r| {
                    r.get(0)
                })
                .optional()
                .ctx(|| "load workspace".into())?;
            let Some(doc) = doc else { return Ok(()) };
            let w: Workspace =
                serde_json::from_str(&doc).map_err(json_err("unmarshal workspaces"))?;
            st.owners = load_owners(c)?;
            match st.workspaces.iter().position(|x| x.id == id) {
                Some(i) => st.workspaces[i] = w,
                None => st.workspaces.push(w),
            }
            let agents: Vec<Agent> = load_doc_rows(c, "agents", id)?;
            st.agents.insert(id.to_owned(), agents);
            let feed: Vec<FeedItem> = load_doc_rows(c, "feed", id)?;
            st.feed.insert(id.to_owned(), feed);
            let findings = load_findings_of(c, id)?;
            st.findings.insert(id.to_owned(), findings);
            let mut esc = Vec::new();
            each_escalation(c, id, |key, doc| {
                let e: Escalation =
                    serde_json::from_str(doc).map_err(json_err("unmarshal escalation"))?;
                esc.push((key.to_owned(), e));
                Ok(())
            })?;
            st.escalations.extend(esc);
            let mut stmt = c
                .prepare("SELECT doc_json FROM inbox ORDER BY sort")
                .ctx(|| "query inbox".into())?;
            let docs = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .ctx(|| "query inbox".into())?;
            for doc in docs {
                let it: InboxItem = serde_json::from_str(&doc.ctx(|| "scan inbox".into())?)
                    .map_err(json_err("unmarshal inbox"))?;
                if inbox_targets_workspace(&it.target, id)
                    && !st.inbox.iter().any(|x| x.id == it.id)
                {
                    st.inbox.insert(0, it);
                }
            }
            for pr in prs_of(c, id)? {
                match st.prs.iter().position(|p| p.id == pr.id) {
                    Some(i) => st.prs[i] = pr,
                    None => st.prs.push(pr),
                }
            }
            st.pr_number_seq = c
                .query_row("SELECT last_number FROM pr_seq WHERE id = 1", [], |r| {
                    r.get(0)
                })
                .optional()
                .bare()?
                .unwrap_or(st.pr_number_seq);
            Ok(())
        })?;
        if let Some(i) = st.workspaces.iter().position(|w| w.id == id) {
            stamp_at(&mut st, i);
            return Ok(Some(st.workspaces[i].clone()));
        }
        Ok(None)
    }

    /// Removes a copy of a workspace another machine owns. Who owns it stays on record, and pull
    /// requests of a forge stay without a workspace.
    pub fn drop_workspace_copy(&self, id: &str) -> Result<()> {
        let mut st = self.state.write();
        if let Some(db) = &self.db {
            db.tx(|tx| purge(tx, id))?;
        }
        forget(&mut st, id);
        Ok(())
    }

    /// Gives a workspace another id everywhere it is named. Files of its data directory and its
    /// git refs are the caller's.
    pub fn rename_workspace(&self, from: &str, to: &str) -> Result<Workspace> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| Error::msg("a rename needs a database"))?;
        {
            let mut st = self.state.write();
            if !st.workspaces.iter().any(|w| w.id == from) {
                return Err(Error::msg(format!("workspace {from:?} not found")));
            }
            if st.workspaces.iter().any(|w| w.id == to) {
                return Err(Error::msg(format!("workspace {to:?} exists")));
            }
            let _sessions = self.session_mu.lock();
            db.durable_tx(|tx| rename(tx, from, to))?;
            forget(&mut st, from);
            for w in &mut st.workspaces {
                if w.parent_id == from {
                    w.parent_id = to.to_owned();
                }
                for step in w.plan.iter_mut().flat_map(|p| &mut p.steps) {
                    if step.workspace == from {
                        step.workspace = to.to_owned();
                    }
                }
            }
        }
        self.load_workspace(to)?
            .ok_or_else(|| Error::msg("the renamed workspace is gone"))
    }
}

fn forget(st: &mut State, id: &str) {
    st.workspaces.retain(|w| w.id != id);
    st.agents.remove(id);
    st.feed.remove(id);
    st.findings.remove(id);
    let prefix = format!("{id}{ESCALATION_KEY_SEP}");
    st.escalations
        .retain(|k, _| k != id && !k.starts_with(&prefix));
    st.inbox
        .retain(|it| !inbox_targets_workspace(&it.target, id));
    st.prs
        .retain(|p| p.workspace_id != id || p.source != PrSource::Local);
    for p in &mut st.prs {
        if p.workspace_id == id {
            p.workspace_id.clear();
        }
    }
}

fn each_escalation(
    c: &Connection,
    id: &str,
    mut f: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    let prefix = format!("{id}{ESCALATION_KEY_SEP}");
    let mut found = Vec::new();
    rows(
        c,
        "SELECT workspace_id, doc_json FROM escalations ORDER BY workspace_id",
        &[],
        |r| {
            let key = s(&r, "workspace_id");
            if key == id || key.starts_with(&prefix) {
                found.push((key.to_owned(), s(&r, "doc_json").to_owned()));
            }
            Ok(())
        },
    )?;
    found.iter().try_for_each(|(k, d)| f(k, d))
}

fn prs_of(c: &Connection, id: &str) -> Result<Vec<Pr>> {
    let mut out = Vec::new();
    rows(
        c,
        "SELECT doc_json FROM prs WHERE json_extract(doc_json, '$.workspaceId') = ? ORDER BY sort",
        &[&id],
        |r| {
            out.push(serde_json::from_str(s(&r, "doc_json")).map_err(json_err("unmarshal prs"))?);
            Ok(())
        },
    )?;
    Ok(out)
}

fn inbox_of(c: &Connection, id: &str) -> Result<Vec<InboxItem>> {
    let mut out: Vec<InboxItem> = Vec::new();
    rows(c, "SELECT doc_json FROM inbox ORDER BY sort", &[], |r| {
        let it: InboxItem =
            serde_json::from_str(s(&r, "doc_json")).map_err(json_err("unmarshal inbox"))?;
        if of_workspace(&it, id) {
            out.push(it);
        }
        Ok(())
    })?;
    Ok(out)
}

/// Permission requests and questions live in a process.
fn of_workspace(it: &InboxItem, id: &str) -> bool {
    let transient = it.id.starts_with("perm-") || it.id.starts_with("ib-ask-");
    inbox_targets_workspace(&it.target, id) && !transient
}

fn export(
    c: &Connection,
    id: &str,
    paths: &dyn Fn(&str) -> String,
    ids: &dyn Fn(&str) -> String,
    emit: &mut Emit<'_>,
) -> Result<()> {
    let doc: String = c
        .query_row("SELECT doc_json FROM workspaces WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()
        .ctx(|| "save workspace".into())?
        .ok_or_else(|| Error::msg(format!("workspace {id:?} not found")))?;
    let mut w: Workspace = serde_json::from_str(&doc).map_err(json_err("unmarshal workspaces"))?;
    w.worktree_path.clear();
    w.port = 0;
    w.generation = 0;
    w.released = None;
    w.schedule_id.clear();
    w.scheduled_prompt_pending = false;
    // Their keys are in no save: a chat's messages name the agent, not its CLI's handle.
    let mut out = Chunks::new(emit, "workspace");
    out.push(&ids(&to_line(&w)?))?;
    out.flush()?;

    let mut out = Chunks::new(emit, "agents");
    rows(
        c,
        "SELECT doc_json FROM agents WHERE workspace_id = ? ORDER BY sort",
        &[&id],
        |r| {
            let mut a: Agent =
                serde_json::from_str(s(&r, "doc_json")).map_err(json_err("unmarshal agents"))?;
            a.session_id.clear();
            out.push(&ids(&to_line(&a)?))
        },
    )?;
    out.flush()?;

    // Oldest first, so that a new row leaves the chunks before it alone.
    let mut out = Chunks::new(emit, "feed");
    rows(
        c,
        "SELECT doc_json FROM feed WHERE workspace_id = ? ORDER BY sort DESC",
        &[&id],
        |r| out.push(&ids(s(&r, "doc_json"))),
    )?;
    out.flush()?;

    let mut out = Chunks::new(emit, "escalations");
    each_escalation(c, id, |_, doc| out.push(&ids(doc)))?;
    out.flush()?;

    let mut out = Chunks::new(emit, "inbox");
    for it in inbox_of(c, id)? {
        out.push(&ids(&to_line(&it)?))?;
    }
    out.flush()?;

    let mut out = Chunks::new(emit, "prs");
    for mut p in prs_of(c, id)? {
        p.commits = None;
        p.files = None;
        out.push(&ids(&to_line(&p)?))?;
    }
    out.flush()?;

    for (table, cols, order) in PLAIN {
        let mut out = Chunks::new(emit, table);
        rows(
            c,
            &format!("SELECT {cols} FROM {table} WHERE workspace_id = ? ORDER BY {order}"),
            &[&id],
            |mut r| {
                r.remove("workspace_id");
                out.push(&ids(&to_line(&r)?))
            },
        )?;
        out.flush()?;
    }
    let mut out = Chunks::new(emit, "finding_notes");
    rows(
        c,
        "SELECT n.* FROM finding_notes n JOIN findings f ON f.id = n.finding_id
			WHERE f.workspace_id = ? ORDER BY n.finding_id, n.sort, n.id",
        &[&id],
        |r| out.push(&paths(&to_line(&r)?)),
    )?;
    out.flush()?;

    let mut sessions = Vec::new();
    let mut out = Chunks::new(emit, "sessions");
    rows(
        c,
        "SELECT * FROM session WHERE workspace_id = ? ORDER BY created_at, id",
        &[&id],
        |mut r| {
            r.remove("workspace_id");
            r.remove("loop_id");
            set(&mut r, "provider_session_ref", Value::Null);
            sessions.push(s(&r, "id").to_owned());
            out.push(&paths(&to_line(&r)?))
        },
    )?;
    out.flush()?;
    let mut out = Chunks::new(emit, "session_context");
    rows(
        c,
        "SELECT x.* FROM session_context x JOIN session s ON s.id = x.session_id
			WHERE s.workspace_id = ? ORDER BY x.created_at, x.id",
        &[&id],
        |r| out.push(&paths(&to_line(&r)?)),
    )?;
    out.flush()?;
    for sid in sessions {
        // No session id inside: a forked chat's chunks are its parent's.
        let mut out = Chunks::new(emit, &format!("chat/{sid}"));
        rows(
            c,
            "SELECT sm.idx AS session_idx, m.* FROM session_message sm
				JOIN message m ON m.id = sm.message_id
				WHERE sm.session_id = ? ORDER BY sm.idx, sm.message_id",
            &[&sid],
            |mut m| {
                let idx = m.remove("session_idx");
                let mid = s(&m, "id").to_owned();
                let (mut content, mut tools) = (Vec::new(), Vec::new());
                rows(
                    c,
                    "SELECT * FROM message_content WHERE message_id = ? ORDER BY idx, id",
                    &[&mid],
                    |mut b| {
                        b.remove("message_id");
                        // A thinking block's signature covers its text.
                        if s(&b, "type") != "thinking" {
                            let text = paths(s(&b, "content_json"));
                            set(&mut b, "content_json", text);
                        }
                        content.push(b);
                        Ok(())
                    },
                )?;
                rows(
                    c,
                    "SELECT * FROM tool_call WHERE message_id = ? ORDER BY id",
                    &[&mid],
                    |mut t| {
                        t.remove("message_id");
                        tools.push(t);
                        Ok(())
                    },
                )?;
                out.push(&to_line(&json!({
                    "idx": idx, "message": m, "content": content, "tools": tools,
                }))?)
            },
        )?;
        out.flush()?;
    }
    Ok(())
}

fn import(
    tx: &Transaction<'_>,
    t: &ImportTarget,
    names: &[String],
    read: &dyn Fn(&str) -> Result<String>,
) -> Result<()> {
    let id = t.workspace_id.as_str();
    purge(tx, id)?;
    let below = |prefix: &str| -> Vec<&String> {
        let mut l: Vec<&String> = names
            .iter()
            .filter(|n| n.strip_prefix(prefix).is_some_and(|r| r.starts_with('/')))
            .collect();
        l.sort();
        l
    };
    let each = |prefix: &str, f: &mut dyn FnMut(&str) -> Result<()>| -> Result<()> {
        for n in below(prefix) {
            for line in read(n)?.lines().filter(|l| !l.is_empty()) {
                f(line)?;
            }
        }
        Ok(())
    };
    fn parse<T: serde::de::DeserializeOwned>(line: &str, what: &str) -> Result<T> {
        serde_json::from_str(line).map_err(json_err(format!("import {what}")))
    }

    let sort: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(sort), -1) + 1 FROM workspaces",
            [],
            |r| r.get(0),
        )
        .bare()?;
    let mut old_project = String::new();
    let mut seen = false;
    each("workspace", &mut |line| {
        let mut w: Workspace = parse(line, "workspace")?;
        old_project = std::mem::replace(&mut w.project_id, t.project_id.clone());
        w.id = id.to_owned();
        w.worktree_path = t.worktree_path.clone();
        w.port = t.port;
        w.generation = t.generation;
        w.is_main = false;
        w.archived = false;
        w.host_pr_id.clear();
        w.schedule_id.clear();
        w.scheduled_prompt_pending = false;
        seen = true;
        upsert_doc_tx(tx, "workspaces", id, &w, usize::try_from(sort).unwrap_or(0))
    })?;
    if !seen {
        return Err(Error::msg("the save has no workspace in it"));
    }
    let mut n = 0i64;
    each("agents", &mut |line| {
        let mut a: Agent = parse(line, "agents")?;
        a.workspace_id = id.to_owned();
        a.id = format!("{id}-{}", a.code);
        a.session_id.clear();
        n += 1;
        tx.execute(
            "INSERT INTO agents (workspace_id, doc_json, sort) VALUES (?,?,?)",
            params![id, to_line(&a)?, n - 1],
        )
        .ctx(|| "import agents".into())?;
        Ok(())
    })?;
    let mut feed: Vec<String> = Vec::new();
    each("feed", &mut |line| {
        feed.push(line.to_owned());
        Ok(())
    })?;
    for (i, doc) in feed.iter().rev().enumerate() {
        parse::<FeedItem>(doc, "feed")?;
        tx.execute(
            "INSERT INTO feed (workspace_id, doc_json, sort) VALUES (?,?,?)",
            params![id, doc, i as i64],
        )
        .ctx(|| "import feed".into())?;
    }
    each("escalations", &mut |line| {
        let mut e: Escalation = parse(line, "escalations")?;
        e.workspace_id = id.to_owned();
        upsert_escalation_tx(tx, &escalation_key(id, &e.agent_code), &e)
    })?;
    let top: i64 = tx
        .query_row("SELECT COALESCE(MIN(sort), 0) FROM inbox", [], |r| r.get(0))
        .bare()?;
    let mut items: Vec<InboxItem> = Vec::new();
    each("inbox", &mut |line| {
        let it: InboxItem = parse(line, "inbox")?;
        if of_workspace(&it, id) {
            items.push(it);
        }
        Ok(())
    })?;
    let count = items.len() as i64;
    for (i, it) in items.iter().enumerate() {
        tx.execute(
            "INSERT INTO inbox (id, doc_json, sort) VALUES (?,?,?) ON CONFLICT(id) DO NOTHING",
            params![it.id, to_line(it)?, top - count + i as i64],
        )
        .ctx(|| "import inbox".into())?;
    }
    each("prs", &mut |line| {
        import_pr(tx, t, &old_project, parse(line, "prs")?)
    })?;
    for (table, _, _) in PLAIN {
        each(table, &mut |line| {
            let mut r: Row = parse(line, table)?;
            set(&mut r, "workspace_id", id);
            insert(tx, table, &r)
        })?;
    }
    let findings: BTreeSet<String> = load_findings_of(tx, id)?
        .into_iter()
        .map(|f| f.id)
        .collect();
    each("finding_notes", &mut |line| {
        let r: Row = parse(line, "finding_notes")?;
        match findings.contains(s(&r, "finding_id")) {
            true => insert(tx, "finding_notes", &r),
            false => Ok(()),
        }
    })?;
    let mut sessions = Vec::new();
    each("sessions", &mut |line| {
        let mut r: Row = parse(line, "sessions")?;
        set(&mut r, "workspace_id", id);
        r.remove("loop_id");
        set(&mut r, "provider_session_ref", Value::Null);
        let sid = s(&r, "id").to_owned();
        // No CLI here knows this conversation: its next turn starts with the transcript.
        if !below(&format!("chat/{sid}")).is_empty() {
            let mut cfg: Map<String, Value> =
                serde_json::from_str(s(&r, "config_json")).unwrap_or_default();
            cfg.insert("forkInject".into(), Value::Bool(true));
            set(&mut r, "config_json", to_line(&cfg)?);
        }
        insert(tx, "session", &r)?;
        sessions.push(sid);
        Ok(())
    })?;
    each("session_context", &mut |line| {
        let r: Row = parse(line, "session_context")?;
        match sessions.iter().any(|sid| sid == s(&r, "session_id")) {
            true => insert(tx, "session_context", &r),
            false => Ok(()),
        }
    })?;
    for sid in &sessions {
        each(&format!("chat/{sid}"), &mut |line| {
            import_message(tx, sid, parse(line, "chat")?)
        })?;
    }
    set_owner_tx(
        tx,
        id,
        &Owner {
            generation: t.generation,
            released: None,
            digest: t.digest.clone(),
        },
    )
}

fn import_message(tx: &Transaction<'_>, sid: &str, mut line: Row) -> Result<()> {
    let Some(Value::Object(m)) = line.remove("message") else {
        return Err(Error::msg("import chat: a line without a message"));
    };
    let mid = s(&m, "id").to_owned();
    // A chat of another workspace here may share it (a fork); otherwise a leftover is older.
    let shared: bool = tx
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM session_message WHERE message_id = ?)")
        .bare()?
        .query_row([&mid], |r| r.get(0))
        .bare()?;
    if !shared {
        tx.prepare_cached("DELETE FROM message WHERE id = ?")
            .bare()?
            .execute([&mid])
            .ctx(|| "import message".into())?;
        insert(tx, "message", &m)?;
        for (key, table) in [("content", "message_content"), ("tools", "tool_call")] {
            for v in line
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let mut r = v.as_object().cloned().unwrap_or_default();
                set(&mut r, "message_id", mid.as_str());
                insert(tx, table, &r)?;
            }
        }
    }
    tx.prepare_cached("INSERT INTO session_message (session_id, message_id, idx) VALUES (?,?,?)")
        .bare()?
        .execute(params![
            sid,
            mid,
            line.get("idx").and_then(Value::as_i64).unwrap_or_default()
        ])
        .ctx(|| "import session_message".into())?;
    Ok(())
}

/// A forge's pull request is this machine's row of it, with the review the user had not sent. A
/// local one keeps its number when that is free.
fn import_pr(tx: &Transaction<'_>, t: &ImportTarget, old_project: &str, mut p: Pr) -> Result<()> {
    p.workspace_id = t.workspace_id.clone();
    p.project_id = t.project_id.clone();
    let get = |pid: &str| -> Result<Option<Pr>> {
        let doc: Option<String> = tx
            .query_row("SELECT doc_json FROM prs WHERE id = ?", [pid], |r| r.get(0))
            .optional()
            .ctx(|| "import prs".into())?;
        doc.map(|d| serde_json::from_str(&d).map_err(json_err("unmarshal prs")))
            .transpose()
    };
    if p.source == PrSource::Local {
        let seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(last_number), 0) FROM pr_seq",
                [],
                |r| r.get(0),
            )
            .bare()?;
        if get(&p.id)?.is_some() || !(1..=1 << 31).contains(&p.number) {
            p.number = seq + 1;
            p.id = p.number.to_string();
        }
        tx.execute(
            "INSERT INTO pr_seq (id, last_number) VALUES (1, ?1)
			ON CONFLICT(id) DO UPDATE SET last_number = MAX(last_number, ?1)",
            [p.number.max(seq)],
        )
        .ctx(|| "import prs".into())?;
    } else {
        let same: Option<String> = tx
            .query_row(
                "SELECT id FROM prs WHERE json_extract(doc_json, '$.projectId') = ?
					AND json_extract(doc_json, '$.number') = ? AND json_extract(doc_json, '$.source') = ?",
                params![t.project_id, p.number, p.source.as_str()],
                |r| r.get(0),
            )
            .optional()
            .ctx(|| "import prs".into())?;
        match same {
            Some(here) => {
                let mut mine = get(&here)?.unwrap_or_default();
                mine.workspace_id = t.workspace_id.clone();
                if mine.pending_comments.is_empty() {
                    mine.pending_comments = p.pending_comments;
                }
                p = mine;
            }
            None => {
                if !old_project.is_empty() {
                    let (from, to) = (format!("-{old_project}-"), format!("-{}-", t.project_id));
                    p.id = p.id.replacen(&from, &to, 1);
                }
                // Another pull request's row.
                if get(&p.id)?.is_some() {
                    return Ok(());
                }
            }
        }
    }
    let sort: i64 = tx
        .query_row("SELECT COALESCE(MAX(sort), -1) + 1 FROM prs", [], |r| {
            r.get(0)
        })
        .bare()?;
    upsert_doc_tx(tx, "prs", &p.id, &p, usize::try_from(sort).unwrap_or(0))
}

fn purge(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let ctx = || format!("drop workspace {id:?}");
    let mut sessions = Vec::new();
    rows(
        tx,
        "SELECT id FROM session WHERE workspace_id = ?",
        &[&id],
        |r| {
            sessions.push(s(&r, "id").to_owned());
            Ok(())
        },
    )?;
    for sid in &sessions {
        delete_session_tx(tx, sid)?;
    }
    for it in inbox_of(tx, id)? {
        tx.execute("DELETE FROM inbox WHERE id = ?", [&it.id])
            .ctx(ctx)?;
    }
    for mut p in prs_of(tx, id)? {
        if p.source == PrSource::Local {
            tx.execute("DELETE FROM prs WHERE id = ?", [&p.id])
                .ctx(ctx)?;
        } else {
            p.workspace_id.clear();
            upsert_doc_tx(tx, "prs", &p.id, &p, 0)?;
        }
    }
    let mut keys = Vec::new();
    each_escalation(tx, id, |k, _| {
        keys.push(k.to_owned());
        Ok(())
    })?;
    for k in keys {
        tx.execute("DELETE FROM escalations WHERE workspace_id = ?", [k])
            .ctx(ctx)?;
    }
    for table in [
        "agents",
        "feed",
        "findings",
        "events",
        "workspace_merge",
        "chat_wakeup",
    ] {
        tx.execute(&format!("DELETE FROM {table} WHERE workspace_id = ?"), [id])
            .ctx(ctx)?;
    }
    tx.execute("DELETE FROM workspaces WHERE id = ?", [id])
        .ctx(ctx)?;
    Ok(())
}

fn rename(tx: &Transaction<'_>, from: &str, to: &str) -> Result<()> {
    let ctx = || format!("rename workspace {from:?}");
    let quoted = |id: &str| serde_json::to_string(id).unwrap_or_default();
    let (qf, qt) = (quoted(from), quoted(to));
    let (df, dt) = (format!("workspaces/{from}/"), format!("workspaces/{to}/"));
    let x = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Result<()> {
        tx.execute(sql, args).map(drop).ctx(ctx)
    };
    x(
        "INSERT INTO workspaces (id, doc_json, sort)
			SELECT ?2, json_set(replace(doc_json, ?3, ?4), '$.id', ?2), sort FROM workspaces WHERE id = ?1",
        &[&from, &to, &df, &dt],
    )?;
    for (table, text) in [
        ("feed", Some("doc_json")),
        ("events", Some("payload_json")),
        ("findings", None),
        ("workspace_merge", None),
        ("chat_wakeup", None),
        ("parked_question", None),
        ("workspace_opening", None),
        ("session", None),
        ("scheduled_prompt_run", None),
        ("agents", None),
    ] {
        match text {
            Some(col) => x(
                &format!(
                    "UPDATE {table} SET workspace_id = ?2,
						{col} = replace(replace({col}, ?3, ?4), ?5, ?6) WHERE workspace_id = ?1"
                ),
                &[&from, &to, &qf, &qt, &df, &dt],
            )?,
            None => x(
                &format!("UPDATE {table} SET workspace_id = ?2 WHERE workspace_id = ?1"),
                &[&from, &to],
            )?,
        }
    }
    x(
        "UPDATE agents SET doc_json = json_set(doc_json, '$.workspaceId', ?1,
			'$.id', ?1 || '-' || json_extract(doc_json, '$.code')) WHERE workspace_id = ?1",
        &[&to],
    )?;
    x(
        "UPDATE message_content SET content_json = replace(content_json, ?2, ?3)
			WHERE instr(content_json, ?2) > 0 AND message_id IN (
				SELECT sm.message_id FROM session_message sm
				JOIN session s ON s.id = sm.session_id WHERE s.workspace_id = ?1)",
        &[&to, &df, &dt],
    )?;
    let mut esc = Vec::new();
    each_escalation(tx, from, |k, d| {
        esc.push((k.to_owned(), d.to_owned()));
        Ok(())
    })?;
    for (k, d) in esc {
        let mut e: Escalation = serde_json::from_str(&d).map_err(json_err("escalation"))?;
        e.workspace_id = to.to_owned();
        x("DELETE FROM escalations WHERE workspace_id = ?", &[&k])?;
        upsert_escalation_tx(tx, &escalation_key(to, &e.agent_code), &e)?;
    }
    for it in inbox_of(tx, from)? {
        let old = it.id.clone();
        let mut new = it;
        new.id = old.replacen(from, to, 1);
        new.target = new.target.replacen(from, to, 1);
        x(
            "UPDATE inbox SET id = ?2, doc_json = ?3 WHERE id = ?1",
            &[&old, &new.id, &to_line(&new)?],
        )?;
    }
    for mut p in prs_of(tx, from)? {
        p.workspace_id = to.to_owned();
        upsert_doc_tx(tx, "prs", &p.id, &p, 0)?;
    }
    x(
        "UPDATE workspaces SET doc_json = json_set(doc_json, '$.parentId', ?2)
			WHERE json_extract(doc_json, '$.parentId') = ?1",
        &[&from, &to],
    )?;
    let mut planned = Vec::new();
    rows(
        tx,
        "SELECT id, doc_json FROM workspaces WHERE instr(doc_json, ?) > 0",
        &[&qf],
        |r| {
            let mut w: Workspace =
                serde_json::from_str(s(&r, "doc_json")).map_err(json_err("workspaces"))?;
            for step in w.plan.iter_mut().flat_map(|p| &mut p.steps) {
                if step.workspace == from {
                    step.workspace = to.to_owned();
                }
            }
            planned.push(w);
            Ok(())
        },
    )?;
    for w in planned {
        upsert_doc_tx(tx, "workspaces", &w.id, &w, 0)?;
    }
    x(
        "UPDATE OR REPLACE workspace_owner SET workspace_id = ?2 WHERE workspace_id = ?1",
        &[&from, &to],
    )?;
    x("DELETE FROM workspaces WHERE id = ?", &[&from])
}
