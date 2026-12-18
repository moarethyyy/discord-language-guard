# Agent Memory

Project: Discord Language Guard, a Serenity-based Rust bot hosted by GitHub
Actions. The legacy name is retained for package, workflow, and repository
compatibility. The active features are anti-ping protection and repository
activity notifications for one guild; the old language detector and moderation
commands were intentionally removed.

## Architecture

### Modules

- `src/main.rs`: initializes tracing and a multi-thread Tokio runtime, runs
  `host::run()`, exits non-zero on fatal startup errors.
- `src/config.rs`: parses `DISCORD_TOKEN` and host environment; `GH_TOKEN` falls
  back to `GITHUB_TOKEN` when unset or empty.
- `src/github.rs`: GitHub API client for the lease release, state branch
  persistence, status checks, repository events and commit comparisons, and
  successor workflow dispatch. `ApiLimiter` enforces 300 outbound GitHub API
  calls per sliding hour in memory.
- `src/state.rs`: lease schema stored in the body of the prerelease tagged
  `state` (`epoch`, `active_run_id`, `ready_run_id`, `connected_at`, `error`).
- `src/bot.rs`: Serenity client/runtime. Intents are `GUILD_MESSAGES |
  MESSAGE_CONTENT`. Runtime holds `StateStore` and the shared `Arc<Http>`;
  activation loads state, sets active, and starts handoff, maintenance, and
  repository watch tasks. Message and interaction handlers only run while
  active.
- `src/host.rs`: workflow-facing lifecycle: wait for Discord readiness, claim or
  become passive successor in the lease, activate, wait for shutdown/signal/hard
  deadline/handoff completion, shut down. Shutdown flushes anti-ping state with a
  10-second timeout when this process was active.
- `src/antiping.rs`: constants, state schema and mutations, `StateStore`,
  command definitions and handlers, autocomplete, status formatting, message
  guard, timeout escalation, violation-history maintenance, action-log embeds,
  warning embed, and unit tests.
- `src/repo_watch.rs`: repository event polling, `watch.json` state, PushEvent
  enrichment through compare or commit endpoints, embed builders, and unit
  tests.

### Host and lease lifecycle

- `.github/workflows/host.yml` is manually dispatched and runs the host binary
  after downloading the newest non-prerelease release and verifying its SHA-256.
- Active host periodically dispatches a successor. The successor marks
  `ready_run_id`, waits until `active_run_id` points to itself, then activates.
- Before lease transfer the active host sets its local `active` flag false,
  flushes anti-ping state, increments the lease epoch, and assigns
  `active_run_id` to the successor. Messages and interactions are ignored during
  local deactivation.
- The repository watcher stops mid-batch when `running` or `active` becomes
  false. It saves watch state after every posted event instead of flushing at
  shutdown.
- `.github/workflows/watchdog.yml` checks activity every 15 minutes and
  dispatches `host.yml` only if no host run is active.
- `host.yml` retains legacy detector environment variables and inputs for
  deployment compatibility. `dry_run` is reserved and ignored by anti-ping
  behavior.

### Anti-ping runtime

- `StateStore` stores `BotState` in `std::sync::RwLock` for read-only message
  checks and a `tokio::sync::Mutex<()>` to serialize remote updates. A second
  mutex serializes full message-guard actions so a late first-offense timeout
  cannot shorten a concurrent escalated timeout.
- Mutations are computed against freshly-read remote state, written to GitHub
  first, then applied locally. Conflicts (`404`, `409`, `422` on Contents API
  writes) retry up to five times with exponential backoff.
- `Runtime::activate` loads state before setting active, then spawns the
  maintenance task (15-second interval, immediate first tick, skipped while
  inactive, exits when `running` is false). The task persists timed-disable
  expiries and 1-hour violation-history resets, then posts their log embeds.
- `StateStore::maintain` checks local state for due entries, then persists
  through the same serialized update path. Timed disables become active again
  once `now >= disabled_until`; expired violation histories are removed.
- The maintenance task needs the shared HTTP client stored in `Runtime` during
  client construction; without it, it exits with
  `antiping_maintenance_http_missing`.
