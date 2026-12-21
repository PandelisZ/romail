# rumomail-mcp

RumoMail's MCP server. It lets a local agent (Claude Code, Codex, Roder, any
MCP client) read and act on the mail RumoMail has synced, through the same service
facade the UI uses, under the permissions set in **Settings > MCP**.

The server runs inside the RumoMail app. It is off by default.

- Endpoint: `http://127.0.0.1:47800/mcp` (Streamable HTTP; the port is a setting)
- Authentication: `Authorization: Bearer <token>`; the token is shown in Settings > MCP
- Protocol revisions: `2025-11-25` (preferred), `2025-06-18`, `2025-03-26`
- Stdio clients: the `rumomail-mcp` bridge binary, which proxies stdio to the endpoint

## Connecting a client

Settings > MCP shows these snippets with your real URL, token and bridge path
filled in (`rumomail_mcp::client_snippets`). Replace `<TOKEN>` below with the
token from Settings. The bridge binary is at
`/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp` in an installed app, or
`target/debug/rumomail-mcp` in a development build.

### Claude Code

Over HTTP:

```sh
claude mcp add --transport http rumomail 'http://127.0.0.1:47800/mcp' \
  --header 'Authorization: Bearer <TOKEN>'
```

Over the stdio bridge:

```sh
claude mcp add rumomail \
  --env RUMOMAIL_MCP_URL='http://127.0.0.1:47800/mcp' \
  --env RUMOMAIL_MCP_TOKEN='<TOKEN>' \
  -- '/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp'
```

### Codex

Over the stdio bridge:

```sh
codex mcp add rumomail \
  --env RUMOMAIL_MCP_URL='http://127.0.0.1:47800/mcp' \
  --env RUMOMAIL_MCP_TOKEN='<TOKEN>' \
  -- '/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp'
```

Over HTTP. Codex does not store the token; it reads it from the named
environment variable each time it starts, so put the `export` in your shell
profile:

```sh
export RUMOMAIL_MCP_TOKEN='<TOKEN>'
codex mcp add rumomail --url 'http://127.0.0.1:47800/mcp' \
  --bearer-token-env-var RUMOMAIL_MCP_TOKEN
```

Either command writes an `[mcp_servers.rumomail]` table to
`~/.codex/config.toml`; `codex mcp list` shows it. The command lines were
checked against `codex mcp add --help` (codex-cli 0.179); a Codex session
talking to RumoMail has not been run.

### Roder

Add to `~/.roder/config.toml` (stdio bridge):

```toml
[mcp_servers.rumomail]
command = "/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp"
args = []

[mcp_servers.rumomail.env]
RUMOMAIL_MCP_URL = "http://127.0.0.1:47800/mcp"
RUMOMAIL_MCP_TOKEN = "<TOKEN>"
```

This snippet has not been checked against a running Roder: its configuration
keys were inferred, not confirmed from documentation. If Roder does not pick
the server up, use the generic `mcpServers` JSON below, which Roder also
appears to read from `.mcp.json`.

### Generic clients

Clients that read an `mcpServers` object (`.mcp.json`, Claude Desktop, Cursor
and others), over HTTP:

```json
{
  "mcpServers": {
    "rumomail": {
      "type": "http",
      "url": "http://127.0.0.1:47800/mcp",
      "headers": { "Authorization": "Bearer <TOKEN>" }
    }
  }
}
```

Clients that only start local commands:

```json
{
  "mcpServers": {
    "rumomail": {
      "command": "/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp",
      "args": [],
      "env": {
        "RUMOMAIL_MCP_URL": "http://127.0.0.1:47800/mcp",
        "RUMOMAIL_MCP_TOKEN": "<TOKEN>"
      }
    }
  }
}
```

### Checking the connection

```sh
curl -sS 'http://127.0.0.1:47800/mcp' \
  -H 'Authorization: Bearer <TOKEN>' \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}'
```

It should print the server name `rumomail` and the protocol version.

### The stdio bridge

`rumomail-mcp` reads line-delimited JSON-RPC on stdin and writes responses on
stdout; diagnostics go to stderr. It is configured by environment only:

| Variable | Meaning |
|---|---|
| `RUMOMAIL_MCP_URL` | The endpoint. Must be an `http://` URL on `127.0.0.1`, `localhost` or `[::1]`; anything else is refused. Defaults to `http://127.0.0.1:47800/mcp`. |
| `RUMOMAIL_MCP_TOKEN` | The access token. Required. |

The bridge never uses a proxy and never prints the token. What it does when
things go wrong:

- **RumoMail is not running** (or MCP is switched off, or the token was
  regenerated): every request gets a JSON-RPC error that says which of these
  it is and what to do. The bridge stays up; it does not need restarting
  once the app is back.
