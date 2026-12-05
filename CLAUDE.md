# llmtodo

A Linear-style task tracker: a GPUI desktop app for people, and a CLI with full feature coverage for LLM agents. Both talk to one local API server backed by a SQLite file.

`SPEC.md` holds the scope, the stack and the decisions so far. Read it first. `ARCHITECTURE.md` states which crate and server layer may depend on which.

## Crates

- `crates/core`: domain types and Markdown helpers
- `crates/api-types`: request and response types shared by server and clients
- `crates/client`: typed HTTP client for the CLI and the app
- `crates/server`: axum + sqlx API server
- `crates/cli`: the `llmtodo` binary
- `crates/ui`: the GPUI desktop app's views and model, as a library
- `crates/app`: the `llmtodo-app` binary. It holds `main.rs` and start-up only
- `crates/ui-bench`: GPU frame benchmarks for `ui`, in their own package

`core`, `api-types`, `client`, `server` and `cli` are built and tested. `ui` and `app` are the GPUI app. It reads and writes through the client crate; `crates/ui/src/model/backend.rs` runs the client on its own tokio thread. App tests run with `cargo test -p llmtodo-ui`. The server tests also run on a shared Postgres database (LLM-450): `docker compose up -d --wait postgres`, then `LLMTODO_TEST_POSTGRES_URL=postgres://llmtodo:llmtodo@127.0.0.1:54329/llmtodo cargo test -p llmtodo-server`. The same variable runs `cargo test -p llmtodo-cli --test db_migrate_restart`. `scripts/check` runs every check, both backends included. The repo has no GitHub Actions CI (LLM-624), so run it before you request a review. Any schema change needs a migration in `crates/server/migrations` and in `crates/server/migrations-postgres`. `SPIKE.md` records what the spike proved and its open risks.

## Issue tracking

This repo tracks its own build in llmtodo. Load the `llmtodo` skill in `.claude/skills/llmtodo` before you touch a ticket. The map issue is LLM-1. Run `scripts/gen-agent-docs` after any CLI change, so `docs/agents/cli-reference.md` stays current. After the owner approves a ticket and its PR is merged to `main`, run `scripts/publish` from the main checkout. The issue tracker doc explains it.

## Build and review

Claude Code builds. agy reviews, and Claude Code reviews in its place when agy is out of quota. Every ticket that ends in a commit gets at least one reviewer-agent review before the owner sees it.

1. **Build.** Claim the ticket and work on a branch named after it, such as `llm-589-review-queue`. When the checks pass, commit and push the branch.
2. **Request a review.** Move the ticket to In Review: `llmtodo issue update <KEY> --status "In Review"`. That ends your claim and makes it wait on the reviewer. Then run `scripts/request-review <KEY>` (base `main`, or pass a base ref). It runs agy headless with the `llmtodo-review` skill. When agy cannot review (it hits its quota, is missing, or writes no answer), the script runs Claude Code headless with the same skill instead. Do not wait for agy's quota to reset. The reviewer answers with `llmtodo issue review answer`: numbered findings marked `blocking`, `should-fix` or `nit`. The script prints the answer and exits 0 on pass, 3 on changes requested, 1 when no reviewer wrote an answer.
3. **Pass** moves the ticket to User review for the owner, with the reviewer's notes kept. Finish as the llmtodo skill says.
4. **Changes requested** moves the ticket back to In Progress. Claim it, fix every blocking and should-fix finding or decline it with a reason, commit and push. For a UI ticket, rebuild the preview with `scripts/preview-build <KEY>`. Add one line per finding to the Agent notes under `Round N (<reviewer>, changes requested)`, such as `Round 2 (agy, changes requested)`: `1. fixed in <sha>`, `2. declined: <why>`, `3. skipped (nit)`. Then go back to step 2.
5. Stop after round 3 and ask the owner with `llmtodo issue ask`.

agy reviews a throwaway clone (no hardlinks, no remote, build cache copied in) with a clean environment, so its commands cannot change this checkout. Its permission rules are not the guard; the clone is, and it does not jail agy, which still runs as the owner. llmtodo detects agy from `ANTIGRAVITY_AGENT` as an agent with harness `antigravity`, so agy never acts as the owner, who may approve. When `AGY_MODEL` is set, the script passes `--model "$AGY_MODEL"` and sets `LLMTODO_ACTOR=agent:antigravity/<model>/<effort>` to name the model and effort; otherwise agy uses its default model. The Claude reviewer gets the same clone and clean environment, the `dontAsk` permission mode with only read, git, cargo and `llmtodo issue view`/`review show` allowed, and only project settings. It returns its verdict as structured output, and the script posts the answer as `agent:claude-code/<model>/<effort>`. `CLAUDE_REVIEW_MODEL` and `CLAUDE_REVIEW_EFFORT` pick it, default `opus` and `high`. `REVIEWER=agy` or `REVIEWER=claude` forces one reviewer with no fallback.

The reviewer never edits code, commits, branches or claims. A builder never edits a reviewer's answer.

### Match the review to the risk

Review costs more than the fix on most small tickets. A bug-hunt sweep on 2026-12-05 cost about twice its estimate, mostly from review passes that found rare edge cases in code written to fix the pass before. So size the review by risk:

