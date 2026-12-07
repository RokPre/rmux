import asyncio
import socket
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from relay_core import DirectionGate, UnixStreamRelay


class RelayCoreTests(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.listen = self.root / "relay.sock"
        self.upstream = self.root / "server.sock"
        self.servers = []
        self.relays = []

    async def asyncTearDown(self):
        for relay in reversed(self.relays):
            await relay.close()
        for server in reversed(self.servers):
            server.close()
            await server.wait_closed()
        self.temp.cleanup()

    async def start_relay(self, **kwargs):
        relay = UnixStreamRelay(self.listen, self.upstream, **kwargs)
        await relay.start()
        self.relays.append(relay)
        return relay

    async def listen_upstream(self, handler):
        server = await asyncio.start_unix_server(handler, path=self.upstream)
        self.servers.append(server)
        return server

    async def test_both_direction_delays_and_probe_then_attach_connections(self):
        seen = []

        async def handler(reader, writer):
            line = await reader.readline()
            seen.append(line)
            writer.write(b"ok:" + line)
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        await self.start_relay(client_to_server_delay=0.08, server_to_client_delay=0.10)

        async def request(payload):
            reader, writer = await asyncio.open_unix_connection(self.listen)
            start = time.monotonic()
            writer.write(payload)
            await writer.drain()
            result = await reader.readline()
            elapsed = time.monotonic() - start
            writer.close()
            await writer.wait_closed()
            return result, elapsed

        probe, attach = await asyncio.gather(request(b"ping\n"), request(b"attach\n"))
        self.assertCountEqual(seen, [b"ping\n", b"attach\n"])
        self.assertEqual(probe[0], b"ok:ping\n")
        self.assertEqual(attach[0], b"ok:attach\n")
        for _, elapsed in (probe, attach):
            self.assertGreaterEqual(elapsed, 0.15)
            self.assertLess(elapsed, 1.0)

    async def test_closing_gate_during_delay_holds_chunk_until_reopened(self):
        received = asyncio.Event()

        async def handler(reader, writer):
            await reader.readexactly(1)
            received.set()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        gate = DirectionGate()
        relay = await self.start_relay(
            client_to_server_delay=0.15,
            client_to_server_gate=gate,
        )
        reader, writer = await asyncio.open_unix_connection(self.listen)
        writer.write(b"x")
        await writer.drain()
        await asyncio.sleep(0.03)
        gate.close()
        await asyncio.sleep(0.20)
        self.assertFalse(received.is_set())
        gate.open()
        await asyncio.wait_for(received.wait(), timeout=1)
        writer.close()
        await writer.wait_closed()
        await relay.close()

    async def test_direction_gates_preserve_fifo_and_flush_multiple_queued_chunks(self):
        received = asyncio.Event()
        request_bytes = bytearray()

        async def handler(reader, writer):
            request_bytes.extend(await reader.read())
            received.set()
            writer.write(b"response")
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        c2s = DirectionGate(open=False)
        s2c = DirectionGate(open=False)
        await self.start_relay(
            queue_chunks=2,
            client_to_server_gate=c2s,
            server_to_client_gate=s2c,
        )
        reader, writer = await asyncio.open_unix_connection(self.listen)
        payload = b"first\nsecond\n" + (b"payload-" * 262_144)
        writer.write(payload)
        drain = asyncio.create_task(writer.drain())
        await asyncio.sleep(0.05)
        self.assertFalse(received.is_set(), "closed client-to-server gate must hold traffic")
        self.assertFalse(drain.done(), "a full bounded queue must backpressure the client")

        c2s.open()
        await asyncio.wait_for(drain, timeout=3)
        writer.write_eof()
        await asyncio.wait_for(received.wait(), timeout=2)
        self.assertEqual(bytes(request_bytes), payload)
        await asyncio.sleep(0.05)
        self.assertFalse(reader.at_eof(), "closed server-to-client gate must hold its response")

        s2c.open()
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"response")
        writer.close()
        await writer.wait_closed()

    async def test_close_cancels_active_idle_connection(self):
        upstream_connected = asyncio.Event()

        async def handler(reader, writer):
            upstream_connected.set()
            await reader.read()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        relay = await self.start_relay()
        reader, writer = await asyncio.open_unix_connection(self.listen)
        await asyncio.wait_for(upstream_connected.wait(), timeout=1)
        await asyncio.wait_for(relay.close(), timeout=1)
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"")
        writer.close()
        await writer.wait_closed()

    async def test_close_cancels_connection_blocked_by_gate(self):
        gate = DirectionGate(open=False)

        async def handler(reader, writer):
            await reader.read()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        relay = await self.start_relay(client_to_server_gate=gate)
        reader, writer = await asyncio.open_unix_connection(self.listen)
        writer.write(b"queued behind closed gate")
        await writer.drain()
        await asyncio.sleep(0.02)
        await asyncio.wait_for(relay.close(), timeout=1)
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"")
        writer.close()
        await writer.wait_closed()

    async def test_close_aborts_connection_with_blocked_upstream_writer(self):
        upstream_connected = asyncio.Event()
        release_handler = asyncio.Event()

        async def handler(reader, writer):
            writer.transport.pause_reading()
            upstream_connected.set()
            await release_handler.wait()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        relay = await self.start_relay(queue_chunks=1)
        reader, writer = await asyncio.open_unix_connection(self.listen)
        await asyncio.wait_for(upstream_connected.wait(), timeout=1)
        writer.write(b"x" * (4 * 1024 * 1024))
        drain = asyncio.create_task(writer.drain())
        try:
            await asyncio.sleep(0.1)
            self.assertFalse(drain.done(), "stalled upstream must backpressure its client")
            await asyncio.wait_for(relay.close(), timeout=1)
        finally:
            release_handler.set()
            writer.transport.abort()
            if not drain.done():
                drain.cancel()
            await asyncio.gather(drain, return_exceptions=True)
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"")

    async def test_close_aborts_buffered_output_during_graceful_wait_closed(self):
        class BufferedOutputRelay(UnixStreamRelay):
            def __init__(self, *args, **kwargs):
                super().__init__(*args, **kwargs)
                self.output_written = asyncio.Event()
                self.buffered_bytes = 0
                self.output_bytes = 0

            async def _forward_pair(self, client_reader, client_writer, server_reader, server_writer):
                payload = b"output" * 1_000_000
                client_writer.write(payload)
                self.output_bytes = len(payload)
                self.buffered_bytes = client_writer.transport.get_write_buffer_size()
                self.output_written.set()

        async def handler(reader, writer):
            try:
                await reader.read()
            finally:
                writer.close()
                await writer.wait_closed()

        await self.listen_upstream(handler)
        relay = BufferedOutputRelay(self.listen, self.upstream)
        await relay.start()
        self.relays.append(relay)
        reader, writer = await asyncio.open_unix_connection(self.listen)
        await asyncio.wait_for(relay.output_written.wait(), timeout=1)
        self.assertGreater(relay.buffered_bytes, 0, "test requires pending transport output")
        await asyncio.sleep(0.05)
        self.assertEqual(len(relay._connections), 1)
        handler_task = next(iter(relay._connections))
        self.assertFalse(handler_task.done(), "handler must be waiting for graceful close")
        await asyncio.wait_for(relay.close(), timeout=1)
        received = await asyncio.wait_for(reader.read(), timeout=1)
        self.assertLess(len(received), relay.output_bytes)
        writer.close()
        await writer.wait_closed()

    async def test_streams_are_isolated_between_clients(self):
        async def handler(reader, writer):
            identity = await reader.readline()
            writer.write(b"reply:" + identity)
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        await self.start_relay()

        async def request(identity):
            reader, writer = await asyncio.open_unix_connection(self.listen)
            writer.write(identity + b"\n")
            await writer.drain()
            result = await reader.readline()
            writer.close()
            await writer.wait_closed()
            return result

        replies = await asyncio.gather(request(b"alpha"), request(b"beta"))
        self.assertEqual(replies, [b"reply:alpha\n", b"reply:beta\n"])

    async def test_upstream_failure_is_connection_local_and_listener_cleans_up(self):
        relay = await self.start_relay()
        reader, writer = await asyncio.open_unix_connection(self.listen)
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"")
        writer.close()
        await writer.wait_closed()

        async def handler(reader, writer):
            writer.write(await reader.read())
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        reader, writer = await asyncio.open_unix_connection(self.listen)
        writer.write(b"still alive")
        await writer.drain()
        writer.write_eof()
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"still alive")
        writer.close()
        await writer.wait_closed()

        await relay.close()
        self.assertFalse(self.listen.exists())

    async def test_never_removes_preexisting_or_replaced_paths(self):
        self.listen.write_text("owned by someone else")
        relay = UnixStreamRelay(self.listen, self.upstream)
        with self.assertRaises(OSError):
            await relay.start()
        self.assertEqual(self.listen.read_text(), "owned by someone else")
        self.listen.unlink()
        existing_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        occupied = UnixStreamRelay(self.listen, self.upstream)
        try:
            existing_listener.bind(str(self.listen))
            existing_listener.listen()
            original = self.listen.lstat()
            with self.assertRaises(OSError):
                await occupied.start()
            current = self.listen.lstat()
            self.assertTrue(self.listen.is_socket())
            self.assertEqual((current.st_dev, current.st_ino),
                             (original.st_dev, original.st_ino))
        finally:
            await occupied.close()
            existing_listener.close()
            if self.listen.exists():
                self.listen.unlink()

        relay = await self.start_relay()
        self.listen.unlink()
        self.listen.write_text("replacement")
        await relay.close()
        self.assertEqual(self.listen.read_text(), "replacement")

    async def test_half_close_flushes_request_before_response(self):
        async def handler(reader, writer):
            payload = await reader.read()
            writer.write(b"finished:" + payload)
            await writer.drain()
            writer.close()
            await writer.wait_closed()

        await self.listen_upstream(handler)
        await self.start_relay()
        reader, writer = await asyncio.open_unix_connection(self.listen)
        writer.write(b"request")
        await writer.drain()
        writer.write_eof()
        self.assertEqual(await asyncio.wait_for(reader.read(), timeout=1), b"finished:request")
        writer.close()
        await writer.wait_closed()


if __name__ == "__main__":
    unittest.main()
