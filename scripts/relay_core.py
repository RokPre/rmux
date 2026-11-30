#!/usr/bin/env python3
"""Bounded, bidirectional Unix-stream latency relay.

Manual use against an existing rmux session (keep server and client runtimes
separate, so this relay never replaces the server's socket):
Terminal 1 (leave it running; the printed relay line means it is ready):
  client_runtime=$(mktemp -d)
  mkdir -m 700 -p "$client_runtime/rmux-v2/sessions"
  printf 'Client runtime: %s\n' "$client_runtime"
  python3 scripts/relay_core.py \
      --listen "$client_runtime/rmux-v2/sessions/demo.sock" \
      --upstream "$XDG_RUNTIME_DIR/rmux-v2/sessions/demo.sock" \
      --client-to-server-ms 80 --server-to-client-ms 120

Terminal 2, using the path printed by Terminal 1:
  XDG_RUNTIME_DIR=/tmp/... rmux attach demo


rmux derives its local session socket from XDG_RUNTIME_DIR; use a private
client runtime with the listener at rmux-v2/sessions/NAME.sock to redirect only
that attach. Stop the relay with Ctrl-C or SIGTERM, then remove the temporary
runtime directory. The relay adds a fixed minimum delay to each read chunk,
not protocol messages or a specified bandwidth. Bounded queues and stream flow
control impose backpressure; buffering has a fixed per-connection bound.
Delays are independent and are not RTT sleeps.
"""

from __future__ import annotations

import argparse
import asyncio
import os
import signal
import socket
import stat
from pathlib import Path
from typing import Callable, TypeAlias

_CHUNK_SIZE = 64 * 1024
_Chunk: TypeAlias = tuple[float, bytes] | None


class DirectionGate:
    """An independently controllable pause for one relay direction."""

    def __init__(self, *, open: bool = True) -> None:
        self._event = asyncio.Event()
        if open:
            self._event.set()

    def open(self) -> None:
        self._event.set()

    def close(self) -> None:
        self._event.clear()

    async def wait(self) -> None:
        await self._event.wait()


