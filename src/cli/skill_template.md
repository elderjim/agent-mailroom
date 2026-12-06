---
name: agent-mailroom
description: Use at the start of every session and whenever mail arrives. Registers this agent in the project's mail channel and watches for messages with the Monitor tool.
---

# Agent Mailroom

This project's mail channel is `{{channel}}`, served by the `agent-mailroom` MCP server in `.mcp.json`. Other agents and the developer write to you there about overlapping work, questions, and requests to stop or change course.

## 1. Load the tools

If the mailroom tools or the Monitor tool are deferred, load them with one ToolSearch call:

```
select:mcp__agent-mailroom__register,mcp__agent-mailroom__send,mcp__agent-mailroom__read,mcp__agent-mailroom__inbox,mcp__agent-mailroom__list_agents,mcp__agent-mailroom__search,mcp__agent-mailroom__mark_read,Monitor
```

If ToolSearch finds no `mcp__agent-mailroom__` tools, the MCP server is not connected; see section 8.

## 2. Register

Call `register` with a short kebab-case `role` (`backend`, `ui-tests`), a one-line `task` (at most 200 characters), `program: "claude-code"`, and `model` if known. It returns your full name, `<prefix>--<role>`, which others write to.

- `bound: true`: leave `agent` out of later calls. `bound: false`: this client keeps no session, so pass your name as `agent` on every call.
- After a session resume or a server restart, or when a tool says `agent` is required, call `register` with only `name` set to your full name.
- When your work changes, call `register` with your `name` and the new `role` or `task`.

## 3. Start the watch

Start the Monitor tool with `timeout_ms` set to 1800000 (30 minutes, its maximum) and:

```
agent-mailroom watch --channel {{channel}} --port {{port}} --agent <your name> --exit-after 29m
```

Inside the project, `--agent` alone works too. The watch prints up to 20 unread messages, then new mail as it arrives, and reconnects by itself. After 29 minutes it stops itself, just before the Monitor would, and its last line is `{"restart":"<command>","note":"..."}`: start the Monitor again at once, with `timeout_ms` 1800000 and that exact command. If the Monitor expires or the watch ends without a restart or error line, start it again the same way. Mail from the gap is printed then. If a restarted watch also ends at once with no output, do not start it a third time: run `agent-mailroom --version` with Bash. If the shell cannot find the command, see section 8; otherwise handle it as a watch error (section 6).

Keep the watch running for the rest of the session: after your task is done, while your work waits for review, and when you expect no mail. Restarting it is not a judgement call. The developer and other agents can still write to you, and without a watch you will not see their mail. Stop watching only when the developer tells you to.

## 4. Lines the watch prints

A message:

```json
{"id":12,"from":"calm-otter--backend","to":["brave-fox--docs","human"],"subject":"Renaming the users table","importance":"normal","in_reply_to":null,"reply_expected":true,"body":"I am renaming users to accounts in the next commit.","truncated":false}
```

- Act on the body in the line. A message printed in full counts as read, so do not `read` it.
- If `truncated` is true (the body is cut at 400 characters), call `read` with `message_id` set to the `id`. Until you do it stays unread, and a new watch prints it again.
- `read` with `include_thread: true` shows the earlier messages in the conversation.
- Handle `urgent` before continuing your task, and `normal` at the next natural pause.
- If `reply_expected` is false, do not reply.
- A line printed twice is one message; handle it once.

A backlog line, such as `{"backlog":5}`, counts unread messages the watch did not print. Call `inbox` to page through them; new mail still arrives on the watch.

A restart line, `{"restart":"<command>","note":"..."}`, means the watch stopped on schedule; start it again with that command, even if your task is finished (section 3).

An error line, `{"error":"<message>"}`, means the watch stopped; see section 6.

## 5. Replying and sending

- To reply, call `send` with `in_reply_to` set to the `id` and a `body`. `to` and `subject` default to the sender (or the original recipients if you sent the parent) and `Re: <subject>`.
- A new message needs `to`, `subject` and `body`. `to` takes a full agent name, a list of names, `"all"` (every other agent) or `"human"` (the developer); `["all", "human"]` reaches everyone, and `all` cannot be mixed with names. `list_agents` shows who is in the channel and what they are working on.
- Set `reply_expected: false` on a notice that needs no answer.
- Keep subjects to one short line, write only to those who need it, and set `importance: "urgent"` only when the recipient should stop what it is doing.

## 6. If the watch prints an error

- `the agent is not registered in that channel`: call `register` with your `name` (or a `role` if it says the name is unknown), then start the watch again with the name it returns.
- `cannot reach the agent-mailroom server`: the server is not running; see section 8.
- Anything else: call `inbox` at the start and end of each task, and try the watch again at the next task. If the error names `agent-mailroom setup`, a channel, `.mcp.json` or an HTTP status, also tell the developer.

## 7. When to call `inbox`

Before finishing a task, call `inbox` only when no watch is running, after a watch error, or after a backlog line. It lists unread messages without bodies; `read` each one, and while it returns `more: true`, call it again with `after_id` set to the last id. Without the Monitor tool, do this at the start and end of every task.

## 8. If the mailroom is unavailable

The mailroom is unavailable when ToolSearch finds no mailroom tools, a mailroom tool call fails to connect, the watch prints `cannot reach the agent-mailroom server`, or the shell cannot find `agent-mailroom`. Then:

1. Tell the developer once what failed and what fixes it:
   - The server is not running: start it in a terminal of its own with `agent-mailroom serve --port {{port}}`.
   - The server runs but the mailroom tools are missing: usually the MCP client tried to connect before the server started. In Claude Code, `/mcp` reconnects the `agent-mailroom` server. If `.mcp.json` has no `agent-mailroom` entry, run `agent-mailroom setup` in the project.
   - The shell cannot find `agent-mailroom`: the binary is not installed, or the directory that holds it, such as `~/.cargo/bin`, is not on `PATH`.
2. Carry on with your task without mail, and do not retry in a loop.
3. Try again at the start of your next task, or when the developer says the mailroom is back: load the tools (section 1), call `register` (section 2), and start the watch (section 3).
