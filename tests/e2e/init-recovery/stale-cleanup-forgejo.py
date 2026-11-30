#!/usr/bin/env python3
"""Run-owned mock Forgejo endpoint for the #1610 cleanup acceptance.

Only the pull-request lookup used by ``build_recreate_plan_with_probe`` is
served. Every published head in the fixture is exposed as a closed (unmerged)
PR carrying its recorded head, so a leaf whose actual branch head moved is a
genuine head-drift gate rather than an inaccessible lookup.
"""

from __future__ import annotations

import argparse
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path


def load_heads(repo: Path) -> dict[int, dict]:
    document = json.loads((repo / ".exo" / "published-heads.json").read_text(encoding="utf-8"))
    return {int(head["pr_number"]): head for head in document.get("heads", [])}


def handler_factory(heads: dict[int, dict]) -> type[BaseHTTPRequestHandler]:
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
            body = json.dumps(
                {
                    "number": number,
                    "title": f"stale plan residue {number}",
                    "body": "closed publication fixture",
                    "state": "closed",
                    "merged": False,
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
    heads = load_heads(Path(args.repo).resolve())
    if not heads:
        print("FIXTURE-ERROR: no published heads to serve", file=sys.stderr)
        return 2
    HTTPServer(("127.0.0.1", args.port), handler_factory(heads)).serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
