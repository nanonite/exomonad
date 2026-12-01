#!/usr/bin/env python3
"""Run-owned mock Forgejo endpoint for the #1611 acceptance.

Serves the exact PR state and head from the fixture's ``published-heads.json``
plus ``pr-states.json`` so a closed drifted publication and a merged
architecture PR are genuine observations.
"""

from __future__ import annotations

import argparse
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def load(repo: Path) -> tuple[dict[int, dict], dict[int, dict]]:
    heads = {
        int(head["pr_number"]): head
        for head in json.loads((repo / ".exo" / "published-heads.json").read_text()).get(
            "heads", []
        )
    }
    states = {
        int(number): state
        for number, state in json.loads((repo / ".exo" / "pr-states.json").read_text()).items()
    }
    return heads, states


def handler_factory(heads: dict[int, dict], states: dict[int, dict]) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802 - http.server API
            path = self.path.split("?", 1)[0]
            prefix = "/api/v1/repos/owner/repo/pulls/"
            if not path.startswith(prefix):
                self.send_response(404)
                self.end_headers()
                return
            try:
                number = int(path[len(prefix) :])
            except ValueError:
                self.send_response(404)
                self.end_headers()
                return
            head = heads.get(number)
            if head is None:
                self.send_response(404)
                self.end_headers()
                return
            state = states.get(number, {"state": "closed", "merged": False})
            body = json.dumps(
                {
                    "number": number,
                    "title": f"retired plan residue {number}",
                    "body": "remote-retirement fixture",
                    "state": state["state"],
                    "merged": bool(state["merged"]),
                    "head": {"ref": head["head_branch"], "sha": head["head_sha"]},
                    "base": {"ref": head["base_branch"], "sha": head["head_sha"]},
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args: object) -> None:
            return

    return Handler


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", required=True)
    parser.add_argument("--port", required=True, type=int)
    args = parser.parse_args(argv)
    heads, states = load(Path(args.repo).resolve())
    if not heads:
        print("FIXTURE-ERROR: no published heads to serve")
        return 2
    HTTPServer(("127.0.0.1", args.port), handler_factory(heads, states)).serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(__import__("sys").argv[1:]))
