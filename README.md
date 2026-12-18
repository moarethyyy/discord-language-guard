# Discord Language Guard

A Rust Discord bot built on Serenity and hosted entirely by GitHub Actions. The
current feature set is anti-ping protection and repository activity
notifications for one Discord guild:

- Messages from non-exempt members that mention an active protected user are
  deleted.
- First offense applies a 1-minute timeout; repeat offenses within 1 hour
  apply a 1-hour timeout.
- The author receives a warning embed that is deleted after 10 seconds.
- Every guard and management action is posted to log channel
  `1582586619280494632` with exact IDs, content, timestamps, and outcome.
- The protected list and per-user enable/disable state are managed with the
  guild-scoped `/antiping` command.
- State is persisted in a dedicated `state` git branch, separate from the lease
  stored in the prerelease tagged `state`.
- Repository activity from `Morethy/gtasa_android_poarthy` is posted to channel
  `1582049124600119437` as embeds for pushes, branch and tag changes, pull
  requests, releases, issues, and other supported events.

## Repository layout

- `src/main.rs` - binary entry point and tracing setup.
- `src/antiping.rs` - anti-ping state, commands, message guard, and tests.
- `src/repo_watch.rs` - repository event polling, watch state, embeds, and tests.
- `src/bot.rs` - Discord client, event handlers, activation, maintenance, handoff.
- `src/host.rs` - lease, activation, handoff, deadline, and shutdown lifecycle.
- `src/config.rs` - environment parsing.
- `src/github.rs` - lease release, state branch persistence, repository events,
  commit comparisons, and successor dispatch.
- `src/state.rs` - lease schema.
- `AGENT_MEMORY.md` - implementation details, decisions, and milestones.
- `.github/workflows/host.yml` - long-running host workflow.
- `.github/workflows/watchdog.yml` - recovery scheduler.
- `.github/workflows/build-release.yml` - manual validation, build, and release.
- `Cargo.lock` - committed lockfile for reproducible builds.

## Discord setup

The bot targets guild `1579125540697149615` only. It must be invited to that
guild before the host is started. Other guilds, direct messages, bots, and
webhooks are ignored.

Required gateway intents:

- `GUILD_MESSAGES`
- `MESSAGE_CONTENT` (privileged; enable it in the Discord Developer Portal for
  the application before starting the host)

Required permissions:

- View Channels, Send Messages, Embed Links, and Read Message History in the log
  channel.
- View Channels, Send Messages, and Embed Links in repository feed channel
  `1582049124600119437`.
- View Channels, Send Messages, Manage Messages, Embed Links, and Read Message
  History in channels where anti-ping messages are sent.
- Moderate Members for timeouts.

`Manage Messages` is required to delete other members' messages and expired
warning messages. `Moderate Members` is required to apply and extend timeouts.

On gateway readiness the bot registers the guild-scoped `/antiping` command. It
does not register global commands.

## Anti-ping behavior

Seeded protected users on first initialization:

- `1004345494337753160`
- `1509316121549996042`
- `1030421461770453002`
- `1242433299020906568`

List managers (authorized for `add`, `remove`, `enable`, and `disable`):

- `1242433299020906568`
- `1509316121549996042`

Any user on the protected list is fully exempt from the message guard, including
when their protection is disabled or expired.

### Commands

All command responses are ephemeral and disable mentions.

| Command | Access | Behavior |
| --- | --- | --- |
| `/antiping status` | Any member in the target guild | Shows the protected list and each user's status; long lists are split into follow-up messages. |
| `/antiping add user:<user>` | List manager | Adds the user as enabled. Adding an existing user is a no-op. |
| `/antiping remove user:<user>` | List manager | Removes the user from the protected list entirely, including any disabled entry. |
| `/antiping enable user:<user>` | List manager | Clears a timed or permanent disable and enables protection. |
| `/antiping disable user:<user> [hours] [forever]` | List manager | Disables protection temporarily or permanently. |

`disable` rules:

- `hours` is an optional integer from 1 to 8760 with autocomplete presets
  `1`, `3`, `6`, `12`, and `24`; custom values in range are also accepted.
- `forever: true` disables until manually enabled.
- Omitting both options disables permanently.
- Providing both `hours` and `forever` is rejected.
- Providing `forever: false` without `hours` is rejected.
- Timed disables expire automatically; an expiry task polls every 15 seconds and
  persists the transition.

### Message guard

For each message in the target guild:

1. Ignore messages from bots, webhooks, other guilds, and direct messages.
2. Exempt authors in the protected list, regardless of their own protection
   state.
3. If the message mentions any active protected user, delete the message first.
4. Send the warning embed, then delete it after 10 seconds.
5. Record the violation, apply a 1-minute or 1-hour timeout, and post the log
   embed.
6. If the violation detected stale history, post the history-reset log first.

Warning embed:

- Title: `Ping blocked`
- Description: `Pinging admins and key staff members is not allowed. Your message was deleted.`
- Color: `#ED4245` (`0xED4245`)

