#!/usr/bin/env python3
"""OpenSSH ProxyCommand that delays only this connection's TCP traffic."""

import argparse
import os
import socket
import sys
import threading
import time


def forward(source: int, destination: int, delay: float, control: str) -> None:
    try:
        while data := os.read(source, 65536):
            if os.path.exists(control):
                time.sleep(delay)
            view = memoryview(data)
            while view:
                view = view[os.write(destination, view):]
    except (BrokenPipeError, ConnectionResetError, OSError):
        pass


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("port", type=int)
    parser.add_argument("--delay-ms", type=int, default=10)
    parser.add_argument("--control", required=True, help="delay only while this file exists")
    args = parser.parse_args()
    if args.delay_ms < 0:
        parser.error("--delay-ms must be non-negative")
    with socket.create_connection((args.host, args.port)) as connection:
        upstream = threading.Thread(
            target=forward, args=(sys.stdin.fileno(), connection.fileno(), args.delay_ms / 1000, args.control), daemon=True
        )
        upstream.start()
        forward(connection.fileno(), sys.stdout.fileno(), args.delay_ms / 1000, args.control)


if __name__ == "__main__":
    main()