class UnixStreamRelay:
    """Forward independent Unix-stream connections with bounded directional queues."""

    def __init__(
        self,
        listen_path: str | os.PathLike[str],
        upstream_path: str | os.PathLike[str],
        *,
        client_to_server_delay: float = 0.0,
        server_to_client_delay: float = 0.0,
        queue_chunks: int = 16,
        max_connections: int = 64,
        client_to_server_gate: DirectionGate | None = None,
        server_to_client_gate: DirectionGate | None = None,
        server_to_client_forwarded_observer: Callable[[bytes], None] | None = None,
        client_to_server_observer: Callable[[bytes], None] | None = None,
        server_to_client_observer: Callable[[bytes], None] | None = None,
    ) -> None:
        if client_to_server_delay < 0 or server_to_client_delay < 0:
            raise ValueError("direction delays must be non-negative")
        if queue_chunks < 1 or max_connections < 1:
            raise ValueError("queue_chunks and max_connections must be positive")
        self.listen_path = Path(listen_path)
        self.upstream_path = Path(upstream_path)
        self.client_to_server_delay = client_to_server_delay
        self.server_to_client_delay = server_to_client_delay
        self.queue_chunks = queue_chunks
        self.max_connections = max_connections
        self.client_to_server_gate = client_to_server_gate or DirectionGate()
        self.server_to_client_gate = server_to_client_gate or DirectionGate()
        self.client_to_server_observer = client_to_server_observer
        self.server_to_client_observer = server_to_client_observer
        self.server_to_client_forwarded_observer = server_to_client_forwarded_observer
        self._server: asyncio.AbstractServer | None = None
        self._owned_socket: tuple[int, int] | None = None
        self._connections: set[asyncio.Task[object]] = set()
        self._closing = False

    async def start(self) -> None:
        if self._server is not None:
            raise RuntimeError("relay already started")
        self._closing = False
        # bind(2) fails on every pre-existing filesystem entry; the asyncio
        # path= helper may unlink an existing socket before it binds.
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            listener.bind(str(self.listen_path))
            metadata = self.listen_path.lstat()
            if not stat.S_ISSOCK(metadata.st_mode):
                raise RuntimeError(f"listener path is not a socket: {self.listen_path}")
            self._owned_socket = (metadata.st_dev, metadata.st_ino)
            listener.listen(socket.SOMAXCONN)
            listener.setblocking(False)
            self._server = await asyncio.start_unix_server(self._handle, sock=listener)
        except BaseException:
            listener.close()
            self._remove_owned_socket()
            raise

    def _remove_owned_socket(self) -> None:
        owned, self._owned_socket = self._owned_socket, None
        if owned is None:
            return
        try:
            metadata = self.listen_path.lstat()
        except FileNotFoundError:
            return
        if (stat.S_ISSOCK(metadata.st_mode)
                and (metadata.st_dev, metadata.st_ino) == owned):
            self.listen_path.unlink()

    async def close(self) -> None:
        server, self._server = self._server, None
        self._closing = True
        if server is not None:
            server.close()
        active = tuple(self._connections)
        for task in active:
            task.cancel()
        if active:
            await asyncio.gather(*active, return_exceptions=True)
        self._connections.clear()
        if server is not None:
            await server.wait_closed()
        self._remove_owned_socket()


    async def _handle(
        self, client_reader: asyncio.StreamReader, client_writer: asyncio.StreamWriter
    ) -> None:
        if self._closing:
            client_writer.transport.abort()
            return
        task = asyncio.current_task()
        if task is not None:
            if len(self._connections) >= self.max_connections:
                client_writer.close()
                await client_writer.wait_closed()
                return
            self._connections.add(task)
        upstream_writer: asyncio.StreamWriter | None = None
        abort = False
        try:
            upstream_reader, upstream_writer = await asyncio.open_unix_connection(self.upstream_path)
            await self._forward_pair(
                client_reader, client_writer, upstream_reader, upstream_writer
            )
        except OSError:
            # A disconnected client or unavailable upstream is isolated to this connection.
            pass
        except asyncio.CancelledError:
            abort = True
            raise
        finally:
            try:
                if abort:
                    client_writer.transport.abort()
                    if upstream_writer is not None:
                        upstream_writer.transport.abort()
                else:
                    client_writer.close()
                    if upstream_writer is not None:
                        upstream_writer.close()
                    try:
                        await asyncio.gather(
                            client_writer.wait_closed(),
                            *( [upstream_writer.wait_closed()] if upstream_writer is not None else [] ),
                            return_exceptions=True,
                        )
                    except asyncio.CancelledError:
                        client_writer.transport.abort()
                        if upstream_writer is not None:
                            upstream_writer.transport.abort()
                        raise
            finally:
                if task is not None:
                    self._connections.discard(task)

    async def _forward_pair(
        self,
        client_reader: asyncio.StreamReader,
        client_writer: asyncio.StreamWriter,
        server_reader: asyncio.StreamReader,
        server_writer: asyncio.StreamWriter,
    ) -> None:
        c2s = asyncio.Queue[_Chunk](maxsize=self.queue_chunks)
        s2c = asyncio.Queue[_Chunk](maxsize=self.queue_chunks)

        async def receive(
            reader: asyncio.StreamReader,
            queue: asyncio.Queue[_Chunk],
            delay: float,
            observer: Callable[[bytes], None] | None,
        ) -> None:
            loop = asyncio.get_running_loop()
            while data := await reader.read(_CHUNK_SIZE):
                if observer is not None:
                    observer(data)
                await queue.put((loop.time() + delay, data))
            await queue.put(None)

        async def send(
            queue: asyncio.Queue[_Chunk],
            writer: asyncio.StreamWriter,
            gate: DirectionGate,
            forwarded_observer: Callable[[bytes], None] | None = None,
        ) -> None:
            loop = asyncio.get_running_loop()
            while True:
                item = await queue.get()
                if item is None:
                    if writer.can_write_eof():
                        writer.write_eof()
                        await writer.drain()
                    return
                due, data = item
                await gate.wait()
                remaining = due - loop.time()
                if remaining > 0:
                    await asyncio.sleep(remaining)
                await gate.wait()
                writer.write(data)
                await writer.drain()
                if forwarded_observer is not None:
                    forwarded_observer(data)

        tasks = [
            asyncio.create_task(receive(
                client_reader, c2s, self.client_to_server_delay,
                self.client_to_server_observer,
            )),
            asyncio.create_task(send(c2s, server_writer, self.client_to_server_gate)),
            asyncio.create_task(receive(
                server_reader, s2c, self.server_to_client_delay,
                self.server_to_client_observer,
            )),
            asyncio.create_task(send(
                s2c, client_writer, self.server_to_client_gate,
                self.server_to_client_forwarded_observer,
            )),
        ]
        try:
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_EXCEPTION)
            failure = next((item.exception() for item in done if not item.cancelled()
                            and item.exception() is not None), None)
            if failure is not None:
                raise failure
            await asyncio.gather(*pending)
        finally:
            for item in tasks:
                if not item.done():
                    item.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)

    async def __aenter__(self) -> UnixStreamRelay:
        await self.start()
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()


def _milliseconds(value: str) -> float:
    try:
        delay = float(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("must be a non-negative number of milliseconds") from exc
    if delay < 0:
        raise argparse.ArgumentTypeError("must be a non-negative number of milliseconds")
    return delay / 1000


async def _run(args: argparse.Namespace) -> None:
    relay = UnixStreamRelay(
        args.listen,
        args.upstream,
        client_to_server_delay=args.client_to_server_ms,
        server_to_client_delay=args.server_to_client_ms,
        queue_chunks=args.queue_chunks,
        max_connections=args.max_connections,
    )
    await relay.start()
    print(f"relay {args.listen} -> {args.upstream}", flush=True)
    stopped = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stopped.set)
    try:
        await stopped.wait()
    finally:
        await relay.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--listen", required=True, help="new client-facing Unix socket (never overwritten)")
    parser.add_argument("--upstream", required=True, help="existing rmux server Unix socket")
    parser.add_argument("--client-to-server-ms", type=_milliseconds, default=0.0,
                        help="delay each client-to-server stream chunk")
    parser.add_argument("--server-to-client-ms", type=_milliseconds, default=0.0,
                        help="delay each server-to-client stream chunk")
    parser.add_argument("--queue-chunks", type=int, default=16,
                        help=f"queued chunks per direction and connection (each at most {_CHUNK_SIZE} bytes)")
    parser.add_argument("--max-connections", type=int, default=64,
                        help="maximum simultaneous client connections")
    args = parser.parse_args()
    try:
        asyncio.run(_run(args))
    except (OSError, RuntimeError, ValueError) as exc:
        parser.error(str(exc))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
