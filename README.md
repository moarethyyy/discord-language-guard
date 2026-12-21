# Discord Language Guard

A Rust Discord bot built on Serenity and hosted entirely by GitHub Actions. The
current feature set is anti-ping protection, member welcome banners, and
repository activity notifications for one Discord guild:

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
- New human members receive a generated 2400x800 welcome banner in channel
  `1579488866254069914`, using their avatar, display name, and the guild name.
- Repository activity from `Morethy/gtasa_android_poarthy` is posted to channel
  `1584123491463200869`: branches, tags, pull requests, releases, issues, and
  force-push summaries as embeds, and individual commits as embeds with rendered
  PNG sheets inside the embed.

## Repository layout

- `src/main.rs` - binary entry point and tracing setup.
- `src/antiping.rs` - anti-ping state, commands, message guard, and tests.
- `src/repo_watch.rs` - repository activity and snapshot polling, watch state,
  per-event embeds, commit sheet embeds, and tests.
- `src/bot.rs` - Discord client, event handlers, activation, maintenance, handoff.
- `src/host.rs` - lease, activation, handoff, deadline, and shutdown lifecycle.
- `src/config.rs` - environment parsing.
- `src/diff_image.rs` - commit-sheet HTML/CSS PNG renderer, syntax tokenizer,
  headless Chrome runner, and tests.
- `src/welcome.rs` - welcome banner HTML/CSS renderer, avatar/guild lookup,
  headless Chrome runner, Discord delivery, and tests.
- `src/github.rs` - lease release, state branch persistence, conditional
  repository activity and snapshot requests, commit comparisons, and successor
  dispatch.
- `src/state.rs` - lease schema.
- `assets/fonts/` - bundled OFL fonts and licenses used by rendered images:
  Atkinson Hyperlegible for commit sheets; Anton, Poppins, and Vazirmatn for
  welcome banners.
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

- `GUILD_MEMBERS` (privileged; enable Server Members Intent in the Discord
  Developer Portal for the application before starting the host)
- `GUILD_MESSAGES`
- `MESSAGE_CONTENT` (privileged; enable Message Content intent in the Discord
  Developer Portal for the application before starting the host)

Required permissions:

- View Channels, Send Messages, Embed Links, and Read Message History in the log
  channel.
- View Channels, Send Messages, Embed Links, and Attach Files in the welcome
  channel `1579488866254069914`.
- The repository feed channel uses an existing incoming webhook; the bot does
  not need a webhook-creation permission there. It needs `Create Public Threads`
  in that channel to attach a `comments` thread to each webhook message.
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

## Welcome banner

When a human member joins the target guild, the active host posts a generated
welcome message to channel `1579488866254069914` (overridable with
`WELCOME_CHANNEL_ID`). Bots and joins in other guilds are ignored, and an
in-memory 10-minute per-user reservation suppresses duplicate welcomes during
reconnects.

- The 2400x800 PNG follows the fixed dark/cream/rose template palette
  (`#121016`, `#EFE8D8`, `#d58a78`, `#2D2935`): the joining member's guild
  avatar fills the clipped left panel, the display name is shown in the main
  headline, and the actual guild name appears in `Pull up a seat in ...`.
- Names are normalized and HTML-escaped, with automatic shrinking/wrapping for
  long display names and shrinking/ellipsis for long guild names. Persian and
  Arabic names use the bundled Vazirmatn font and right-to-left headline style.
- The avatar is the joining member's profile picture (member avatar, then global
  user avatar, then default avatar; never the guild icon), downloaded
  server-side and embedded in the HTML as a data URI. If it cannot be fetched,
  the banner uses an initials medallion instead. If avatar and display names
  are unavailable, safe fallbacks are used.
- The message mentions only the joining member (allowed mentions restricted to
  that user) and attaches the PNG directly as `welcome.png` on a plain message
  with no embed. If headless Chrome is unavailable or rendering fails, it falls
  back to a plain text welcome (no embed).
