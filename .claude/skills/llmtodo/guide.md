# llmtodo guide

The full guide to the `llmtodo` CLI for agents. `SKILL.md` in this folder has the short version. The examples use the team key `ABC`. Use the key of your own team.

`llmtodo <command> --help` lists the flags of one command. `llmtodo schema` prints every command, flag, exit code and API shape as JSON.

## Rules

- **Output is JSON** when stdout is not a terminal. Pass `--fields key,title,status.name` to save tokens.
- **Set a session ID** before you claim: `export LLMTODO_SESSION=$CLAUDE_CODE_SESSION_ID`. The CLI reads Claude Code's session ID on its own, but a release must match the session that claimed.
- **Give each subagent its own session.** Subagents can inherit the parent's session ID, and a claim by the same session succeeds again with `changed: false`. Set `LLMTODO_SESSION=$CLAUDE_CODE_SESSION_ID-<subagent-name>` in each subagent's brief. The CLI also finds the subagent's own transcript by that line, so its time, tokens and model are its own. See "Token usage". A repeated claim prints a warning on stderr.
- **Never prompt.** Pass `--no-input`. Commands that delete ask first, so pass `-y` when you mean it.
- **Exit codes are stable.** 2 bad arguments: when the parser finds a required flag, argument or subcommand missing, `details.missing` lists it and `details.reason` is `missing_arguments`. 3 not found, 4 claim held by another session, 5 stale version, 6 validation, 10 patch matched zero or several times, 12 needs the network (offline on a shared database). The full list is in the reference.
- **Agents may do anything except prune.** Trash and restore are fine. Prune is the owner's.
- **Workflow states are fields, not labels.** Mark a ticket ready with `-w agent`, never with a label such as `ready-for-agent`. The section "Use fields for workflow states" lists the field for each state.
- `.llmtodo.toml` at the git root sets the default team and project, so most commands need neither flag. `llmtodo init` writes it. See "Set up a repo" in `SKILL.md`.

## Pick and claim work

```sh
llmtodo issue frontier ABC-1 --fields key,title,priority     # open, unblocked, unassigned sub-issues
llmtodo issue frontier --project llmtodo --for kind=agent     # the whole project, for agents
llmtodo issue view ABC-12                                     # description, comments, relations, work log
llmtodo issue claim ABC-12                                    # assignee + In Progress; exit 4 if held
```

A claim refuses a task that lacks a time estimate or a cost estimate, with exit code 6. See "Estimate before you claim", below. A claim by the same session again changes nothing, so retries are safe. A claim on a blocked issue works, but prints a warning with the open blockers. Claims never time out. `issue release ABC-12` frees one and moves it back to Todo. `--steal` takes one over and records who held it. An agent's `issue update --status` that would end another session's claim, a move to a closed or review status, fails with exit code 4 unless you pass `--force`, as `issue release` does. The owner and the app are not blocked.

## Estimate before you claim

Every task needs an estimated working time and an estimated token cost before work starts. Read the task, estimate both, and set them. The owner can create tasks without estimates, so the agent that picks up a task adds them.

```sh
llmtodo issue create -t "Title" --estimate-minutes 45 --estimate-cost 2.50 -w agent
llmtodo issue update ABC-12 --estimate-minutes 45 --estimate-cost 2.50
llmtodo issue claim ABC-12
```

- The time is minutes of active agent work. The cost is the token cost in USD.
- Filling in an empty estimate needs no reason.
- A set estimate stays frozen. It can change only when the spec changes. The server refuses any other change with exit code 6.
- To change one after a spec change, name the change: `llmtodo issue update ABC-12 --estimate-minutes 90 --estimate-reason "The spec added CSV export."`. The activity log records the old value, the new value and the reason.
- A refused claim has `details.reason` set to `estimate_missing`, and `details.missing` names the fields. A refused change has `estimate_frozen`.
- Tasks that a session already holds are not affected. Their holder can claim again, and `--steal` still works.

