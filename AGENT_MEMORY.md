# Agent Memory

Project: Discord Language Guard, a Serenity-based Rust bot hosted by GitHub
Actions. The legacy name is retained for package, workflow, and repository
compatibility. The active features are anti-ping protection, member welcome
banners, and repository activity notifications for one guild; the old language
detector and moderation commands were intentionally removed.

## Architecture

### Modules

- `src/main.rs`: initializes tracing and a multi-thread Tokio runtime, runs
  `host::run()`, exits non-zero on fatal startup errors.
- `src/config.rs`: parses `DISCORD_TOKEN`, `REPO_WATCH_WEBHOOK_URL`,
  `WELCOME_CHANNEL_ID` (default `1579488866254069914`), and host environment;
  `GH_TOKEN` falls back to `GITHUB_TOKEN` when unset or empty.
- `src/github.rs`: GitHub API client for the lease release, state branch
  persistence, conditional repository Activity and snapshot requests, branch
  listing and commit comparisons, and successor workflow dispatch. `ApiLimiter`
  enforces 300 non-304 outbound GitHub API calls per sliding hour in memory.
- `src/state.rs`: lease schema stored in the body of the prerelease tagged
  `state` (`epoch`, `active_run_id`, `ready_run_id`, `connected_at`, `error`).
- `src/bot.rs`: Serenity client/runtime. Intents are `GUILD_MEMBERS |
  GUILD_MESSAGES | MESSAGE_CONTENT`. Runtime holds `StateStore` and the shared
  `Arc<Http>`; activation loads state, sets active, and starts handoff,
  maintenance, and repository watch tasks. Message, interaction, and
  guild-member-addition handlers only run while active.
- `src/host.rs`: workflow-facing lifecycle: wait for Discord readiness, claim or
  become passive successor in the lease, activate, wait for shutdown/signal/hard
  deadline/handoff completion, shut down. Shutdown flushes anti-ping state with a
  10-second timeout when this process was active. Disallowed gateway intents
  (for example a disabled privileged intent) log `gateway_disallowed_intents`,
  write that lease error, and exit with code 3.
- `src/antiping.rs`: constants, state schema and mutations, `StateStore`,
  command definitions and handlers, autocomplete, status formatting, message
  guard, timeout escalation, violation-history maintenance, action-log embeds,
  warning embed, and unit tests.
- `src/repo_watch.rs`: repository Activity polling, direct release/tag/pull/issue
  snapshot polling, version 2 `watch.json` state, event and commit embed
  builders, webhook JSON/multipart delivery, retry handling, and unit tests.
- `src/diff_image.rs`: commit-sheet preparation, syntax tokenizer, HTML/CSS
  document, bundled-font data URIs, headless Chrome screenshot runner, PNG
  signature/dimension validation, temp-workspace cleanup, and tests. Input
  needs `stats` or a nonempty `files` list; otherwise it returns no image.
- `src/welcome.rs`: member join handling, avatar and guild-name lookup,
  welcome-banner HTML/CSS document, bundled-font data URIs, headless Chrome
  screenshot runner, PNG validation, fallback embed delivery, dedupe, and tests.

### Host and lease lifecycle

- `.github/workflows/host.yml` is manually dispatched and runs the host binary
  after downloading the newest non-prerelease release and verifying its SHA-256.
- Active host periodically dispatches a successor. The successor marks
  `ready_run_id`, waits until `active_run_id` points to itself, then activates.
- Before lease transfer the active host sets its local `active` flag false,
  flushes anti-ping state, increments the lease epoch, and assigns
  `active_run_id` to the successor. Messages and interactions are ignored during
  local deactivation.
- The repository watcher polls Activity every 5 seconds (POLL_INTERVAL), runs
  direct snapshot polls on every second eligible tick (about 10 seconds), and
  stops mid-batch when `running` or `active` becomes false. It saves each sent
  event key immediately and flushes dirty state before network work on the next
  tick.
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
  maintenance task. The watcher uses a 5-second interval with an immediate first
  tick, exits when `running` is false, skips polling while `active` is false, and
  loads state lazily on the first eligible tick.
- If `dirty` is set, the tick saves pending state before any network work. The
  first load with missing, invalid, or legacy version 1 `watch.json` sets
  `initialized = false` and seeds on the next eligible step.
- Tick order: poll Activity, then on every second eligible tick
  (`tick.is_multiple_of(SNAPSHOT_POLL_EVERY)`) poll releases, tags, pull
  requests, and issues in that order. The direct loop breaks when the watcher
  becomes inactive.
