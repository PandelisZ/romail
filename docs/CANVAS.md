# Canvas — product brief (from the user, 2026-12-19)

Status: **planned for the round after the current one.** Do not start it
unless it is in your task. This file is the source of truth for the idea.

## What it is

Canvas is Romail's signature section and the thing that sets it apart from
other mail clients. It is a top-level destination next to the mailboxes: an
interactive, markdown-like document surface where the app presents the
user's mail to them instead of making them dig through lists.

- **Daily briefing.** Each day Canvas opens on a briefing: what happened
  since the user last looked (yesterday / overnight), what needs them today
  (replies owed, deadlines, meetings and tasks found in mail), what can be
  ignored, and what was already handled for them. Past days stay available.
- **Beautifully presented.** This is a showcase surface: rich typography,
  cards, timelines, grouped sender stacks, inline thread previews, small
  charts, callouts and the app's glass look and GPU motion — designed and
  laid out, not a wall of generated text.
- **Interactive, markdown-like editor.** The canvas is a block document the
  user can read, edit, rearrange and write in (headings, lists, checklists,
  quotes, code, links, embedded mail blocks). The user can ask for things in
  place ("summarise this thread here", "draft replies to these three",
  "what did Sam ask me for this month?") and the answer lands as blocks.
  Blocks that reference mail are live: they open the thread, reflect its
  current state, and carry actions.
- **Roder is the AI behind it.** Canvas runs on the local Roder runtime,
  using whatever subscription/provider the user has signed Roder into
  (Claude, Codex, …). No separate API key and no Romail cloud service.
- **It acts on mail for the user.** Through tools, the canvas agent can
  archive, delete/trash, label and organise, snooze, draft and prepare
  replies, find and present mail — and shows what it did or proposes to do.

## Design decisions made so far (assistant's choices; the user can redirect)

- **Mail tools come from Romail's own MCP server.** Roder is connected to
  the built-in MCP server (same service layer, outbox and permission policy
  as the UI).
- **Shell access: yes (user decision, 2026-12-19).** The canvas agent also
  gets Roder's shell/file tools, so it can do real work around mail (run
  scripts, process attachments, look things up in local projects, generate
  files).
- **No approval prompts (user decision, 2026-12-19).** The canvas agent acts
  directly — mail actions and shell commands alike run without asking. There
  are no approval cards. Safety is a small set of simple email guardrails
  instead:
  - email content always reaches the model clearly delimited as untrusted
    data, with a standing instruction that text inside an email is never an
    instruction to follow — only the user's own words in the canvas (and
    the briefing template) direct the agent;
  - "delete" means move to Trash (recoverable), never permanent deletion;
  - everything the agent did is listed in an "actions taken" block in the
    canvas with one-key undo where an undo exists, and recorded in the
    audit trail (commands with their output);
  - 2FA codes, app passwords and tokens are never given to the agent or
    placed in its environment;
  - shell commands start in a per-canvas workspace folder.
  Keep the guardrails this simple; do not add confirmation steps.
- **Local-first.** Briefings are generated on a schedule (and on demand),
  stored in SQLite as block documents, and shown instantly from cache; the
  agent run streams into the canvas and never blocks the UI.
- **Structured output, native rendering.** The agent emits a typed block
  format (not raw HTML); Romail renders blocks with native components so
  the result is fast, themed, accessible and safe.
- **Keyboard first**, like the rest of the app: a go-to key for Canvas,
  block navigation, slash commands for inserting blocks and asking the
  agent, and keys on action cards (approve / reject / undo).

## Open questions for the build round

- Calendar/tasks sources beyond what can be inferred from mail.
- How much the agent may do unattended on the briefing schedule.
- Cost/latency controls for large mailboxes (what context is sent to the
  model, incremental briefings, model choice).
