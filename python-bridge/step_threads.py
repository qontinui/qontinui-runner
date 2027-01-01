"""Threads that carry the library's steps out, away from the bridge's event loop.

A step blocks its thread until it is done. One that navigates waits there for a workflow,
which the bridge carries out on its event loop, and the steps of that workflow need threads
in turn. So a step never runs on the bridge's loop, and there is no largest number of
threads: a step gets one that is free, or else a new one.

Threads are kept and used again, because the library opens a connection to the screen for
each thread it works on and never closes it.
"""

import asyncio
import contextvars
import threading
from collections.abc import Callable, Coroutine
from concurrent.futures import Future
from queue import SimpleQueue
from typing import Any, NamedTuple

from run_outcome import Work


class _Task(NamedTuple):
    step: Callable[[], Coroutine[Any, Any, bool]]
    context: contextvars.Context
    work: Work | None
    result: "Future[bool]"


class StepThreads:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._free: list[SimpleQueue[_Task]] = []  # The one used last comes last
        self.threads: list[threading.Thread] = []

    @property
    def all_free(self) -> bool:
        """No step is at work."""
        with self._lock:
            return len(self._free) == len(self.threads)

    async def carry_out(
        self, step: Callable[[], Coroutine[Any, Any, bool]], work: Work | None
    ) -> bool:
        """Carry ``step`` out on a thread with a loop of its own, in the caller's context.

        Cancelling this stops the waiting only: the step goes on until it returns by
        itself, and until then it counts as at work for ``work``.
        """
        task = _Task(step, contextvars.copy_context(), work, Future())
        # From here on ``cancel()`` cannot take the result's place.
        task.result.set_running_or_notify_cancel()
        thread = self._a_thread()
        if work is not None:
            work.begin_work()
        thread.put(task)
        return await asyncio.wrap_future(task.result)

    def _a_thread(self) -> "SimpleQueue[_Task]":
        with self._lock:
            if self._free:
                return self._free.pop()
            tasks: SimpleQueue[_Task] = SimpleQueue()
            thread = threading.Thread(
                target=self._work, args=(tasks,), name=f"step-{len(self.threads) + 1}", daemon=True
            )
            thread.start()
            self.threads.append(thread)
            return tasks

    def _work(self, tasks: "SimpleQueue[_Task]") -> None:
        with asyncio.Runner() as runner:
            while True:
                task = tasks.get()
                error: BaseException | None = None
                succeeded = False
                try:
                    succeeded = runner.run(task.step(), context=task.context)
                except BaseException as e:  # Whoever waits for the step has to hear of it
                    error = e
                # Both before the result is known, so that whoever acts on it finds them so.
                with self._lock:
                    self._free.append(tasks)
                if task.work is not None:
                    task.work.end_work()
                if error is not None:
                    task.result.set_exception(error)
                else:
                    task.result.set_result(succeeded)
                del task, error