Detection uses Discord's `message.mentions` list; replying to a protected user's
message without mentioning them is not blocked.

### Timeouts and violation history

- First offense: 1-minute timeout.
- Second and later offenses within 1 hour: 1-hour timeout.
- A clean 1-hour window resets the offense level. Expired histories are cleared
  by the 15-second maintenance task and logged as `Violation history reset`.
- Timeout expiry is stored as a UTC Unix timestamp in state and used for the
  Discord timeout. The bot needs `Moderate Members` and a role above the
  offender. Discord enforces role hierarchy: move the bot's role above every
  role it must moderate.
- Administrators and guild owners cannot be timed out; the delete and log still
  run.

### Action log

All anti-ping actions post to channel `1582586619280494632`:

- Message deletion and timeout, including escalation outcome.
- Violation history resets.
- Protection restores after timed disables.
- `/antiping add`, `remove`, `enable`, and `disable` changes.

Guard log embeds include protected users pinged, exact message content, action
taken, offense level, channel, and timestamps. Offender and message ID fields are
omitted. Management log embeds include target, actor, action, and expiry.
Timeout and history-reset timestamps remain in state but are omitted from guard
log embeds. Mentions in log embeds are disabled; the IDs are still visible.
Logging fails if the bot cannot view or send embeds in that channel.

## Repository activity feed

The bot polls the public GitHub events API for
`Morethy/gtasa_android_poarthy` every 60 seconds and posts repository changes to
channel `1582049124600119437` in the target guild.

- Polling uses up to three pages of 100 events per cycle and stops early on a
  short page.
- The first run records the current event IDs on page 1, writes `watch.json`,
  and posts a single `Repository watch connected` embed. Existing events are
  baselined and not posted as backlog.
- Later runs post unseen events in `created_at` order, one embed per event, and
  persist the seen ID after each post.
- Push events are enriched through the GitHub compare API to include commit
  messages and the total commit count. New branches and tags use the head commit
  endpoint. A failed compare or commit lookup still posts a simpler push embed.
- Seen event IDs are kept in a FIFO of up to 300 IDs. Event IDs are not
  monotonic, so deduplication uses the ID set rather than a numeric cursor.

Posted event types:

- `PushEvent`: branch or tag name, total commits, latest commit messages, and a
  compare or commit link.
- `CreateEvent` and `DeleteEvent`: branches, tags, or other refs.
- `PullRequestEvent`: PR title, source and target branches, author, merge commit,
  and merge state. Merged pull requests use the merge color.
- `ReleaseEvent`: release name, tag, body preview, asset count, and release link.
- `IssuesEvent`: issue title, number, state, author, and labels.
- Other repository events use a generic `Repository activity` embed with the
  event type and optional action.

Intentionally skipped event types: `WatchEvent`, `ForkEvent`,
`IssueCommentEvent`, `PullRequestReviewEvent`, `PullRequestReviewCommentEvent`,
and `CommitCommentEvent`.

Embed design:

- Every embed uses the repository as the author, the owner avatar as the author
  icon, and the footer `GTASA Android Poarthy • repository activity`. Event
  embeds use the actor avatar as the thumbnail; the connected embed uses the
  owner avatar.
- Event timestamps come from GitHub. Links point to the repository, commits,
  pull requests, issues, or releases as available.
- Colors are semantic: blue for code activity, green for creation, red for
  deletion, orange for merges, pink for releases, and gray for generic events.
- Titles and commit lists are truncated to Discord limits. Mentions are
  disabled on every message.

## State

### Anti-ping state branch

Protected-user state lives in the `state` branch at `state.json`:

```json
{
  "version": 2,
  "protected_users": {
    "1004345494337753160": {
      "enabled": true,
      "disabled_until": null
    }
  },
  "violations": {
    "123456789012345678": {
      "offense_level": 1,
      "last_violation_at": 1780000000,
      "timeout_expires_at": 1780000060,
      "history_resets_at": 1780003600
    }
  }
}
```

- `disabled_until` is either `null` or a UTC Unix timestamp in seconds.
- `violations` stores the current offense level, last violation time, timeout
  expiry, and 1-hour history reset time per offender. Version 1 state is
  migrated on read with an empty `violations` map. Legacy history windows longer
  than the current window are clamped on read.
- The branch is created as an orphan branch on first use through the Git Data
  API.
- Reads resolve the branch head with `GET /git/ref/heads/state`, then fetch the
  file with `GET /contents/state.json?ref=<head_sha>` so the prerelease tag
  `state` cannot be confused with the branch.
- Writes use the Contents API with the file SHA and retry conflicts up to five
  times with exponential backoff.
- Updates are persisted remotely before being applied to local memory.
- State is loaded on activation and flushed during handoff and active shutdown.
- Seed data is written only when the branch or file does not exist. Existing
  invalid JSON or an unsupported `version` fails activation.
