"""Read side-volume records at their positions in the guest serial stream."""


def recording_lines(path):
    with path.open(errors="replace") as serial:
        disk = None
        try:
            for line in serial:
                if not line.startswith("agent.trace-block "):
                    yield line
                    continue
                if disk is None:
                    disk = path.with_name("turns.raw").open("rb")
                    if disk.readline(64) != b"agent-turn-trace-v1\n":
                        raise ValueError("unexpected component trace volume")
                _, offset, length = line.split()
                disk.seek(int(offset))
                block = disk.read(int(length))
                if len(block) != int(length) or not block.endswith(b"\n"):
                    raise ValueError(f"incomplete trace block at {offset}")
                yield from block.decode("ascii").splitlines()
        finally:
            if disk:
                disk.close()