- Handoff flush and active-shutdown flush compare local snapshot with remote and
  write only when needed, under the same mutation lock.
- Tracing logs include event names, counts, and error details; they do not
  include message content or tokens. Discord action-log embeds include exact
  message content, protected-user mentions, and channel IDs, with mentions
  disabled. Guard log embeds omit offender and message ID fields.
- Command responses use inline code for user IDs so responses never ping users.

### Repository watch runtime

- `Runtime::activate` calls `repo_watch::spawn` after spawning the anti-ping
  maintenance task. The watcher polls immediately, then every 60 seconds. It
  exits when `running` is false and skips polling while `active` is false;
  state load is lazy on the first eligible poll.
- On load, `watch.json` is read from the `state` branch. Missing or invalid
  state seeds from events page 1: record every event ID, save, mark initialized,
  and post a `Repository watch connected` embed best-effort. Existing page-1
  events are baselined and never posted as backlog. Connected send failure is
  logged as `repo_watch_connected_send_failed` and not retried.
- On poll, pending dirty state is saved first. Then up to 3 pages of 100 events
  (`EVENTS_PER_PAGE`) are fetched, stopping on an empty or short page. Events
  with IDs already in `seen_event_ids` are skipped, unseen events are sorted by
  `created_at`, and each is processed in order.
- Before each event the watcher rechecks `running` and `active`; remaining
  events stay unseen if the host is deactivating. After an embed is posted, or
  after an ignored event type deliberately produces no embed, the event ID is
  recorded in memory and saved immediately.
- If state save fails after posting, the event ID stays in memory with
  `dirty = true`. The next poll retries saving before fetching events, which
  prevents repeated duplicate posts while state is unpersisted. A failed embed
  send returns an error without remembering the event, so the next poll retries
  it.
- `PutStateResult::Updated { sha }` updates cached `watch_sha`. `Conflict`
  re-reads and merges remote IDs before retrying up to `WATCH_STATE_RETRIES`
  times with backoff. Unresolved state write failures are logged as
  `repo_watch_poll_failed` and leave the ID in memory for the next retry.
- PushEvent enrichment runs when `payload.commits` is absent. If `before` is
  nonzero and differs from `head`, it uses `compare_commits`; missing or zero
  `before`, or a compare `None` result, falls back to `commit(head)`. Transport
  or API errors are logged via `repo_watch_enrich_failed`, and the event is
  still posted from its existing payload.
- Posted types: `PushEvent`, `CreateEvent`, `DeleteEvent`, `PullRequestEvent`,
  `ReleaseEvent`, `IssuesEvent`, and generic fallback for other repository
  events. Ignored types are `WatchEvent`, `ForkEvent`, `IssueCommentEvent`,
  `PullRequestReviewEvent`, `PullRequestReviewCommentEvent`, and
  `CommitCommentEvent`; their IDs are still marked seen when encountered.
- Pull requests and issues include `AUTHOR` only when the actor login differs
  from the entity user login. Merged PRs use merge color and merged title even
  when the action is `closed`.
- Embed base: repository as author with repository URL and owner avatar, actor
  avatar thumbnail, event timestamp, footer
  `GTASA Android Poarthy • repository activity`, and mentions disabled. Colors
  are semantic: code `0x3B82F6`, create `0x57F287`, delete `0xED4245`, merge
  `0xFAA61A`, release `0xEB459E`, generic `0x95A5A6`.
- Embed limits: title 256 chars, field values 1,024 chars via `fit_lines`,
  commit message first line 80 chars, release body 600 chars. Push embeds show
  up to 5 commits. Event timestamp parsing uses Serenity `Timestamp::parse`.
- Logs include event names, counts, event IDs, and errors; they omit message
  content and tokens.
- Repository watch embeds use a calm utility-feed visual direction
  (ENERGY 1 / RHYTHM 1 / MOTION 1): one semantic accent per post, real GitHub
  avatars and links, and no generated assets or decorative motion.

### GitHub state branch