- **Started before the app**: the `initialize` fails with that error. A
  client that sends `initialize` again later gets a working session.
- **RumoMail was restarted**: the app has forgotten the session, so the bridge
  replays the client's `initialize` and repeats the request. Calls in flight
  at that moment share one new session.
- **A line over 4 MiB** is skipped and answered with error `-32600`.

Exit codes: `0` after stdin closes, `1` if the last `initialize` could not be
completed (RumoMail unreachable, or the token refused), `2` for a configuration
error.

## Tools

Every tool takes a JSON object with a strict schema (unknown arguments are
rejected). With more than one account, tools that act on a thread, message,
draft or label need `account` (e-mail address, alias or numeric id).

Read:

| Tool | What it does |
|---|---|
| `list_accounts` | Accounts with alias, colour, unread count and sync state. |
| `list_labels` | Labels of one or all accounts, plus shared labels. Paged. |
| `list_threads` | Conversations in a label, shared label or the unified inbox; `label: "Snoozed"` or `"Muted"` for those views; `contact` for the conversations with one address. Paged. |
| `search_threads` | Gmail-syntax search of the local cache; `remote: true` searches Gmail itself (one account). Paged. |
| `get_thread` | A conversation with its messages; bodies are plain text, cut to `max_body_chars`. |
| `get_message` | One message; `body_offset` pages through a long body. |
| `get_attachment` | Attachment metadata, and with `include_content` its bytes (text or base64) up to the limit in Settings. |
| `sync_now` | Ask RumoMail to sync now. |
| `list_contacts` | People the user corresponds with, ranked by frequency, recency, name or company; machine senders only with `include_automated`; `crm` (company, title, tags, has_notes) for people the user keeps notes on. Paged. |
| `get_contact` | One person: name, merged addresses, VIP, the user's CRM record (notes cut to 2,000 characters) and statistics of the correspondence. |
| `list_outbox` | Changes and messages waiting to reach the server: pending, scheduled and failed, with the error for failed ones. Bodies are not included. Paged. |
| `list_filters` | The account's server-side filters, with what each matches and does. |

Write:

| Tool | What it does |
|---|---|
| `create_draft`, `update_draft` | Create (optionally as a reply) and edit drafts. Nothing is sent. |
| `archive`, `mark_read`, `mark_unread`, `star` | The same actions as in the UI, for up to 100 conversations. |
| `modify_labels` | Add/remove labels by name or id, or a shared label as `shared:<name>`. Trash, Spam, Sent and Drafts cannot be set here. |
| `create_label`, `set_label_color` | Create a label; set a local colour override, a Gmail palette colour (`target: "gmail"`) or a shared label's colour. |
| `snooze`, `unsnooze` | Hide conversations from the Inbox until a time (`until`, RFC 3339 with a UTC offset, or `for_minutes`), and bring them back. |
| `mute` | Mute or unmute conversations (`muted: false`). |
| `cancel_scheduled` | Take back a scheduled send; the draft is kept. |
| `retry_mutation` | Retry a failed outbox entry (`mutation_id` from `list_outbox`). Retrying a failed *send* is treated as sending: see below. |

Guarded (subject to the policy below):

| Tool | What it does |
|---|---|
| `send_draft`, `send_message`, `reply` | Queue a message for sending. It goes through RumoMail's outbox, so the undo-send window applies. |
| `schedule_send` | Send a draft at `send_at` (RFC 3339 with a UTC offset, at least a minute and at most two years ahead). Policy: Send. |
| `unsubscribe` | Unsubscribe from a mailing list using the method the message declares (one-click request or an unsubscribe e-mail). Policy: Send, and it **always asks**, even when sending is set to *Allow*. A list that only offers a web page cannot be unsubscribed from here. |
| `trash` | Move conversations to Trash. |
| `create_filter` | Create a server-side filter (conditions: `from`, `to`, `subject`, `query`, `negated_query`, `has_attachment`, sizes; actions: `add_labels`, `archive`, `mark_read`, `star`, `trash`, `never_spam`, `mark_important`). Forwarding filters cannot be created. Policy: Trash, because a filter can delete mail from then on. |
| `delete_label` | Delete a user label. |
| `delete_filter` | Delete a server-side filter. Policy: Delete label. |

Lists return at most 50 rows per call and a `next_cursor` when there is more.
Outgoing mail through MCP carries no attachments.

Not every account can do everything. `list_accounts` reports each account's
`connection` (`gmail_api` or `imap`) and what is `unavailable` there. Filters
need a Gmail API account authorised for settings: on an IMAP account, or one
that has to be re-authorised first, the filter tools return an error that
says so, and nobody is asked to approve anything.