- Logs include event names, channel IDs, status codes, and render state only;
  they never include member names, user IDs, or tokens.

Bundled fonts in `assets/fonts/` (all OFL): Anton for the headline, Poppins for
the badge/footer, and Vazirmatn for Persian/Arabic fallback.

## Repository activity feed

The bot watches `Morethy/gtasa_android_poarthy` and posts each new repository
event individually to channel `1584123491463200869` in the target guild through
the incoming Discord webhook configured by `REPO_WATCH_WEBHOOK_URL`. After each
webhook message is delivered, the bot creates a public thread named `comments`
from that message. The webhook is named `GitHub` and uses the GitHub profile
picture; the bot neither creates nor modifies webhooks. Commits are never
grouped into a combined activity embed.

- The repository Activity API is polled every 5 seconds through a conditional
  `ETag` request. The newest 100 entries are inspected on each changed poll.
- Releases, tags, pull requests, and issues are polled as direct snapshots on
  every second eligible tick, about every 10 seconds. Each list request also
  uses `ETag`; a `304 Not Modified` response skips snapshot work without a body.
- Direct lists fetch additional pages, up to 10 pages of 100 entries each, when
  the first page is full. Branch comparison during branch creation lists up to
  10 pages of branches and comparison pages.
- The first load with missing, legacy version 1, or invalid `watch.json`
  baselines current Activity IDs and direct snapshots and saves version 2 state
  without replaying existing entries. Seeding never posts a startup or connected
  message.
- A valid version 2 load reuses saved snapshots and ETags, so changes that
  occurred during a restart or handoff are emitted on the next successful poll.

Activity API handling:

- `push`: compares `before...after` and emits every commit individually. A zero
  or missing `before`, a missing compare, or a same/missing head falls back to
  the head commit, so the push is not silently dropped.
- `force_push`: emits a force-push summary embed, then every commit in the
  comparison.
- `branch_creation`: emits a branch-created embed, compares the new head
  against every other branch head to find the closest positive ancestor, and
  emits the new commits individually.
- `branch_deletion`: emits a branch-deleted embed.
- `pr_merge` and `merge_queue_merge`: acknowledged without an embed because the
  pull-request snapshot poll emits the merge.
- Other activity types use a generic `Repository activity` embed.

Direct snapshot handling:

- Releases: `published`, `updated`, and `deleted`. Draft releases are ignored
  until published. Release body previews are limited to 600 characters.
- Tags: `created`, `updated`, and `deleted`. A moved tag reports the old and new
  short commit SHAs.
- Pull requests: `merged`, `opened`, `reopened`, `closed`, `converted to draft`,
  `ready for review`, and `updated`. A merge takes precedence over the closed
  state. Missing pull requests are dropped from state without a deletion embed.
- Issues: `opened`, `reopened`, `closed`, `updated`, and `deleted`. Pull-request
  entries returned by the issues endpoint are ignored.
- Each event is deduplicated by an event key such as `commit:<sha>`,
  `release:<id>:<action>:<sig>`, `pull:<number>:<action>:<sig>`, or
  `issue:<number>:<action>:<sig>`. A key is saved after its webhook message is
  sent, and a snapshot and ETag are saved only after all events for that
  response complete.

Message design:

- Non-commit embeds use the repository as the author with the owner avatar as
  the author icon. Commit embeds use the commit author (GitHub profile link and
  avatar when available, or the git author name) as the embed author. There is
  no thumbnail, footer, or embed timestamp.
- Individual commit posts are embeds. Each uses a linked
  `<branch>: <first commit-message line>` title and a linked short-SHA `COMMIT`
  field. No plain message content or `SUPPRESS_EMBEDS` flag is sent.
