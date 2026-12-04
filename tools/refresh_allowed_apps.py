#!/usr/bin/env python3
"""Refresh the compositor's remembered-app signature for the RDP launcher.

Run on the target machine after replacing /usr/bin/cutefish-rdp-launcher (or
the binary it execs). The compositor keys its ComputerControl allowlist on
device, inode and ctime, so a reinstall invalidates the old entry and the
server would otherwise hang on an authorization dialog. A compositor restart
is still required.
"""

import json
import os
import pathlib

LAUNCHER = "/usr/bin/cutefish-rdp-launcher"
CONFIG = pathlib.Path.home() / ".config/cutefish/compositor.conf"


def main() -> None:
    stat = os.stat(LAUNCHER)
    signature = "%d:%d:%d.%d" % (
        stat.st_dev,
        stat.st_ino,
        stat.st_ctime_ns // 1_000_000_000,
        stat.st_ctime_ns % 1_000_000_000,
    )
    entry = {
        "path": os.path.realpath(LAUNCHER),
        "file": signature,
        "name": "Cutefish RDP Server",
        "app_id": "",
    }
    raw = json.dumps([entry], separators=(",", ":"))
    escaped = raw.replace("\\", "\\\\").replace('"', '\\"')
    CONFIG.parent.mkdir(parents=True, exist_ok=True)
    CONFIG.write_text('[ComputerControl]\nAllowedApps="' + escaped + '"\n')
    print(f"Updated {CONFIG} with signature {signature}")
    print("Restart the compositor for this to take effect.")


if __name__ == "__main__":
    main()