- `WatchState` version 2 stores `seen_keys: VecDeque<String>` capped at
  `SEEN_LIMIT = 2000`, plus `releases: BTreeMap<String, ReleaseTrack>`,
  `tags: BTreeMap<String, String>`, `pulls: BTreeMap<String, PullTrack>`,
  `issues: BTreeMap<String, IssueTrack>`, and `etags: BTreeMap<String, String>`.
- `ReleaseTrack` stores `sig`, `tag`, `name`, and `prerelease`. `PullTrack`
  stores `sig`, `state`, `merged`, and `draft`. `IssueTrack` stores `sig`,
  `title`, `state`, `author`, and `labels`.
- `WatchState::from_json` treats `version: 1` as `LoadedWatchState::Legacy`,
  parses `version: 2` and trims keys to the cap, and rejects other versions.
  Legacy, invalid, or missing state starts a baseline seed instead of replaying
  backlog or failing startup.
- Seeding fetches the newest 100 Activity entries plus one direct snapshot of
  each list. It records `activity:<id>` keys, direct tracks and tags, and ETags,
  saves version 2 state, and marks initialized. Seeding posts no connected or
  startup message.
- Activity polling uses a conditional `GET /activity?per_page=100&direction=desc&time_period=week`
  with the saved `activity` ETag. `304 Not Modified` returns no body and costs no
  local limiter slot. GitHub's Activity endpoint uses cursor `after` pagination
  and ignores a numeric `page` parameter, so the watcher deliberately inspects
  only the newest 100 entries. A changed response sorts items by timestamp
  ascending, processes unseen items in order, and saves the new ETag only after
  all items complete.
- Activity handling:
  - `push`: `compare_all(before, after)` emits one commit embed per
    `commit:<sha>`. Missing/zero `before`, same/missing head, or a
    `None` comparison falls back to the head commit. Comparison entries without
    `stats` fetch full commit details for up to `MAX_COMMIT_DETAIL_FETCHES = 20`
    commits per push/branch batch; detail errors log
    `repo_watch_commit_detail_failed` and fall back to the comparison entry.
  - `force_push`: sends a keyed force-push summary embed, then emits every
    comparison commit individually.
  - `branch_creation`: sends the branch-created embed, lists up to 10 pages of
    branches, compares every other branch head to the new head with `per_page=1`
    and picks the smallest positive `ahead_by` as the nearest base, then emits
    every commit from the full comparison.
  - `branch_deletion`: sends a branch-deleted embed.
  - `pr_merge` and `merge_queue_merge`: acknowledged without a duplicate embed
    because the pull snapshot emits the merge.
  - Unknown non-empty activity types use a keyed generic `Repository activity`
    embed.
- `compare_all` pages comparisons with `per_page=100` up to 10 pages, stopping
  at `total_commits` or a short page. `commit_post` requires a commit SHA and
  builds a commit embed: a linked `<branch>: <first message line>` title
  (capped at 256 chars), the commit author login or git name (capped at 100
  chars) as embed author with profile link and avatar when available, and a
  linked short-SHA `COMMIT` field. Commit body text is not posted separately.
- Commit detail fetching is needed when `stats` is missing or `files` is
  missing/empty, capped at 20 lookups per push or branch batch. Every commit
  then attempts a PNG sheet: the clean first message line (branch prefix
  stripped), repository, branch, short SHA, author, totals, up to 4 largest
  files, and capped syntax-highlighted patch rows in a landscape two-column
  layout. Sheets bundle Atkinson Hyperlegible Next/Mono fonts and are
  captured by headless Chrome/Chromium at 2048x1152 logical size and 2x scale
  (4096x2304 PNG). When capture succeeds, the PNG is uploaded as a multipart
  `files[0]` attachment and shown inside the embed as
  `image.url = "attachment://diff-<sha>.png"` with a matching `attachments`
  entry; plain `content` and `SUPPRESS_EMBEDS` are not sent. Old textual
  `FILES`, `DIFF`, and `CHANGED FILES` embed fields and their helpers are
  removed. Detail failure logs `repo_watch_commit_detail_failed`; render failure
  logs `repo_watch_commit_image_failed`; a missing unsupported input or
  unavailable browser logs `repo_watch_commit_image_unavailable`. The commit
  embed still posts without an image (or without a sheet for comparison
  payloads) instead of failing the feed.
- Direct snapshot polling fetches page 1 conditionally with the source ETag. A
  `304` skips the source. If page 1 is full (100 entries), pages 2 through 10 are
  fetched unconditionally and combined. The page-1 ETag and full snapshot update
  are committed only after all derived events are sent.