Estimates let us compare the plan with the real time and cost later. So estimate honestly once, and do not adjust an estimate to match the work.

### How to estimate

Estimate from measured tasks, not from how big the task feels. Agents still guess about 2.5 times too high, for both time and cost. Agents rank tasks well, so a task that feels twice as big does take about twice as long. Only the scale is wrong.

The numbers below come from 150 closed tasks in every project, measured on 2026-11-18. 72 of them were measured in full, and the table uses those 72. `scripts/estimate-report` runs the comparison again.

1. Find two or three closed tasks like this one, and read what they really took:

   ```sh
   llmtodo issue query -q "<words from the title>" --fields key,title,estimate_minutes,estimate_cost_usd,active_seconds,cost_usd --limit 10
   ```

2. Start from their real time and cost. `active_seconds` is the real time, and `cost_usd` is the real cost. Skip a task with under 60 active seconds. Its work was not measured in full.
3. If you find no similar task, start from this table. Write the middle number as your estimate. The range shows where half of the measured tasks fell.

   | Task | Range | Estimate | Cost range | Cost estimate |
   |---|---|---|---|---|
   | Small change in one place, with a test | 3 to 9 min | 5 min | $0.65 to $2 | $1.25 |
   | Feature or fix outside the UI, such as the server, the CLI or a script | 5 to 15 min | 9 min | $1.25 to $4 | $2 |
   | UI change across a few files, with tests | 5 to 16 min | 11 min | $1.50 to $3 | $2.50 |
   | Visual work, such as an animation, custom drawing or drag | 12 to 20 min | 14 min | $1.50 to $3.50 | $2.50 |
   | Feature across the server, the CLI and the app | 25 to 40 min | 35 min | $5 to $7 | $6 |

4. Check your number against your instinct. Tasks that agents estimated at 15 minutes took 5. Tasks estimated at 30 took 10, and tasks estimated at 60 took 19. So if you have a gut number, multiply it by 0.4.
5. Only 2 of 72 tasks took over 40 minutes. If your estimate is over 40 minutes, split the task, or check it against a similar closed task first.
6. Work out the cost from the time. Measured tasks cost $0.22 per active minute, and half of them cost $0.17 to $0.31. A cost outside that range for your time is probably wrong.
7. Move to the top of the range for these kinds of work. Each one took longer than the rest:
   - Visual work. Its estimates were 0.69 of the real time, against 0.40 for other work.
   - A hand-off to a second agent or session. These took a median of 13 minutes, against 7 for one session.
   - Work the owner reviews in the app before it closes.
8. Move to the bottom of the range in a small or new project. Tasks outside llmtodo took a median of 7 minutes, against 13 in llmtodo.
9. Add time only for a known risk, such as a bug with no known cause or an API you have not used. Say the risk in your Agent notes.

## Mark a ticket as Analyzing

Mark a ticket when you read it or fill in its details without a claim. Examples: you write tickets from the owner's chat, or you research before you plan. The app shows the mark in the LLM status column, so the owner sees that an agent is on it.

```sh
llmtodo issue analyze ABC-12          # set the mark for this session
llmtodo issue analyze ABC-12 --done   # end it when you are done
```

- The mark blocks nobody. Other agents can still write, claim and finish the ticket, and the owner can still edit it.
- Each write you make to the ticket keeps the mark alive. It ends 15 minutes after your last write, so a crashed agent cannot leave it on.
- A claim ends it, because Locked replaces Analyzing. Finishing or deleting the ticket ends it too.
- Use a claim, not this mark, when you will change code for the ticket.

## Write to a ticket

The description is the main record. Put notes there, not in comments.