- Never commit `state.json` to `main`.

### Repository watch state

The repository feed stores deduplication state in the same `state` branch at
`watch.json`:

```json
{
  "version": 1,
  "seen_event_ids": [
    "30567508127"
  ]
}
```

- `seen_event_ids` is a FIFO list capped at 300 IDs. New IDs are appended and
  the oldest IDs are dropped first.
- The file is created on first seed. Later writes use the cached file SHA and
  retry conflicts up to five times with exponential backoff.
- On conflict, remote `watch.json` IDs are merged into local state before
  retrying.
- Invalid or unsupported `watch.json` is logged and replaced by a fresh seed
  rather than blocking the bot.
- `watch.json` writes are independent of `state.json`; both use the same branch
  and are serialized in-process. Never commit `watch.json` to `main`.

### Lease release

The prerelease tagged `state` remains the lease store for host coordination. Its
release body is lease JSON:

```json
{"epoch":0,"active_run_id":null,"ready_run_id":null,"connected_at":null,"error":null}
```

The `state` release must remain a prerelease and must not be the repository's
latest release. It must not be deleted while a host is running. The `state`
branch is independent of this release and tag.

## Host lifecycle

The host workflow:

1. Exits if more than two other host runs are already active.
2. Re-enables the watchdog.
3. Downloads the newest non-prerelease release and verifies its checksum.
4. Runs the binary, restarting it with backoff if it crashes.
5. Stops at the configured lifetime; the binary also has a hard deadline.

The binary connects to Discord, waits for gateway readiness, then claims or joins
the active lease. Activation loads anti-ping state before enabling handlers and
starts the expiry and repository watch tasks. The repository watcher polls
immediately, then every 60 seconds, and stops mid-batch when the host becomes
inactive or shuts down. Before its handoff deadline the active host dispatches a
successor, waits for it to become ready, disables local handlers, flushes state,
and transfers the lease. The successor activates and the old process exits.

The host process shares a sliding 60-minute, in-memory cap of 300 GitHub
API-equivalent calls across lease operations, anti-ping state reads/writes,
repository event and comparison requests, watch state writes, and `gh`
subprocesses.

The watchdog checks every 15 minutes and dispatches `host.yml` only when no host
run is active.

## Environment

The binary reads:

| Variable | Meaning |
| --- | --- |
| `DISCORD_TOKEN` | Bot token; supplied as a repository secret |
| `GH_TOKEN` | GitHub token for lease, state persistence, and successor dispatch |
| `GITHUB_TOKEN` | Fallback for `GH_TOKEN` when it is unset or empty |
| `GITHUB_REPOSITORY` | `owner/repo` |
| `GITHUB_RUN_ID` | Current workflow run id |
| `LIFETIME_MINUTES` | Run lifetime, default `330`, maximum `350` |
| `GENERATIONS_LEFT` | Successor handoffs left; empty means unlimited |
| `PREDECESSOR_RUN_ID` | Run that dispatched this successor |
| `DRY_RUN` | Parsed for compatibility and forwarded during handoff; no longer changes message handling |

`host.yml` sets both `GH_TOKEN` and `GITHUB_TOKEN`, retains the existing workflow
inputs and legacy environment variables so the deployment surface stays stable,
and marks `dry_run` as a reserved compatibility input.

## Build and release

`build-release.yml` is manually dispatched with a release tag. It runs format,
clippy, and tests, builds with `--locked`, writes a basename checksum, verifies
it, and publishes:

- `discord-language-guard`
- `discord-language-guard.sha256`

The host workflow downloads the newest non-prerelease release, so no workflow
change is needed for a normal update. To roll back, publish a new release from an
older known-good source and checksum. Do not reuse a tag with different bytes.

## Limitations

- The target guild, feed channel, watched repository, managers, and seed list
  are compile-time constants.
- Anti-ping and repository watch state require repository contents write access
  from `GITHUB_TOKEN`.
- The repository feed reads the public events API. The first run baselines
  existing events. After a long outage, events beyond the three-page fetch window
  or the 300-ID cap can be skipped.
- The feed intentionally skips stars, forks, issue comments, pull request
  reviews, pull request review comments, and commit comments.
- A repository watch state write failure pauses new feed posts until the state
  is persisted, which avoids posting the same event every poll. A failed embed
  send is retried on the next poll while the event remains unseen.
- There is a brief handoff interval where the old host has stopped handling
  events but the successor has not finished activating. A repository event
  posted during that overlap can be duplicated before its watch state is
  persisted.
- Warning auto-deletion tasks are in-memory; a process restart during the
  10-second warning lifetime can leave the warning in place.
- Console logs contain lifecycle events and error details, not message content
  or tokens. Discord action-log embeds contain exact message content and user
  IDs; access to log channel `1582586619280494632` should be restricted.
- The action-log path depends on channel permissions. A log send failure is
  retried only by normal tracing, not by a queue.
- There is no LICENSE file in this repository.