- **Small or low-risk change**, such as an error text, a CLI flag check or a test fix: the reviewer agent only. Skip `/code-review`.
- **Risky change**, such as server start-up, sync, claims, reviews, permissions or migrations: the reviewer agent, then `/code-review` at `medium`. Use `high` only when the owner asks.
- **At most two `/code-review` passes.** If the second pass still finds a blocking problem, fix it, and the orchestrator or the owner reads that last commit. Do not run a third pass.
- **A finding blocks only when the new code is worse than `main`, or misses the ticket's "Done when".** A rare edge case that `main` has too goes into Agent notes, declined with that reason.
- **Do not grow the scope.** A problem found during review that the ticket does not cover goes into Agent notes. File a ticket for it only when the owner asks, or when it is a real bug with a clear repro, and leave it for a later run.

### Large sweeps with parallel agents

Before a run of many tickets, ask the owner for a token budget and agree on the review level above. Then:

- **Bundle tiny tickets.** Several one-line fixes in one area go into one branch and one PR, with one review.
- **One fresh agent per ticket, or per small bundle.** A long-lived agent that works through many tickets carries an ever larger context, and every step and every resume after a usage limit re-reads it. Use a cheaper model, such as Sonnet, for simple CLI and text fixes.
- **One orchestrator merges.** Builders push and report "ready to merge". The orchestrator merges with `gh pr merge <n> --merge`, never with `--delete-branch`: gh removes any worktree that has the PR's branch checked out, with its uncommitted work. Delete branches only after every worktree is done.
- **Never use `git stash` in a worktree.** All worktrees of a repo share one stash list, so another agent can pop yours. Keep work in progress in a WIP commit on your own branch.
- **Run `scripts/check` from a worktree as `COMPOSE_PROJECT_NAME=llmtodo scripts/check`.** Without it, docker compose tries to start a second Postgres container on the same port and fails.
- **Expect the shared test Postgres to be busy.** Several runs at once can hit its connection limit ("too many clients"). Run the step again.

## Worktrees and data

A new git worktree starts without a `target` folder and compiles every dependency again. Several at once overload the machine. Before the first build in a worktree, copy the build cache from the main checkout: `cp -cRp <main checkout>/target <worktree>/target`. The copy takes under a minute and uses almost no disk, because APFS shares the file blocks.

The owner's real data lives in `~/Library/Application Support/llmtodo`. Tests and previews must use `LLMTODO_DATA_DIR` with a temporary folder.

## Reference repos

Keep shallow clones of the upstream repos outside this repo (for example in `<refs>/`). Read them before you write GPUI or UI code. They show working solutions for most app problems, and GPUI has no stable docs.

- `<refs>/zed`: Zed. GPUI lives in `crates/gpui`, with runnable examples in `crates/gpui/examples`.
- `<refs>/gpui-component`: GPUI Kit, which the app is built on. It already bundles the Lucide icons in `crates/assets`. Usage examples are in `crates/story`.

Where to look:

| Problem | Look in |
|---|---|
| GPUI API: elements, layout, focus, actions, key contexts | `zed/crates/gpui`, `zed/crates/gpui/examples` |
| Lists, tables, inputs, dialogs, dock panels, Markdown | `gpui-component/crates/component`, `gpui-component/crates/story` |
| Icons | `gpui-component/crates/assets` |
| Zed look: panels, title bar, status bar | `zed/crates/ui`, `zed/crates/title_bar`, `zed/crates/workspace` |
| Theme colors and tokens | `zed/crates/theme`, `zed/assets/themes` |
| Vim modes and folding | `zed/crates/vim`, `zed/crates/editor` |

### Licenses: what may be copied

This repo is MIT, so the license decides what we can copy.

- **Copy freely, keep the notice:** `zed/crates/gpui` and all of GPUI Kit are Apache-2.0. Lucide icons are ISC. Add a header to copied files that names the source.
- **Read, do not copy:** most other Zed crates are GPL-3.0, including `ui`, `theme`, `vim`, `editor`, `workspace` and `title_bar`. Study how they solve a problem, then write our own code.
- **Theme files:** each theme in `zed/assets/themes` has its own `LICENSE` file. Check that file before you reuse colors from it.

### Skills

- `.claude/skills/gpui-kit` and `.claude/skills/gpui-kit-design-guides` are copied from GPUI Kit. Load them before any app work. The design guide applies on top of the Zed look from `SPEC.md`. `.claude/skills/NOTICE.md` records the source and license.
- `.claude/skills/llmtodo-review` is the reviewer's procedure for agy (see "Build and review").
- `zed/.agents/skills/gpui-test` explains `#[gpui::test]`, seeds and flaky test replay. Read it in place when you write app tests. It is not copied, because Zed's license for repo-level files is unclear.
- `zed/.agents/skills/gpui-bench` covers GPUI benchmarks and UI hangs. Read it in place when the app is slow.

### Keep the clones in step

GPUI Kit is pinned in `crates/ui/Cargo.toml`, `crates/app/Cargo.toml` and `crates/ui-bench/Cargo.toml` at gpui-component `0f047bb`. It takes GPUI from crates.io as `gpui-pre =0.3.14`, which is zed `f126950`. Do not add a separate GPUI dependency: it would compile a second, mismatched copy. The zed clone sits at `f126950` and the gpui-component clone at `0f047bb`. On every upgrade, check out the matching revisions in both clones and recopy the GPUI Kit skills, so the code you read matches the code we compile:

```sh
git -C <refs>/zed fetch --depth 1 origin <rev> && git -C <refs>/zed checkout <rev>
```
