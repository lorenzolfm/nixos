import os
import re
import sys
from datetime import datetime, timedelta, timezone

STATE = os.path.expanduser("~/.local/state/lune")
LINE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})\.\d+Z luned\[\d+\] (.*)$")
FLOW = re.compile(r"^flow (\S+): (.*)$")
KEEP = (
    "starts unattended", "starts interactive", "Flow paused", "Pull request merged",
    "Resume —", "Retry", "Take over", "reported:", "flow cleared", "Abort", "Done",
    "opened a pull request", "pull request opened",
)


def since_of(arg):
    now = datetime.now(timezone.utc)
    m = re.fullmatch(r"(\d+)([hmd])", arg)
    if m:
        n, unit = int(m[1]), m[2]
        return now - {"h": timedelta(hours=n), "m": timedelta(minutes=n), "d": timedelta(days=n)}[unit]
    return datetime.fromisoformat(arg.replace("Z", "+00:00")).astimezone(timezone.utc)


def lines():
    for name in ("lune.log.1", "lune.log"):
        path = os.path.join(STATE, name)
        if os.path.exists(path):
            with open(path, errors="replace") as f:
                yield from f


def main():
    since = since_of(sys.argv[1] if len(sys.argv) > 1 else "12h")
    home = os.path.expanduser("~/Projects/misc/")
    seen = set()
    for raw in lines():
        m = LINE.match(raw.rstrip("\n"))
        if not m:
            continue
        at = datetime.fromisoformat(m[1]).replace(tzinfo=timezone.utc)
        if at < since:
            continue
        f = FLOW.match(m[2])
        if not f:
            continue
        where, what = f[1].replace(home, ""), f[2]
        if not any(k in what for k in KEEP):
            continue
        what = what[:400]
        key = (where, what)
        if key in seen:
            continue
        seen.add(key)
        local = at.astimezone().strftime("%m-%d %H:%M")
        print(f"{local}  {where}  {what}")


main()
