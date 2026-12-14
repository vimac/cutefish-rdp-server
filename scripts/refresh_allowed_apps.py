#!/usr/bin/env python3
"""Refresh the compositor's remembered computer-control grant for the launcher.

The compositor stores the trusted launcher's file identity as `dev:ino:ctime`
in ~/.config/cutefish/compositor.conf under [ComputerControl] AllowedApps.
Replacing the launcher binary (install/cp create a new inode) invalidates it,
which makes every startup stall at the authorization prompt until the entry is
refreshed. Run this after every launcher redeploy, then restart the compositor.

Usage:
    refresh_allowed_apps.py [launcher_path] [config_path]

Defaults: /usr/bin/cutefish-rdp-launcher and
          ~/.config/cutefish/compositor.conf
"""
import json
import os
import pathlib
import re
import sys


def main() -> int:
    launcher = sys.argv[1] if len(sys.argv) > 1 else "/usr/bin/cutefish-rdp-launcher"
    config = pathlib.Path(
        sys.argv[2] if len(sys.argv) > 2 else
        pathlib.Path.home() / ".config/cutefish/compositor.conf"
    )
    if not pathlib.Path(launcher).exists():
        print(f"launcher not found: {launcher}", file=sys.stderr)
        return 1
    if not config.exists():
        print(f"config not found: {config}", file=sys.stderr)
        return 1

    text = config.read_text()
    match = re.search(r'^AllowedApps="(.*)"$', text, re.M)
    if not match:
        print("no [ComputerControl] AllowedApps entry found; grant consent once via the desktop prompt first", file=sys.stderr)
        return 1

    # Qt's conf format escapes embedded double quotes as \"
    entries = json.loads(match.group(1).replace('\\"', '"'))
    st = os.stat(launcher)
    new_file = f"{st.st_dev}:{st.st_ino}:{st.st_ctime_ns // 10**9}.{st.st_ctime_ns % 10**9:09d}"

    found = False
    for entry in entries:
        if entry.get("path") == launcher:
            old = entry.get("file")
            if old == new_file:
                print(f"grant already current: {new_file}")
                return 0
            print(f"old signature: {old}")
            print(f"new signature: {new_file}")
            entry["file"] = new_file
            found = True
    if not found:
        print(f"no entry for {launcher}; refusing to guess", file=sys.stderr)
        return 1

    serialized = json.dumps(entries, separators=(",", ":")).replace('"', '\\"')
    config.write_text(
        re.sub(r'^AllowedApps=".*"$', f'AllowedApps="{serialized}"', text, count=1, flags=re.M)
    )
    print(f"updated {config}; restart the compositor for this to take effect")
    return 0


if __name__ == "__main__":
    sys.exit(main())
