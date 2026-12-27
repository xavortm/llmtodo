# llmtodo — spec and stack

A Linear-style task tracker. People use a fast native app. LLM agents use a CLI that covers every feature.

Agents do about 99% of the reading and writing. The owner mostly reads headings and skims descriptions in the app, and directs the work. So the CLI and the API come first, and agents choose the technical details. The app is a fast, good-looking window onto the same data.

Status: approved by the owner on 2026-11-10, after a design review. A gap review on the same day added the sections marked "(gap review)" and decisions 7 to 16. The owner can veto any of them.

## What the two projects use from Linear today

I scanned two of the owner's projects. Both use one Linear workspace and one team (`ABC`). I also counted field use on 250 issues from the two projects.

| Feature | How it is used | Use rate |
|---|---|---|
| Issue key `ABC-123` | Every doc, commit and PR refers to issues by key | all |
| Markdown description | The main record. Notes, PR links and triage blocks go here, not in comments | all |
| Collapsible sections `+++ Title` / `+++` | Agent notes at the end of a description | common |
| Statuses | Backlog, Todo, In Progress, In Review, Done, Canceled, Duplicate. Each has a type | all |
| Assignee | Set on started work, `@me` on claim | 80% |
| Parent and sub-issues | Epic maps, sub-tasks | 44% |
| Relations | `related` (254) and `blocks` (42) | heavy |
| Attachments | GitHub PR links (212), commits, API links | 85% |
| Labels | Flat labels plus one group (`Area` → fe, be, design). Workflow states use waiting on, relations and statuses, not labels | all |
| Priority | Default sort order | 20% |
| Projects | One per product, with a state | all |
| Project documents | Long Markdown docs inside a project | one project |
| Milestones | Two exist in one project. No issue uses them yet | low |
| Comments | Only when the owner asks | 5 of 250 |
| Cycles, estimates, due dates | Not used | none |

### Agent workflows the CLI must support

- Read an issue with its comments and work log in one call.
- Query by project, status, label, assignee, parent, wanted executor, or text search. Output JSON.
- Create an issue from a description file, with a parent, labels and a project.
- Replace a description from a file, or patch one section or one exact string in it.
- Add or remove one label without touching the others.
- Claim an issue atomically: set the assignee and In Progress in one call, and fail if someone else holds it.
- Add relations: `blocks`, `blocked-by`, `related`, `duplicate`.
- Attach a PR link or a local path to an issue.
- Run the "frontier" query. It lists the open sub-issues of a map issue that have no open blocker and no assignee.
- Search the backlog for duplicates before creating an issue.
- Find which tickets a session worked on, and which sessions worked on a ticket.
- Fail instead of prompting (`--no-input`), and skip confirmation on writes (`-y`).

## Scope

### v1

- macOS only. Paths, launchd and the app bundle assume a Mac.
- Teams with a key, projects, issues, sub-issues. One installation is one workspace, so the workspace exists only as settings.
- Statuses per team, each with a fixed type. Priority, assignee, labels with one level of groups.
- Actors: the human owner and agents, with harness, model and effort.
- Atomic claims, and a work log of agent sessions per ticket.
- Relations, link attachments, comments.
- Description revisions and an activity log.
- Project documents in Markdown.
- Milestones, because one of the projects already has them.
- Full-text search and duplicate search.
- GitHub sync by polling.
- Sharing the database between laptops by handoff.
- An optional shared Postgres database, such as Neon, next to the default SQLite file. Laptops then share live data with no handoff (LLM-450).
- Native desktop app with vim keys, and the CLI.
- Import from Linear, so existing issues move over with their keys.
- A file store for images: those copied from Linear during the import, and those pasted into a description or uploaded with `issue attach --upload` (LLM-976).

### Later

- Web frontend (v2).
- A basic vim mode inside the built-in Markdown editor.
- An S3-compatible sync target, such as Cloudflare R2.
- Board (kanban) view.
- Uploads of files that are not images.
- Cycles and due dates, if a project needs them.
- Comparing estimates with actual time and cost, as deltas and charts.
- MCP server, as a thin wrapper over the same API.
- Code signing and a Homebrew tap.
- Linux support.

## Architecture

```
 GPUI app ──┐
            ├──HTTP + WebSocket──> local API server ──> SQLite file (default)
 CLI ───────┘   (127.0.0.1:7878)                    └─> or a shared Postgres database (optional)
```

By default, everything runs on the owner's Mac. All clients talk to one local API server. With the optional Postgres backend, only the database is hosted: each laptop still runs its own server, and the servers share the database (see "Shared Postgres"). No client opens the database file directly. This keeps validation, issue keys, claims and live updates in one place.

### One Rust workspace

| Crate | Job |
|---|---|
| `core` | Domain types, Markdown helpers, `+++` section parsing, issue key parsing, owner question parsing, the shared issue filter |
| `api-types` | Request and response types shared by server and clients |
| `client` | Typed HTTP client used by the CLI and the app |
| `server` | axum + sqlx, on SQLite or Postgres |
| `cli` | clap. Binary name `llmtodo` |
| `ui` | The GPUI desktop app's views and model, as a library |
| `app` | The `llmtodo-app` binary: `main.rs` and start-up |
| `ui-bench` | GPU frame benchmarks for `ui`. See "Performance" |

Rust everywhere means one set of types. The CLI, app and server cannot drift apart.

`ARCHITECTURE.md` states which crate and server layer may depend on which.

The server is a library inside the `server` crate. The `llmtodo` binary runs it with `llmtodo server run`, so one installed binary holds both the CLI and the server. The `server` crate keeps a small `main.rs` for development.

### Dependencies (gap review)

| Need | Crate |
|---|---|
| Async runtime | tokio |
| HTTP server and WebSocket | axum |
| Database | sqlx with the SQLite driver, and the Postgres driver for the shared backend |
| JSON schemas for the route table | schemars |
| HTTP client | reqwest |
| CLI parsing | clap with derive |
| IDs | uuid, version 7 |
| Time | jiff |
| Errors | thiserror in libraries, anyhow in binaries |
| Logging | tracing, with daily log files |

### Data model (gap review)

- **Team**: key such as `ABC`, name, statuses, and the next issue number.
- **Status**: belongs to a team. It has a name, a type, a color and a position.
- **Label** and **label group**: workspace-wide, so every team shares them.
- **Project**: workspace-wide, with a short slug, a state and links to one or more teams. Linked GitHub repos belong to a project. A project also has a local folder, the main checkout of its repo on this machine. `llmtodo init` saves the git root there. Any CLI call from a repo with `.llmtodo.toml` saves it when the project has none yet, whether or not the call starts the server. The check runs once per CLI process and costs one project read (LLM-215). `llmtodo project update --local-path` sets it by hand, and `""` clears it. A worktree saves the checkout it came from (LLM-213). A project also has an optional icon, a Lucide name, and an optional color, `#rrggbb`. Agents pick the icon through the CLI, from `llmtodo project icons`. The owner picks the color in the app. The server refuses an icon that is not in the app's icon list, and a color in another form (LLM-196).
- **Milestone**: belongs to one project.
- **Issue**: belongs to one team. It has an optional project, milestone and parent. It also has `waiting_on`, which is empty, `agent` or `owner`.
- **Relation**: a typed edge between two issues.
- **Attachment**: a link or a local path on an issue.
- **Comment**: Markdown on an issue. Comments can be edited and deleted, and edits keep revisions.
- **Document**: Markdown inside a project.
- **Actor**, **claim** and **work session**: see the section on actors below.
- **Saved view**: a named issue query. The app and `issue query --view <name>` both use it.
- **Revision**: the text of a description, document or comment body at one version.
- **Activity event**: one field change, with the actor, the session and the time.
- **Settings**: workspace name, default team, GitHub poll interval and similar values.

Every record has a UUIDv7 ID. Issues also have a key. Projects, teams and labels also accept their slug, key or name wherever the CLI takes an ID.

### Storage

- SQLite in WAL mode at `~/Library/Application Support/llmtodo/llmtodo.db`. Only the server opens it.
- The database file never lives in a repo. Each git worktree would get its own copy, and parallel agents would not see each other's claims.
- A claim runs in a `BEGIN IMMEDIATE` transaction, so two claimers cannot both win.
- Text search uses FTS5. It covers titles, descriptions, comments and documents. Duplicate search (`issue query --similar`) uses the FTS5 trigram tokenizer and returns matches by score. A word of a script written without spaces, such as Chinese or Japanese, or an emoji, matches as a substring of a title or body, since the tokenizer takes a whole run of such text as one word. An emoji next to a letter is a word of its own, and a variation selector (U+FE0F) on either side does not count. The substring match ignores case for ASCII only on SQLite, and for every script on Postgres. Combining marks stay in their word (LLM-868).
- Migrations use `sqlx migrate`, embedded in the binary. Queries are runtime queries with `query_as` and `QueryBuilder`, not the checked `query!` macros. Most issue queries are built from filters at run time, and FTS5 tables confuse the macros. The server integration tests run every query instead. SQL text is built only from constants, through one audited `sql!` macro; values always go through `bind`.
- Imported files live in `files/` in the data folder, named by their content hash.
- Markdown is the record. The server stores a derived copy of any structure that must be queried, and writes it in the same transaction as the Markdown. Nothing edits the copy on its own. Owner questions are the first case.

### Shared Postgres (LLM-450)

The owner can pick a shared Postgres database instead of the SQLite file. SQLite stays the default, and a setup that never opts in sees no change. Neon is the first target, and any Postgres 17 with `pg_trgm` and ICU works, such as Supabase.