```sh
# Add or replace a collapsible section at the end. No version needed.
llmtodo issue update ABC-12 --upsert-section "Agent notes" --body-file notes.md

# Replace one section, chosen by heading text or `+++` title.
llmtodo issue update ABC-12 --section "Plan" --body $'\n1. Do this\n'

# Replace one exact string. It must occur exactly once.
llmtodo issue update ABC-12 --replace "TODO: pick a crate" --with "Use comrak."

# A full replace needs the version you read, from `issue view`.
llmtodo issue update ABC-12 --description-file desc.md --base-version 4
```

`--body-file -` and `--description-file -` read stdin.

A section body cannot open or close sections around it. The server refuses, with exit code 6, a body with a `+++` line outside a code fence, a body that leaves a code fence open, or a body that breaks a line with a lone `\r`. In a heading section such as `## Plan`, a heading of the same or a higher level is refused too. Put such lines in a fenced code block. A new section's name must be one line without `+++`. `--replace` and a full replace edit the raw text, so they skip this check.

Other writes:

```sh
llmtodo issue update ABC-12 --status "In Review" --add-label Area/cli --remove-label Area/app
llmtodo issue attach ABC-12 https://github.com/owner/repo/pull/7
llmtodo issue attach ABC-12 shot.png --upload                 # stores an image, see below
llmtodo issue relation add ABC-12 blocked-by ABC-9
llmtodo issue update ABC-12 --status Done                     # ends your claim
```

### Images

A description can link an image, such as `[image-1.png](/v1/files/<hash>)`. The owner pastes screenshots this way. Look at each one before you work on the ticket: save it to a temporary folder, then open the file.

```sh
llmtodo file get /v1/files/<hash> -o "$TMPDIR/image-1.png"
```

`issue view --json` lists every attached image under `attachments`, with a `metadata.mime` such as `image/png`. To add an image, run `issue attach <KEY> <path> --upload`. It prints the attachment. Link its `url` in the text as `[title](url)`. It takes PNG, JPEG, GIF and WebP up to 20 MB.

When a ticket has UI work the owner can review, do not mark it Done after it lands. Write its review section first, then move it to a review status. The next section explains both.

## Send a ticket to a review status

A review status is any status with the review flag, such as User review or In Review. `llmtodo status list` shows `review: true` on it, and `llmtodo status update <ID> --review` sets the flag. Only a `started` status can be a review status, and a team has at most one status with the `agent` review role. A new team has none until the owner gives one. The server refuses others with exit code 6. A ticket moves to a review status only with a `+++ Review` section in its description. The section has two headings, and each needs at least one line. The server refuses the move with exit code 6 otherwise, and the error shows the format. `details.reason` is `review_section_missing`, and `details.missing` names the empty headings.

```sh
llmtodo issue review set ABC-12 --step "Open the inbox." --step "Hover an option button." \
  --check "The text turns black on the white background."
llmtodo issue update ABC-12 --status "User review" -w owner
```

`review set` writes this section, or replaces it. Each `--step` and `--check` is one line of text, and a blank or multi-line one fails with exit code 6:

```md
+++ Review
### Steps to reproduce
1. Open the inbox.
2. Hover an option button.

### What to check
- The text turns black on the white background.
+++
```

Write it for the owner, who reads it once and acts on it:

- Use very simple words.
- Put one action on each line.
- Give no reasons. The rest of the description holds the context.
- The owner must not need to read anything twice.

A move to a review status hands the ticket to the owner. It ends your claim, so the app no longer shows the ticket as locked, and the activity log records the reason `review`. The frontier skips the ticket while it waits for the owner. A claim on it moves it back to the first work status. It also sets `waiting_on owner` when the update does not set it. A new issue created in a review status waits on its reviewer the same way, unless the create sets `waiting_on`.

## Act on the owner's answer

The owner answers in the app with Approve or Request changes. Each answer is one round. The server stores every round, and `issue review show ABC-12` lists them with the section.

