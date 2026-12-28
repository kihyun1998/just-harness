#!/usr/bin/env python3
"""A local stand-in for a language server, for tests and measuring.

It speaks LSP over stdin and stdout and appends what it does to --log, one JSON
line each: "start" with its pid, process group, arguments and folder,
"message" with each message it gets, "published" with what it published, and
"exit".

It publishes after each didOpen and didChange, from the words that start the
file's lines:

  BAD ...         an error on that line; WARN, INFO and HINT the lower severities
  LONG n          an error with a message of n characters
  PLAIN ...       an error with no severity, code or source
  OTHER name n    n warnings in the file `name` beside it
  BROKEN name n   n errors in the file `name` beside it
  LATER s name n  n warnings in the file `name` beside it, s seconds after
                  everything else is published
  VERSION d       the file's own publish carries its version plus d
  SILENT          nothing is published for the file itself
  AGAIN           the file's own diagnostics are published twice
  CRASH           it exits with status 3 before publishing

Every --bad WORD makes a line starting with WORD an error too.
"""

import argparse
import json
import os
import sys
import time
from pathlib import Path
from urllib.parse import unquote, urlparse

SEVERITIES = {"BAD": 1, "WARN": 2, "INFO": 3, "HINT": 4}


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--log", required=True, help="file each event is appended to")
    parser.add_argument("--bad", action="append", default=[], metavar="WORD")
    parser.add_argument(
        "--init-delay", type=float, default=0, help="seconds before initialize is answered"
    )
    parser.add_argument("--delay", type=float, default=0, help="seconds before each publish")
    parser.add_argument(
        "--die", action="store_true", help="exit with status 4 when initialize comes"
    )
    parser.add_argument(
        "--refuse", action="store_true", help="answer initialize with an error"
    )
    parser.add_argument(
        "--noise", action="store_true", help="write a line that is no message after initialize"
    )
    parser.add_argument(
        "--ask", action="append", default=[], metavar="METHOD", help="send this request once initialized"
    )
    parser.add_argument(
        "--deaf", action="store_true", help="do not answer shutdown, and outlive exit and a closed stdin"
    )
    parser.add_argument(
        "--abrupt", action="store_true", help="exit with status 0 when shutdown comes, unanswered"
    )
    return parser.parse_args()


class Server:
    def __init__(self, args):
        self.args = args
        self.bad = {**SEVERITIES, **{word: 1 for word in args.bad}}

    def log(self, event, **fields):
        with open(self.args.log, "a") as log:
            log.write(json.dumps({"event": event, "pid": os.getpid(), **fields}) + "\n")

    def send(self, message):
        body = json.dumps({"jsonrpc": "2.0", **message}).encode()
        sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
        sys.stdout.buffer.flush()

    def receive(self):
        length = None
        while True:
            line = sys.stdin.buffer.readline()
            if not line:
                return None
            if line == b"\r\n":
                return json.loads(sys.stdin.buffer.read(length))
            name, value = line.decode().split(":", 1)
            if name.lower() == "content-length":
                length = int(value)

    def leave(self, status):
        self.log("exit", status=status)
        os._exit(status)

    def publish(self, uri, diagnostics, version=None):
        params = {"uri": uri, "diagnostics": diagnostics}
        if version is not None:
            params["version"] = version
        self.send({"method": "textDocument/publishDiagnostics", "params": params})
        self.log("published", uri=uri, count=len(diagnostics))

    def publish_beside(self, uri, severity, name, count):
        path = Path(unquote(urlparse(uri).path)).with_name(name)
        start = {"line": 0, "character": 0}
        self.publish(
            path.as_uri(),
            [
                {
                    "range": {"start": start, "end": start},
                    "severity": severity,
                    "message": f"other {k + 1}",
                }
                for k in range(count)
            ],
        )

    def check(self, uri, version, text):
        time.sleep(self.args.delay)
        own, later, stamp, times = [], [], None, 1
        for number, line in enumerate(text.splitlines()):
            words = line.split() or [""]

            def found(severity, message):
                start = {"line": number, "character": 2}
                own.append(
                    {
                        "range": {"start": start, "end": start},
                        "severity": severity,
                        "code": f"E{number + 1}",
                        "source": "fake",
                        "message": message,
                    }
                )

            if words[0] in self.bad:
                found(self.bad[words[0]], line)
            elif words[0] == "LONG":
                found(1, "x" * int(words[1]))
            elif words[0] == "PLAIN":
                found(1, line)
                for key in ("severity", "code", "source"):
                    del own[-1][key]
            elif words[0] == "OTHER":
                self.publish_beside(uri, 2, words[1], int(words[2]))
            elif words[0] == "BROKEN":
                self.publish_beside(uri, 1, words[1], int(words[2]))
            elif words[0] == "LATER":
                later.append((float(words[1]), words[2], int(words[3])))
            elif words[0] == "VERSION":
                stamp = version + int(words[1])
            elif words[0] == "AGAIN":
                times = 2
            elif words[0] == "SILENT":
                times = 0
            elif words[0] == "CRASH":
                self.leave(3)
        for _ in range(times):
            self.publish(uri, own, stamp)
        done = time.monotonic()
        for seconds, name, count in later:
            time.sleep(max(0, done + seconds - time.monotonic()))
            self.publish_beside(uri, 2, name, count)

    def run(self):
        self.log(
            "start", group=os.getpgid(0), args=sys.argv[1:], folder=os.getcwd(), env=dict(os.environ)
        )
        while (message := self.receive()) is not None:
            self.log("message", message=message)
            method, params = message.get("method"), message.get("params")
            if method == "initialize":
                if self.args.die:
                    self.leave(4)
                time.sleep(self.args.init_delay)
                if self.args.refuse:
                    error = {"code": -32603, "message": "not today"}
                    self.send({"id": message["id"], "error": error})
                    continue
                self.send({"id": message["id"], "result": {"capabilities": {"textDocumentSync": 1}}})
                if self.args.noise:
                    print("Loading the workspace", flush=True)
                for number, asked in enumerate(self.args.ask):
                    items = {"items": [{"section": "a"}, {"section": "b"}]}
                    self.send({"id": f"ask-{number}", "method": asked, "params": items})
            elif method == "textDocument/didOpen":
                document = params["textDocument"]
                self.check(document["uri"], document["version"], document["text"])
            elif method == "textDocument/didChange":
                document = params["textDocument"]
                self.check(document["uri"], document["version"], params["contentChanges"][0]["text"])
            elif method == "shutdown" and not self.args.deaf:
                if self.args.abrupt:
                    self.leave(0)
                self.send({"id": message["id"], "result": None})
            elif method == "exit" and not self.args.deaf:
                self.leave(0)
        if self.args.deaf:
            time.sleep(600)
        self.leave(1)


if __name__ == "__main__":
    Server(parse_args()).run()