- **Each laptop keeps its own server.** The CLI, the app and agents still talk only to `127.0.0.1:7878`. Only the server's storage changes. Nothing of ours is hosted.
- **Every feature works on both backends.** The server tests run on both: `LLMTODO_TEST_POSTGRES_URL` points them at Postgres, `compose.yaml` runs a local one, and `scripts/check` runs both. `tests/postgres.rs` runs two servers on one database.
- **One backend layer.** `store/backend.rs` holds our own pool, connection and query types over both sqlx drivers. SQL is written once with `?` placeholders. On Postgres the layer turns them into `$1`, `$2` and so on, and turns `CROSS JOIN ... ON` into `JOIN ... ON`. Values bind as integers, reals, text or blobs, and booleans bind as 0 or 1 (LLM-452).
- **One schema shape.** `migrations-postgres/0001_init.sql` matches SQLite after `0020`, table by table and column by column, and a test checks it. IDs and timestamps are TEXT, integers and flags BIGINT. The Postgres schema adds a `nocase` ICU collation, and `json_each`, `json_valid`, `json_extract` and `instr` for text, so the queries need no second form. Every later schema change needs a migration in both folders (LLM-453).
- **Search** uses a generated `tsvector` with a GIN index for full text, ranked with `ts_rank`. Duplicate search matches any word of 3 or more characters with `ILIKE` over a `pg_trgm` index, scored by words found and word similarity. SQLite strips diacritics and Postgres does not (LLM-455). Postgres drops combining marks left after NFC composition, in the index and in the query, so `Zalgo` finds `Z̷a̶l̸g̵o`. SQLite's tokenizer cannot drop them, so its schema stays as it is (its migration 0025 does nothing) and there only the marked text finds it (LLM-868).
- **Two servers can write at once.** Every write transaction on Postgres takes one shared advisory lock, as SQLite's `BEGIN IMMEDIATE` does. One write runs at a time per database, so claims, keys, estimate checks, review moves, order rewrites and activity seqs stay atomic and in commit order (LLM-457).
- **Live events cross laptops.** A write sends `NOTIFY` on commit. A server listens on one direct connection, not through a pooler, and sends the other servers' events after the last seq it sent. It listens only while a client follows its live events, and lets go a minute after the last one leaves. A socket never hears events older than its hello (LLM-459, LLM-465).
- **Background jobs.** The GitHub poll runs on the server that holds a session advisory lock. Another takes over when it stops or loses its connection. On Postgres the poll pauses after 10 minutes with no request and no live client, so Neon can suspend the database, and the next poll catches up (LLM-460, LLM-465).
- **Imported files** keep their bytes in `files.content` on Postgres, so every laptop serves them. SQLite keeps them in `files/` and leaves the column empty (LLM-458).
- **Latency.** Each statement is a network round trip. The independent reads of an issue page and of the issue view run at once on their own connections. Only a connection idle for 30 seconds gets a ping before use, and an idle one closes after 4 minutes, before Neon suspends at 5. A page holds up to 5,000 issues. `tests/latency.rs` times the common requests through a delaying proxy (LLM-465).
- **Offline.** A laptop with no network keeps working on a local copy. See "Offline on a shared database" (LLM-471).
- **The connection string is a secret.** It never goes in `config.toml`, which can live in a dotfiles repo. The server reads it from `LLMTODO_DATABASE_URL`, or else from the macOS Keychain item `llmtodo-database`. `llmtodo db set-url` writes that item from stdin. TLS uses rustls with the system's root certificates (LLM-461).
- **Only the main data folder.** `[database] backend` in `config.toml` applies only to the data folder that the config names, or the standard one. A preview or test folder always opens its own SQLite file (LLM-461).
- **Moving between backends.** `llmtodo db migrate --to postgres|sqlite` stops the server, writes a backup, copies every table in one transaction and checks the row count of each. The command holds the server lock from the stop until the config has switched, so a server the app starts meanwhile exits and cannot open the old database (LLM-477). Then it switches the config and starts the server. IDs, keys and seqs stay the same. A target with issues needs `--replace`. After a move to Postgres the local file moves to `backups/`. `llmtodo db use postgres|sqlite` switches with no copy, for a laptop that joins: its local SQLite file moves to `backups/` untouched. Nothing merges two databases (LLM-462).
- **An agent asks first.** When an agent sets llmtodo up, it asks the owner which backend to use, and whether to migrate or join. It never runs `db migrate` or `db use` without the answer, and never asks for the connection string in chat (LLM-464).

### Offline on a shared database (LLM-471)

A laptop with no network keeps working. The server reads a local copy, and the changes it makes wait in an outbox that replays when the network is back. SQLite setups see no change.

- **The local copy.** A server on Postgres keeps `mirror.db` in its data folder, a SQLite file with the shared schema. At start, and after each replay, it writes the copy whole with `store::transfer::copy_workspace`, into a new file that gets its name only once complete. After each write on this server, and after each notice from another server, it copies again the rows of each record the new activity names: an issue's rows, or the catalog tables for an event with no issue. More than 2,000 events since the last refresh write the copy whole.
- **The copy may lag.** The listener still runs only while a client follows live events (decision 51), so a change on the other laptop reaches the copy with the next write here or the next live client. Nothing refreshes on a timer, so Neon can still sleep.
- **Going offline.** A request that loses the database, or a health check that cannot reach it, swaps the pool to the copy, as `sync pull` swaps a file. The request runs again on the copy, unless the connection dropped during its commit, when it may have landed. Clients get `reload` and a `sync` message. A server that starts with no network and a copy starts offline. With no copy it stays down, as before (LLM-470).
- **The outbox.** Each write offline runs on the copy, so reads see it at once, and adds one row to the `outbox` table of `mirror.db`: the method, the path, the request JSON, the caller's context, the time, the issue as the write found it, and the description it left. The outbox lives only in the copy, outside both migration folders, and each new copy takes the old one's rows.
- **Online only.** Claim, steal, release, `sync`, `db migrate`, `db use`, prune, the Linear import and the GitHub poll refuse with `needs_network`, exit code 12. Two laptops could both win a claim made offline.
- **Provisional keys.** An issue created offline gets its real UUID at once and a key such as `LLM-~1`. `~` never appears in a real key. On replay it gets the next real key, and the provisional key stays as an alias in `issue_keys`. Paths and request fields that name a provisional key are stored with the issue's ID, so they follow the issue even when two laptops picked the same provisional key.
- **Replay.** The server tries Postgres again with backoff, from half a second up to 15 seconds. Then it replays the outbox rows in order through the router, on a second server state over Postgres, each in its own `Write`, under the original actor and session, with the original time as `created_at`. Changes made while it replays join the queue. Once none waits, the pool swaps back, the copy is written again, and clients get `reload`.
- **Fields.** A field (status, priority, labels, assignee, parent, project, milestone, step, team, waiting on, wanted executor, estimates, git fields) applies when Postgres still holds the value the change saw. When the other side changed it meanwhile, the later change by time wins. A lost offline change is recorded as a `sync_conflict` event, so the activity log shows both.
- **Descriptions.** A description nobody else changed applies as written. Otherwise both edits merge three ways from the text the change saw. When both changed the same lines, or neighbouring ones, the shared text stays, the offline text goes into a `+++ Sync conflict` section in a code fence, and the issue waits on the owner.
- **Comments and notes** always apply. They only add.
- **Trashed or moved meanwhile.** Edits to an issue trashed meanwhile still apply, so the trash keeps them. Old keys resolve after a team move. A status move out of a completed status follows the existing rules.
- **Refused changes.** A change that Postgres refuses, such as a label deleted meanwhile, stays in the outbox, marked failed, with the error. `llmtodo db outbox` lists the rows, and `llmtodo db outbox drop <id>` discards one, after the owner says so. `db use` and `db migrate` refuse while rows remain.
- **Health and the app.** `/v1/health` reports `database.offline`, `syncing`, `waiting` and `failed`, and the live socket sends a `sync` message when they change. The status bar shows `Offline · N changes waiting` in the foreground color, then `Syncing N…`, then `Live`, and `N changes refused` while failed rows remain.

### Backups and prune

- The server writes a copy of the database to `backups/` in the data folder every day and keeps the last 14. At startup it writes one when the newest copy is older than 24 hours, because the server may not run every day.
- It also writes a copy before every migration, every prune, every import and every `sync pull`.
- On Postgres, a backup is a copy of every table into a new SQLite file in the same `backups/` folder, with the same keep. So a backup is also a way back to local SQLite. Each laptop writes its own (LLM-460).
- Deleted issues go to a trash. Their keys are never reused. Nothing is deleted on a timer.
- Trashing a parent moves its live children to the top level, and each child's activity records the parent change. Restoring the parent attaches them again when they still have no parent, unless that would make a cycle. Trashed children keep their parent; one restored while its parent is still in the trash goes to the top level, and comes back with the parent. A child moved meanwhile, even back to the top level, stays where it is. A detached child trashed meanwhile gets its parent back too, as a trashed child keeps its parent. The order of the live children comes back with them, unless it would now close a cycle with other `blocks` relations; then the restore leaves them without steps. The activity order (`seq`), not the clock, decides which changes came after the trash (LLM-866).
- Deleted projects and documents go to the trash too, and keep their slug. A new one with that slug is refused with a conflict that names the trashed one and its restore command. `project restore` and `doc restore` bring them back. A trashed project takes no writes: new issues, moves into it, milestone changes, document creates, edits and restores, and repo links are refused as not found, with `trashed: true`, as for a trashed issue. Issues already in it keep taking other edits, and an offline change replays as it would for a trashed issue. GitHub sync skips its repos. A name or slug that matches a live and a trashed project names the live one, except for `restore`. `project list --trashed` lists only the trash (LLM-859).
- A reply's parent must be a live comment on the same issue; any other `--parent` is refused with a validation error (exit 6). Deleting a comment keeps its replies and moves them to the top level. An offline reply whose parent was deleted meanwhile replays as a top-level comment (LLM-858).
- `llmtodo prune --before <date>` deletes trashed issues and all their revisions. It also removes their relations and attachments.
- `llmtodo prune --revisions-before <date>` trims old revisions of live issues and keeps the newest one.
- Both prune commands show what they will delete and ask for confirmation unless `-y` is set.
- Agents may do anything else, including delete and restore. Prune is the only permanent delete, so the server rejects it from an agent actor. Only the owner runs prune.
- Dates without a time mean midnight in the local time zone.

### Sharing between laptops

The local database is the primary copy. Only one machine is the primary at a time.

This handoff is for the SQLite backend. A shared Postgres database needs no handoff, so `sync push`, `sync pull` and `sync status` refuse on it with exit code 6 (LLM-461).

- `llmtodo sync push` writes a copy with `VACUUM INTO`, compresses it, and uploads it with a manifest. The manifest holds the owner host, schema version, a generation counter that goes up on every push, and a timestamp.
- `llmtodo sync pull` downloads the copy and makes this machine the primary. It refuses while another machine holds the lock, unless `--take` is set.
- Pull refuses a copy with a newer schema than the installed binary. An older copy migrates forward after the download.
- The v1 target is a folder path, such as Dropbox or iCloud. Only the copy goes there, never the live file. An S3-compatible target comes later.
- Paths in the work log that belong to another machine show with their hostname, marked as "on another machine".

Gap review additions:

- The lock is the owner host in the manifest. `llmtodo sync push --release` pushes and clears the owner, so another machine can pull without `--take`.
- A machine that is not the primary serves reads but rejects writes with the "not primary" exit code. The app shows a banner.
- Each database stores the generation it last pushed or pulled, plus a flag that says it has writes since then. Pull refuses to replace a database with unpushed writes unless `--force` is set. Push refuses when the remote generation is newer than the local one.
- Sync commands run inside the server. Pull stops writes, makes a backup, swaps the file and reopens the pool. Clients see a reconnect.
- Uploads write to a temporary name and rename at the end. The manifest goes last, so a half-synced folder never looks complete.
- The copy includes the `files/` folder.
- `llmtodo sync status` shows the local generation, the remote manifest and whether this machine has unpushed writes.