- Direct diff handling:
  - Releases iterate oldest-to-newest (`.iter().rev()`): new ID emits
    `published`, changed `sig` emits `updated`, and IDs missing from the new
    snapshot emit `deleted` from the previous track. Draft releases are omitted
    from tracks and never baselined.
  - Tags map name to commit SHA: new emits `created`, changed SHA emits `updated`
    with old and new short SHAs, and absence emits `deleted`.
  - Pull requests track `state`, `merged`, and `draft`: new merged emits
    `merged` (merged wins over closed), new closed emits `closed`, other new
    entries emit `opened`; changes emit `merged`, `reopened`, `closed`,
    `converted to draft`, `ready for review`, or `updated`. Absence is dropped
    silently without a deletion embed.
  - Issues skip entries containing `pull_request`: new closed emits `closed`,
    other new entries emit `opened`; changes emit `reopened`, `closed`, or
    `updated`; absence emits `deleted` from the previous track.
- `send_keyed` no-ops when the key is already seen, refuses to send while
  inactive, builds a JSON embed payload for non-commit events, and delegates to
  `send_keyed_payload` with no image. `send_keyed_commit` builds a commit embed
  payload, adding `image.url = "attachment://<filename>"` and an `attachments`
  entry when `CommitImage` exists, then passes it and the image to the same
  delivery path. It logs `repo_watch_event_posted`, then creates a public
  thread named `comments` from the returned webhook message and logs
  `repo_watch_thread_created` or `repo_watch_thread_create_failed`. Thread
  failure is non-fatal: the key is still recorded and saved so the message is
  not duplicated. A failed webhook send or failed key save leaves the key absent
  from persisted state so the next changed poll retries it.
- `process_actions` stops mid-batch when `send_keyed` returns inactive. In that
  case the snapshot and ETag are not updated, but already-sent keys remain
  persisted. During the next poll the new response recomputes events and skips
  the sent keys.
- Snapshot/ETag save failures set `dirty = true`; the top of the next tick
  retries the save before fetching. `PutStateResult::Updated { sha }` updates
  `watch_sha`. `Conflict` re-reads remote state, uses the remote version 2 state
  as the merge base, appends local-only `seen_keys`, trims, and retries up to
  `WATCH_STATE_RETRIES` times with exponential backoff. Snapshots and ETags keep
  the remote values after a conflict.
- Activity `pr_merge` and `merge_queue_merge` entries are intentionally skipped;
  the direct pull snapshot owns pull-request state.
- Embed base: non-commit embeds use the repository as author with repository
  URL and owner avatar icon, no thumbnail, no footer, no timestamp, and mentions
  disabled. Commit embeds override the author with the commit author (profile
  URL and avatar when available) and include one linked short-SHA `COMMIT`
  field. Colors are semantic: code `0x3B82F6`, create `0x57F287`, delete
  `0xED4245`, merge `0xFAA61A`, release `0xEB459E`, generic `0x95A5A6`.
- Commit embeds use linked `<branch>: <first commit-message line>` titles
  (capped at 256 chars), commit author names capped at 100 chars, and no
  description or commit body. When a PNG sheet is available, the embed carries
  `image.url = "attachment://diff-<sha>.png"`; the payload includes a matching
  `attachments` entry and the PNG bytes are uploaded as multipart `files[0]`.
  Commit payloads have no plain `content` and never set `flags` or
  `SUPPRESS_EMBEDS`. Release embeds have `TAG`, `TARGET`, `AUTHOR`, and up to
  three linked `ASSETS` with sizes; tag embeds have `TAG` and linked `COMMIT`;
  pull embeds have body preview (300 chars), `FROM`, `INTO`, `CHANGES`,
  `AUTHOR`, `MERGE COMMIT`; issue embeds have body preview (300 chars),
  `AUTHOR`, `STATE`, `COMMENTS` when nonzero, and up to five sorted `LABELS`.
  Branch embeds show `HEAD`/`LAST COMMIT` for valid SHAs; force-push embeds show
  `BEFORE`/`AFTER`. Seeding posts no message. No repository embed has footer,
  timestamp, thumbnail, `ACTOR`, `COMMITS`, or `LATEST COMMITS` fields.