- **Approve, no open PR.** The server moves the ticket to Done at once. Nothing is left to do.
- **Approve, with an open PR.** The ticket stays in its review status and waits on an agent, so the frontier offers it. Merge the PR, update anything else that is left, then run `llmtodo issue update ABC-12 --status Done`.
- **Request changes.** The feedback says what to change, from the reviewer agent or the owner. The ticket moves back to the first work status, such as In Progress, and waits on an agent, and any claim ends. Claim it, make the changes, write the review section again, and move it back to the review status.

```sh
llmtodo issue review wait                    # blocks until the next answer, then prints it as JSON
llmtodo issue review wait ABC-12             # only answers on ABC-12
llmtodo issue review wait --after-seq 812    # answers after the last one you handled
llmtodo issue review answer ABC-12 approve   # answer as the owner does in the app
llmtodo issue review answer ABC-12 ABC-14 ABC-15 approve   # several in one write; exit 6 if any is refused
llmtodo issue review answer ABC-12 request-changes -m "The text is too small."
```

`review wait` listens on the live events, so it does not poll. The answer it prints has `seq`, `key`, `round`, `verdict`, `feedback`, `author`, `status` and `waiting_on`. Pass that `seq` to `--after-seq` on the next wait, so you miss no answer between two waits. `--timeout <seconds>` gives up with exit code 13, `timeout`.

## Review on a branch, with a reviewer agent

A team can put a reviewer agent before the owner. It then has two review statuses, each with a role: the reviewer's, such as In Review, and the owner's, such as User review. `llmtodo status list` shows the role. A ticket's work stays on its branch and PR until the owner approves, so nothing reaches `main` or the owner's installed app before that.

1. Work on a branch named after the ticket, in its own worktree. Commit, push, and open a PR. Run `llmtodo issue update ABC-12 --pr <url>`.
2. Write the `+++ Review` section and the Agent notes. If the repo has a preview build script, build the branch app, so the owner can try it without a compile.
3. Move the ticket to the reviewer's status: `llmtodo issue update ABC-12 --status "In Review"`. The move ends your claim and sets `waiting_on reviewer`. Then start the reviewer the way the repo says, often with a script.
4. The reviewer reads the diff and answers once per round:
   - **Pass**, with optional notes: the ticket moves to the owner's status and waits on the owner. The notes stay on the ticket.
   - **Request changes**: act on it as on the owner's Request changes. Claim the ticket, fix or decline each finding with a reason, commit, and push. Write one line per finding in the Agent notes. Then go back to step 2: update the review section if the fixes changed it, and rebuild the preview, since the new commit makes the old one stale.
5. The owner approves or requests changes, as in "Act on the owner's answer". After Approve, merge the PR, publish if the repo publishes, and mark the ticket Done.

A reviewer agent never edits code, commits, pushes, claims or approves. `llmtodo issue review queue` lists the tickets that wait on it. It answers with `llmtodo issue review answer ABC-12 pass` or `request-changes`, and the server refuses its `approve` with exit code 6. Only the owner approves: another human actor, such as `LLMTODO_ACTOR=human:Mallory`, is refused too. An agent that sets a human `LLMTODO_ACTOR` acts as that human, but each thing it changes, an issue, a label or a setting, records an `actor_override` event in the activity log.

## Dependencies

A dependency is a `blocked-by` relation: "ABC-12 depends on ABC-9" means ABC-12 is blocked by ABC-9. The server refuses a relation that would make a cycle, with exit code 6, and names the cycle in the error.

```sh
llmtodo issue relation add ABC-12 blocked-by ABC-9            # ABC-12 depends on ABC-9
llmtodo issue create -t "Title" --blocked-by ABC-9
llmtodo issue deps ABC-12                                     # the tree, both directions
llmtodo issue deps ABC-12 --open                              # hides closed tasks
llmtodo issue query --depends-on ABC-9 --fields key,depth     # open tasks that wait for ABC-9
```