### Server

- axum, bound to `127.0.0.1:7878`. `llmtodo server install` writes a launchd file that starts it at login. The CLI starts the server if it is not running.
- The app's Set Up Agents step (LLM-917) links `/usr/local/bin/llmtodo` to the CLI in the app bundle and installs the agent skill, so a downloaded app needs no `llmtodo server install`. At start the app updates an out-of-date skill and keeps files the person edited.
- REST with JSON. The route table in `api-types` lists every route with its JSON schemas. See decision 27.
- Live updates: the server sends WebSocket events right after each write it makes. On SQLite this works because there is one server process. On Postgres, the servers pass events through `LISTEN/NOTIFY` (see "Shared Postgres").
- No tokens. Only the local machine can reach the server. Identity is an actor plus a session ID.

Gap review additions:

- **Browser protection.** A web page in the owner's browser can also reach `127.0.0.1`. The server rejects requests whose `Host` header is not `127.0.0.1` or `localhost`. It also rejects requests that carry an `Origin` header, until the web frontend exists.
- **One server at a time.** The server holds a lock file in the data folder. It writes `server.json` next to it with the port, PID and version. Clients read `server.json` to find the port.
- **Version check.** Every response carries the server version. When the CLI is newer than the running server, it asks the server to stop and starts its own binary. This covers the case where launchd still runs an old binary after an upgrade. The app does the same only when it starts the `llmtodo` inside its own bundle, and that bundle is in an `Applications` folder, so a newer app dragged into Applications replaces the old server. An app run from `target`, a dev bundle in `target/release` or a preview never stops a server.
- **Update in place (LLM-919).** Update to <version> in the app's title bar downloads the release's DMG into `<data dir>/updates`, checks its size and the SHA-256 GitHub reports, copies the app out of the read-only image beside the bundle, checks its signature, bundle ID, version and build commit, and swaps it with the running bundle in one `renamex_np` call. Releases are ad-hoc signed (decision 55), and `codesign --verify` passes for any ad-hoc signature, so the signature check proves the copy is whole, not who built it: the SHA-256 in GitHub's HTTPS answer is the only trust anchor. When the running app has a real Team ID, the copy must have the same one. Each redirect of the download must stay on HTTPS. The swap happens only if the bundle's commit is still the one it had before the download; when `scripts/publish` changed it meanwhile, nothing is swapped and the title bar offers Restart to update for that build. The swap also waits when the bundle on disk is not the running app's build at the click. The download, the copy and the mount carry the app's pid; the app removes those of apps that are gone at start and before each install. Restart to update and Check for Updates wait while an install runs. The title bar then shows Restart to update, whose helper stops the server and opens the new bundle. The app does this only for a writable bundle in an `Applications` folder, not on a disk image and not translocated. A release with no SHA-256, or any failed step, leaves the bundle as it was and opens the release page. The app writes the download itself, so it carries no quarantine flag and macOS does not ask again.
- **Paths.** All endpoints live under `/v1/`.
- **Errors.** Every error returns `{"error": {"code", "message", "details"}}`. The `code` is a stable string, and the CLI maps it to an exit code.
- **Lists.** List endpoints use cursor pagination with a `limit`. The CLI fetches all pages unless `--limit` is set.
- **Time.** The server stores and returns UTC timestamps in RFC 3339 format. Clients show local time.
- **Event catch-up.** Each activity event has a growing sequence number, and WebSocket events carry it. After a reconnect, a client asks for events after its last sequence number. When the gap is too old, the client reloads.

## Actors, claims and the work log

### Actors

An actor has a kind, `human` or `agent`. Agent actors also carry optional `harness`, `model` and `effort` fields, such as `claude-code / opus-5.5 / high` or `ollama / qwen3-coder`.

The CLI picks the actor in this order:

1. `LLMTODO_ACTOR`
2. `.llmtodo.toml`
3. Detection: `ANTIGRAVITY_AGENT` set means an Antigravity (agy) agent, whose session is `ANTIGRAVITY_CONVERSATION_ID`. `CLAUDECODE` or `AI_AGENT` set means a Claude Code agent. Antigravity wins when both are set, because agy started from a Claude Code shell inherits Claude's variables. Nothing set means the human owner.

A human actor in `.llmtodo.toml` applies only when no agent is detected. Every caller in the repo shares that file, so it must not turn an agent into the owner. Only `LLMTODO_ACTOR` overrides the detection. When a detected harness (`CLAUDECODE`, `AI_AGENT`, `ANTIGRAVITY_AGENT`) runs a call whose `LLMTODO_ACTOR` names a human, the call acts as that human, and the server records one `actor_override` event, naming the harness, on each thing the call changes: each issue, and each label, view, setting or other entity outside an issue (LLM-855). The mark is reported by the client, so it records an honest agent's override; it does not stop an agent that hides its harness. Only the owner approves a review: an agent, a system actor or another human such as `human:Mallory` gets `owner_only`.

The model comes from the session transcript, and `LLMTODO_MODEL` overrides it. Effort comes from `CLAUDE_EFFORT`.

`LLMTODO_ACTOR` and the `actor` line of `.llmtodo.toml` take `owner` or `human` (both the human owner), `human:<name>`, or `agent:<harness>/<model>/<effort>`, where any part may be empty. A model ID may hold slashes, such as a Bedrock ARN: the first part is the harness and the last the effort. Anything else is refused (LLM-854).

The server creates an agent actor the first time it sees a new mix of harness, model and effort in a write. A read does not store one: it answers with the actor and a nil ID until the first write. `me` in the CLI means the current actor. `owner` always means the human owner.

A wanted executor (`--for`) is a list of `key=value` filters on `kind`, `harness`, `model` and `effort`. In `--for` each key comes once. Each value is one short line, stored trimmed, and `kind` is `agent` or `human`. A change queued offline before this rule replays as sent.

### Assignee and wanted executor

- **assignee**: the actor who holds the issue now.
- **wanted executor**: an optional requirement, such as "any agent", "opus at high effort" or "a human".

The frontier query filters on the wanted executor, for example `--for model=opus-5.5`.

The wanted executor is a set of `key=value` filters on the actor fields `kind`, `harness`, `model` and `effort`. An empty set means anyone. An actor matches when every filter matches. `kind=agent` is the "any agent" case.

### Claims

- A claim belongs to an actor plus a session. The session ID comes from `LLMTODO_SESSION`, then `CLAUDE_CODE_SESSION_ID`, and the CLI generates one if neither is set.
- `issue claim ABC-12` sets the assignee and In Progress in one transaction. It fails with a stable exit code if another session holds the issue.
- Claims never end on their own. The frontier query and the app show each claim's age.
- `issue release` frees an issue. `issue claim --steal` takes it over and records who stole it.
- A claim stores the host, worktree path, branch and session ID. The CLI reads them from git and the environment, and flags can override them.

Gap review additions:

- "In Progress" means the team's first status of type started. Claims never depend on a status name.
- A claim by the same session again succeeds and changes nothing, so agents can retry safely.
- A claim fails on an issue that is completed or canceled.
- A claim fails on a task with no time estimate or no cost estimate, with exit code 6. Tasks already claimed are not affected. See decision 39.
- A claim succeeds on an issue with open blockers. The response lists those blockers, and the CLI prints a warning.
- A claim ends when the issue moves to a completed or canceled status. It also ends when someone sets a different assignee. The activity log records both cases.
- A generated session ID only lives for one CLI call. The CLI prints a warning on claim, because a later `release` cannot match it. Agents should set `LLMTODO_SESSION`.
- A claim copies its branch, worktree and host to the issue. The issue keeps them after the claim ends, in a git panel with the PR and the commits. Agents update them with `issue update --git-here`, `--branch`, `--worktree` and `--pr`. When a session's worktree is gone, the app reads its commits from the project's local folder. `LLMTODO_PROJECT_DIR` wins for development runs. The app's working folder never counts (LLM-215).

### Analyzing (LLM-98)

An agent can mark an issue as Analyzing while it reads the issue or fills in its details without a claim. Examples: an agent writes tickets from the owner's chat, or researches before it plans.

- `issue analyze ABC-12` sets the mark. `issue analyze ABC-12 --done` ends it.
- The server keeps one mark per issue, in the `analyzing` table, with the actor, the session, the start time and the time of the session's last write to the issue. A mark from a new session replaces the old one.
- Analyzing never blocks. Other sessions can write, claim and finish the issue. The app keeps the task editable.
- Every write by the marking session to the issue moves the last-write time. The mark expires 15 minutes after that time, so a crashed agent cannot leave it on. Reads leave out an expired mark, and a later write does not bring it back.
- A claim ends the mark, because Locked replaces Analyzing. A move to a completed or canceled status ends it too, and so does a delete.
- `--done` from another session changes nothing. It does not take the mark away from its owner.
- Issues carry the mark as `analyzing`, with `expires_at`. The app compares `expires_at` with its clock, so the mark goes away without a server event.
- The app list shows both states in one LLM status column: Locked in the lock color, Analyzing in gray with an eye icon.

### Work log

Every write from an agent adds or updates a work-session record on the ticket, so agents never need to remember a flag. A record holds:

- harness and version, model, effort
- session ID and transcript path (`~/.claude/projects/<repo-slug>/<session-id>.jsonl` for Claude Code)
- terminal pane ID, host, worktree, branch
- start time and last-seen time
- commits made on that branch while the session ran

`llmtodo session note` adds free-form notes and links to a session, such as a plan file or a scratchpad path. `issue view` lists the sessions on a ticket. `llmtodo session show <id>` lists the tickets a session touched.

Gap review additions:

- The CLI sends the current `HEAD` commit with every agent write. The server stores the first and the latest `HEAD` per session and ticket. The commit list is the git range between them, read by the CLI from the local repo when `issue view` runs on the same host.
- The terminal pane ID comes from the multiplexer environment variables, when they are set.
- Reads do not touch the work log. Only writes update the last-seen time.

## Issues and descriptions