- Repository feed sends go to the ready-made incoming webhook URL in
  `REPO_WATCH_WEBHOOK_URL` with `allowed_mentions: {"parse": []}` and
  `wait=true`; the bot does not list, create, or modify webhooks. Non-commit
  embeds post JSON. Commit embeds post JSON when no sheet is available, or
  multipart form data with `payload_json` containing the embed plus
  `attachments: [{"id": 0, "filename": "<png>"}]` and `files[0]` carrying the
  PNG bytes (`image/png`) when rendered. No payload sets `flags`. Webhook errors
  redact the URL via `reqwest::Error::without_url`. The `wait=true` response
  supplies the message and channel IDs, and the bot calls Serenity's
  `Http::create_thread_from_message` with `{"name":"comments"}` to start a
  public thread. If the response cannot be parsed or lacks IDs, the thread is
  skipped and the event is still considered delivered to avoid duplicate
  webhook posts.
- Display limits: embed title 256 chars via `truncate`, commit author name 100
  chars, release body 600 chars, commit body 500 chars, PR/issue body previews
  300 chars, release assets 3 shown.
  Rendered commit sheets are fixed 2048x1152 logical at 2x scale, show at most
  4 largest files, and cap rows per card: 34 for one file or each of two/
  three-file layouts, 15 for grid cells (four-file 2x2, two right-hand cells of
  a three-file layout). Rows are round-robin within those capacities; the
  largest patch takes the tall slot in a three-file sheet. Per-file footers
  report exact shown/total diff lines plus hidden hunks or notes, and the sheet
  footer reports `Top N of M files shown`. Code lines are limited to 100 chars
  including the ellipsis; hunk and metadata lines to 110 chars, also including
  the ellipsis. Titles clamp to two clean lines. Confirm message first line is
  the title. Mentions are disabled on every message.
- Logs include event names, counts, keys, sources, and errors; they omit message
  content and tokens.
- Repository watch embeds use a calm utility-feed visual direction
  (ENERGY 1 / RHYTHM 1 / MOTION 1): one semantic accent per post, real GitHub
  author icons and links, and no decorative motion. The rendered commit sheet is
  the intentional image exception: warm paper/ink palette, Atkinson Hyperlegible
  fonts, monospace code, restrained status colors, and no gradients, glows,
  pills, uppercase tracking, or fake terminal chrome.

### Welcome runtime

- `EventHandler::guild_member_addition` fires only while `active` is true, only
  for target guild `1579125540697149615`, and ignores bot accounts.
- Duplicate joins are suppressed by an in-memory 10-minute per-user reservation;
  welcome state is not persisted.
- Display name is the member's guild nickname, then global display name, then
  username, normalized/truncated to 48 characters. Server name is fetched with
  `Http::get_guild`, normalized/truncated to 80 characters, and remembered as a
  fallback for later fetch failures (`our server` if never fetched).
- Avatar comes from the joining member's own profile picture via `Member::face()`
  (member avatar, then global user avatar, then default avatar; never the guild
  icon). It is downloaded server-side as PNG/JPEG/WEBP/GIF up to 4 MB with a
  10-second timeout, then embedded as an HTML data URI. Failures render an
  initials medallion instead of failing the welcome.
- Banner rendering builds a 1200x400 logical HTML/CSS stage and captures it at
  2x device scale with headless Chrome/Chromium (`CHROME_BIN`, then
  `google-chrome`, `google-chrome-stable`, `chromium`, `chromium-browser`) to a
  2400x800 PNG. Chrome is invoked with the same sandbox/network-off flags as
  commit sheets; temp workspaces are removed on drop. Missing Chrome or render
  failure logs and falls back to a plain text welcome with no embed.
- Layout matches the reference template exactly with no extra background
  effects (no glow, streaks, sparkles, vignette, or avatar filters). Palette:
  flat background `#121016`, cream `#EFE8D8`, rose accent `#d58a78`, dark
  panel `#2D2935`. Left clipped diagonal panel contains the member's avatar;
  right side contains `Welcome in,` badge, Anton display name with rose offset
  shadow, skewed rose underline, and `Pull up a seat in <guild name>` footer in Poppins.
  Bundled Vazirmatn supplies Persian/Arabic fallback and RTL headline styling.
  Inline JS shrinks/wraps long names and shrinks/ellipsizes long guild names.
- User/server strings are HTML-escaped before insertion; HTML uses a restrictive
  CSP allowing only inline style/script and data fonts/images. Eager font data
  URIs are cached in a `OnceLock`.
- Delivery posts to `WELCOME_CHANNEL_ID` (default `1579488866254069914`) as a
  plain message (no embed) with content `<@id> Welcome in!`, the PNG attached as
  `welcome.png`, and `allowed_mentions.users = [id]`. Fallback content is
  `<@id> Welcome in, <name>! Pull up a seat in <server>.` with no attachment and
  no embed.