`issue view` and every list include `depth` and `open_blockers`, so you rarely need another call. Depth is the longest chain of open blockers. If A depends on B and B depends on C, A has depth 2 and B has depth 1. Done, canceled and trashed tasks end the chain. A closed task has depth 0.

In the tree, each node has `key`, `title`, `status` and `depth`. The root has `depends_on` and `blocks`. A node with `truncated: true` has more behind it that the tree leaves out, because the node shows earlier in the tree or the chain is over 40 levels. A claim on a blocked task still works, and its warning lists the longest chain. The frontier skips tasks with open blockers.

## Order an epic

An epic's sub-issues can have an order in steps. Each step holds one task, or a group of tasks that can be done in any order. A task waits until every task of the step before it is done. The server stores the order as `blocked-by` relations with `source: order`, so the frontier, `depth`, `open_blockers` and claim warnings follow it.

```sh
llmtodo issue order show ABC-1                                # the steps, then the sub-issues with no step
llmtodo issue order set ABC-1 18 28 42 11,23,4,2,5 94         # the whole order: one step per argument
llmtodo issue update ABC-23 --order-step 2                    # move one task to step 2
llmtodo issue update ABC-23 --order-step none                 # take one task out of the order
llmtodo issue order clear ABC-1                               # no order at all
```

- A step is one key, or a comma list of keys. Bare numbers take the parent's team.
- Every key must be a live, direct sub-issue of the epic, or the command fails with exit code 6. Sub-issues you leave out lose their step.
- `--order-step` takes an existing step, the last step plus one for a new last step, or `none`.
- A trashed task drops out of the order. A task moved to another parent leaves the old order. A closed task keeps its step.
- A manual `blocked-by` from an earlier step to a later one makes a cycle, so the order write fails with exit code 6 and `details.reason` set to `order_cycle`.
- `issue relation remove` refuses an order edge. Change the order instead.

When the owner asks you to order an epic, or the epic waits on an agent with that request:

1. Read the sub-issues: `llmtodo issue query --parent ABC-1 --description --fields key,title,status.name,description`. Read `issue order show ABC-1` for the current order.
2. Decide the order from their content. A task goes after the tasks whose results it needs: a schema before the code that reads it, server work before the app work that calls it, shared code before its users. Tasks that do not depend on each other share a step.
3. Keep manual `blocked-by` relations in mind. They must point from an earlier step to a later one, or the write fails.
4. Write the whole order in one call with `issue order set`, and check it with `issue order show`.
5. Put one line per step with the reason in the epic's Agent notes, then clear `waiting_on` with `-w none`.

## Keep the git panel current

Each issue shows a git panel with its branch, worktree, PR and commits. A claim fills the branch and worktree from your checkout. The panel keeps them after the claim ends.

Update the panel whenever one of them changes: you switch branch or worktree, or you open a PR.

```sh
llmtodo issue update ABC-12 --git-here                        # branch and worktree from the current checkout
llmtodo issue update ABC-12 --branch fix/thing --worktree /path/to/worktree
llmtodo issue update ABC-12 --pr https://github.com/owner/repo/pull/7
llmtodo issue update ABC-12 --branch none --worktree none --pr none   # clear them
```

`--pr` also attaches the PR, so the GitHub sync follows it. The commits come from the work log: `issue view` lists them when the worktree, or the current repo, has them. A session lists only the commits made in its checkout. Commits it pulled in with a fast-forward or a rebase belong to other sessions.

## Waiting on an agent or the owner

Each issue can wait on one side: `agent` means it is ready for an agent to pick up, `owner` means it needs the owner's answer first. The frontier skips issues that wait on the owner. Finishing an issue clears it.

```sh
llmtodo issue update ABC-12 -w owner        # you need an answer: prefer `issue ask`, below
llmtodo issue update ABC-12 -w agent        # ready to pick up
llmtodo issue update ABC-12 -w none
llmtodo issue query --waiting-on owner --open
```