- Each team has its own statuses. Each status has a fixed type: backlog, unstarted, started, completed or canceled. A new team starts with Backlog, Todo, In Progress, In Review, Done, Canceled and Duplicate. "Open" means any type other than completed or canceled.
- Priority uses Linear's five levels: none, urgent, high, medium, low.
- In the app (LLM-301), each level has one fixed Lucide icon: an octagon alert for urgent and signal bars for high, medium and low. The list's Priority column shows the icon, and nothing for none. It hides after the waiting column when room runs short. The right-click menu, the task view's Priority button, `p` and `:priority <level>` set it, on every marked task too. `:sort priority`, `:group priority` and the filter word `priority:<level>` work like their status versions. A saved view keeps one priority, because the server's query takes one.
- An issue takes at most one label from each label group.
- Attachments are links (PRs, commits, URLs) and local file paths. `issue attach` takes an http or https link, a `file://` URL or an absolute path, and refuses any other scheme, such as `javascript:` or `data:`, and bare words. A URL is attached once per issue by hand; a second time is a conflict, unless it brings a `--title`, which renames the attachment. Attaching a URL `--pr` or the GitHub sync attached succeeds; one `--pr` attached becomes the person's. Only a GitHub PR URL (`github.com/<owner>/<repo>/pull/<n>`) is a pull request. `issue update --pr` replaces the attachment the previous `--pr` made, and `--pr none` or `--pr ""` removes it; a PR a person attached stays, and so do one the GitHub sync attached first and one the sync saw merged. `--pr` stores the URL's scheme and host in lowercase, as the sync does. The Linear import skips an attachment URL `issue attach` would refuse. The sync can still attach a replaced PR again when its branch or title names the issue (LLM-856).
- An image attachment is a stored file (LLM-976). Cmd-V in the description editor, or in the description of a new issue, takes a screenshot or copied image files. It puts a plain link such as `[image-1.png](/v1/files/<hash>)` at the cursor and attaches the image. The attached images show in a strip under the description, in the preview and in the editor. A click opens one in the browser, and the X removes it from the issue while no agent holds it. Removing an image keeps the link and the stored file. The server takes PNG, JPEG, GIF and WebP by their bytes, up to 20 MB each. It refuses SVG, which can hold a script. The app turns TIFF and BMP into PNG first. The file's address is the SHA-256 of its bytes, so the same image is stored once and attached to an issue once. Copied files that are not all images paste as text. Images work offline: the local copy holds them, and an upload made offline replays.
- The server stores every description and document revision, plus an activity log of field changes. `issue history` lists revisions. `issue restore --revision` brings one back. Only the newest revision and every 32nd version are stored in full. Each other revision is a line delta against the next newer one, so an edit costs about the size of the change (LLM-346).
- Writes that change a description or document carry the version they were based on. The server rejects a write based on an old version. Status, label and assignee changes skip this check.
- A description patch replaces a section, chosen by heading text or `+++` title, or replaces an exact string that must match once.

Gap review additions:

- A full description replace needs `--base-version`, or `--force` to skip the check. A patch does not need a version, because its section or exact string must still match. A patch that finds no match, or more than one, fails.
- Titles, names, branches, worktree paths and actor parts are one line (LLM-847). The server trims them and refuses newlines, tabs and other control characters, the Unicode line and paragraph separators, and bidi embeddings, overrides and isolates, with exit code 6 and `details.field` and `details.rule`. Titles of issues and documents hold at most 500 characters, names at most 100, an actor's harness, model or effort 200, a branch 255 and a worktree path 1024, which must be absolute. A branch or worktree in the client context that breaks them is dropped, so a claim does not copy it to the git panel, and a bad host or actor part is cleaned: the characters that break a line are dropped and it is cut to its limit. The request still runs, since the client reads them from git. The CLI resolves a relative `--worktree`. The Linear import keeps Linear's values as they are. Descriptions, comments and bodies stay multi-line. `core::text` holds the one check.
- `issue restore <key>` takes an issue out of the trash. `issue restore <key> --revision <n>` brings back an old description.
- Moving an issue to another team gives it a new key. The old key stays as an alias, so old links, commits and PR titles still resolve.
- The server rejects a parent change or a `blocks` relation that would create a cycle.
- `blocked-by` is stored as the reverse of `blocks`. `related` has no direction.
- Setting an issue to the Duplicate status needs a `duplicate` relation to the original. Adding a `duplicate` relation moves the issue to Duplicate.
- The default sort is priority, then the last update time. Issues with no priority come last.
- Issue keys inside Markdown show as links in the app.

## Waiting on and owner questions

An issue can wait on one side. `agent` means it is ready for an agent to pick up, and `owner` means it needs the owner's answer first. The frontier skips issues that wait on the owner. A move to a completed or canceled status clears the field.

Owner questions are how an agent asks the owner for a decision. The description is the record. The questions live as Markdown in a `+++ Owner questions` section, and `core` parses them. The server keeps a derived copy in the `questions` table, written in the same transaction as the description. Issues carry `open_questions`, and `GET /v1/questions` lists questions without loading any description. The table also records which revision answered a question and who wrote it, so undo reads no revisions.

- Each question starts with a `### Q<n>.` heading. `- a)` lines are options, and a question without options takes free text.
- The answer runs from `**Answer:**` to the next question. An empty answer means the question is open.
- `issue ask` adds a question and sets `waiting_on` to `owner`. `issue questions` lists them, and `issue answer` answers one.
- When the owner answers the last open question, `waiting_on` moves to `agent`, so the frontier offers the issue again. An update that sets `waiting_on` itself keeps its own value.
- `issue undo-answer` opens the question again and sets `waiting_on` back to `owner`. Only the actor who answered can undo. It fails when the issue is closed, when the question or answer changed, or when another actor wrote to the issue after the answer.

The inbox in the app lists every open question across issues. It reads them from `GET /v1/questions`, not from descriptions. A choice shows its options as buttons, and every question shows an input. The task view draws the same cards in its Owner questions tab.

## Review rounds (LLM-138)

A ticket with UI work goes to a review status when it lands. A review status is any status with the review flag, such as User review or In Review (LLM-151). The flag decides, never the name. The owner tries it in the app and answers there.

- **The steps and checks are Markdown**, in a `+++ Review` section with the headings `### Steps to reproduce` and `### What to check` (decision 38). `core` parses them.
- **A move to a review status needs both headings with content**, by any path: an update, a new issue, a release or the GitHub sync. The server refuses with exit code 6 and shows the format. The GitHub sync skips the move instead.
- **A move to a review status hands the ticket to the owner.** It ends the live claim with the reason `review`, so the app does not show the ticket as locked. It sets `waiting_on owner`, unless the same update sets it. A new issue created in a review status waits the same way: on `reviewer` in an agent-review status and on `owner` in an owner-review status, unless the create sets `waiting_on` (LLM-882).
- **The answers are the owner's actions**, so they live in a `reviews` table with the issue, the round, the verdict, the feedback, the author and the time. Each answer writes an activity event with the field `review`.
- **Approve** with no open PR moves the ticket to the team's first completed status, which clears `waiting_on` and ends the claim. With an open PR the ticket stays in its review status, waits on an agent, and loses its claim and assignee. An agent merges the PR and marks it Done. The branch field does not count, because it stays set after work lands.
- **Request changes** needs feedback. The ticket moves to the team's first work status, such as In Progress, because its work has started (LLM-603). A team without one falls back to its first unstarted status. The ticket waits on an agent, and loses its claim and assignee, so the frontier offers it again.
- **One answer per round.** A round ends when the ticket enters a review status again.
- **The frontier skips a ticket in a review status**, unless it waits on an agent after an approval with an open PR. A claim on a ticket in a review status moves it to the first work status.
- **Migration 0012 sets the flag** on every status named In Review or User review, in every team. New teams get it on In Review, and a Linear import on either name. At the next start the server ends the live claims on issues in a review status, once, as the `migration` system actor, so the activity log records each one. Setting the flag on a status later ends the claims on its issues the same way.
- **`issue review wait`** blocks on the live events until the next answer, and prints it as JSON with its `seq`.
- **A reviewer agent can review before the owner (LLM-588).** A review status has a role, `agent` or `owner`, stored beside the flag, so no rule reads a name. A move to an `agent` status, such as llmtodo's In Review, ends the claim and sets `waiting_on reviewer`, by an update or the GitHub sync. The frontier skips a ticket that waits on a reviewer or the owner. The reviewer answers `passed` or `changes_requested`. A pass moves the ticket to the team's first `owner` status, where it waits on the owner, and its feedback stays on the ticket as the reviewer's notes. A request for changes works as the owner's does. Only the owner approves: an agent's approve is refused with exit code 6, and pass works only in an `agent` status. An agent may still request changes in an `owner` status, because the owner often relays feedback through an agent. A PR opening that moves a ticket into a review status sets `waiting_on` to that status's reviewer, as a manual move does. A status that is not a review status stores no role, and a role sent with `review: false` is refused. Only a `started` status can be a review status, a team has at most one `agent` status, and a team's PR-open or PR-merged status cannot be deleted (LLM-861).
- **Migration 0023 sets the roles.** Every review status is the owner's, except In Review in a team that also has User review, which becomes the reviewer's. A team with one review status keeps the flow above. SQLite cannot alter a CHECK constraint, and rebuilding `issues` would cascade deletes through its foreign keys, so the migration widens the CHECKs on `waiting_on` and on the verdict by editing the schema text, then bumps the schema cookie so every open connection rereads it. Open tickets already in the reviewer's In Review move from `waiting_on owner` to `reviewer`, unless they hold an open question for the owner.
- **In the app**, the review panel sits at the top of the task view: the steps as a numbered list, the checks as a list, a feedback field, and the Approve and Request changes buttons. Earlier rounds show below it.

## Dependencies (LLM-99)

A dependency is the `blocks` relation. There is no new relation type. "A depends on B" means B blocks A.

