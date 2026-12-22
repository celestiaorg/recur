//! Tool calls as the desktop words them (`crates/panes/chat/src/tools.rs`): a row in the
//! transcript, and what its sheet shows. A call this does not know keeps its name and arguments.

use recur_agent::display::todos::{Todo, parse_board_todos, parse_todos, todo_counts};
use recur_agent::display::web::{web_fetch_prompt, web_fetch_url, web_search_query};
use recur_agent_tools::bare_name;
use recur_agent_tools::display::permission_tools::permission_tool_label;
use recur_agent_tools::display::plan_tools::{
    parse_edit_plan, parse_submit_plan_body, parse_submit_plan_steps, parse_update_plan_step_title,
    submit_plan_label,
};
use recur_agent_tools::display::schedule_tools::{is_schedule_tool, schedule_tool_label};
use recur_domain::ChatItem;
use recur_engine::view::subagent::{
    is_subagent_launch_ack, parse_subagent_args, subagent_meta, subagent_pending_label,
};
use recur_textmate::{DiffKind, diff_lines, looks_like_unified_diff, parse_unified_diff};
use serde_json::{Value, json};

use super::clip;
use crate::markdown;

const MAX_LABEL: usize = 240;
const MAX_TEXT: usize = 64 * 1024;
const MAX_ARGS: usize = 40;

pub(super) struct Step<'a> {
    i: &'a ChatItem,
    input: Value,
    /// The worktree, which a phone does not need to know.
    root: &'a str,
}

fn line(s: &str) -> String {
    let mut out = String::new();
    for w in s.split_whitespace() {
        if out.len() > MAX_LABEL {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(clip(w, MAX_LABEL));
    }
    clip(&out, MAX_LABEL).to_owned()
}

fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

pub(super) fn relative<'a>(root: &str, p: &'a str) -> &'a str {
    if root.is_empty() {
        return p;
    }
    match p.strip_prefix(root) {
        Some(rest) if rest.starts_with('/') => &rest[1..],
        _ => p,
    }
}

impl<'a> Step<'a> {
    pub(super) fn new(i: &'a ChatItem, root: &'a str) -> Self {
        let input = serde_json::from_str(&i.input).unwrap_or(Value::Null);
        Step { i, input, root }
    }

    fn arg(&self, key: &str) -> &str {
        self.input.get(key).and_then(Value::as_str).unwrap_or("")
    }

    fn name(&self) -> &str {
        bare_name(&self.i.tool)
    }

    pub(super) fn file(&self) -> &str {
        let f = match self.arg("file_path") {
            "" => self.arg("file"),
            f => f,
        };
        relative(self.root, f)
    }

    fn todos(&self) -> Vec<Todo> {
        if self.i.tool == "TodoWrite" {
            return parse_todos(&self.i.input);
        }
        if self.i.result_error {
            return Vec::new();
        }
        parse_board_todos(&self.i.result)
    }