Set `-w agent` when a ticket is ready for work, also on `issue create`. `issue create` leaves waiting on empty, so a new ticket without the flag shows no icon in the app.

## Use fields for workflow states

Do not make labels for a state the tracker already has. The app shows the waiting icon only for the `waiting_on` field, so a label such as `ready-for-agent` shows nothing.

| State | Use | Not a label such as |
|---|---|---|
| Ready for an agent | `issue update ABC-12 -w agent` | `ready-for-agent` |
| Needs the owner | `issue ask ABC-12 "Question?"`, or `-w owner` | `needs-owner` |
| Blocked | `issue relation add ABC-12 blocked-by ABC-9` | `blocked` |
| In review | a review status, see "Send a ticket to a review status" | `in-review` |
| In progress or done | `issue claim ABC-12`, or `--status <name>` | `wip`, `done` |

`label create` refuses a name with one of these words, with exit code 6. The words are ready, agent, owner, human, waiting, blocked, review, progress, wip and done. The error names the field or command to use. Pass `--force` only when the owner asks for such a label. `label update --name` has the same check.

## Ask the owner

When you need a decision from the owner, ask it as an owner question. Do not write the question in prose in your notes. The owner answers every question in one place, the inbox in the app.

```sh
llmtodo issue ask ABC-12 "Fork the crate or send an upstream PR?" -o "a=Fork" -o "b=Upstream PR"
llmtodo issue ask ABC-12 "What should the binary be called?" --context "It shows in the Dock."
llmtodo issue questions ABC-12 --all                          # every question on ABC-12, with answers
llmtodo issue questions                                       # open questions on every open issue
llmtodo issue answer ABC-12 Q1 b                              # answer, as the owner does in the app
llmtodo issue undo-answer ABC-12 Q1                           # take the answer back
```

`issue ask` adds the question to the `+++ Owner questions` section of the description and sets `waiting_on owner`. An `-o` without a letter takes the next free one. Leave out `-o` for a free-text question. The owner can also answer a choice with their own text, so do not assume the answer is an option letter. When the owner answers the last open question, `waiting_on` moves to `agent`, so the frontier offers the issue again. Read the answers with `issue questions` or `issue view`. Issues carry `open_questions`, the number of questions with no answer, so a list shows it without the description.

`issue undo-answer` opens the question again and sets `waiting_on owner`. Only the actor who answered can undo. It fails with exit code 6 when another actor wrote to the issue after the answer, the question or answer changed, or the issue is closed. `details.reason` in the error names the rule.

The section is plain Markdown, so you can also write it by hand:

```md
+++ Owner questions
### Q1. Fork the crate or send an upstream PR?
Optional context.

- a) Fork
- b) Upstream PR

**Answer:** b) Upstream PR

### Q2. What should the binary be called?

**Answer:**
+++
```

Each question starts with a `### Q<n>.` heading. `- a)` lines are options. The answer runs from `**Answer:**` to the next question, and an empty answer means the question is open.

Context and answers cannot change this structure. Outside a code fence, the server refuses, with exit code 6, a context line that is a `### Q<n>.` heading, an answer line (`**Answer:**` or `Answer:`) or an option line (`- a)`, `- a.`, `* a)` or `* a.`), and, in a multi-line answer, a line that is a `### Q<n>.` heading. A `+++` or `+++ Title` line, a code fence left open, or a lone carriage return is refused in both. A one-line answer stays on the `**Answer:**` line, so it cannot change the structure. An empty answer is refused too. Use `issue undo-answer` to open a question again.

## Give a new project an icon

Every project gets a Lucide icon, and the agent picks it. The app draws it in the sidebar and the title bar. Do this when you create a project, or run `llmtodo init --create`:

