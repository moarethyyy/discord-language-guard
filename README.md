# Discord Language Guard

A Rust Discord bot built on Serenity and hosted entirely by GitHub Actions. The
current feature set is anti-ping protection for one Discord guild:

- Messages from non-exempt members that mention an active protected user are
  deleted.
- The author receives a warning embed that is deleted after 10 seconds.
- The protected list and per-user enable/disable state are managed with the
  guild-scoped `/antiping` command.
- State is persisted in a dedicated `state` git branch, separate from the lease
  stored in the prerelease tagged `state`.

## Repository layout

- `src/main.rs` - binary entry point and tracing setup.
- `src/antiping.rs` - anti-ping state, commands, message guard, and tests.
- `src/bot.rs` - Discord client, event handlers, activation, expiry, handoff.
- `src/host.rs` - lease, activation, handoff, deadline, and shutdown lifecycle.
- `src/config.rs` - environment parsing.
- `src/github.rs` - lease release, state branch persistence, successor dispatch.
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

Recommended channel permissions: View Channels, Send Messages, Manage Messages,
Embed Links, Read Message History. `Manage Messages` is required to delete other
members' messages and expired warning messages.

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

Warning embed:

- Title: `Ping blocked`
- Description: `Pinging admins and key staff members is not allowed. Your message was deleted.`
- Color: `#ED4245` (`0xED4245`)

Detection uses Discord's `message.mentions` list; replying to a protected user's
message without mentioning them is not blocked.

## State

### Anti-ping state branch

Protected-user state lives in the `state` branch at `state.json`:

```json
{
  "version": 1,
  "protected_users": {
    "1004345494337753160": {
      "enabled": true,
      "disabled_until": null
    }
  }
}
```

- `disabled_until` is either `null` or a UTC Unix timestamp in seconds.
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
starts the expiry task. Before its handoff deadline the active host dispatches a
successor, waits for it to become ready, disables local handlers, flushes state,
and transfers the lease. The successor activates and the old process exits.

The host process shares a sliding 60-minute, in-memory cap of 300 GitHub
API-equivalent calls across lease operations, anti-ping state reads/writes, and
`gh` subprocesses.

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

- The target guild, managers, and seed list are compile-time constants.
- Anti-ping state requires repository contents write access from `GITHUB_TOKEN`.
- There is a brief handoff interval where the old host has stopped handling
  events but the successor has not finished activating.
- Warning auto-deletion tasks are in-memory; a process restart during the
  10-second warning lifetime can leave the warning in place.
- Logs contain lifecycle events and error details, not message content or
  tokens. Discord user IDs are rendered in command responses only.
- There is no LICENSE file in this repository.