    fn icon(&self) -> &'static str {
        match self.name() {
            "done" => "circle-check",
            "report_finding" | "update_finding" | "list_findings" => "hat-glasses",
            "submit_plan" | "update_plan_step" | "edit_plan" | "CreatePlan" | "createPlan" => {
                "notebook-pen"
            }
            "TodoWrite" | "update_todos" => "list-todo",
            "create_artifact" | "present_artifact" | "list_artifacts" => "grid",
            "create_workspace"
            | "merge_child"
            | "read_child"
            | "archive_child"
            | "message_child"
            | "message_workspace"
            | "read_workspace"
            | "present_workspace"
            | "list_workspace_briefs"
            | "get_workspace_context" => "box",
            "Bash" | "TaskStop" | "KillShell" | "run_background" | "read_terminal"
            | "stop_terminal" | "list_terminals" => "chevrons-right",
            "Read" => "file",
            "Edit" | "Write" | "NotebookEdit" => "pencil",
            "Delete" => "trash",
            "Grep" | "Glob" | "LSP" | "readLints" | "ReadLints" => "search",
            "WebFetch" | "WebSearch" => "globe",
            "Task" | "task" | "Agent" | "SendMessage" | "ListAgents" | "TaskCreate"
            | "TaskUpdate" | "TaskGet" | "TaskList" => "bot",
            _ if is_schedule_tool(&self.i.tool) => "clock",
            "ToolSearch" => "pocket-knife",
            _ => "plug",
        }
    }

    fn label(&self) -> String {
        let i = self.i;
        let doing = i.result_pending;
        let verb = |now: &str, done: &str| (if doing { now } else { done }).to_owned();
        if !i.description.is_empty() {
            return line(&i.description);
        }
        let f = base(self.file());
        let named = |now: &str, done: &str| {
            let v = verb(now, done);
            if f.is_empty() {
                format!("{v} file")
            } else {
                format!("{v} {f}")
            }
        };
        match self.name() {
            "Bash" => verb("Running command", "Ran command"),
            "Read" => named("Reading", "Read"),
            "Edit" if !self.writes() => named("Editing", "Edited"),
            "Edit" | "Write" => named("Writing", "Wrote"),
            "Delete" => named("Deleting", "Deleted"),
            "Grep" | "Glob" => verb("Searching", self.name()),
            "LSP" => "Queried language server".into(),
            "WebFetch" => verb("Fetching page", "Fetched a page"),
            "WebSearch" => verb("Searching the web", "Searched the web"),
            "Task" | "task" | "Agent" if doing || self.launched() => {
                let a = parse_subagent_args(self.input.as_object());
                let label =
                    subagent_pending_label(&a.subagent_type, a.background || self.launched());
                label.trim_end_matches('…').to_owned()
            }
            "Task" | "task" | "Agent" => "Ran a subagent".into(),
            "NotebookEdit" => "Edited notebook".into(),
            "TaskStop" | "KillShell" => verb("Stopping task", "Stopped task"),
            "CreatePlan" | "createPlan" => verb("Writing plan", "Wrote plan"),
            "ToolSearch" => verb("Searching tools", "Searched tools"),
            "readLints" | "ReadLints" => verb("Reading lints", "Read lints"),
            "TodoWrite" | "update_todos" => match todo_counts(&self.todos()) {
                _ if doing => "Updating todos".into(),
                (_, 0) => "Updated todos".into(),
                (done, total) => format!("Updated todos · {done}/{total}"),
            },
            "report_finding" => verb("Reporting finding", "Reported finding"),
            "update_finding" => match self.arg("status") {
                _ if doing => "Updating finding".into(),
                "resolved" => "Marked resolved".into(),
                "invalid" => "Marked invalid".into(),
                _ => "Updated finding".into(),
            },
            "list_findings" => verb("Listing findings", "Listed findings"),
            "done" => verb("Wrapping up", "Turn complete"),
            "ask_user" if i.result_error => "Ask failed".into(),
            "ask_user" => verb("Asking", "Asked"),
            "switch_mode" if i.result_error => "Mode switch failed".into(),
            "switch_mode" => verb("Switching mode", "Switched mode"),
            "submit_plan" => {
                let steps = self.input.get("steps").unwrap_or(&Value::Null);
                submit_plan_label(doing, parse_submit_plan_steps(steps).len())
            }
            "update_plan_step" => verb("Updating plan step", "Updated plan step"),
            "edit_plan" => verb("Editing plan", "Edited plan"),
            "run_background" => verb("Starting process", "Started process"),
            "read_terminal" => verb("Reading terminal", "Read terminal"),
            "stop_terminal" => verb("Stopping", "Stopped"),
            "list_artifacts" => verb("Listing artifacts", "Listed artifacts"),
            "create_workspace" => verb("Creating workspace", "Created workspace"),
            "" => "Tool".into(),
            _ if is_schedule_tool(&i.tool) => {
                schedule_tool_label(&i.tool, &self.input, &i.result, doing, i.result_error)
            }
            _ => line(&permission_tool_label(&i.tool)),
        }
    }

    fn meta(&self) -> String {
        match self.name() {
            "TodoWrite" | "update_todos" => self
                .todos()
                .into_iter()
                .find(|t| t.status == "in_progress")
                .map(|t| line(&t.content))
                .unwrap_or_default(),
            "submit_plan" => line(self.arg("summary")),
            "update_plan_step" => {
                let title = parse_update_plan_step_title(&self.i.result);
                line(&[self.arg("step_id"), &title].join(" "))
            }
            "edit_plan" => line(&parse_edit_plan(&self.input)),
            "report_finding" => line(self.arg("message")),
            "ask_user" => line(self.arg("question")),
            "done" => line(self.arg("summary")),
            "Task" | "task" | "Agent" => {
                let a = parse_subagent_args(self.input.as_object());
                let meta = subagent_meta(&a.subagent_type, &a.model);
                match (a.background || self.launched(), meta.is_empty()) {
                    (false, _) => line(&meta),
                    (true, true) => "background".into(),
                    (true, false) => line(&format!("{meta} · background")),
                }
            }
            "switch_mode" => String::new(),
            // A description took the label: the desktop shows the command dim beside it.
            "Bash" | "run_background" => line(self.arg("command")),
            "Read" | "Edit" | "Write" | "Delete" | "NotebookEdit" => {
                if self.i.description.is_empty() {
                    String::new()
                } else {
                    line(base(self.file()))
                }
            }
            "Grep" | "Glob" if !self.arg("pattern").is_empty() => {
                let path = relative(self.root, self.arg("path"));
                let pattern = line(self.arg("pattern"));
                if path.is_empty() || path == self.root {
                    format!("\"{pattern}\"")
                } else {
                    format!("\"{pattern}\" in {}", line(path))
                }
            }
            "WebSearch" => line(&web_search_query(Some(&self.input), "")),
            "WebFetch" => line(&web_fetch_url(Some(&self.input), "")),
            _ if self.i.tool_input.trim_start().starts_with('{') => String::new(),
            _ => line(relative(self.root, &self.i.tool_input)),
        }
    }

    /// A Task the agent left running in the background.
    fn launched(&self) -> bool {
        !self.i.result_error && is_subagent_launch_ack(&self.i.result)
    }

    /// `Edit` without a diff and with a body is a new file.
    fn writes(&self) -> bool {
        self.name() == "Write"
            || (self.name() == "Edit"
                && self.input.get("old_string").is_none()
                && !looks_like_unified_diff(clip(&self.i.result, MAX_TEXT)))
    }

    /// What a report_finding call filed, as the turn's digest shows it.
    pub(super) fn finding(&self) -> Option<Value> {
        if self.name() != "report_finding" || self.i.result_error {
            return None;
        }
        let n = |k: &str| self.input.get(k).and_then(Value::as_i64).unwrap_or(0);
        Some(json!({
            "severity": line(self.arg("severity")),
            "file": clip(self.file(), MAX_LABEL),
            "line": n("line"),
            "endLine": n("end_line"),
            "text": clip(self.arg("message"), 4096),
        }))
    }

    /// A subagent's launch, which the desktop leaves to the child's own row.
    pub(super) fn launches_subagent(&self) -> bool {
        let i = self.i;
        self.name() == "create_workspace"
            && !i.result_error
            && self.input.get("standalone") != Some(&Value::Bool(true))
            && (i.result.is_empty() || i.result.starts_with("Created subagent"))
    }

    pub(super) fn row(&self) -> Value {
        let i = self.i;
        json!({
            "k": "tool",
            "id": i.tool_id,
            "icon": self.icon(),
            "label": self.label(),
            "meta": self.meta(),
            "file": clip(self.file(), MAX_LABEL),
            "err": i.result_error,
            "pending": i.result_pending,
            "steps": i.children.len(),
            // While a subagent runs, its newest step, as the desktop's open card shows it.
            "now": i.result_pending.then(|| {
                let c = i.children.iter().rfind(|c| c.kind == "tool")?;
                Some(Step::new(c, self.root).label())
            }).flatten(),
        })
    }

    fn lines(&self) -> Option<Vec<Value>> {
        let row = |t: &str, s: &str| json!({ "t": t, "s": clip(s, 2000) });
        let kinds = |rows: Vec<recur_textmate::DiffRow>| {
            rows.iter()
                .map(|r| {
                    let t = match r.kind {
                        DiffKind::Add => "add",
                        DiffKind::Del => "del",
                        DiffKind::Ctx => "ctx",
                    };
                    row(t, &r.text)
                })
                .collect()
        };
        match self.name() {
            "Edit" if self.input.get("old_string").is_some() => Some(kinds(diff_lines(
                clip(self.arg("old_string"), MAX_TEXT),
                clip(self.arg("new_string"), MAX_TEXT),
            ))),
            "Edit" if !self.writes() => {
                Some(kinds(parse_unified_diff(clip(&self.i.result, MAX_TEXT))))
            }
            "Edit" | "Write" if !self.arg("content").is_empty() => Some(
                clip(self.arg("content"), MAX_TEXT)
                    .lines()
                    .map(|l| row("add", l))
                    .collect(),
            ),
            _ => None,
        }
    }

    /// Everything the step's sheet shows.
    pub(super) fn detail(&self) -> Value {
        let i = self.i;
        let mut out = self.row();
        out["cut"] =
            json!(i.input.len() > MAX_TEXT || i.result.len() > MAX_TEXT || i.result_truncated);
        let lines = self.lines();
        // A diff says what the call did; the tool's "ok" adds nothing.
        if lines.is_none() || i.result_error {
            out["result"] = json!(clip(&i.result, MAX_TEXT));
        }
        if let Some(lines) = lines {
            out["lines"] = json!(lines);
            return out;
        }
        match self.name() {
            "Bash" | "run_background" => {
                out["command"] = json!(clip(self.arg("command"), MAX_TEXT))
            }
            "Read" | "Grep" | "Glob" | "WebSearch" => {}
            "WebFetch" => {
                out["prompt"] = json!(markdown::render(&web_fetch_prompt(Some(&self.input), "")))
            }
            "Task" | "task" | "Agent" => {
                out["prompt"] = json!(markdown::render(clip(self.arg("prompt"), MAX_TEXT)));
                out["html"] = json!(markdown::render(clip(&i.result, MAX_TEXT)));
                out["result"] = json!("");
                out["children"] = i
                    .children
                    .iter()
                    .filter(|c| c.kind == "tool")
                    .take(super::MAX_ROWS)
                    .map(|c| Step::new(c, self.root).row())
                    .collect();
            }
            "TodoWrite" | "update_todos" => {
                out["todos"] = self
                    .todos()
                    .iter()
                    .map(|t| json!({ "title": t.content, "status": t.status }))
                    .collect();
                out["result"] = json!(if i.result_error {
                    clip(&i.result, MAX_TEXT)
                } else {
                    ""
                });
            }
            "submit_plan" => {
                let steps = self.input.get("steps").unwrap_or(&Value::Null);
                out["html"] = json!(markdown::render(clip(
                    &parse_submit_plan_body(&self.input),
                    MAX_TEXT
                )));
                out["todos"] = parse_submit_plan_steps(steps)
                    .iter()
                    .map(|s| json!({ "title": s.title, "status": s.status }))
                    .collect();
            }
            "report_finding" | "done" => {
                let text = match self.arg("message") {
                    "" => self.arg("summary"),
                    m => m,
                };
                out["html"] = json!(markdown::render(clip(text, MAX_TEXT)));
            }
            _ => {
                let text = |v: &Value| match v {
                    Value::String(s) => clip(s, MAX_TEXT).to_owned(),
                    v => clip(
                        &serde_json::to_string_pretty(v).unwrap_or_default(),
                        MAX_TEXT,
                    )
                    .to_owned(),
                };
                out["args"] = match &self.input {
                    Value::Object(m) => m
                        .iter()
                        .take(MAX_ARGS)
                        .map(|(k, v)| json!([clip(k, MAX_LABEL), text(v)]))
                        .collect(),
                    _ => json!([["input", clip(&i.input, MAX_TEXT)]]),
                };
            }
        }
        out
    }
}