- When full commit details are available, the commit embed displays a landscape
  retina PNG commit sheet containing the repository, branch, short SHA, clean
  commit title, author, additions/deletions totals, up to four largest changed
  files, and syntax-highlighted diff rows. Files are arranged in a two-column
  grid; a single file, or the largest patch in a three-file sheet, gets a tall
  slot. Each card footer reports exact shown diff lines and any hidden hunks or
  notes, and the sheet footer reports `Top N of M files shown` when files are
  omitted. The PNG is uploaded as a multipart attachment and shown inside the
  embed through an `attachment://` image URL; the former `FILES`, `DIFF`, and
  `CHANGED FILES` text fields are gone. If rendering is unavailable, the commit
  embed still posts without an image.
- Direct event embeds show relevant details: releases show `TAG`, `TARGET`,
  `AUTHOR`, and up to three linked `ASSETS` with sizes; tags show `TAG` and a
  linked `COMMIT`; pull requests show title with body preview (up to 300
  characters), `FROM`, `INTO`, `CHANGES`, `AUTHOR`, and `MERGE COMMIT`; issues
  show title with body preview (up to 300 characters), `AUTHOR`, `STATE`,
  `COMMENTS` when nonzero, and up to five sorted `LABELS`. Branch embeds show
  `HEAD` or `LAST COMMIT` when a SHA is available, and force-push embeds show
  `BEFORE` and `AFTER`.
- When a comparison entry lacks diff stats or a file list, the watcher fetches
  full commit details for up to 20 commits per push or branch batch. A detail
  failure logs `repo_watch_commit_detail_failed` and falls back to the
  comparison metadata (normally a commit embed without a sheet). Image failures
  log `repo_watch_commit_image_failed`; unavailable renderers log
  `repo_watch_commit_image_unavailable`, and the embed still posts without an
  image.
- Colors are semantic: blue for code activity, green for creation, red for
  deletion, orange for merges, pink for releases, and gray for generic events.
- Titles are truncated to 256 characters and commit author names to 100
  characters. Mentions are disabled on every message.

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

The repository feed stores deduplication keys, direct snapshots, and ETags in
the same `state` branch at `watch.json`:

```json
{
  "version": 2,
  "seen_keys": [
    "activity:55416281915",
    "commit:ec0f1f22b7b7ffc7497df1737a5bc1a438449e0e"
  ],
  "releases": {
    "485281956": {
      "sig": "0123456789abcdef",
      "tag": "26.1.2",
      "name": "GTA SA Port 26.1.2",
      "prerelease": false
    }
  },
  "tags": {
    "26.1.2": "3f8185ed6c2b7c47f32f1bb325603ccd62f997aa"
  },
  "pulls": {
    "4": {
      "sig": "abcdef0123456789",
      "state": "open",
      "merged": false,
      "draft": false
    }
  },
  "issues": {
    "7": {
      "sig": "fedcba9876543210",
      "title": "Controls overlap on small screens",
      "state": "open",
      "author": "Morethy",
      "labels": ["bug", "ui"]
    }
  },
  "etags": {
    "activity": "W/\"activity-etag\"",
    "releases": "W/\"releases-etag\"",
    "tags": "W/\"tags-etag\"",
    "pulls": "W/\"pulls-etag\"",
    "issues": "W/\"issues-etag\""
  }
}
```

- `version` must be 2. Version 1 is recognized as legacy state and triggers a
  fresh baseline seed after logging. Unsupported or invalid state also triggers
  a fresh seed rather than blocking the bot.
- `seen_keys` is a FIFO list of 2,000 individual event keys. This retains recent
  activity while bounding state size.
- Direct source maps store the last observed snapshot needed to detect creates,
  updates, and deletes. Signature fields are FNV-1a digests of relevant fields.
- `etags` stores the last `ETag` for each conditional source.
- The file is created on first seed. Later writes use the cached file SHA and
  retry conflicts up to five times with exponential backoff.
- On conflict, remote version 2 state is the merge base and local-only
  `seen_keys` are appended before trimming. Snapshots and ETags keep the remote
  values.