- Logs include `welcome_sent` (channel id, rendered flag),
  `welcome_renderer_unavailable`, `welcome_render_failed`,
  `welcome_avatar_unavailable`, `welcome_guild_fetch_failed`, and
  `welcome_send_failed`; they omit member names, user IDs, avatars, and tokens.
- Welcome tests cover normalization/truncation, HTML escaping, RTL detection,
  initials, faithful reference layout assertions (no extra effects), PNG header
  validation, and an ignored Chrome render smoke test (`WELCOME_PREVIEW_PATH`
  optionally writes the PNG).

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
  than overwriting. Invalid, legacy version 1, or unsupported `watch.json` is
  logged and replaced by a fresh version 2 seed.
- The `state` branch is separate from the prerelease/tag also named `state`. The
  release body stores the lease and must remain a prerelease and not latest.
  Never commit `watch.json` to `main`.

## Constants and data

- Target guild: `1579125540697149615`.
- Action-log channel: `1582586619280494632`.
- Welcome channel: `1579488866254069914`, overridable with `WELCOME_CHANNEL_ID`;
  the bot needs View Channels, Send Messages, Embed Links, and Attach Files
  there.
- Welcome banner: 2400x800 PNG (1200x400 logical at 2x), fixed flat palette
  `#121016`/`#EFE8D8`/`#d58a78`/`#2D2935` (no extra effects), plain message
  attachment (no embed); dedupe window 10 minutes; avatar fetch limit 4 MB and
  timeout 10 seconds; display name limit 48 chars; server name limit 80 chars;
  attachment name `welcome.png`.
- Welcome fonts: Anton (display), Poppins Regular/SemiBold/ExtraBoldItalic
  (badge/footer), Vazirmatn Variable (Persian/Arabic fallback), all OFL in
  `assets/fonts/`.
- Repository feed channel: `1584123491463200869`.
- Repository feed webhook: `1584124073397583873`, named `GitHub` with the
  previous Octocat avatar.
- Repository feed thread name: `comments`.
- Repository feed permissions: the bot needs `Create Public Threads` in channel
  `1584123491463200869` to attach `comments` threads to webhook messages.
- Watched repository: `Morethy/gtasa_android_poarthy`.
- Repository feed Activity interval: 5 seconds, newest 100 entries per changed
  poll (no cursor pagination).
- Repository feed direct snapshot interval: every second eligible tick, about 10
  seconds. Lists use 100 entries per page, up to 10 pages; extra pages are fetched
  only when page 1 is full and changed.
- Repository watch state: `watch.json` version `2`, at most 2,000 seen keys.
- Repository feed comparisons: 100 commits per page, up to 10 pages; branch
  creation lists up to 10 pages of branches and probes other heads with
  `per_page=1`.
- Repository feed display limits: 256-char title, 600-char release body,
  500-char commit body, 300-char PR/issue body preview, 3 release assets, 20
  commit detail lookups per batch. Commit sheets: 2048x1152 logical at 2x scale
  (4096x2304 PNG), 4 largest files, 34-row tall capacity or 15-row cell
  capacity, 100 code chars per line including ellipsis, 2-line title, exact
  omitted line/hunk/note/file footer counts.
- Repository feed colors: code `0x3B82F6`, create `0x57F287`, delete `0xED4245`,
  merge `0xFAA61A`, release `0xEB459E`, generic `0x95A5A6`.
- Repository feed embeds have no footer, timestamp, or thumbnail and no
  `ACTOR`, `COMMITS`, or `LATEST COMMITS` fields; commit embeds use the commit
  author, a linked `COMMIT` field, and an inline `attachment://` PNG sheet,
  fetch details for up to 20 commits per push/branch batch when stats or files
  are missing, and fall back to an embed without a sheet when rendering fails.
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
- `ApiLimiter`: 300 non-304 calls per sliding 3600 seconds; conditional `304`
  responses are free locally.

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

- `version` must be 2. Version 1 is recognized as legacy state and starts a fresh
  baseline seed after logging. Unsupported or invalid JSON also starts a fresh
  seed.
- Seeding records Activity IDs as `activity:<id>`, fills direct snapshots and
  tag maps, and stores one ETag per source, then saves and marks initialized. It
  never replays existing entries as backlog and posts no startup message.
- `seen_keys` is a deque of event keys. `remember_key` ignores duplicates,
  appends new keys, and trims the oldest beyond 2,000.
- Key formats include `activity:<id>`, `commit:<sha>`,
  `force-push:<activity_id>`, `branch-created:<activity_id>`,
  `branch-deleted:<activity_id>`, `activity-type:<id>:<type>`,
  `release:<id>:<action>:<sig>`, `tag:<name>:<action>:<sha>`,
  `pull:<number>:<action>:<sig>`, and `issue:<number>:<action>:<sig>`.