- Branch: `state` (orphan branch created through Git Data API blob/tree/commit/ref).
- Paths: `state.json` for anti-ping and `watch.json` for repository watch.
- Read: resolve branch head through `GET /git/ref/heads/state`; fetch content
  through `GET /contents/<path>?ref=<head_sha>` to avoid ambiguity with the
  `state` prerelease tag.
- Create: if branch is absent, create blob, tree, commit, and ref. Ref creation
  `409`/`422` is treated as a race; callers re-read the resulting branch.
  Missing files are created by the contents PUT.
- Write: `PUT /contents/<path>` with `branch: "state"`, base64 content, and
  optional existing file `sha`. `PutStateResult::Updated { sha }` carries the
  new file SHA from `/content/sha`. `Conflict` covers `404`, `409`, and `422`.
- `Github::state_lock: AsyncMutex<()>` serializes state writes in-process.
  Callers cache the returned file SHA for the next write. `state.json` and
  `watch.json` have independent file SHAs.
- Missing branch/file triggers seed initialization on load. Existing
  `state.json` with invalid JSON or unsupported `version` fails startup rather
  than overwriting. Invalid `watch.json` is logged and replaced by a fresh
  seed.
- The `state` branch is separate from the prerelease/tag also named `state`. The
  release body stores the lease and must remain a prerelease and not latest.
  Never commit `watch.json` to `main`.

## Constants and data

- Target guild: `1579125540697149615`.
- Action-log channel: `1582586619280494632`.
- Repository feed channel: `1582049124600119437`.
- Watched repository: `Morethy/gtasa_android_poarthy`.
- Repository feed poll interval: 60 seconds.
- Repository feed fetch: 100 events per page, up to 3 pages per poll.
- Repository watch state: `watch.json` version `1`, at most 300 seen event IDs.
- Repository feed display limits: 5 commits, 256-char title, 1,024-char field,
  80-char first commit line, 600-char release body.
- Repository feed colors: code `0x3B82F6`, create `0x57F287`, delete `0xED4245`,
  merge `0xFAA61A`, release `0xEB459E`, generic `0x95A5A6`.
- Repository feed footer: `GTASA Android Poarthy • repository activity`.
- List managers: `1242433299020906568`, `1509316121549996042`.
- Seed protected users (first initialization only): `1004345494337753160`,
  `1509316121549996042`, `1030421461770453002`, `1242433299020906568`.
- State schema version: `2`.
- First-offense timeout: 60 seconds.
- Repeat-offense timeout: 3600 seconds.
- Violation-history window: 3,600 seconds (1 hour). Legacy 24-hour windows are
  clamped on read.
- Max temporary disable: `8760` hours (365 days).
- Warning embed: title `Ping blocked`; description `Pinging admins and key staff
  members is not allowed. Your message was deleted.`; color `0xED4245`.
- Warning lifetime: 10 seconds.
- Maintenance poll interval: 15 seconds.
- State conflict retries: 5.
- `ApiLimiter`: 300 calls per sliding 3600 seconds.

## State semantics

```json
{
  "version": 2,
  "protected_users": {
    "<discord_user_id>": {
      "enabled": true,
      "disabled_until": null
    }
  },
  "violations": {
    "<discord_user_id>": {
      "offense_level": 1,
      "last_violation_at": 1780000000,
      "timeout_expires_at": 1780000060,
      "history_resets_at": 1780003600
    }
  }
}
```

- Map keys are Discord user IDs serialized as strings by Serenity's `UserId`.
- Version 1 state is accepted and migrated on read with an empty `violations`
  map. Versions other than 1 or 2 are rejected.
- `disabled_until`: `null` or UTC Unix seconds.
- `enabled: true` means active for message matching; `disabled_until` should be
  `null` and is cleared by normalization.
- `enabled: false` with `disabled_until: Some(t)` means inactive until `t`;
  after `t` the user is already treated as active by `is_active` even before the
  expiry task persists the transition, and the task later rewrites the entry to
  `enabled: true, disabled_until: null`.
- `enabled: false` with `disabled_until: null` means permanently disabled until
  `/antiping enable`.
- Exemption rule: any user present in `protected_users` is fully exempt from the
  message guard even when disabled or expired. This prevents protected staff
  from being punished by anti-ping while their protection is off.