- Event keys are persisted after each sent webhook message. Snapshot and ETag
  updates are persisted only after every action derived from a response has been
  sent.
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
immediately, then every 5 seconds for Activity and every second eligible poll
(about 10 seconds) for direct snapshots. It stops mid-batch when the host becomes
inactive or shuts down. Before its handoff deadline the active host dispatches a
successor, waits for it to become ready, disables local handlers, flushes state,
and transfers the lease. The successor activates and the old process exits.

The host process shares a sliding 60-minute, in-memory cap of 300 GitHub
API-equivalent calls across lease operations, anti-ping state reads/writes,
repository Activity and snapshot requests, branch listings, comparisons, watch
state writes, and `gh` subprocesses. Conditional responses with status `304 Not
Modified` are not charged against this local cap; non-304 responses are.

The watchdog checks every 15 minutes and dispatches `host.yml` only when no host
run is active.

## Environment

The binary reads:

| Variable | Meaning |
| --- | --- |
| `DISCORD_TOKEN` | Bot token; supplied as a repository secret |
| `REPO_WATCH_WEBHOOK_URL` | Incoming webhook URL for the repository feed; supplied as a repository secret |
| `GH_TOKEN` | GitHub token for lease, state persistence, and successor dispatch |
| `GITHUB_TOKEN` | Fallback for `GH_TOKEN` when it is unset or empty |
| `GITHUB_REPOSITORY` | `owner/repo` |
| `GITHUB_RUN_ID` | Current workflow run id |
| `LIFETIME_MINUTES` | Run lifetime, default `330`, maximum `350` |
| `GENERATIONS_LEFT` | Successor handoffs left; empty means unlimited |
| `PREDECESSOR_RUN_ID` | Run that dispatched this successor |
| `WELCOME_CHANNEL_ID` | Welcome banner channel id, default `1579488866254069914` |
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

Commit sheets bundle the Atkinson Hyperlegible fonts from
`assets/fonts/` with their OFL license files and invoke headless Chrome/Chromium
(`CHROME_BIN` first, then `google-chrome`, `google-chrome-stable`, `chromium`, or
`chromium-browser` on `PATH`). GitHub's Ubuntu runners provide Chrome; if no
browser is available, commit events still post as embeds without a sheet.

Welcome banners bundle Anton, Poppins, and Vazirmatn from `assets/fonts/` with
their OFL license files and use the same headless Chrome/Chromium lookup. If no
browser is available, the welcome falls back to a plain text message (no embed).

## Limitations

- The target guild, feed channel, watched repository, managers, and seed list
  are compile-time constants.
- Anti-ping and repository watch state require repository contents write access
  from `GITHUB_TOKEN`.
- The Activity API poll reads the newest 100 entries without cursor pagination.
  More than 100 repository activities between two successful polls, for example
  after a long outage, can be skipped. Direct snapshot lists are capped at 10
  pages of 100 entries, and additional list pages are fetched only on the first
  change to page 1. Changes below the first 100 entries of a direct list can be
  missed while page 1 is unchanged.
- Commit posts fetch full commit details for at most 20 commits per push or
  branch batch to render the 4096x2304 PNG sheet; remaining commits use
  comparison metadata, normally as embeds without a sheet. Sheets show at most
  four files and cap diff rows per card (up to 34 in a tall slot, 15 in a grid
  cell), while footers account for omitted lines, hunks, notes, and files.
  Rendering requires a headless Chrome/Chromium binary, and render failures or
  unavailability never block the commit embed.
- The feed monitors commits, branches, tags, releases, pull requests, and issues.
  It does not post stars, forks, comments, reviews, or other repository events.
- Recreated direct entities are compared against the last saved snapshot, and
  deleted pull requests are dropped silently rather than posted.
- A repository watch state write failure pauses new feed posts until the state
  is persisted, which avoids posting the same event every poll. A failed
  webhook send is retried on the next poll while the event remains unseen.
- Thread creation failure is logged after the webhook message is delivered. The
  event key is still saved so the message is not duplicated; grant
  `Create Public Threads` in the feed channel to ensure every message gets its
  `comments` thread.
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