- Release drafts are omitted from `releases`, so publishing a previously
  drafted release produces a `published` event. Release signatures cover tag,
  name, body, prerelease flag, publish timestamp, and URL, not assets or
  `updated_at`.
- Pull signatures cover title, state, merged/draft flags, head and base refs,
  head SHA, merge commit SHA, URL, and author. Issue signatures cover title,
  state, state reason, labels, body, URL, and author.
- On conflict, remote version 2 state is the merge base and local-only
  `seen_keys` are appended, then trimmed. The merged state replaces local state,
  and snapshots and ETags remain the remote values.
- `dirty` tracks unsaved local changes. A successful save clears it. Any save
  error leaves it set, so the next tick retries persistence before network work.
- `send_keyed` saves each event key after a successful Discord send. Direct
  snapshot and ETag updates are saved only after every action for that response
  completes. An inactive break leaves the snapshot untouched for retry.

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
  token values. `host.yml` supplies `DISCORD_TOKEN`,
  `REPO_WATCH_WEBHOOK_URL`, `WELCOME_CHANNEL_ID` (default
  `1579488866254069914`), `GH_TOKEN`, and `GITHUB_TOKEN`.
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
  Contents API state encoding and sheet font data URIs. `reqwest` enables
  `json`, `multipart`, and `rustls`; multipart adds `futures-util` and
  `mime_guess` to the locked reqwest dependency graph.
- Commit sheets include `assets/fonts/AtkinsonHyperlegibleNext.ttf` and
  `AtkinsonHyperlegibleMono.ttf` (with their OFL license files) at compile time
  and require headless Chrome/Chromium at runtime (`CHROME_BIN` first, then
  `google-chrome`, `google-chrome-stable`, `chromium`, or `chromium-browser`).
  The `ubuntu-24.04` host workflow provides Chrome; unavailable browsers fall
  back to commit embeds without a sheet.
- Welcome banners include `assets/fonts/Anton-Regular.ttf`,
  `Poppins-Regular.ttf`, `Poppins-SemiBold.ttf`,
  `Poppins-ExtraBoldItalic.ttf`, and `Vazirmatn-Variable.ttf` with their OFL
  license files at compile time and use the same headless Chrome/Chromium
  lookup; unavailable browsers fall back to a plain text welcome (no embed).
  `GUILD_MEMBERS` (Server Members Intent) must be enabled in the
  Discord Developer Portal before deploying a host that includes welcome
  support.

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
- `v0.8.1` (released from commit `2047981`): replaced the 60-second
  `/events` poller with 5-second conditional Activity polling and about
  10-second direct release/tag/pull/issue snapshots. Added version 2
  `watch.json` with per-event keys, snapshots, and ETags; legacy v1 state seeds
  a fresh baseline. Every commit and direct event is posted individually with no
  footer, timestamp, `ACTOR`, `COMMITS`, or `LATEST COMMITS` fields. `build-release`
  run `50445162111` passed fmt, clippy, tests, locked release build, checksum
  verification, and published the release.
- `v0.8.1` rollout: cancelled host run `50433250353` (lease epoch `33`) and
  dispatched `host.yml` run `50445320966`. It claimed lease epoch `34` at
  `04:49:01Z` and migrated `watch.json` to version 2 at state branch head
  `cb113f38d319313fe8d7135eaa903515748027ca`: 54 Activity keys, 4 releases, 4
  tags, no pull or issue snapshots, and 5 ETags. The footerless connected embed
  posted to channel `1582049124600119437` at `04:49:05Z` as message
  `1583707725362364498`; Discord API inspection confirmed fields `REPOSITORY`,
  `CHANNEL`, `STATUS`, repository author, and no footer or embed timestamp. A
  live event from the new watcher is still pending until the repository changes.
- `v0.8.2` (released from commit `2e252b0`): removed the automatic
  `Repository watch connected` seed embed, its builder, and its test. Seeding
  now persists baseline state silently. `build-release` run `50447552761`
  passed fmt, clippy, tests, locked release build, checksum verification, and
  published the release.
- `v0.8.2` cleanup and rollout: deleted v0.8.1 connected message
  `1583707725362364498` through the Discord API and verified it returns `404`.
  Sent a one-time sample commit embed as message `1583713535433777153` at
  `05:12:10Z` from latest push Activity `55409286450`, commit
  `db1948c65aaa997d6902f9ae0a83a1d9add32022` on `launcher-ui-refactor`, with
  `BRANCH` field and no footer/timestamp. The temporary sender script was
  deleted and not committed. Cancelled host run `50445320966` and dispatched
  `host.yml` run `50447696089`, which claimed lease epoch `35` at `05:14:20Z`.
  Channel inspection confirmed the sample remains and v0.8.2 sent no startup
  embed.