/// The call `id`, wherever it nests.
pub(super) fn find<'a>(items: &'a [ChatItem], id: &str) -> Option<&'a ChatItem> {
    items.iter().find_map(|i| {
        if i.kind == "tool" && i.tool_id == id {
            return Some(i);
        }
        find(&i.children, id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(tool: &str, input: Value) -> ChatItem {
        ChatItem {
            kind: "tool".into(),
            tool: tool.into(),
            input: input.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn rows_are_worded_as_on_the_desktop() {
        let label = |i: &ChatItem| Step::new(i, "/wt").row()["label"].clone();
        let mut i = item(
            "Edit",
            json!({ "file_path": "/wt/src/a.go", "old_string": "a\nb", "new_string": "a\nc" }),
        );
        assert_eq!(label(&i), "Edited a.go");
        let d = Step::new(&i, "/wt").detail();
        assert_eq!(d["file"], "src/a.go");
        assert_eq!(d["lines"][1], json!({ "t": "del", "s": "b" }));
        i.result_pending = true;
        assert_eq!(label(&i), "Editing a.go");
        assert_eq!(
            label(&item("Write", json!({ "file_path": "b", "content": "x" }))),
            "Wrote b"
        );
        assert_eq!(
            label(&item("Bash", json!({ "command": "ls" }))),
            "Ran command"
        );
        assert_eq!(label(&item("mcp__x__do_it", json!({}))), "Do it");
        let mut task = item(
            "Task",
            json!({ "subagent_type": "Explore", "model": "haiku", "run_in_background": true }),
        );
        task.result_pending = true;
        task.children = vec![item("Read", json!({ "file_path": "/wt/a.rs" }))];
        let row = Step::new(&task, "/wt").row();
        assert_eq!(row["label"], "Exploring in the background");
        assert_eq!(row["meta"], "Explore · haiku · background");
        assert_eq!(row["now"], "Read a.rs");
        let wake = item(
            "mcp__recur__schedule_wakeup",
            json!({ "delay_seconds": 600, "reason": "CI run" }),
        );
        assert_eq!(label(&wake), "Check back in 10 min · CI run");
        task.result_pending = false;
        task.result = "done".into();
        assert_eq!(label(&task), "Ran a subagent");
        let create = item("mcp__recur__create_workspace", json!({ "task": "x" }));
        assert!(Step::new(&create, "").launches_subagent());
        let alone = item(
            "mcp__recur__create_workspace",
            json!({ "standalone": true }),
        );
        assert!(!Step::new(&alone, "").launches_subagent());
        let grep = item("Grep", json!({ "pattern": "x", "path": "/wt/src" }));
        assert_eq!(Step::new(&grep, "/wt").row()["meta"], "\"x\" in src");
    }

    #[test]
    fn an_unknown_call_shows_its_arguments_by_name() {
        let d = Step::new(&item("Custom", json!({ "a": "b", "n": 1 })), "").detail();
        assert_eq!(d["args"], json!([["a", "b"], ["n", "1"]]));
        assert_eq!(relative("/wt", "/wtx/a"), "/wtx/a");
    }
}