- `add` on existing user is a no-op and does not re-enable or alter that user.
- `remove` deletes the entry completely.
- `violations` semantics: no entry means first-offense behavior. An entry with
  `history_resets_at > now` means level 2. On a violation at or after
  `history_resets_at`, the stale entry is reported as a reset and replaced with
  a first-offense entry.
- `offense_level` is capped at 2; the second and later offenses within 1 hour
  use the 1-hour timeout.
- `timeout_expires_at` is `last_violation_at + 60` for level 1 and
  `last_violation_at + 3600` for level 2.
- `history_resets_at` advances to `last_violation_at + 3600` on every violation.

### Repository watch state semantics

```json
{
  "version": 1,
  "seen_event_ids": [
    "30567508127"
  ]
}
```

- `version` must equal 1; other values are invalid.
- `seen_event_ids` is a deque of event ID strings. `remember` ignores
  duplicates, appends new IDs, and drops the oldest entries beyond 300.
- On conflict, remote state is cloned as the merge base and local-only IDs are
  appended, then trimmed. The merged state replaces local state.
- Missing, invalid, or unsupported `watch.json` content starts a seed from
  events page 1: record page-1 IDs, save, set initialized, and post the
  connected embed best-effort.
- `dirty` tracks unsaved in-memory IDs. A successful save clears it. Any save
  error leaves it set, so the next poll retries persistence before network
  work.

## Commands and permissions

All responses are ephemeral and use `CreateAllowedMentions` with users, roles,
and everyone disabled. Valid commands defer ephemerally before GitHub state I/O;
malformed or unauthorized commands answer directly ephemerally. Successful
`add`, `remove`, `enable`, and `disable` changes also post a management log embed;
no-op attempts are not logged.

| Subcommand | Options | Access |
| --- | --- | --- |
| `status` | none | Any member in target guild |
| `add` | required user | List manager |
| `remove` | required user | List manager |
| `enable` | required user | List manager |
| `disable` | required user; optional integer `hours` (1..=8760, autocomplete); optional boolean `forever` | List manager |

Disable parsing decisions:

- `hours` only: timed disable.
- `forever: true` only: permanent disable.
- neither: permanent disable.
- both supplied: rejected.
- `forever: false` without `hours`: rejected.
- Manager-only enforcement covers `enable`/`disable` as a safe default; revisit
  only if requirements change. `status` is intentionally open to guild members.

Autocomplete for `hours`: always offers matching presets `1`, `3`, `6`, `12`,
`24`; a custom valid integer in `1..=8760` is included (for example `48`).
Nonmatching/invalid input returns an empty list. Responses allow up to 25
choices. Status output is chunked below Discord's 2000-character limit.

Guild commands are registered on `ready` only when the target guild appears in
`Ready::guilds`; otherwise a `target_guild_missing` warning is logged. There are
no global commands (legacy commands were removed).

## Message guard

Only messages in the target guild are checked. Bots, webhooks, and other guilds
are ignored. Authors present in `protected_users` are exempt. Detection scans
`message.mentions` for any active protected user (direct user mentions; bare
replies and role mentions are not treated as protected-user mentions).

On match:

1. Delete the original message with `ChannelId::delete_message`.
2. Send the warning embed with mentions disabled; spawn a 10-second task to
   delete it.
3. Record the violation through `StateStore::record_violation`, which reads the
   current remote state and persists the new offense level before returning.
4. Apply the timeout with `GuildId::edit_member` and
   `EditMember::disable_communication_until_datetime`.
5. Post the action-log embed with the outcome. A deletion failure, state-write
   failure, or timeout failure is reflected in the log instead of being hidden.
6. If the new violation detected a stale history, post a
   `Violation history reset` embed first.

Guard log embeds omit timeout and history-reset timestamps by request; both
values remain in state and drive timeout/reset behavior.

## Environment and build

- Runtime secrets come from repository secrets; never print, log, or commit
  token values. `host.yml` supplies `DISCORD_TOKEN`, `GH_TOKEN`, and
  `GITHUB_TOKEN`.