1. Read the project's name and description, and think of a word for what it is, such as `rocket`, `book`, `server` or `palette`.
2. `llmtodo project icons <word>` lists the valid names that contain the word. Run it with no word for the full list.
3. Pick one name from that list, and pass it on create: `llmtodo project create "Name" --icon rocket`, or `llmtodo init --create --project-icon rocket`.
4. For an existing project, run `llmtodo project update <slug> --icon rocket`. `--icon none` clears it.

The server refuses a name that is not in the list, with exit code 6. Leave the color alone: `--color` takes `#rrggbb`, but the owner picks colors in the app.

## Create tickets

Search for duplicates first. `--similar` searches every project. Other queries use the default project from `.llmtodo.toml`; pass `--all-projects` to search them all. With `--team` for a team the default project is not in, `issue query`, `issue create`, `view create` and `view update --replace-query` leave that project out and say so on stderr, unless `--milestone` is given. A project with no teams fits every team.

```sh
llmtodo issue query --similar "websocket catch up test" --fields key,title,score --limit 5
llmtodo issue create -t "Title" --parent ABC-1 -l Area/server --description-file body.md --for kind=agent -w agent
```

Pass `-w agent` when the ticket is ready for an agent to pick up. Leave it out for a ticket that still needs the owner's input, and ask the owner with `issue ask`.

`--for` sets the wanted executor, such as `kind=agent`, `model=opus-5.5,effort=high` or `kind=human`.

To record a duplicate, pass `--duplicate-of ABC-9`. The server adds the duplicate relation, which moves the new issue to Duplicate. The Duplicate status needs the original, so `--status Duplicate` without `--duplicate-of` is refused with exit code 6.

## The work log

Every write you make adds your session to the ticket's work log: harness, model, effort, branch, worktree, terminal pane and commits. You do not need a flag for it. Add a note or a link to your session:

```sh
llmtodo session note "Plan: /path/to/plan.md" --issue ABC-12
llmtodo session show                                          # tickets this session touched
```

## Token usage

The CLI reads your Claude Code transcript and sends your token usage with every write. The server gives what is new since your last ticket write to the ticket you write now. You do not need a flag for it.

Each agent's usage comes from its own transcript file. A subagent shares its parent's Claude Code session, and its transcript is one file in a folder beside the parent's.

- **A subagent with its own `LLMTODO_SESSION`** reports only its own file. Its model comes from that file too.
- **The CLI finds that file by the session name**, on the first write. It checks two rules in order: the agent ran `LLMTODO_SESSION=<name>` in a command, or its brief sets `LLMTODO_SESSION=<name>`. The brief is the subagent's first message. A brief that only mentions the name does not count. The first rule that one file meets picks it. A rule that several files meet narrows the next rule to those files, and when several files still meet it, the newest one wins, so a later subagent may reuse a name. The value may be quoted, and `$CLAUDE_CODE_SESSION_ID-x` counts as the session ID with `-x`. So write the `LLMTODO_SESSION` line in each subagent's brief.
- **When no single file matches**, the subagent counts as the main agent.
- **The main agent** reports its own transcript, plus each subagent file that no other session reports as its own. So the work of subagents that never write to the tracker still counts for it.

Tokens you spend after your last write are not counted until your next one. So make your final status change, such as `--status "In Review"`, after the work is done. `llmtodo usage` shows tokens and cost per ticket; `issue view` shows them per session. Issue lists carry the cost as `cost_usd`. The field is missing when the issue has no usage or no priced model.

## Active time

The CLI also sends your active working time with every write, the same way as tokens. The server gives what is new to the ticket you write now. Each transcript file counts on its own, by the rule in "Token usage". Sessions add up, and so do parallel agents, on one ticket or on several. Two subagents that each work 10 minutes at the same time count 20 minutes.

Active time is the sum of the gaps between the user and assistant lines of one transcript file. Two kinds of gap do not count:

- **A wait.** The gap ends at a prompt from the owner, at a new message from the parent in a subagent's file, or at a subagent's result in the file of the agent that waited for it. The subagent's own file counts that time, so it counts once.
- **Idle time.** The gap is over 10 minutes, the longest foreground tool call Claude Code allows.

