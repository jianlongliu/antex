#!/usr/bin/env python3
"""Surface Ante's SSE reconnect notices.

Ante's kernel writes "Connection interrupted, reconnecting in …" as a plain
`Info` event in `events.jsonl`; its own TUI has no visible status for it. This
watcher tails the current session's log and prints/notifies when the stream
drops and when it comes back.

Usage:
    script/watch-reconnect.py [SESSION_DIR|events.jsonl]
    script/watch-reconnect.py --no-notify
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import shutil
import subprocess
import sys
import time

RECONNECT_MARKERS = (
    "connection interrupted, reconnecting",
    "sse stream ended gracefully, reconnecting",
    "sse response ended before an event id",
)


def latest_events() -> str:
    base = os.path.expanduser("~/.ante/sessions")
    files = glob.glob(os.path.join(base, "*", "events.jsonl"))
    if not files:
        raise SystemExit(f"no events.jsonl under {base}")
    return max(files, key=os.path.getmtime)


def headline(event: dict) -> str:
    info = event.get("Info")
    if isinstance(info, dict):
        return str(info.get("headline") or info.get("message") or info)
    if isinstance(info, str):
        return info
    return ""


def notify(title: str, body: str) -> None:
    body = body.replace('"', "'")[:240]
    title = title.replace('"', "'")[:80]
    if sys.platform == "darwin" and shutil.which("osascript"):
        subprocess.run(
            ["osascript", "-e", f'display notification "{body}" with title "{title}"'],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    elif shutil.which("notify-send"):
        subprocess.run(
            ["notify-send", title, body],
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    else:
        sys.stdout.write("\a")
        sys.stdout.flush()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", nargs="?", help="session directory or events.jsonl")
    parser.add_argument("--no-notify", action="store_true", help="print only")
    args = parser.parse_args()

    path = args.path or latest_events()
    if os.path.isdir(path):
        path = os.path.join(path, "events.jsonl")
    print(f"watching {path}", flush=True)

    handle = open(path, "r", encoding="utf-8", errors="replace")
    handle.seek(0, os.SEEK_END)
    retrying = False
    last_notice = 0.0
    try:
        while True:
            line = handle.readline()
            if not line:
                time.sleep(0.4)
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                continue
            event = record.get("event", record)
            text = headline(event)
            lowered = text.lower()
            if any(marker in lowered for marker in RECONNECT_MARKERS):
                retrying = True
                now = time.monotonic()
                stamp = record.get("timestamp", time.strftime("%H:%M:%S"))
                print(f"[{stamp}] reconnect: {text}", flush=True)
                if not args.no_notify and now - last_notice >= 5:
                    notify("Ante reconnect", text)
                    last_notice = now
            elif retrying and event:
                retrying = False
                stamp = record.get("timestamp", time.strftime("%H:%M:%S"))
                print(f"[{stamp}] connection recovered", flush=True)
                if not args.no_notify:
                    notify("Ante recovered", "the event stream is answering again")
    except KeyboardInterrupt:
        return 0
    finally:
        handle.close()


if __name__ == "__main__":
    raise SystemExit(main())
