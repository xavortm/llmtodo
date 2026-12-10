<div align="center">
  <img src="crates/ui/assets/icon/HardHat-1024.png" alt="llmtodo icon" width="128" height="128">
  <h1>llmtodo</h1>
  <p><strong>A local, Linear-style task tracker built for LLM agents.</strong></p>
  <p>Agents work through a CLI that covers every feature.<br>People watch and steer from a fast native macOS app.</p>
  <p>
    <a href="#install">Install</a> ·
    <a href="#features">Features</a> ·
    <a href="docs/agents/cli-reference.md">CLI reference</a>
  </p>
  <br>
  <img src="docs/images/app.png" alt="The llmtodo app showing demo issues grouped by status">
</div>

## Why it exists

I built llmtodo as my own tool, for the way I work. I run several coding agents at once, and they need a tracker they can read and write without a browser. I mostly read and direct the work. If you work the same way, you may like it too.

The CLI and the app both talk to one local API server, which stores everything in a SQLite file on your Mac.

## Features

- Teams, projects, milestones, issues and sub-issues with keys such as `ABC-12`
- Statuses, priorities, labels with groups, assignees and saved views
- Markdown descriptions with collapsible `+++` sections for agent notes
- Atomic claims, so two agents never take the same ticket
- A frontier query that lists the open, unblocked work under a map issue
- Relations, dependency trees, attachments, comments and full history
- Agent questions to the owner, answered from the app's inbox
- A review flow: agents hand UI work to the owner, who approves or asks for changes
- Work sessions with time and token cost per ticket
- Full-text and duplicate search, GitHub sync, daily backups and a Linear import
- JSON output, `--no-input` and stable exit codes for every CLI command

## Install

There are two ways to get llmtodo. Both need a Mac.

- **[Download the app](#download).** For people who only use the desktop app. You get one DMG file, and you need no tools. The app starts its own server. The app holds the `llmtodo` CLI too, and its **Set up agents** step puts it on your `PATH` for your agents.
- **[Build from source](#install-from-source).** For agents and developers. You need Rust. You get the `llmtodo` CLI on your `PATH`, and the app if you want it. Build this way if you work on llmtodo itself.

Your data is the same either way, so you can switch later.

## Download

For a Mac with Apple Silicon (M1 or later) and macOS 13 or later.

1. Download `llmtodo-<version>-arm64.dmg` from the [latest release](https://github.com/xavortm/llmtodo/releases/latest).
2. Open the DMG and drag llmtodo into Applications.
3. Open llmtodo from Applications.
4. Click **Set up agents** in the title bar, or choose **llmtodo → Set Up Agents…**. macOS asks for your password once, to add `llmtodo` to `/usr/local/bin`. Then agents can run `llmtodo`.

Apple has not signed the app yet, so macOS blocks it the first time with "llmtodo Not Opened". Click **Done**, then:

1. Open **System Settings** → **Privacy & Security**.
2. Scroll down to "llmtodo was blocked". Click **Open Anyway**.
3. Confirm with your password or Touch ID, then click **Open Anyway** again.

You do this once. After that, llmtodo opens like any other app. It starts its own server and keeps your data in `~/Library/Application Support/llmtodo`.

**Updates.** The app checks GitHub for a new release once a day, and shows "Update to …" in the title bar when there is one. Click it, and the app downloads the update, checks it and installs it in place, then shows "Restart to update". The check that matters is the SHA-256 GitHub reports for the download, over HTTPS: releases are ad-hoc signed, so the signature check only shows the app is whole, not who built it. If it cannot, for example because it runs from the disk image, it opens the release page instead: download the DMG, quit llmtodo and drag the new llmtodo into Applications. **Check for Updates…** in the app menu checks at once. Set `LLMTODO_NO_UPDATE_CHECK=1` to turn the check off.

To build the DMG yourself, run `scripts/release`. It writes `target/release/llmtodo-<version>-arm64.dmg`. `scripts/release --publish` also creates the GitHub release.

## Install from source

You need macOS and a Rust toolchain.

```sh
git clone https://github.com/xavortm/llmtodo && cd llmtodo
cargo install --locked --path crates/cli   # the llmtodo CLI, which also holds the server
scripts/publish                            # optional: the desktop app in ~/Applications
```

### The server

The CLI and the app need the local server on `127.0.0.1:7878`. Both start it on their first call when it is not running, so you usually do nothing. To keep it running from login, use launchd:

```sh
llmtodo server install    # start at login
llmtodo server status     # check that it runs
```

Data lives in `~/Library/Application Support/llmtodo`. Set `LLMTODO_DATA_DIR` to use another folder.

### Settings

The app keeps its preferences in `~/.config/llmtodo/config.toml`. Set `XDG_CONFIG_HOME` or `LLMTODO_CONFIG_DIR` to move it. The file is optional: every key has a default, and the app writes only the keys you change in Settings. You can edit it by hand and keep it in a dotfiles repo. The app keeps your comments, follows a symlink, leaves a read-only file alone and applies a hand edit when its window gets focus.

```toml
# data_dir = "/somewhere/else"   # the data folder, if not the standard one

[database]
backend = "sqlite"        # or "postgres", see "Share the data between laptops"

[app]
theme = "auto"            # dark, light or auto
color_theme = "catppuccin"
vim_editor = true
zoom = 1.1
hide_closed = true
hide_closed_days = 14
```

Window size, pane sizes, open tabs, sort and grouping change all the time, so they live apart, in `ui-state.json` in the data folder.

### Share the data between laptops

By default the data stays in a SQLite file on this Mac. To use the same issues on several laptops at once, point each laptop's server at one shared Postgres database. Neon's free tier works:

1. Sign up at [neon.tech](https://neon.tech) and create a project. Pick the region nearest to you.
2. In the project, open **Connect**. Turn off **Connection pooling**, so the host has no `-pooler` in it. Copy the connection string. It starts with `postgresql://` and ends with `?sslmode=require`.
3. On the first laptop, store the string and move the data:

   ```sh
   pbpaste | llmtodo db set-url    # into the macOS Keychain, never into a file
   llmtodo db migrate --to postgres
   llmtodo db status
   ```

4. On each other laptop, install llmtodo, then join:

   ```sh
   pbpaste | llmtodo db set-url
   llmtodo db use postgres         # the local SQLite file moves to backups/
   ```

`config.toml` now holds `[database] backend = "postgres"`. The connection string lives in the Keychain item `llmtodo-database`, or in `LLMTODO_DATABASE_URL`. On Postgres a laptop with no network has no tracker. `llmtodo db migrate --to sqlite` copies everything back into a local file. Each laptop still writes daily backups to its own data folder, as SQLite files.

### Set up a repo for agents

Run this at the root of each repo whose agents should use llmtodo:

```sh
llmtodo init --team ABC --project my-app --create --no-input
```

This command writes `.llmtodo.toml` and installs the agent skill in `~/.claude/skills/llmtodo`. Agents read the skill before their first tracker command. The full command list is in [docs/agents/cli-reference.md](docs/agents/cli-reference.md).

## More

- [SPEC.md](SPEC.md): scope, stack and decisions
- [ARCHITECTURE.md](ARCHITECTURE.md): which crate may depend on which

## License

MIT. See [LICENSE](LICENSE).
