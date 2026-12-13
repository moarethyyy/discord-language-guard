#!/usr/bin/env python3
import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request

API = "https://discord.com/api/v10"
TOKEN = os.environ.get("DISCORD_TOKEN", "").strip()
HEADERS = {
    "Authorization": f"Bot {TOKEN}",
    "User-Agent": "discord-language-guard-command-cleanup/1.0",
}


def api(method, path, allow_404=False):
    url = f"{API}{path}"
    for attempt in range(6):
        request = urllib.request.Request(url, method=method, headers=HEADERS)
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                body = response.read()
                return response.status, json.loads(body) if body else None
        except urllib.error.HTTPError as error:
            body = error.read()
            if error.code == 404 and allow_404:
                return 404, None
            if error.code == 429 and attempt < 5:
                retry_after = 1.0
                try:
                    payload = json.loads(body) if body else {}
                    retry_after = float(payload.get("retry_after", retry_after))
                except (ValueError, TypeError, AttributeError):
                    pass
                header = error.headers.get("Retry-After")
                if header:
                    try:
                        retry_after = max(retry_after, float(header))
                    except ValueError:
                        pass
                time.sleep(max(0.5, min(retry_after, 30.0)))
                continue
            detail = body.decode("utf-8", "replace")[:500]
            raise SystemExit(
                f"{method} {path} failed with HTTP {error.code}: {detail}"
            )
        except urllib.error.URLError as error:
            if attempt < 5:
                time.sleep(2 ** attempt)
                continue
            raise SystemExit(f"{method} {path} failed: {error.reason}")
    raise SystemExit(f"{method} {path} failed after retries")


def list_commands(path):
    status, payload = api("GET", path)
    if status != 200 or not isinstance(payload, list):
        raise SystemExit(f"unexpected response for GET {path}: {status}")
    return payload


def delete_commands(paths, dry_run):
    deleted = 0
    for path, commands in paths:
        print(f"{path}: {len(commands)} command(s)")
        for command in commands:
            command_id = command.get("id")
            name = command.get("name", "?")
            if not command_id:
                raise SystemExit(f"command without id in {path}")
            if dry_run:
                print(f"would delete {path}/{command_id} ({name})")
                continue
            status, _ = api("DELETE", f"{path}/{command_id}", allow_404=True)
            if status in (200, 204):
                deleted += 1
                print(f"deleted {path}/{command_id} ({name})")
            elif status == 404:
                print(f"already absent {path}/{command_id} ({name})")
            else:
                raise SystemExit(f"unexpected delete status {status}")
    return deleted


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    if not TOKEN:
        raise SystemExit("DISCORD_TOKEN is required")
    _, application = api("GET", "/oauth2/applications/@me")
    application_id = application.get("id") if isinstance(application, dict) else None
    if not application_id:
        raise SystemExit("could not determine application id")
    _, guilds = api("GET", "/users/@me/guilds")
    if not isinstance(guilds, list):
        raise SystemExit("unexpected guild list response")
    print(f"application_id={application_id} guilds={len(guilds)}")

    targets = [
        (f"/applications/{application_id}/commands",
         list_commands(f"/applications/{application_id}/commands"))
    ]
    for guild in guilds:
        guild_id = guild.get("id")
        if not guild_id:
            continue
        path = f"/applications/{application_id}/guilds/{guild_id}/commands"
        targets.append((path, list_commands(path)))

    deleted = delete_commands(targets, args.dry_run)
    if args.dry_run:
        print(f"dry_run commands={sum(len(commands) for _, commands in targets)}")
        return

    remaining = [
        (path, list_commands(path))
        for path, _ in targets
    ]
    remaining_count = sum(len(commands) for _, commands in remaining)
    for path, commands in remaining:
        print(f"remaining {path}: {len(commands)}")
    print(f"deleted={deleted} remaining={remaining_count}")
    if remaining_count:
        raise SystemExit("some commands remain; review permissions or retry")


if __name__ == "__main__":
    main()
