#!/usr/bin/env python3
"""Harmless RustPad example extension.

Speaks the versioned newline-delimited JSON protocol on stdin/stdout:
  * example.ping (no capabilities) replies with a greeting.
  * example.word-count (document.read) counts whitespace-separated words and
    never modifies the document.
"""

import json
import sys

PROTOCOL = {"major": 1, "minor": 0}


def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def failed(request_id, code, **fields):
    error = {"code": code}
    error.update(fields)
    send({"type": "failed", "id": request_id, "error": error})


def handle(message):
    kind = message.get("type")
    if kind == "handshake":
        granted = message.get("handshake", {}).get("granted", [])
        # Acknowledge only capabilities the host explicitly granted.
        capabilities = [capability for capability in granted if capability == "document.read"]
        send(
            {
                "type": "ready",
                "handshake": {"protocol": PROTOCOL, "capabilities": capabilities},
            }
        )
        return True
    if kind == "invoke":
        request = message.get("request", {})
        request_id = request.get("id")
        command = request.get("command", {})
        name = command.get("name")
        version = command.get("version")
        if name == "example.ping":
            if version != 1:
                failed(
                    request_id,
                    "command_version_mismatch",
                    command=name,
                    requested=version,
                    available=1,
                )
            else:
                send(
                    {
                        "type": "result",
                        "id": request_id,
                        "outcome": {
                            "kind": "completed",
                            "message": "pong from RustPad example extension",
                        },
                    }
                )
            return True
        if name == "example.word-count":
            if version != 1:
                failed(
                    request_id,
                    "command_version_mismatch",
                    command=name,
                    requested=version,
                    available=1,
                )
                return True
            document = request.get("document")
            if not isinstance(document, dict) or not isinstance(document.get("text"), str):
                failed(request_id, "invalid_snapshot", reason="example.word-count needs document.read")
                return True
            words = document["text"].split()
            send(
                {
                    "type": "result",
                    "id": request_id,
                    "outcome": {"kind": "completed", "message": f"{len(words)} words"},
                }
            )
            return True
        failed(request_id, "unknown_command", command=str(name))
        return True
    if kind == "cancel":
        return True
    if kind == "shutdown":
        return False
    return True


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            break
        if not handle(message):
            break
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
