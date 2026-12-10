"""A TLS listener forwarding opaque bytes to one fixed loopback TCP port."""
import asyncio
import contextlib
from concurrent.futures import Future
import socket
import threading


async def copy(reader, writer, observed=None):
    while chunk := await reader.read(16384):
        writer.write(chunk)
        if observed is not None:
            observed(chunk)
        await writer.drain()


async def upload(client, upstream):
    try:
        await copy(client, upstream)
        upstream.write_eof()
    except (OSError, RuntimeError):
        upstream.close()


async def relay(client, downstream, upstream_port, observed=None):
    remote = None
    sender = None
    try:
        downstream.get_extra_info("socket").setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        source, remote = await asyncio.open_connection("127.0.0.1", upstream_port)
        remote.get_extra_info("socket").setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        sender = asyncio.create_task(upload(client, remote))
        await copy(source, downstream, observed)
    except (OSError, RuntimeError):
        downstream.transport.abort()
    finally:
        if sender:
            sender.cancel()
            await asyncio.gather(sender, return_exceptions=True)
        for writer in (remote, downstream):
            if writer:
                writer.close()
                with contextlib.suppress(OSError, asyncio.TimeoutError):
                    await asyncio.wait_for(writer.wait_closed(), 2)


@contextlib.contextmanager
def proxy(context, upstream_port, port=0, observer=None):
    ready = Future()

    async def serve():
        stop = asyncio.Event()
        async def accept(reader, writer):
            await relay(reader, writer, upstream_port, observer() if observer else None)
        async with await asyncio.start_server(accept, "127.0.0.1", port, ssl=context) as server:
            ready.set_result((server.sockets[0].getsockname()[1], asyncio.get_running_loop(), stop))
            await stop.wait()

    def run():
        try:
            asyncio.run(serve())
        except Exception as exc:
            if not ready.done():
                ready.set_exception(exc)
            else:
                raise

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    bound, loop, stop = ready.result(timeout=8)
    try:
        yield bound
    finally:
        loop.call_soon_threadsafe(stop.set)
        thread.join()
