# Agent Memory

Project: Discord Language Guard, a Serenity-based Rust bot hosted by GitHub
Actions. The legacy name is retained for package, workflow, and repository
compatibility. The active feature is anti-ping protection for one guild; the
old language detector and moderation commands were intentionally removed.

## Architecture

### Modules

- `src/main.rs`: initializes tracing and a multi-thread Tokio runtime, runs
  `host::run()`, exits non-zero on fatal startup errors.
- `src/config.rs`: parses `DISCORD_TOKEN` and host environment; `GH_TOKEN` falls
  back to `GITHUB_TOKEN` when unset or empty.
- `src/github.rs`: GitHub API client for the lease release, state branch
  persistence, status checks, and successor workflow dispatch. `ApiLimiter`
  enforces 300 outbound GitHub API calls per sliding hour in memory.
- `src/state.rs`: lease schema stored in the body of the prerelease tagged
  `state` (`epoch`, `active_run_id`, `ready_run_id`, `connected_at`, `error`).
- `src/bot.rs`: Serenity client/runtime. Intents are `GUILD_MESSAGES |
  MESSAGE_CONTENT`. Runtime holds `StateStore`; activation loads state, sets
  active, starts handoff and expiry tasks. Message and interaction handlers only
  run while active.
- `src/host.rs`: workflow-facing lifecycle: wait for Discord readiness, claim or
  become passive successor in the lease, activate, wait for shutdown/signal/hard
  deadline/handoff completion, shut down. Shutdown flushes anti-ping state with a
  10-second timeout when this process was active.
- `src/antiping.rs`: constants, state schema and mutations, `StateStore`,
  command definitions and handlers, autocomplete, status formatting, message
  guard, warning embed, expiry normalization, and unit tests.

### Host and lease lifecycle

- `.github/workflows/host.yml` is manually dispatched and runs the host binary
  after downloading the newest non-prerelease release and verifying its SHA-256.
- Active host periodically dispatches a successor. The successor marks
  `ready_run_id`, waits until `active_run_id` points to itself, then activates.
- Before lease transfer the active host sets its local `active` flag false,
  flushes anti-ping state, increments the lease epoch, and assigns
  `active_run_id` to the successor. Messages and interactions are ignored during
  local deactivation.
- `.github/workflows/watchdog.yml` checks activity every 15 minutes and
  dispatches `host.yml` only if no host run is active.
- `host.yml` retains legacy detector environment variables and inputs for
  deployment compatibility. `dry_run` is reserved and ignored by anti-ping
  behavior.

### Anti-ping runtime

- `StateStore` stores `BotState` in `std::sync::RwLock` for read-only message
  checks and a `tokio::sync::Mutex<()>` to serialize remote updates.
- Mutations are computed against freshly-read remote state, written to GitHub
  first, then applied locally. Conflicts (`404`, `409`, `422` on Contents API
  writes) retry up to five times with exponential backoff.
- `Runtime::activate` loads state before setting active, then spawns the expiry
  task (15-second interval, immediate first tick, skipped while inactive, exits
  when `running` is false).
- `StateStore::expire` checks local state for due entries, then persists through
  the same serialized update path. Timed disables become active again once
  `now >= disabled_until`.
- Handoff flush and active-shutdown flush compare local snapshot with remote and
  write only when needed, under the same mutation lock.
- Logs include event names, counts, and error details. They do not include
  message content or tokens; command responses use inline code for user IDs so
  responses never ping users.

### GitHub state branch

- Branch: `state` (orphan branch created through Git Data API blob/tree/commit/ref).
- Path: `state.json`.
- Read: resolve branch head through `GET /git/ref/heads/state`; fetch content
  through `GET /contents/state.json?ref=<head_sha>` to avoid ambiguity with the
  `state` prerelease tag.
- Create: if branch is absent, create blob, tree, commit, and ref. Ref creation
  `409`/`422` is treated as a race; callers re-read the resulting branch.
- Write: `PUT /contents/state.json` with `branch: "state"`, base64 content, and
  optional existing file `sha`.
- Missing branch/file triggers seed initialization on load. Existing state with
  invalid JSON or unsupported `version` fails startup rather than overwriting.
- The `state` branch is separate from the prerelease/tag also named `state`. The
  release body stores the lease and must remain a prerelease and not latest.

## Constants and data

- Target guild: `1579125540697149615`.
- List managers: `1242433299020906568`, `1509316121549996042`.
- Seed protected users (first initialization only): `1004345494337753160`,
  `1509316121549996042`, `1030421461770453002`, `1242433299020906568`.
- State schema version: `1`.
- Max temporary disable: `8760` hours (365 days).
- Warning embed: title `Ping blocked`; description `Pinging admins and key staff
  members is not allowed. Your message was deleted.`; color `0xED4245`.
- Warning lifetime: 10 seconds.
- Expiry poll interval: 15 seconds.
- State conflict retries: 5.
- `ApiLimiter`: 300 calls per sliding 3600 seconds.

## State semantics

```json
{
  "version": 1,
  "protected_users": {
    "<discord_user_id>": {
      "enabled": true,
      "disabled_until": null
    }
  }
}
```

- Map keys are Discord user IDs serialized as strings by Serenity's `UserId`.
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

## Commands and permissions

All responses are ephemeral and use `CreateAllowedMentions` with users, roles,
and everyone disabled. Valid commands defer ephemerally before GitHub state I/O;
malformed or unauthorized commands answer directly ephemerally.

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
2. Only after successful deletion, send the warning embed with mentions
   disabled.
3. Spawn a 10-second task to delete the warning; if deletion fails, log
   `antiping_warning_delete_failed`.
4. Deletion failure of the original aborts warning sending and logs
   `antiping_message_delete_failed`.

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
- Target guild onboarding: bot application `1539186310416310342` (`eve`) joined
  guild `1579125540697149615` (`GTA SA Ports`). The host was restarted and
  `host.yml` run `49542260131` claimed lease epoch 14. Successful READY with
  `MESSAGE_CONTENT` confirms the privileged intent is enabled. Guild command
  `antiping` (id `1582376969293537433`) is registered with all five
  subcommands.
- Permission audit: View Channels, Send Messages, Manage Messages, Embed Links,
  and Read Message History are present in the writable channels (`gtasa`,
  multiple language channels, `mr-beast-giveaway`). Announcement, release, and
  resource channels intentionally deny Send Messages.
- Deployment checklist:
  - [x] Validate through Actions and publish `v0.6.0`.
  - [x] Activate `v0.6.0` on the host chain; lease and seeded `state` branch
    confirmed.
  - [x] Invite bot application `1539186310416310342` to guild
    `1579125540697149615`.
  - [x] Confirm Message Content intent is enabled (READY and command
    registration succeeded).
  - [x] Grant required permissions in channels where anti-ping should operate.
  - [ ] Verify `/antiping status`, add/remove, timed/permanent disable,
    re-enable, message deletion/warning, and persistence across restart.
