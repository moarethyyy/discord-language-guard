# Discord Language Guard

A small Rust Discord bot that keeps a Discord channel Persian-only. It listens
for messages in the configured Persian channel, deletes messages that contain
Latin/English text unless Persian context leaves room for occasional Latin
terms, and posts an English-only red embed warning. It also answers `/ping` with
a live, colorless status embed.

The bot is hosted entirely by GitHub Actions. A WebSocket gateway connection is
kept alive for the lifetime of a workflow run. Before the hard deadline, the
current run starts a successor, waits for it to become ready, writes a final
state snapshot, and hands off the active lease. A scheduled watchdog starts a
fresh run if the chain ever stops. No always-on server is required.

## Repository layout

- `src/` - bot, detector, host lifecycle, GitHub state, and configuration.
- `tests/accuracy.rs` - detector accuracy gates.
- `tests/corpus/messages.jsonl` - small multilingual regression corpus.
- `.github/workflows/host.yml` - long-running host workflow.
- `.github/workflows/watchdog.yml` - recovery scheduler.
- `Cargo.lock` - committed lockfile for reproducible builds.

The release binary is not committed. It is downloaded from a normal GitHub
release asset at the start of every host run.

## Discord setup

The bot needs these gateway intents:

- Guilds
- Guild Messages
- Message Content

Message Content is required to detect language. If it is not enabled, the
gateway closes with code 4014. The host writes a lease error and exits with code
3, and the workflow stops rather than retrying forever. Enable **Message
Content Intent** in the Discord Developer Portal, then resume the host.

The bot needs these channel permissions:

- View Channels
- Send Messages
- Read Message History
- Manage Messages (required for deletion)

Without Manage Messages the bot can still post warnings, but it cannot delete
violations. The failure is logged as `delete_forbidden` with a reminder to grant
Manage Messages. The bot cannot grant permissions to itself.

The bot also needs the `applications.commands` OAuth2 scope so it can register
`/ping`.

## Ping command

On every ready event, the bot registers `/ping` as a guild command in each guild
it can see. The reply is ephemeral and uses one embed with no color. It reports
the Discord round-trip time, the bot's resident memory, and its CPU use over a
120 ms window. CPU is shown as a share of one core, so a busy multithreaded
process can exceed 100%.

The command is recreated whenever the bot connects. Changing its copy or metrics
requires a new release.

## Channels and detector configuration

The deployed channel id is set in `.github/workflows/host.yml`:

- `PERSIAN_CHANNEL_IDS` - the only monitored channel.

The detector flags Latin/English messages. A message with Persian support gets
one free Latin word. Each additional Latin word requires three Persian words,
up to a cap of four Latin words. Messages with two or more Latin words also keep
Latin letters below 60% of the total. Finglish and Latin-only messages are still
filtered. Non-Latin foreign-script cases keep the existing conservative checks
to avoid false positives.

Detector environment variables and defaults:

| Variable | Default | Meaning |
| --- | --- | --- |
| `FOREIGN_SCRIPT_RATIO` | `0.30` | Fraction of non-Latin, non-Persian script letters needed to flag |
| `PERSIAN_LATIN_RATIO` | `0.60` | Latin-letter ceiling when a Persian message has two or more Latin words |
| `MIN_LETTERS` | `4` | Minimum letters for a normal message |
| `MIN_WORDS` | `2` | Minimum words after script-aware counting |
| `LINGUA_MIN_CONF` | `0.85` | Confidence needed for Arabic/Urdu flagging |
| `LINGUA_MARGIN` | `0.40` | Margin between top language and runner-up |
| `PERSIAN_FUNCTION_WORD_RATE` | `0.10` | Persian function-word support threshold |

CJK, Thai, Lao, Myanmar, and Khmer text is counted with script-aware letter and
word rules rather than ASCII word splitting.

Bot/channel variables:

| Variable | Meaning |
| --- | --- |
| `DISCORD_TOKEN` | Bot token; supplied as a repository secret |
| `PERSIAN_CHANNEL_IDS` | Comma-separated Persian channel ids |
| `WARNING_TTL_SECS` | Warning lifetime in seconds; default `30` |
| `DRY_RUN` | Detect and log without deleting or warning |

## Host and state model

The host workflow passes these inputs to the binary:

- `lifetime_minutes` - run lifetime, default `330`, maximum `350`.
- `dry_run` - no Discord writes when true.
- `generations_left` - successor handoffs left; empty means unlimited.
- `predecessor_run_id` - the run that dispatched this one.

The host workflow:

1. Exits if more than two other host runs are already active.
2. Re-enables the watchdog. This keeps the watchdog from staying disabled after
   a manual chain test or an inactivity pause.
3. Downloads the newest non-prerelease release and verifies its checksum.
4. Runs the binary, restarting it with backoff if it crashes.
5. Stops the loop on exit code 3 (gateway intents).
6. Stops at the configured lifetime; the binary also has a hard deadline.

