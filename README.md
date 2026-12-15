# Discord Language Guard

A minimal Rust Discord bot skeleton. The process connects to Discord, stays
online with no gateway intents, and exposes no commands or message handlers. It
is a clean base for a new feature.

The bot is hosted entirely by GitHub Actions. A long-running workflow keeps the
process alive, a release asset supplies the binary, and a lease release prevents
duplicate active hosts. A watchdog dispatches a fresh host if the chain stops.

## Repository layout

- `src/main.rs` - binary entry point.
- `src/bot.rs` - minimal Discord client, ready signal, and host runtime.
- `src/host.rs` - lease, handoff, deadline, and shutdown lifecycle.
- `src/config.rs` - environment parsing.
- `src/github.rs` - state release, lease, and successor dispatch.
- `src/state.rs` - lease schema.
- `.github/workflows/host.yml` - long-running host workflow.
- `.github/workflows/watchdog.yml` - recovery scheduler.
- `.github/workflows/build-release.yml` - manual release build.
- `Cargo.lock` - committed lockfile for reproducible builds.

## Discord setup

The bot connects with empty gateway intents, so Message Content is not required.
It does not register slash commands. The Discord application must still have its
bot token supplied as the `DISCORD_TOKEN` repository secret.

## Host lifecycle

The host workflow:

1. Exits if more than two other host runs are already active.
2. Re-enables the watchdog.
3. Downloads the newest non-prerelease release and verifies its checksum.
4. Runs the binary, restarting it with backoff if it crashes.
5. Stops at the configured lifetime; the binary also has a hard deadline.

The binary waits for gateway readiness, then claims or joins the active lease.
Before its handoff deadline it dispatches a successor, waits for the successor to
mark itself ready, and transfers the lease. The successor takes over the active
role and the old process exits.

## Environment

The binary reads:

| Variable | Meaning |
| --- | --- |
| `DISCORD_TOKEN` | Bot token; supplied as a repository secret |
| `GH_TOKEN` | GitHub token used for the state release and successor dispatch |
| `GITHUB_REPOSITORY` | `owner/repo` |
| `GITHUB_RUN_ID` | Current workflow run id |
| `LIFETIME_MINUTES` | Run lifetime, default `330`, maximum `350` |
| `GENERATIONS_LEFT` | Successor handoffs left; empty means unlimited |
| `PREDECESSOR_RUN_ID` | Run that dispatched this successor |
| `DRY_RUN` | Passed through to successor dispatch |

`host.yml` retains the existing workflow inputs and timeout. It also keeps the
legacy detector environment variables so the deployment surface stays stable;
the minimal binary ignores them.

## State and API budget

The persistent state lives in a prerelease tagged `state`. Its release body is
the lease JSON:

```json
{"epoch":0,"active_run_id":null,"ready_run_id":null,"connected_at":null,"error":null}
```

The `state` release must remain a prerelease and must not be the repository's
latest release. It must not be deleted while a host is running.

The process has a sliding 60-minute, in-memory cap of 300 GitHub API-equivalent
calls. Every HTTP request and every `gh` subprocess counts. This keeps outbound
GitHub traffic small while leases, successor polling, and handoffs run.

The watchdog checks every 15 minutes and dispatches `host.yml` only when no host
run is active.

## Build and release

`build-release.yml` is manually dispatched with a release tag. It runs format,
clippy, and tests, builds the binary, writes a basename checksum, and publishes:

- `discord-language-guard`
- `discord-language-guard.sha256`

The host workflow downloads the newest non-prerelease release, so no workflow
change is needed for a normal update. To roll back, publish a new release from an
older known-good source and checksum. Do not reuse a tag with different bytes.

## Limitations

- The skeleton intentionally has no message handling, moderation, or commands.
- The bot is designed for one guild and one active host chain.
- Logs contain run ids and lifecycle events, not message content, user ids, or
  tokens.
- There is no LICENSE file in this repository.