- `v0.8.3` (released from commit `2121685`): repository feed embeds removed
  thumbnails, use `<branch>: <first message line>` commit titles and the commit
  author as embed author, and send through the ready-made `GitHub` webhook.
  `send_embed` builds the `wait=true` URL without a missing reqwest feature,
  parses the returned message and channel IDs, and calls
  `Http::create_thread_from_message` to start a public `comments` thread.
  Thread creation failure is logged without blocking key persistence so a
  webhook message is not duplicated. `build-release` run `50500479305` passed
  fmt, clippy, tests, locked release build, checksum verification, and published
  the release.
- `v0.8.3` rollout and example: cancelled host run `50476863337` (lease epoch
  `36`) and dispatched `host.yml` run `50500698481`, which claimed lease epoch
  `37` at `14:46:04Z` with no lease error. Posted example webhook message
  `1583858403351068793` as `GitHub` with title `main: Release 26.1.2`, author
  `moarthy2`, no thumbnail, fields, footer, or timestamp. It has no thread yet
  because the bot still lacks `Create Public Threads` in
  `1582049124600119437`.
- `v0.8.3` thread blocker: the bot role `eve` (`1582376322024603752`)
  now grants `Create Public Threads`, but channel `1582049124600119437` still
  explicitly denies `Create Public Threads` in its `@everyone` overwrite and
  only allows `Send Messages` in the bot member overwrite. Attempting to
  create a `comments` thread from message `1583879869023129752` returned `403`
  `Missing Access` (`50001`). Allow `Create Public Threads` in a channel
  overwrite for the bot or remove the `@everyone` deny before automatic threads
  can be verified.
- Commit-sheet example webhook message `1583879869023129752` posted at
  `2026-12-19T16:13:07Z` as `GitHub` with title `main: Release 26.1.2`,
  author `moarthy2`, only the `COMMIT` field, and `diff-3f8185e.png`
  (`2400x3400`, showing `4 files changed`, `+18`, `-38`). No thread was created
  because of the channel overwrite denial above.
- `v0.8.4` (released from commit `703c43f`): commit posts are plain webhook
  `content` messages without an embed, sending the rendered PNG only as a direct
  multipart `files[0]` attachment and setting `flags: 4` (`SUPPRESS_EMBEDS`) to
  prevent Discord link-preview embeds; non-commit event embeds remain unchanged.
  Commit sheets are fixed landscape `2048x1152` logical (`4096x2304` PNG at 2x)
  with two-column layouts, capped rows (`34` tall slot / `15` grid cell),
  round-robin allocation within capacities, exact line/hunk/note/file footers,
  and ellipsis included in line limits (`100` code, `110` hunk/meta). The first
  `build-release` run `50513988683` failed clippy (`explicit_counter_loop` in
  `starts_with_chars`); after the counter-loop fix, run `50514192104` passed
  fmt, clippy, tests, locked release build, checksum verification, and published
  the release at `2026-12-19T16:59:22Z`.
- `v0.8.4` rollout: cancelled host run `50500698481` (lease epoch `37`) and
  dispatched `host.yml` run `50514475895`, which claimed lease epoch `38` at
  `2026-12-19T17:00:58Z` with `connected_at` recorded and the release download
  and checksum verification step green.
- Refreshed plain-message webhook example `1583888829469827194` posted at
  `2026-12-19T16:48:44Z` (`GitHub` webhook, channel `1582049124600119437`) with
  `flags: 4` (`SUPPRESS_EMBEDS`). Content is
  `**[main: Release 26.1.2](commit-url)**` followed by
  `[moarthy2](profile-url) · [3f8185e](commit-url)`; `embeds` is empty and
  `files[0]` is `diff-3f8185e.png` (`image/png`, `532170` bytes,
  `4096x2304`). The earlier plain example `1583887660689133699` (sent without
  the flag and therefore showing a link-preview embed) was deleted. Attempting
  the automatic `comments` thread still returns `403 Missing Access` (`50001`)
  because of the channel overwrite denial.