- Workflows use pinned action SHAs:
  - `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1`
  - `dtolnay/rust-toolchain@d915a31d3cb64096b97269d1c7dd6373c82e7d31`
  - `Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0`
- `build-release.yml` runs `cargo fmt --all -- --check`, `cargo clippy
  --all-targets --locked -- -D warnings`, `cargo test --locked`, and `cargo build
  --release --locked`, then verifies checksum and publishes the release.
- Validate builds and tests through GitHub Actions; do not run local `cargo` or
  `rustc` builds. `rustfmt` may be used locally for formatting.
- `Cargo.toml` pins exact dependency versions and explicitly enables Serenity's
  `builder` feature; `base64 = "=0.22.1"` is a direct dependency used for GitHub
  Contents API state encoding.

## Milestones

- `v0.5.0`: deployed minimal lease-only host after removing detector, metrics,
  and `/ping`; workflow lease/handoff/watchdog path verified; guild and global
  application commands cleaned to empty.
- `v0.6.0` (released from commit `36f34ee`): added protected-user state,
  GitHub `state` branch persistence, `/antiping` commands, message guard, expiry
  task, handoff/shutdown flushing, and target-guild command registration.
  `build-release` run `49539957789` passed fmt, clippy, tests, locked release
  build, checksum verification, and published the release.
- `v0.6.0` rollout: the previous host run was cancelled and `host.yml` run
  `49540389669` claimed the lease (epoch 13). The `state` branch was created and
  seeded with the four users, confirming activation and state initialization.
- `v0.7.0` (released from commit `b21eecd`): added 1-minute/1-hour timeout
  escalation, violation history, and action-log embeds for message
  guard, management, history reset, and protection restore. `build-release` run
  `49706936121` passed fmt, clippy, tests, locked release build, checksum
  verification, and published the release.
- `v0.7.0` rollout: the previous host run was cancelled and `host.yml` run
  `49707327734` claimed lease epoch `17`. The existing v1 state loaded
  successfully and upgraded to v2 when the first violation was recorded.
- `v0.7.0` live guard check: user `1518658898146361524` (role `Members 🤓`,
  position `3`) mentioned protected user `1509316121549996042`. The bot deleted
  the message, recorded the level-1 violation, and posted the guard embed. The
  timeout failed because bot role `eve` is position `1`, below the offender's
  role. Discord enforces role hierarchy on timeouts; `Moderate Members` alone is
  insufficient. The bot role must be moved above every role it must moderate.
- `v0.7.1` (released from commit `1f78a21`): removed `TIMEOUT EXPIRES` and
  `HISTORY RESETS` fields from guard log embeds. Timeout and history timestamps
  remain in state. `build-release` run `49709610246` passed fmt, clippy, tests,
  locked release build, checksum verification, and published the release.
- `v0.7.1` rollout: host run `49709849826` claimed lease epoch `18`.
- `v0.7.2` (released from commit `5a4517b`): removed `OFFENDER` and `MESSAGE ID`
  fields from guard log embeds. `build-release` run `49710623078` passed fmt,
  clippy, tests, locked release build, checksum verification, and published the
  release.
- `v0.7.2` rollout: host run `49710857896` claimed lease epoch `19`.
- History bug evidence: user `1518658898146361524` was timed out for 1 hour at
  `03:29:11Z` and again at `03:35:06Z`. The second timeout expired at `04:35Z`,
  but a `06:17:13Z` ping still escalated to level 2 because the history window
  was 24 hours, restarting the 1-hour timeout until `07:17:13Z`.
- `v0.7.3` (released from commit `a97944e`): changed the violation-history
  window from 24 hours to 1 hour, clamped legacy `history_resets_at` values on
  read, and updated guard/reset log copy. `build-release` run `49743837951`
  passed fmt, clippy, tests, locked release build, checksum verification, and
  published the release.
- `v0.7.3` rollout: host run `49744132779` claimed lease epoch `20`. On startup
  it clamped both legacy 24-hour histories to 1 hour and cleared them, posting
  resets at `04:18:37Z` and `07:17:13Z`; the `state` branch has no violations.
  Live role positions are bot `4`, offender `3`, so timeout hierarchy allows
  moderation.