`host.yml` has `contents: write` and `actions: write` because the bot updates the
state release and dispatches successors with the built-in `GITHUB_TOKEN`.

The persistent state lives in a prerelease tagged `state`:

- The release body is the lease JSON: `epoch`, `active_run_id`, `ready_run_id`,
  `connected_at`, and `error`.
- `state.json`, `state.prev.json`, and transient `state.next.json` are the
  snapshot assets.
- The `state` release must not be the repository's latest release and must not be
  deleted while a host is running.

Snapshots are replaced safely: the new snapshot is uploaded as `state.next.json`,
the current snapshot is replaced, and the old asset is cleaned up. Readers try
`state.json`, `state.next.json`, and `state.prev.json`, with retries. If the
state API is unavailable during activation, the bot fails open, starts with an
empty in-memory snapshot, and keeps moderating; a later snapshot attempt can
repair persistence.

The watchdog checks every 15 minutes and dispatches `host.yml` only when no host
run is active. It uses the same built-in token and does not require a personal
access token.

## API budget

The process has a sliding 60-minute, in-memory cap of 300 GitHub API-equivalent
calls. Every HTTP request and every `gh` subprocess counts. The limiter logs
`gh_api_budget` every ten minutes. This keeps outbound GitHub traffic inside a
very small budget even while snapshots, leases, catch-up, and handoffs run.

A successor polls its lease every 5 seconds for the first 5 minutes, then every
60 seconds. The slower phase is deliberate: keeping a literal 5-second cadence
for a full run would exceed the budget. The active run polls for the successor
every 10 seconds for up to 5 minutes during handoff.

## Behavior details

- Channel and thread ids are resolved through parents; active threads and forum
  posts are included.
- Bots, webhooks, DMs, and unrelated system messages are ignored.
- Message edits are not re-moderated; only newly created messages are checked.
- Violations are deleted first, then warned. A failed deletion does not suppress
  the warning.
- Warnings are English-only red embeds and expire after `WARNING_TTL_SECS`; a
  timer removes them, and a periodic sweep cleans up warnings left behind by a
  restart.
- On startup, the bot catches up on messages from the last 10 minutes, capped at
  100 messages per channel. If the stored last-seen id is older, the 10-minute
  floor wins.
- Daily statistics are raw counts keyed by day, channel, and reason, retained for
  90 days.
- Logs contain channel ids, reason codes, and run ids. They do not contain
  message content, user ids, or tokens.

## One-time slash command cleanup

`scripts/delete_commands.py` removes all global and guild slash commands owned by
the bot's application. It is a separate maintenance script, not part of the
running bot. Run it once with the bot token available as `DISCORD_TOKEN`:

```bash
python3 scripts/delete_commands.py
```

It obtains the application id from `/oauth2/applications/@me`, lists every guild
the bot is in, deletes each global and guild command, and verifies that the
resulting command lists are empty. It retries HTTP 429 responses and never prints
the token. This also deletes `/ping`; the bot recreates it on the next ready
event. Run the script only when intentionally clearing every command.

## Rebuilding and updating after CI removal

The disposable build repository is not part of the deployed system. This
repository contains the full source, lockfile, and tests. Rebuild locally with a
current stable Rust toolchain:

```bash
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
```

The accuracy test is part of `cargo test`:

```bash
cargo test --release --locked --test accuracy -- --nocapture
```

Create a checksum and publish a new normal release:

```bash
(cd target/release && sha256sum discord-language-guard) > discord-language-guard.sha256
gh release create v0.3.0 \
  target/release/discord-language-guard \
  discord-language-guard.sha256 \
  --repo OWNER/REPO \
  --title "v0.3.0" \
  --notes "Source: <commit>"
```

The host workflow automatically chooses the newest non-prerelease release, so
no workflow change is needed for a normal update. Keep the `state` release
prerelease and latest=false. If a custom CI is used, upload the binary and
checksum as release assets with exactly those names; the host verifies the
checksum before running.

To roll back, publish a new release from an older known-good source and
checksum. Do not reuse a tag with different bytes.

## Updating channels or behavior

Edit the channel id or env values in `.github/workflows/host.yml`, commit, and
push to the default branch. The next host run reads the updated workflow inputs.
Changing detector code requires a rebuild and a new release.

## Limitations

- The detector is heuristic; mixed-script text is intentionally hard to
  classify. Persian messages tolerate one Latin word, then one more per three
  Persian words up to four total. Finglish and Latin-only messages are filtered,
  including short ones.
- Warnings are temporary and only cover the most recent channel activity.
- Catch-up is bounded to 10 minutes and 100 messages per channel, so long
  outages can leave older messages unchecked.
- The bot is designed for one guild and configured channels; it does not store
  per-user history.
- There is no LICENSE file in this repository.