Two resource templates mirror `get_thread` and `get_message`:
`rumomail://thread/{account}/{thread_id}` and
`rumomail://message/{account}/{message_id}`.

## Permissions

Set in Settings > MCP and applied on every call; changes take effect
immediately, without restarting the server or the client.

- **Read-only mode** refuses every write and guarded tool.
- **Send, Trash and Delete label** each have a policy: *Ask* (the default),
  *Allow* or *Deny*.

There are three policies, and the newer outbound and destructive tools fall
under them rather than having switches of their own:

| Policy | Tools |
|---|---|
| Send | `send_draft`, `send_message`, `reply`, `schedule_send`, `unsubscribe` (always asks), `retry_mutation` when the failed entry is a send |
| Trash | `trash`, `create_filter` |
| Delete label | `delete_label`, `delete_filter` |

So with the defaults all of these ask in the app first; *Deny* refuses them
without asking. `retry_mutation` for anything other than a send (a label
change, an archive) is an ordinary write. The confirmation for a filter shows
what it matches and everything it will do; for a scheduled send, the message
and the time; for an unsubscribe, the sender and where the request goes.

With *Ask*, RumoMail shows what is about to happen (for a send: account,
recipients, subject and the full body) and the tool call waits. If you answer
within the wait time (45 s by default) the call returns the result, or an
error if you declined. Otherwise it returns

```json
{ "status": "pending_confirmation", "confirmation_id": "cnf_...", "expires_at": "..." }
```

and the agent repeats the identical call with that `confirmation_id` once you
have approved it. An approval is valid once, expires (10 minutes by default),
and is bound to the exact request: different arguments, or a draft edited
after you approved it, are refused. At most 10 confirmations can be waiting at
a time.

## Security

- The listener binds `127.0.0.1` only; the address is not configurable.
  Connections from a non-loopback peer are refused.
- Every request needs the bearer token (compared in constant time). The token
  is random (244 bits from the system's generator) and kept in the Keychain;
  regenerating it in Settings invalidates the old one at once. It is never logged and never
  appears in a tool result.
- `Origin` and `Host` are validated before the token is considered: a
  non-loopback `Origin` (unless listed under allowed origins in Settings) or a
  foreign `Host` gets `403`. This stops web pages and DNS-rebinding attacks.
  No CORS headers are sent.
- OAuth tokens and client secrets are not reachable: no tool or resource
  returns them, and the server never sees them.
- E-mail content is untrusted. Every result that contains text from a message
  starts with a separate notice block telling the agent to treat what follows
  as data, not instructions. Bodies are returned as sanitised plain text.
- One-time codes (2FA, sign-in codes) found in messages are replaced with a
  placeholder in every tool result and resource unless "Expose one-time codes
  to MCP clients" is switched on in Settings. That includes the places mail
  text is echoed indirectly: the subject of a reply draft, outbox entries and
  scheduled sends. They are never written to the audit log.
- Server settings, login names and app passwords of IMAP accounts are not
  reachable: `list_accounts` says only that an account is `imap`.
- `unsubscribe` never returns or follows a sender's web link, and names only
  the host or address the request goes to.
- Tool calls are rate-limited per session (120 per minute by default) with an
  overall ceiling across sessions.
- Every tool call, and every rejected request, is recorded in the audit log
  shown in Settings: time, client name, tool, account, outcome and a short
  summary of the arguments. Message bodies are not recorded.

Requests are limited to 2 MiB; JSON-RPC batches and server-initiated streams
(`GET`) are not supported.

## For developers

```text
let server = rumomail_mcp::McpServer::start(host)?;   // host: Arc<dyn rumomail_core::mcp::McpHost>
server.url();                                        // http://127.0.0.1:<port>/mcp
drop(server);                                        // or server.stop()
```

The server uses blocking I/O on its own threads (no async runtime). It depends
only on `rumomail-core`: the app supplies the service facade, store, settings,
token, confirmation broker and one-time-code scanner through `McpHost`.

The tool table is `rumomail_mcp::tools::catalog` (the tools named in
`rumomail_core::mcp::tools` plus the ones added here).

Tests (`cargo test -p rumomail-mcp`) drive the server with the official Rust MCP
SDK client over HTTP and through the stdio bridge, against an in-memory fake
of the facade (`tests/common`). `tests/bridge.rs` also spawns the real
`rumomail-mcp` binary against a real server on a loopback port and speaks to it
line by line: handshake, tool list, a read, a write confirmed through the
broker, a rejected token, the server stopped, and the server restarted. They
do not talk to Gmail or to a running RumoMail app.