- Target guild onboarding: bot application `1539186310416310342` (`eve`) joined
  guild `1579125540697149615` (`GTA SA Ports`). The host was restarted and
  `host.yml` run `49542260131` claimed lease epoch 14. Successful READY with
  `MESSAGE_CONTENT` confirms the privileged intent is enabled. Guild command
  `antiping` (id `1582376969293537433`) is registered with all five
  subcommands.
- Permission audit: View Channels, Send Messages, Manage Messages, Embed Links,
  and Read Message History are present in the writable channels (`gtasa`,
  multiple language channels, `mr-beast-giveaway`). Announcement, release, and
  resource channels intentionally deny Send Messages. Guild-level `Moderate
  Members` and `Manage Messages` are present. Action-log channel
  `1582586619280494632` (`ping-log`) grants View Channels, Send Messages, Manage
  Messages, Embed Links, and Read Message History. A live test message returned
  HTTP 200 and was deleted. The live guard check confirmed future timeouts are
  blocked by role hierarchy until the bot role is moved above target roles.
- `v0.8.0` (released from commit `485e012`): added the repository activity feed
  for `Morethy/gtasa_android_poarthy` in channel `1582049124600119437`, with
  polling, PushEvent compare and commit enrichment, semantic embeds,
  `watch.json` deduplication state, handoff checks, and tests. `build-release`
  run `50390840584` passed fmt, clippy, tests, locked release build, checksum
  verification, and published the release.
- `v0.8.0` rollout: cancelled host run `50357589355` and dispatched `host.yml`
  run `50391135796`. It claimed lease epoch `32` at `21:22:43Z` and downloaded
  the `v0.8.0` release. With no `watch.json` present, it seeded 23 page-1 event
  IDs to `watch.json` (file SHA `0f7bf04f8d4ae238e3e0676f89c666e58933e02f`) and
  posted the `Repository watch connected` embed to channel
  `1582049124600119437` as message `1583595403733893204`. The connected embed
  was verified through the Discord API with matching author, fields, color, and
  footer. A live repository event embed has not yet been observed.
- Deployment checklist:
  - [x] Validate through Actions and publish `v0.6.0`.
  - [x] Activate `v0.6.0` on the host chain; lease and seeded `state` branch
    confirmed.
  - [x] Invite bot application `1539186310416310342` to guild
    `1579125540697149615`.
  - [x] Confirm Message Content intent is enabled (READY and command
    registration succeeded).
  - [x] Grant required permissions in channels where anti-ping should operate.
  - [x] Validate through Actions and publish `v0.7.0`.
  - [x] Activate `v0.7.0` on the host chain; lease epoch `17` confirmed.
  - [x] Confirm guild-level `Moderate Members` and `ping-log` channel access;
    test send returned HTTP 200 and was deleted.
  - [x] Validate through Actions and publish `v0.7.1`.
  - [x] Activate `v0.7.1` on the host chain; lease epoch `18` confirmed.
  - [x] Validate through Actions and publish `v0.7.2`.
  - [x] Activate `v0.7.2` on the host chain; lease epoch `19` confirmed.
  - [ ] Verify `/antiping status`, add/remove, timed/permanent disable,
    re-enable, message deletion/warning, and persistence across restart.
  - [x] Move bot role `eve` above all roles it must moderate; live positions
    are bot `4` and tested offender `3`.
  - [x] After the role move, verify a live timeout is applied and escalated;
    the `06:17:13Z` timeout was applied until `07:17:13Z`.
  - [x] Verify the history-reset action-log embed; it posted at `07:29:18Z`
    with the 1-hour clean-window fields.
  - [ ] Verify management and protection-restore action-log embeds; the guard
    embed is verified.
  - [ ] Verify the 1-minute first-offense timeout after the role move.
  - [x] Verify 1-hour escalation and 1-hour history reset.
  - [x] Validate through Actions and publish `v0.8.0`.
  - [x] Activate `v0.8.0` on the host chain; lease epoch `32` confirmed.
  - [x] Verify seeded `watch.json` and the `Repository watch connected` embed
    (message `1583595403733893204`).
  - [ ] Verify a live repository event embed.