- **Depth** is the longest chain of open blockers. Done, canceled and trashed tasks end the chain. A closed or trashed task has depth 0.
- **The server computes depth and sends it with every issue**, with the direct open blockers, so the CLI and the app agree.
- **The server keeps the graph in memory (LLM-216).** It reads every `blocks` edge and the live issues on them, and computes depth and `has_open_dependents` for every issue in Rust. Each issue and edge is visited once, so a graph where chains share blockers stays linear. A list page then only looks values up, and loads the short forms of its direct open blockers. Before, each page walked its chains again with recursive queries, about 0.5 s a page on one chain of 49,000 tasks.
- **A token marks a stale graph.** The table `dep_graph_token` holds a random token. Triggers replace it on every change to a `blocks` relation, to an issue's status or trash time, on a deleted issue, and on a change to a status type. A read compares the token with the graph's, and builds the graph again when they differ. A random token, not a counter, means a rolled-back write cannot leave a graph that looks current. The server keeps one graph, for its one database.
- **The build reads two strings, not rows.** Each query joins its rows with `group_concat`. sqlx hands over rows one at a time, which took 100 ms for 100,000 edges, against 15 ms as one string. Up to 5,000 issues on edges, the build looks them up by ID. Above that, it scans every live issue, which is faster than looking up each one.
- **Measured on 50,000 issues** with the perf test: a page of 1,000 takes about 50 ms over one open chain of 49,000 tasks, and about 45 ms over one closed chain. A status change that builds the graph again takes about 75 ms. The perf test fails above 200 ms for each of these.
- **The live refresh filters walk the graph in memory (LLM-217).** `--depends-on` and `--closed-blockers-of` follow the in-memory graph from one task. A trashed task sits outside the graph, so its direct edges come from one plain query. On a chain of 49,000 tasks, a refresh that reaches every task fell from about 10 s to 3.5 to 5 s, and the rest is paging.
- **The other single-issue walks are recursive queries.** `issue deps` and the cycle check walk from one task. They use CROSS JOIN, which keeps SQLite's join order, and the index `relations_blocked_by` serves the walk up the chain. Without them, a page of 1,000 issues took 25 seconds on 50,000 issues.
- **Cycles are refused** when a relation is added, with exit code 6. The error names the cycle in its message and in `details.cycle`. A cycle of more than ten keys shows nine, `… N more` and the closing key in the message, and `details.cycle` keeps them all (LLM-869). The check follows closed and trashed tasks too, so reopening one cannot complete a cycle.
- **Live updates.** Closing a blocker changes the depth of tasks that get no event of their own. When the app hears a status, title, trash or relation event, it asks for the dependents with `issue query --depends-on` and applies only their depth and open blockers. Rows in the task view read status and title from the app's live copy.
- **Closed tasks in open chains (LLM-214).** `Issue.has_open_dependents` is true on a closed, live task that an open, live task still waits for, directly or through other closed tasks. It is false on open and trashed tasks. The in-memory graph computes it with one walk from the open tasks through closed blockers. `issue query --closed-blockers-of <KEY>` lists the closed tasks that KEY waits for through closed tasks. The app asks for them in the same live refresh as `--depends-on`, so the flag follows when a task closes, reopens, goes to the Trash or gets a new relation.
- **`issue deps`** expands each task once per direction and stops at 40 levels. A node that stops early has `truncated: true`. This keeps the output small and within the JSON nesting limit of the client.
- **In the app**, the list has a narrow Dependencies column, so the icon and depth do not take room from the title at narrow widths. It hides after the labels, assignee and waiting columns. The palette commands are `:depends`, `:blocks`, `:undepend` and `:unblock`.

## Order (LLM-206)

An epic's sub-issues can have an order. The order is a list of steps. Each step holds one task, or a group of tasks that can be done in any order.

- **The step lives on the sub-issue.** `issues.order_step` is a number scoped to the parent, 1 first. The steps of one parent stay dense, 1..n, and the server renumbers them on each change. An index on `(parent_id, order_step)` serves the reads.
- **The order works as dependencies.** Each task of step N blocks each task of step N+1. These edges are real `blocks` relations with `source = order`. Every other relation has `source = manual`. The edges link neighbouring steps only, because the chain is transitive.
- **The server rewrites the order edges** in the same transaction as each order change: a new order, a step change, a parent change, and a trash or restore. It deletes the parent's order edges and writes them again. So the depth, open blockers, frontier, dependency tree, cycle check and claim warnings follow the order with no change to their queries, and the 50,000-issue plan of LLM-99 stays.
- **Cycles are refused.** A manual `blocks` edge from a later step to an earlier one would make a cycle. The order write checks each edge against the other `blocks` edges and refuses the whole write with exit code 6 and `details.reason = order_cycle`.
- **Manual edges win.** A manual relation on the same two tasks takes over the order edge, so it stays when the order changes. `relation remove` refuses an order edge with exit code 6, and its message points to `--order-step none` and `issue order set`.
- **Trashed tasks drop out of the order**, and a restored task comes back with no step. A new parent takes a task out of the old order. Closed tasks keep their step, so the line still shows done steps.
- **The API.** `Issue.order_step` is the step. Relations carry `source`. `GET /v1/issues/{key}/order` returns the steps, each with a `done` flag, and the live sub-issues with no step. `PUT /v1/issues/{key}/order` takes `steps: Vec<Vec<IssueKey>>`. Every key must be a live, direct sub-issue of the parent, or the write fails with exit code 6. Sub-issues left out lose their step. `UpdateIssue.order_step` moves one task to an existing step, a new last step, or out of the order.
- **Live updates.** One order change writes one activity event with the field `order` on the parent. It holds the old and new steps as keys. The order edges write no relation events.
- **The CLI.** `issue order set <PARENT> <step>...`, where a step is a key or a comma list, and bare numbers take the parent's team. `issue order show <PARENT>` and `issue order clear <PARENT>`. `issue update <KEY> --order-step <n|none>` moves one task.
- **Agents order an epic** with the "Order an epic" section of the llmtodo skill guide. The owner asks in chat, or sets `waiting_on agent` on the epic with the request.
- **In the app** (LLM-208, LLM-209), the task list groups by parent and draws the order as a vertical line with a dot per step. Palette commands change the order.
  - `:group parent` makes one group per parent, in key order, then "No parent". Inside a group, the tasks with a step come first, by step, and each step keeps the chosen sort.
  - `:group project` makes one group per project, by name, then "No project". Each header shows the project's icon.
  - All issues shows a Project column, left-most, with the project's icon and name. Other views hide it. It takes no room from the task view: when room is short, the less useful columns hide first.
  - The order column shows only under this grouping, left of the status. A filled dot means every task of the step is done or canceled, also tasks the filter hides.
  - When the order has more than one step, each dot shows its step number. The dot grows to 14 px, enough for two digits, and rows keep their height. The number takes the colour the dot is not filled with, so it reads on filled and hollow dots.
  - A drop on a parent group's header, or on a task in it, gives the task that parent. A drop on "No parent" clears it.
  - The task view shows the order edges as one chip each way, such as "Order: step 3 of LLM-1". A click opens the parent.
  - The `order` live event refreshes every sub-issue of the parent, and the tasks that wait for them.
  - `:step <n>`, `:step new` and `:step none` act on the marked tasks, or on the selected task. The app works out the parent's whole new order and sends it in one `PUT /order`, so marked tasks land in one step together. A step number means the step as the list shows it before the move. The tasks must share one parent, or the command changes nothing and says why in the status bar.

## GitHub sync

The server polls the GitHub API every 5 minutes while it runs, using the token from `gh auth token`. `llmtodo github sync` runs a poll on demand. `llmtodo project link-repo <owner/name>` links a repo to a project. After a gap, the server catches up on PRs updated since the last poll.

- A PR gets attached to an issue when its branch matches a stored claim branch, or when its branch name or title holds an issue key.
- When the PR opens or is ready for review, the issue moves to In Review.
- When the PR merges, the issue moves to Done.
- A closed, unmerged PR leaves the status alone and keeps the attachment.
- Commits that mention a key get attached as commit links.

The CLI keeps `llmtodo issue attach` for links the poll misses.

Gap review additions:

- Each team setting names the status for "PR open" and "PR merged". The defaults are In Review and Done. A team can turn either move off.
- The sync never moves an issue out of a completed or canceled status.
- When an issue has several PRs, it moves to Done when the first one merges, like Linear.
- A draft PR attaches but does not move the issue.
- Status moves from the sync appear in the activity log with the actor `github`.
- The poll uses conditional requests with ETags, so unchanged repos do not count against the rate limit. When the limit runs out, the poll waits until the reset time.
- A missing or expired `gh` token pauses the sync. The app and `llmtodo github sync` show why.

## CLI design

The CLI mirrors the `linear` CLI (schpet/linear-cli) that both projects use now.

- `llmtodo issue view|query|create|update|delete|claim|release|history|restore|frontier`
- `llmtodo issue comment add`, `issue relation add|remove`, `issue attach`
- `llmtodo issue ask|questions|answer|undo-answer`
- `llmtodo session show|note`
- `llmtodo label|status|project|milestone|doc|team|view ...`
- `llmtodo sync push|pull|status`, `llmtodo db status|set-url|clear-url|use|migrate` (LLM-461, LLM-462), `llmtodo prune`, `llmtodo github sync`, `llmtodo server install|run|stop|status`
- `llmtodo import linear`
- `llmtodo api` sends a raw request, as an escape hatch

Rules for every command:

- Output is JSON when stdout is not a terminal, and a table when it is. `--json` and `--human` force either format.
- Writes return the changed object.
- `--description-file` and `--body-file` accept `-` for stdin.
- `--no-input` and `-y` behave as they do in the `linear` CLI.
- Exit codes are stable and documented. Errors print JSON when the output is JSON.
- `llmtodo schema` prints every command and flag as JSON. It reads the clap definitions, and adds request and response shapes from the route table.
- A test checks that every API route has a CLI command, using the route table.

Gap review additions:

- `--fields key,title,status` limits the JSON output to those fields, so agents spend fewer tokens.
- `issue frontier` takes a map issue, or `--project` for every open, unblocked, unassigned issue in a project. It includes direct sub-issues only, unless `--depth` is set. It sorts by priority, then by key.
- A blocker counts as open while its status is open. A blocker in the trash does not count.

### Exit codes (gap review)

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Unknown error |
| 2 | Bad flags or arguments |
| 3 | Not found |
| 4 | Claim held by another session |
| 5 | Stale version on a description or document write |
| 6 | Validation failed, such as a cycle or a second label from one group |
| 7 | Server unreachable and could not start |
| 8 | Input needed, but `--no-input` is set |
| 9 | This machine is not the primary |
| 10 | Patch matched zero times or more than once |
| 11 | Forbidden, such as prune by an agent |
| 12 | Needs the shared database, while the server works offline (LLM-471) |
| 13 | A wait with `--timeout` ended with nothing, such as `issue review wait` (LLM-871) |

### Config

