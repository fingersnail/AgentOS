# The native scheduler holds pending tasks between calls. Only the owner
# closes the loop. Each call installs its own interrupt callback.
class Runner:
    def __init__(self):
        self._loop = None
        self._interrupt_count = 0

    def get_loop(self):
        if self._loop is None:
            self._loop = _new_loop()
        if self._loop.is_closed():
            raise RuntimeError("Runner is closed")
        return self._loop

    def __enter__(self):
        self.get_loop()
        return self

    def __exit__(self, kind, value, traceback):
        self.close()

    def run(self, coro):
        loop = self.get_loop()
        if loop.is_running():
            raise RuntimeError("Runner.run() inside a running loop")
        self._interrupt_count = 0
        try:
            return loop._run(coro, self._on_sigint)
        except CancelledError:
            if self._interrupt_count:
                raise KeyboardInterrupt
            raise

    def _on_sigint(self, signum, frame, main_task):
        self._interrupt_count += 1
        if self._interrupt_count == 1 and not main_task.done():
            main_task.cancel()
            return
        raise KeyboardInterrupt

    def close(self):
        if self._loop is not None:
            self._loop.close()


def run(main):
    with Runner() as runner:
        return runner.run(main)