- `v0.8.5` (released from commit `4bc46d6`): commit posts restored to embeds.
  Each commit embed uses linked `<branch>: <first message line>` title, commit
  author (profile URL and avatar when available), a linked short-SHA `COMMIT`
  field, no description/body, and the landscape PNG displayed inside the embed
  via `image.url = attachment://diff-<sha>.png` with matching `attachments`
  metadata; plain `content` and `SUPPRESS_EMBEDS` are gone. If rendering is
  unavailable the embed posts without an image. `build-release` run
  `50519778460` passed fmt, clippy, tests, locked release build, checksum
  verification, and published the release at `2026-12-19T17:52:27Z`.
- `v0.8.5` rollout and example: cancelled host run `50514475895` (lease epoch
  `38`) and dispatched `host.yml` run `50519962486`, which claimed lease epoch
  `39` at `2026-12-19T17:53:23Z`. Posted webhook example message
  `1583904399967912006` at `2026-12-19T17:50:36Z` as `GitHub` with title
  `main: Release 26.1.2`, author `moarthy2`, only the `COMMIT` field, inline
  image `diff-3f8185e.png` (`4096x2304`, `532170` bytes), empty content, and
  `flags: 0`. No thread was created because of the channel overwrite denial
  above.
- Feed channel migration: the previous feed channel was deleted, so the feed
  moved to channel `1584123491463200869` with webhook `1584124073397583873`.
  The webhook was set to the `GitHub` name and the previous Octocat avatar, and
  `REPO_WATCH_WEBHOOK_URL` was updated. Verification message
  `1584126289034477568` posted at `2026-12-20T08:32:18Z` with the landscape
  `diff-3f8185e.png` inside the embed (`4096x2304`, `flags: 0`, empty content);
  the bot successfully created the automatic `comments` thread (type `11`,
  parent channel `1584123491463200869`). Cancelled host run `50581362080`
  (lease epoch `41`) and dispatched `host.yml` run `50602410422`, which claimed
  lease epoch `42` at `2026-12-20T08:33:22Z`.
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
  - [x] Validate through Actions and publish `v0.8.1`.
  - [x] Activate `v0.8.1` on the host chain; lease epoch `34` and migrated
    version 2 `watch.json` confirmed.
  - [x] Verify the footerless `v0.8.1` connected embed (message
    `1583707725362364498`); fields and no footer/timestamp confirmed through the
    Discord API.
  - [x] Validate through Actions and publish `v0.8.2`.
  - [x] Activate `v0.8.2` on the host chain; lease epoch `35` confirmed and no
    startup embed was sent.
  - [x] Delete v0.8.1 connected message `1583707725362364498`; Discord API
    returns `404`.
  - [x] Send one-time sample commit embed message `1583713535433777153`;
    temporary sender script removed and not committed.
  - [ ] Verify a live repository event embed from the `v0.8.2` watcher.
  - [x] Validate through Actions and publish `v0.8.3`.
  - [x] Activate `v0.8.3` on the host chain; lease epoch `37` confirmed.
  - [x] Send example webhook message `1583858403351068793` with the `GitHub`
    webhook identity, commit author, branch title, and no thumbnail.
  - [x] Send rendered commit-sheet webhook example `1583879869023129752`
    with `diff-3f8185e.png`, only `COMMIT`, and the cleaned title/author.
  - [x] Validate the landscape/no-embed commit-sheet changes in CI and publish
    `v0.8.4` (`build-release` run `50514192104`; initial run `50513988683`
    failed clippy before the counter-loop fix).
  - [x] Send a refreshed plain-message commit example
    `1583888829469827194` with the direct landscape PNG
    `diff-3f8185e.png` (`4096x2304`), no embed, and `flags: 4` suppressing
    Discord's link-preview embed.
  - [x] Activate `v0.8.4` on the host chain; lease epoch `38` confirmed.
  - [x] Validate through Actions and publish `v0.8.5` (`build-release` run
    `50519778460`).
  - [x] Activate `v0.8.5` on the host chain; lease epoch `39` confirmed.
  - [x] Send embed-with-sheet example `1583904399967912006` with
    `diff-3f8185e.png` inside the embed image, `COMMIT` field, and no text
    content or flags.
  - [x] Set new feed webhook `1584124073397583873` name to `GitHub` and restore
    the previous Octocat avatar.
  - [x] Update `REPO_WATCH_WEBHOOK_URL` for new channel
    `1584123491463200869` and activate host run `50602410422`; lease epoch `42`
    confirmed.
  - [x] Verify commit embed `1584126289034477568` in the new channel and the
    automatic `comments` thread; both succeeded.
  - [ ] Enable **Server Members Intent** for application `1539186310416310342`
    in the Discord Developer Portal before starting a host with welcome support.
  - [ ] Validate and publish the welcome-banner release, deploy it on the host
    chain, and verify a real member join posts in channel `1579488866254069914`.