- Global config: `config.toml`, in the first of these folders: `LLMTODO_CONFIG_DIR`, then `$XDG_CONFIG_HOME/llmtodo`, then `~/.config/llmtodo`, also on macOS. `llmtodo_client::config` resolves the path and reads and writes the file for every client (LLM-449). The top level holds `data_dir`, and the `[app]` table holds the app's preferences. The `[database]` table holds `backend`, `"sqlite"` by default or `"postgres"`, and never the connection string. It applies only to the main data folder (LLM-461).
- The app splits its settings in two. Preferences go to `config.toml`: `theme`, `color_theme`, `vim_editor`, `mascot`, `animations`, `strike_done`, `hidden_columns`, `hide_closed`, `hide_closed_days`, `open_last_view`, `zoom` and `agent_setup_dismissed`. State that changes every few seconds goes to `ui-state.json` in the standard data folder, or in `LLMTODO_CONFIG_DIR` when that is set: the window frame, pane and panel sizes, open tabs, the last task, the sidebar, sort, grouping and collapsed groups. So a `config.toml` in git does not change when the window moves.
- Background images (LLM-566) live in `[app.background.<slot>]` tables of `config.toml`. The slots are `window`, `sidebar`, `list` and `task`. Each takes `image` (a path; `~` and paths relative to the config folder work), `opacity` (0 to 1, default 0.2), `size` (`cover` by default, `contain`, `fill`, `auto`, a scale such as `0.5`, `40%` or `320px` of width), `position` (CSS `background-position` with one or two values) and `repeat` (`no-repeat`, `repeat`, `repeat-x`, `repeat-y`). The window image lines up with the window and shows behind every panel, also the title bar, the sidebar and the status bar. A panel image lines up with its panel and draws over the window image. Images draw over the panel color and under its content. A settings save never writes them; only the Background section of Settings does (LLM-567), one key at a time with `toml_edit`. A value it does not understand falls back to its default and shows in the status bar. `crates/ui/src/shell/backdrop.rs` holds the parsing, the layout and the drawing.
  - Filters (LLM-572): `blur` (a radius in px), `grayscale` (true or false), `brightness` (a factor, 1 by default; below 1 darkens) and `tint` (a color such as `"#1e1e2e"`) with `tint_opacity` (0.3 by default). Blur and brightness are baked in as the image loads; the tint washes over the image only.
  - Images load on a background thread and shrink to the largest size they can show at: the largest screen times its scale factor, or the tile size for a sized image. They never grow, and an image past the GPU limit of 16384 px still shows, shrunk (LLM-573). `crates/ui/src/shell/backdrop/load.rs` is the loader.
  - When the window gets focus, the app checks each image file's modification time and loads a changed file again. A missing file draws nothing and is named once in the status bar (LLM-568).
  - Light and dark (LLM-571): `image_dark`, `image_light`, `opacity_dark` and `opacity_light` override `image` and `opacity` in that mode. The app resolves both modes at once and draws the one the theme is in, so a macOS switch in Auto mode changes the image with the theme.
  - Per team and project (LLM-574): `[app.background.project.<slug>.<slot>]` and `[app.background.team.<KEY>.<slot>]` take the same keys. The most specific table wins, per slot: the sidebar's project, then its team (or the project's teams), then the global table. A sidebar scope change switches the images.
  - View > Show Background Images, Cmd-Shift-B (from anywhere, LLM-582), `g b` and `:background` hide or show all images, as for a screen share (LLM-575). The switch is saved in `ui-state.json` and never changes `config.toml`. The menu item is disabled while no image is set.
  - `attachment` (LLM-576): `fixed` by default, or `scroll`, as CSS `background-attachment`. With `scroll`, the list image moves with the list's scroll offset and the task image with the description's. A repeated image keeps filling the panel; one that does not repeat scrolls away. The window and sidebar slots take only `fixed`.
  - The list's open and close animation draws the page color and the same images as the panel under it, lined up with the panel, so the image does not vanish while rows move (LLM-570). Popovers, menus and dialogs keep their solid color. Small legibility discs, such as the waiting mark and the order dot, keep the page color too.
  - Settings has a Background images section (LLM-567): per slot a preview, Choose image… (a file picker), Remove, an opacity field (0 to 100, steps of 5) and dropdowns for size, position and repeat. A hand-written value with no entry leaves its dropdown on Custom. The image and its opacity belong to the mode the app is in: Settings and the panel write `image_dark` / `image_light` and `opacity_dark` / `opacity_light`, so light and dark each keep their own, and a plain `image` or `opacity` from before moves to the other mode. Remove takes out this mode's image; the table goes when no mode has an image or shader left. Per-mode, per-project and per-team tables stay hand edits.
  - Edit live (LLM-580): Settings › Background images › Edit live…, View › Edit Backgrounds… (LLM-581), or `:background edit`, closes Settings and opens a floating Backgrounds panel over the app. It edits one slot at a time and adds the controls Settings leaves out: blur, brightness, grayscale, tint with its strength, and scrolling for the list and task panel. It opens in the middle over a dimmed app, with a thick, high-contrast border. The first drag or the first change lifts the dimming and leaves it where it is, so the images show while they change. Each opening starts in the middle again. Esc or its close button closes it. Settings and the panel share one view, `crates/ui/src/settings/backgrounds.rs`.
  - Animated GIF, APNG and WebP images play every frame at the file's own timing; a frame of 0 ms shows for 100 ms, as in browsers. With Animations off, the first frame shows. One timer redraws only the workspace root at the next frame, so the cached panels do not draw again (LLM-569).
  - A changed image fades: the old one out and the new one in over 200 ms, for a config edit, a scope switch, a light or dark switch and the hide switch. A new image that still loads keeps the old one, then fades in once ready. With Animations off, the swap is at once (LLM-577).
  - Shaders (LLM-578): `shader` in place of `image` runs a fragment shader in the slot, with `fps` (1 to 120, 30 by default) and `scale` (the share of the slot's pixels it renders, 0.25 to 1, 0.5 by default). `shader_dark` and `shader_light` work as `image_dark` and `image_light`. A file ending in `.glsl`, `.frag` or `.fs` is GLSL in ShaderToy form (`mainImage`, `iTime`, `iResolution`, `iMouse`, plus `iOrigin`, `iBackground`, `iForeground`, `iAccent`); anything else is WGSL with `fn main_image(frag: vec2<f32>) -> vec4<f32>` and the inputs in `u` (`time`, `resolution`, `origin`, `pointer`, `background`, `foreground`, `accent`). `builtin:aurora`, `builtin:grain` and `builtin:waves` ship with the app, and, made for the sidebar with slow motion and low contrast, `builtin:silk` (satin folds under a drifting light, with a faint light at the pointer; on a light theme the folds show in their shadows and the shine goes white), `builtin:lights` (soft drifting orbs) and `builtin:metal` (brushed metal with a sweeping sheen) (LLM-583). `background` is the panel's own fill (the sidebar's for the sidebar slot), and `foreground` and `accent` come blended onto it, so a translucent token such as the Default theme's accent arrives as it shows. Silk's shadows sink below a dark background, toward black; `:shader copy <name>` writes one next to `config.toml` to edit. A shader file that changes compiles again when the window gets focus; a compile error shows in the status bar with its line, and the slot keeps its last good shader. With Animations off a shader draws one frame; in the background it runs at 2 fps; while the window is hidden it stops. Opacity, fades, the hide switch and light and dark work as for images. A frame goes to GPUI's `surface()` as an IOSurface-backed YCbCr 4:2:0 buffer, with no copy through the CPU, where one flat color lies under the slot: the panel's opaque fill, with no window background under a panel shader. The frame is blended with that color at the slot's opacity on the GPU, because a surface is opaque and ignores element opacity. Both paths stay (LLM-579): while a slot fades, while a parent fades it in (the task panel's slide), or where the slot lies over another background, such as a panel shader over a window image or shader, the frame is read back and painted as an image. The shader runs once per frame for every place it shows; see `SPIKE.md`. `crates/ui/src/shell/shader/` holds it.
- The app never fights the person's setup for `config.toml`:
  - No file is fine. The app does not create it at start, and writes only the keys the person changes.
  - A save edits the file in place with `toml_edit`, so comments, key order, formatting and unknown keys survive.
  - A save follows a symlink, so a dotfiles manager's link survives and its target gets the change.
  - A read-only file stays read-only. The change lasts until quit, and Settings shows one quiet note.
  - A hand edit applies while the app runs. The app checks the file's modification time when its window gets focus. A file that does not parse keeps the last good settings, Settings shows the error with its line, and the app never writes over it.
- The first start without `ui-state.json` moves an old `ui.json` over: its state to `ui-state.json`, and its preferences that differ from the defaults to `config.toml` when that file has no `[app]` table yet. `ui.json` stays, so an older build still starts.
- Per-repo defaults (team, project, actor): `.llmtodo.toml`. The CLI looks for it in the current folder and every parent up to the git root.
- Data folder: `~/Library/Application Support/llmtodo/`, holding the database, backups, files, logs and `drafts.json`, the description text the server has not accepted yet.
- `LLMTODO_DATA_DIR` overrides the data folder. Tests and a second local install use it.
- The CLI and the app pick the data folder with one function, `llmtodo_client::data_dir::resolve`. The order is the `--data-dir` flag, then `LLMTODO_DATA_DIR`, then `data_dir` in the global config, then the standard folder.

### Agent instructions

The repo ships the `llmtodo` Claude Code skill in `.claude/skills/llmtodo`. It teaches agents the CLI: setup, claim, frontier, the work log and notes. The binary embeds the skill, and `llmtodo init` or `llmtodo skill install` copies it to `~/.claude/skills/llmtodo`, so every repo gets the same one. `llmtodo init` writes `.llmtodo.toml` in a new repo. `docs/agents/issue-tracker.md` keeps the steps for this repo only, and `docs/agents/cli-reference.md` is generated from `llmtodo schema` (LLM-136).

## Desktop app

GPUI with GPUI Kit (longbridge, formerly `gpui-component`). It has a Markdown viewer, a virtual list, a data table, a code editor, menus, dialogs and dock panels.

### Design language

Zed is the visual target. The app should feel like a Zed window that shows issues instead of code.

- Dense layout with docked panels, thin borders and no heavy shadows.
- A title bar, a sidebar panel, a main pane and a status bar, like Zed's workspace.
- The title bar names the project of the current scope. With a linked repo, it shows the repo as a link, such as `xavortm/llmtodo`, and a click opens it. Without a repo, it shows the project's local folder, and a click copies it. Any other scope shows the tracker's name alone. The bar never shows the app's working folder. `LLMTODO_PROJECT_DIR` names a folder for development runs and wins over the rest (LLM-213).
- Dark theme by default, with a light theme. Colors come from theme tokens, so a Zed theme file can map onto them later.
- Zed's text sizes and spacing. Monospace font for issue keys, branches and paths.
- Small info elements, such as hover cards, captions and badges, use a smaller font than body text, the same size as their label, and a line height near 1.3 (LLM-198).
- Icons come from Lucide, bundled as SVG files. Each status type, priority level and relation type gets one fixed icon.
- Each project shows its own icon in the sidebar and the title bar. A project without one shows a folder. The icon takes the project's color. Like tag colors, project colors are an exception to the monochrome theme. Without a color, the icon stays monochrome. The owner sets the color from the project row's right-click menu or `:project-color`, out of 8 presets that keep 3:1 contrast in every theme, plus None (LLM-196).
- The app embeds every Lucide icon, so it can draw any icon an agent picks. `llmtodo_core::project_style` holds the one list of names. The server checks it, and a test in `ui` checks that it matches GPUI Kit's icons (LLM-196).
- Keyboard first. Every action has a key or a palette command, and the mouse is optional.

### Views in v1

- Sidebar with teams and projects
- Issue list with filters and saved views
- Issue detail with a Markdown preview, the activity log and the work log
- Project documents
- Command palette
- Claims list: which agent holds which ticket, in which worktree and terminal pane
- Inbox: every open owner question, answered in place
- Trash, with restore

### Hide closed tasks (LLM-214)

Settings has "Hide old closed tasks" and "Hide after", in days. The field takes 0 to 3650. 0 hides every Done and Canceled task at once, also one with no close time. At every value, a closed task stays while `has_open_dependents` is true, so the done steps of an ordered epic stay while later steps are open. When every task in the chain is closed, the chain hides like any other closed task. A held task sets no hide timer. The live refresh of the flag builds the rows again.

### Keys

- `c` creates an issue. The form has a title and a Markdown description. Linear's other shortcuts are left out.
- Vim keys handle navigation: `j`/`k` to move, `gg`/`G` for the top and bottom, `h`/`l` between panes, `Enter` to open, `Esc` to go back, `/` to filter.
- `:` opens the command palette, which takes commands such as `:status done` and `:assign me`.
- `x` selects issues for a bulk action.
- A right-click on any column heading opens a checklist of the columns. The choice is saved in the UI settings. The title column cannot be hidden. The width rule then hides columns from those that remain (LLM-121).
- In the palette, Enter runs a command that writes to a task only when its first word is typed in full, so `a` cannot run `assign me`. The first match stays selected, and ctrl-n or a click still picks any suggestion (LLM-120).

GPUI Kit's key contexts, such as `mode == normal`, carry the vim modes.

### Markdown editing

- Descriptions and docs open as a rendered preview. `+++` sections show as collapsible blocks.
- `e` opens the built-in editor with raw Markdown and syntax highlighting. It folds `+++` sections, like code folding in Zed. `Esc` or `Cmd+S` saves and goes back to the preview.
- `E` (`Shift+E`) opens the text in `$EDITOR`, such as nvim, in a new terminal pane or window. The app reloads and saves when the file is written.
- When a save fails because an agent changed the text first, the app keeps the owner's text and shows both versions side by side. The owner picks one or merges by hand.
- The app starts the server if it is not running, the same way the CLI does.

### Previews (owner decision)

`scripts/preview` lets the owner try the app without risk to real data. By default it builds fresh demo data with `scripts/seed-demo`, which shows every feature and UI state; `real`, `empty` or a folder path pick other data. It puts the data in a fresh temporary folder, starts a server there on a free port, opens the app against it, and waits until the app exits. Then it stops the server and removes the folder. A preview that fails keeps the folder with its logs and prints the end of the failing log. The owner then reports issues. `LLMTODO_DATA_DIR` and `server.json` make this work, so the port is not fixed at 7878. 7878 is only the default.

A preview can never write real data (LLM-137). It always opens on its temporary folder. The sidebar still lists the real tracker, so the owner can look up a real ticket. The real tracker is read-only whenever the app opened on another folder: the HTTP client refuses every write, and the app does not start the real server. To look up a real ticket, the real server must already run. Preview UI settings live in `~/Library/Application Support/llmtodo-preview`.

Risk: GPUI has no stable release, and its API changes with Zed. We pin a git revision and upgrade on purpose. Local reference clones of Zed and GPUI Kit, described in `CLAUDE.md`, stay at the pinned revision.

## Linear import and cutover

- `llmtodo import linear` reads the Linear GraphQL API with the owner's Linear token. It imports issues, comments, relations, attachments, labels, projects, documents and milestones.
- The import keeps `ABC-123` keys. The next new issue continues the numbering.
- The import is idempotent: running it again updates records by their Linear ID instead of creating duplicates.
- Cutover waits for the owner (decision 23). When it happens, it is one-shot. Import, check the result, and re-run as needed. Then stop writing to Linear and switch `docs/agents/issue-tracker.md` in both repos to the `llmtodo` CLI, with one commit per repo.

Gap review additions:

- The token comes from `LINEAR_API_KEY`. The owner sets it when the import is ready to test.
- `--dry-run` prints counts and every mapping problem without writing anything.
- Linear users become actors. The owner's Linear user maps to the owner. Other users become human actors with their Linear name.
- Linear statuses map by their type. Names stay as they are.
- Archived issues import into the trash. Linear's history of field changes is not imported. Each issue gets one activity event that says it came from Linear.
- Linear-hosted images in descriptions and comments need a Linear login and stop working after cutover. The import downloads them into `files/` and rewrites the links to the local server.
- The import waits and retries when it hits the Linear rate limit.

## Build order

1. `core`, `server` and `cli`, with tests.
2. Dogfooding: llmtodo tracks its own build with its own CLI. No other repo changes.
3. The Linear import, tested read-only against the real workspace. Imported data is test data.
4. The `app`, previewed by the owner on throwaway data.
5. Cutover of the other projects, only when the owner decides. See decision 23.

A GPUI spike runs in parallel with step 1. It proves the `+++` folding and the vim key contexts, because GPUI is the biggest risk.

GitHub sync and laptop sharing are not needed for the cutover. They can land after step 2, before or during step 3.

## Performance

The app targets 120 frames a second, so one frame has 8.3 ms. It must hold that with 50,000 issues in the list.

Two tools measure it:

- `cargo bench -p llmtodo-ui-bench` draws real frames through GPUI's headless Metal renderer. It shapes and rasterizes text, builds the scene and submits it to the GPU. The package is separate from `llmtodo-ui`, because GPUI's benchmarks refuse the `test-support` feature that the app's tests turn on. `scripts/check` fails when the package pulls that feature in.
- The ignored `perf_tests` in `llmtodo-ui` time the main thread in a test window. They leave out rasterizing and presenting.

The benchmark app has no asset source, so icons draw nothing. The real frames cost a little more.

### Task list frame times (LLM-113)

I measured these on 2026-11-11 on an Apple Silicon MacBook Pro, at commit `e9d0c2d` plus the benchmark. The window is 1400 by 900 points. Three other agents built code at the same time, so the worst frames are noisy. Each row comes from 140 to 1,400 drawn frames.

| Benchmark | Issues | Time per step | Draw p50 | Draw p99 | Draw max |
|---|---|---|---|---|---|
| Scroll 40 points | 1,000 | 3.7 ms | 3.4 ms | 5.3 ms | 8.3 ms |
| Scroll 40 points | 10,000 | 4.0 ms | 3.7 ms | 5.8 ms | 22.9 ms |
| Scroll 40 points | 50,000 | 4.9 ms | 4.4 ms | 7.9 ms | 25.8 ms |
| Filter keystroke | 1,000 | 7.3 ms | 5.3 ms | 21.1 ms | 82.9 ms |
| Filter keystroke | 10,000 | 5.4 ms | 4.2 ms | 15.7 ms | 27.7 ms |
| Filter keystroke | 50,000 | 6.5 ms | 5.3 ms | 12.0 ms | 16.5 ms |
| First draw | 1,000 | 16.2 ms | 6.7 ms | 18.0 ms | 26.7 ms |
| First draw | 10,000 | 17.0 ms | 5.7 ms | 17.1 ms | 28.4 ms |
| First draw | 50,000 | 21.6 ms | 8.4 ms | 28.2 ms | 49.7 ms |

"Time per step" is Criterion's mean. For scroll and the filter it covers one input and the frame after it. For the first draw it covers every frame until the new window is clean, with a cold glyph atlas. "Draw" is one frame, from layout to present.

What the numbers say:

- Scrolling stays inside the frame budget at every size. The median frame grows by 1 ms from 1,000 to 50,000 issues.
- A filter keystroke on a small list builds the rows on the main thread, so 1,000 issues has the slowest worst frame. From 2,000 issues the rows build on a background task, and the keystroke frame stays near 5 ms.
- A new window draws about two to three frames before it is clean. At 50,000 issues the median frame is still inside the budget.

## Tests

- Server integration tests run against a temporary SQLite file. When `LLMTODO_TEST_POSTGRES_URL` is set, they run against a fresh Postgres database for each data folder instead, and `scripts/check` runs them both ways (LLM-453, LLM-463). Tests that read SQLite internals return early on Postgres.
- A two-server test runs two servers on one Postgres database. Both claim one task at once and exactly one wins, and a write on one reaches a live client of the other. A round trip from SQLite through Postgres and back keeps every row (LLM-457, LLM-459, LLM-462).
- CLI tests run against a server started inside the test process.
- A concurrency test starts 20 claimers on one frontier at once and checks that each issue gets exactly one owner.
- The coverage test checks that every API endpoint has a CLI command.

Gap review additions:

- A sync test pushes from one data folder and pulls into another. It checks the lock, the unpushed-writes refusal and the schema check.
- The import runs against recorded Linear API responses, so tests need no network. A second run checks that nothing changes.
- A WebSocket test drops a client, makes writes, and checks that the client catches up from its last sequence number.
- Description patch tests cover headings, `+++` titles, exact strings, zero matches and two matches.
- The GitHub sync runs against recorded API responses.

## Decision log

1. **Single owner.** There is no sign-up, no roles and no sharing. Actors stay, so agents and the owner can hold tickets.
2. **Keep issue keys.** The Linear import keeps `ABC-123`, and keys are never reused.
3. **Local first.** SQLite on the owner's Mac. Postgres, Neon and Render are dropped. Remote access is a handoff, not a live connection. Decision 50 changes this: SQLite stays the default, and a shared Postgres database is an option.
4. **Markdown editing.** Preview by default, the built-in editor on `e`, and `$EDITOR` on `Shift+E`, which is `E`.
5. **GitHub sync in v1**, by polling, because the local server has no public URL.
6. **Vim keys** in the app instead of Linear's shortcuts, except `c`.

Gap review, 2026-11-10. These stand unless the owner vetoes them. The owner answered the open questions the same day, in decisions 17 to 21.

7. **macOS only in v1.** Linux comes later.
8. **One binary.** `llmtodo` holds the CLI and the server.
9. **Browser requests are rejected** by `Host` and `Origin` checks, because a web page can reach localhost.
10. **Claims end on completion** or on a change of assignee. Claims still never time out.
11. **Labels and projects are workspace-wide.** Statuses stay per team.
12. **Moving teams gives a new key** and keeps the old key as an alias.
13. **A full description replace needs a base version.** A patch does not.
14. **Non-primary machines are read-only.** Pull refuses to drop unpushed writes without `--force`.
15. **The import copies Linear images** into a local file store, because Linear links break after cutover.
16. **First PR merge moves the issue to Done.** The sync never reopens a finished issue.

17. **Claims on blocked issues warn** and do not fail. The response lists the open blockers.
18. **The import skips Linear's field history.** Nothing in the two projects reads it.
19. **Agents may do anything except prune.** Prune is the only permanent delete, and only the owner runs it.
20. **Zed is the design target, and Lucide supplies the icons.**
21. **Agents decide technical details.** The owner directs the work and reviews it.

Owner answers, 2026-11-10:

22. **Agents use git freely in this repo.** Commit, push and branch without asking.
23. **Stay in this repo.** The other projects keep Linear. They migrate only after llmtodo tracks its own build, and only when the owner says so.
24. **The owner supplies the Linear key** when asked, as `LINEAR_API_KEY`.
25. **The owner reviews the app in live previews** on throwaway data, not through screenshots.

Build decisions, 2026-11-10:

26. **Runtime SQL queries** instead of `query!` macros, covered by integration tests. See Storage.
27. **The route table replaces utoipa.** `api-types` lists every route with JSON schemas from `schemars`. The server asserts at startup that it serves exactly those routes. `llmtodo schema` prints the table, and a CLI test checks that each route names a real command.
28. **Exit code 11** means forbidden, such as prune by an agent.
29. **Release** clears the assignee and moves a started issue back to the team's first unstarted status, unless `--status` names another.
30. **Delete, prune and label delete ask first.** Without a terminal they need `-y`, or they exit with code 8.
31. **Token usage per ticket comes from transcripts.** Agent writes carry the transcript's cumulative usage by model; the server gives the new part to the first ticket the write touches. Prices sit in settings, seeded with list prices. See `docs/agents/issue-tracker.md`.
32. **Analyzing is a soft mark**, separate from claims. It never blocks, and it expires 15 minutes after the session's last write. See "Analyzing".
33. **Dependencies reuse the `blocks` relation.** Depth is computed by the server, in one query per page. See "Dependencies".
34. **Issue lists carry the token cost** as `cost_usd`, from one grouped query per page. The app shows it in a Cost column that hides first, and in the task view's meta line, with a dash for a missing value.
35. **`ARCHITECTURE.md` holds the crate and layer rules.** It marks each rule as true today or as a target.
36. **Checks run locally, with no hosted CI.** `scripts/check` runs the format check, clippy with warnings as errors, and the tests on both backends. The GitHub Actions job was removed at the owner's request (LLM-624). It ran on macOS only, as the app needs GPUI's macOS backend (decision 7).
37. **Server rules live in `ops`, and SQL lives in `store`.** Reads with no rule may call `store` from `routes`, and the GitHub sync and Linear import sit at the `ops` level. `crates/server/tests/layers.rs` enforces the layer rules. See `ARCHITECTURE.md`.
38. **Markdown is the record, and queried structure is a derived copy.** See Storage. The `questions` table is the first case. SQL cannot parse Markdown, so the server fills a new derived table in Rust when it next opens the database, inside one transaction.
39. **Tasks carry frozen estimates, and active time is measured (LLM-133).** Every task needs an estimated working time and an estimated token cost before a claim, and a claim without them exits with code 6. Tasks already claimed are not affected. A set estimate changes only with a reason that names a spec change, and the activity log records the old value, the new value and the reason. Active time comes from transcript timestamps and reaches the server with each write, the same way as token usage. A gap that ends at an owner prompt, or that is over 10 minutes, does not count. Sessions add up. Past work gets no invented time. See `docs/agents/issue-tracker.md`.
40. **Review rounds (LLM-138).** A move to a review status needs a `+++ Review` section with steps and checks. The owner's answers live in a `reviews` table. Approve closes a ticket with no open PR at once. Request changes needs feedback and hands the ticket back to the agents. See "Review rounds".
41. **The app holds every issue row, up to about 50,000 issues.** The owner chose this on LLM-122 (Q1), so the list has no server-side paging. The snapshot carries the rows without descriptions, plus the open owner questions. The app fetches a description when a task opens. A change to teams, statuses, labels, projects, views or documents sends the catalog alone, and the app maps the issues it holds to it.
42. **One issue filter.** `IssueFilter` in `core` holds the statuses, labels, assignee and LLM status filters. The server turns it into SQL, and the app's list runs `IssueFilter::matches`, so a saved view keeps what the list shows. Free text stays apart: the list matches what a row shows, and the server searches with FTS5.
43. **Task view layout (LLM-142).** The title row has a meta line under it: the labels, the cost, time and estimate, and the dependencies as chips. The line wraps on a narrow task view. Each panel below, such as Review or Git, starts with a section title and ends with a hairline. The Edit and Preview buttons sit in the description panel's header, beside its tabs.
44. **Trackers are a development tool (LLM-126).** The owner answered Q2 on LLM-122 on 2026-11-11. The app can switch between data folders through environment variables only, so a preview can look up a real ticket. One installation stays one workspace. Real tracker settings are possible future work, so no code may assume one data folder for the life of a process: the client takes the folder as an input and resolves it in one place.
45. **Shared client logic lives in `client` (LLM-126).** The live event stream, the data folder choice and the caller's identity are modules of the client crate. The app and the CLI use them, so a later client such as an MCP server gets them for free. A `Harness` trait reads an agent's session, transcript, usage and active time. Claude Code is the first harness, and Antigravity (agy) the second (LLM-594). An agent from another harness names itself with `LLMTODO_ACTOR` and sends no usage.
46. **A status flag marks review, not a name (LLM-151).** Some teams use In Review for the step that llmtodo's own team calls User review. A status has a `review` flag, and every review rule reads it: the claim end, the review section gate, the frontier, the review panel, the inbox list and review answers.
47. **Workflow states are fields, not labels (LLM-161).** Ready for an agent and needs the owner are `waiting_on`. Blocked is a `blocked-by` relation, and in review is a review status. `label create` and `label update --name` refuse a name with a workflow word, such as ready, owner or blocked, with exit code 6. `--force` creates it anyway. The check lives in the CLI, so the owner can still make any label in the app.
48. **Tabs that do not fit go under More (LLM-197).** The task view's tab bar shows the tabs that fit, from the left. The rest go under a "More (N)" button at the right end of the tabs, which opens a GPUI Kit dropdown menu. The bar never scrolls sideways. It measures each label with the text system as it renders, and a canvas records the room the tabs had. Keyboard tab switching still reaches every tab.
49. **An epic's order is stored as real `blocks` edges (LLM-206).** A sub-issue has a step number scoped to its parent. The server turns the steps into `blocks` relations with `source = order` and rewrites them on each order change, in the same transaction. Six queries read `blocks` edges, so real edges keep all of them, the cycle check and the 50,000-issue plan unchanged. A view that computed the edges on the fly would touch every one of them. See "Order (LLM-206)".
50. **An optional shared Postgres backend (LLM-450).** The owner chose this on 2026-11-23, to share live data between laptops. SQLite stays the default. Each laptop keeps its own local server, and only the database is hosted, with Neon as the first target. Every feature works on both backends. This replaces the "no repository traits" rule in `ARCHITECTURE.md` with one backend layer. A laptop that joins a shared database sets its local file aside as a backup, and nothing merges two databases. See "Shared Postgres".
51. **A shared database is allowed to sleep (LLM-465).** Neon suspends a database after 5 idle minutes, and its free tier counts the hours a database runs. So on Postgres the server holds no connection and runs no job while nobody uses it: the event listener runs only while a client follows live events, and the GitHub poll pauses after 10 quiet minutes. The cost is a slower first request after a pause, while the database wakes.
52. **Offline writes on a shared database queue and replay (LLM-471).** The owner chose this on 2026-11-23, as one task. A server on Postgres keeps a SQLite copy and serves it while the database is out of reach. Writes queue in an outbox in the copy and replay in order through the normal routes, with their original actor, session and time. Fields keep the later change by time, descriptions merge three ways or get a `+++ Sync conflict` section, comments always apply, and a refused change stays in the outbox for the owner. Claims and the other online-only commands refuse with exit code 12. The copy refreshes only after real writes and live notices, so decision 51 still holds. See "Offline on a shared database".
53. **The app starts from a cache of the last load (LLM-625).** After each full load, the API thread saves the snapshot to `app-cache.json` in the data folder. On the next start it reads that file before it connects, so the sidebar and the list show at once. The rows are dimmed under a soft band that sweeps from top to bottom, and edits wait, until the live snapshot replaces the cache. The rows then fade back to full strength over 300 ms. With Animations off, the rows are dimmed with no sweep and come back at once. A missing file, a file this app cannot read, or a read-only tracker means no cache, and the start works as before.
54. **agy reviews before the owner, and review work lives on branches (LLM-587).** The owner chose this on 2026-11-26. A coding agent builds each ticket on its own branch and PR, builds a preview of the branch app, and moves the ticket to In Review, the reviewer's status. agy (Antigravity) reviews it in a throwaway clone through `scripts/request-review`, or when the owner says "review tickets" (`.agents/skills/review-tickets`). agy passes it to User review with notes, or requests changes. Only the owner approves. Nothing reaches `main` or the installed app before that: after Approve, an agent merges the PR, publishes and marks the ticket Done. When agy is out of quota, Claude Code reviews in its place (LLM-626), so the loop never waits for a quota reset. Generic skills say "a reviewer agent" and name no tool.
55. **A DMG download, unsigned for now (LLM-913).** The owner chose this on 2026-12-08. `scripts/release` builds `llmtodo-<version>-arm64.dmg` on this Mac, with no GitHub Actions (decision 36), and `--publish` puts it on a GitHub release. The build is Apple Silicon only. Without an Apple Developer ID the app is ad-hoc signed, so macOS shows "Not Opened" once and the user clicks Open Anyway, as the README says. An unsealed bundle would get "is damaged" instead, with no way past it. `llmtodo server run` never calls git, because on a Mac without the Xcode command line tools `/usr/bin/git` asks to install them. A Developer ID later only needs `LLMTODO_SIGN_IDENTITY` and `LLMTODO_NOTARY_PROFILE`.
56. **The first issue makes the first team (LLM-914).** A new install has no team, and the app has no team form. When the app's catalog has no team, a new issue goes as `CreateFirstTeam`: the backend asks the server, and only when it really has no team does it create `TASK`, "Tasks", and put the issue there. Otherwise it is a plain create. The CLI and the server do not change, so `llmtodo issue create` on an empty tracker still asks for `team create`.
57. **Each agent's time, tokens and model come from its own transcript file (LLM-921).** The orchestrator chose this on 2026-12-09. A Claude Code subagent shares its parent's session, so the CLI finds its own subagent file by its `LLMTODO_SESSION`: the file whose agent ran the export, or whose brief sets it. A brief that only mentions the name does not count. A subagent reports only that file. The main agent reports its own file and each subagent file that no other session reports as its own. The server keeps seen marks per file, so parallel agents add up and never take each other's work. Marks kept for a whole transcript before this count once more, the old way, and then move onto each file. See the guide's "Token usage" and "Active time".