`llmtodo usage` shows time per ticket, and `issue view` shows it per session. Issue lists carry it as `active_seconds`. The field is missing when the task has no time data. Past work gets no invented time: a session that reported tokens before time tracking existed counts time only from its next write on.

## Choose the database

The server keeps the data in a SQLite file in the data folder by default. The owner can share one Postgres database between laptops instead, such as a free Neon database. Each laptop still runs its own local server, and the CLI, the app and agents still talk only to that local server. Only its storage changes.

```sh
llmtodo db status                       # configured backend, stored URL host, what the server opened
llmtodo db set-url                      # reads the connection string from stdin into the macOS Keychain
llmtodo db migrate --to postgres        # copies this laptop's data, then switches
llmtodo db use postgres                 # joins a database that already holds the data
llmtodo db migrate --to sqlite          # copies the shared data back into a local file
llmtodo db use sqlite                   # switches back with no copy
```

Rules:

- **Ask the owner first.** Never run `db migrate` or `db use` without the owner's answer. They stop the server, move data and change `config.toml`.
- **The connection string is a secret.** Never ask for it in chat, and never write it in a file, a ticket or a command line. The owner pipes it in: `! pbpaste | llmtodo db set-url`, or `! op read op://<vault>/<item>/<field> | llmtodo db set-url`. `LLMTODO_DATABASE_URL` can stand in for the Keychain, for example under `op run`.
- **Migrate or join.** `db migrate --to postgres` is for the first laptop: it copies everything and refuses a target that already holds issues, unless `--replace` is set. `db use postgres` is for each further laptop: it moves the local SQLite file to `backups/` untouched and opens the shared data. Nothing merges two databases.
- **Use the direct connection string.** On Neon, turn off connection pooling in the Connect dialog. The host must not contain `-pooler`, because live updates need a direct connection.
- **Only the main data folder.** The choice in `config.toml` applies only to the main data folder. A folder set with `LLMTODO_DATA_DIR` for a test or preview always keeps its own SQLite file. `db use` and `db migrate` refuse there with exit code 6.
- **Laptop handoff is SQLite only.** `llmtodo sync` refuses on a shared database, because every laptop already sees the same data.
- **Offline.** On Postgres the server keeps a local copy, `mirror.db`, in the data folder. With no network it works on the copy. Reads and most writes go on as usual. Writes wait in an outbox and replay by themselves when the network is back. `llmtodo db status` shows `offline` and `waiting`. See "Work offline" below.

### Work offline

What works offline on a shared database, and what does not:

- **Works:** every read, and every write except those below: create, update, comment, relations, order, labels, projects, documents, notes, and the review section.
- **Online only:** `issue claim`, `issue claim --steal`, `issue release`, `sync`, `db migrate`, `db use`, `prune`, `import linear` and `github sync`. They fail with exit code 12, `needs_network`. Two laptops could both win a claim made offline. Wait until you are online, then try again. Do not work on a ticket you could not claim.
- **New issues** get a provisional key, such as `LLM-~1`. Use it as usual. After replay the issue gets its real key, and the provisional key still resolves.
- **Clashes.** A field changed on both laptops keeps the later change, and the activity log records a `sync_conflict` event. A description changed on both laptops merges. When both changed the same lines, the issue gets a `+++ Sync conflict` section with the offline text, and waits on the owner. Comments always apply.
- **Refused changes.** A change the shared database refuses on replay stays in the outbox, marked failed. `llmtodo db outbox` lists the outbox. `llmtodo db outbox drop <id> -y` discards one row. Drop a row only after the owner says so.

## Search

```sh
llmtodo issue query -q "claim conflict"                       # full text: titles, descriptions, comments
llmtodo issue query --open --assignee me
llmtodo issue query --label Area/cli --open
```
