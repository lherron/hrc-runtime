#!/usr/bin/env python3
"""Warn before this node's Claude credential expires. Exit 0 ok, 10 action due.

Run it in the node's user session: over ssh the macOS keychain is locked and a
good login reads as logged out. Never prints the token.
"""

import argparse
import json
import os
import pwd
import subprocess
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

TOKEN_FILE = Path.home() / ".config/praesidium/claude-oauth-token"
TOKEN_LIFE = timedelta(days=365)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--login-days", type=int, default=7)
    parser.add_argument("--token-days", type=int, default=30)
    args = parser.parse_args()

    if TOKEN_FILE.exists():
        # Lance writes the file when he mints the token, so mtime is the mint date.
        minted = datetime.fromtimestamp(TOKEN_FILE.stat().st_mtime, timezone.utc)
        kind, expires, days = "setup-token", minted + TOKEN_LIFE, args.token_days
    else:
        claude = Path.home() / ".local/bin/claude"
        command = str(claude) if claude.exists() else "claude"
        # Claude finds its keychain item by USER, which the scheduler does not set;
        # without it a good login reads as logged out.
        env = {**os.environ, "USER": pwd.getpwuid(os.getuid()).pw_name}
        # A logged-out status exits non-zero but still prints its JSON.
        run = subprocess.run([command, "auth", "status"], capture_output=True, text=True, timeout=45, env=env)
        try:
            status = json.loads(run.stdout)
        except ValueError:
            sys.exit(f"claude auth status exit {run.returncode} printed no JSON: {run.stderr.strip()[:300]}")
        if not status.get("loggedIn"):
            print("Claude login: logged out")
            return 10
        if not status.get("loginExpiresAt"):
            sys.exit(f"claude auth status has no loginExpiresAt (authMethod {status.get('authMethod')})")
        kind, days = "login", args.login_days
        expires = datetime.fromisoformat(status["loginExpiresAt"].replace("Z", "+00:00"))

    left = expires - datetime.now(timezone.utc)
    print(f"Claude {kind}: expires {expires:%Y-%m-%d %H:%M}Z, {left.days} days left")
    return 10 if left <= timedelta(days=days) else 0


if __name__ == "__main__":
    sys.exit(main())
