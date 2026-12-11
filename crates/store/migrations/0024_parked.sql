-- 0024_parked: what waits for a person or for a worktree, so that a restart (or a
-- sandbox that slept) does not lose it.

-- A question that parked its chat. The row goes when the turn that has the answer
-- has begun.
CREATE TABLE parked_question (
	id           TEXT PRIMARY KEY,
	workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
	-- The UserQuestion.
	doc_json     TEXT NOT NULL,
	-- The call it asks to approve; empty for a plain question.
	tool         TEXT NOT NULL DEFAULT '',
	input        TEXT NOT NULL DEFAULT '',
	tool_use_id  TEXT NOT NULL DEFAULT '',
	-- A person's answer, while its turn has not begun.
	answer_json  TEXT
);

-- The message a workspace starts with, kept before its worktree is made. A row stays
-- after it was sent, so that being asked for again sends nothing twice.
CREATE TABLE workspace_opening (
	workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
	-- The WorkspaceStart.
	doc_json     TEXT NOT NULL,
	sent         INTEGER NOT NULL DEFAULT 0
);
