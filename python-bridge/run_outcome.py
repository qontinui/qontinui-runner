"""One run of an automation, and how it ended.

A ``Run`` collects what its end will say: whether a stop was asked for, whether the limit
was reached, how many steps have ended and which failed first. ``outcome`` turns that into
a status and a reason. Nothing here emits an event or carries out a step.

What the running code belongs to travels in a context variable, because several
threads take part: ``asyncio.run_coroutine_threadsafe`` and ``asyncio.to_thread`` both hand
the caller's context on.
"""

import threading
import time
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from enum import Enum
from typing import NamedTuple

from step_failure import StepFailure, current_step, fit, no_step

DEFAULT_LIMIT_SECONDS = 600.0

NAVIGATION = "navigation"  # The one kind of work outside a run that reads as running


class _Over(Enum):
    """What came first and so decides how the run ended."""

    WORK_DONE = "work done"
    STOP = "stop"
    LIMIT = "limit"


class Outcome(NamedTuple):
    status: str  # "completed" | "failed" | "timeout" | "cancelled"
    reason: str | None


class Work:
    """What was asked for by one command, and whether all of it has returned.

    Whoever does a part of it in another thread or on the event loop counts itself in
    (``begin_work``) and out (``end_work``). A future cannot say this: once cancelled it
    is done, while the library is still inside the step.
    """

    def __init__(self, kind: str) -> None:
        self.kind = kind  # As a sentence names it: "run", "navigation"
        self.lock = threading.RLock()
        self._at_work = 0  # threads and coroutines that have not returned yet
        self._returned = threading.Event()
        self._returned.set()
        self._called_off = False

    @property
    def over(self) -> bool:
        """No further step may start."""
        return self._called_off

    def request_stop(self) -> bool:
        """Ask for the stop, or give it up. False if it was over before."""
        with self.lock:
            was_on = not self._called_off
            self._called_off = True
            return was_on

    def begin_work(self) -> None:
        with self.lock:
            self._at_work += 1
            self._returned.clear()

    def end_work(self) -> None:
        with self.lock:
            self._at_work -= 1
            if self._at_work == 0:
                self._returned.set()

    @property
    def returned(self) -> bool:
        """Nothing of it is still at work."""
        return self._returned.is_set()

    def wait_returned(self, seconds: float) -> None:
        self._returned.wait(seconds)


class Run(Work):
    """One run, shared by the threads that take part in it.

    ``lock`` also covers sending the event that ends a step and the event that ends the
    run, so that the reason counts exactly the steps that were announced before it.
    """

    def __init__(
        self,
        number: str,
        workflow_id: str,
        limit_seconds: float = DEFAULT_LIMIT_SECONDS,
        initial_state_ids: list[str] | None = None,
    ) -> None:
        super().__init__("run")
        self.number = number
        self.workflow_id = workflow_id
        self.limit_seconds = limit_seconds
        self.initial_state_ids = initial_state_ids
        self.started_at = time.time()
        self.steps_ended = 0
        self.steps_carried_out = 0
        self.first_failure: StepFailure | None = None
        self.problem: str | None = None
        self.succeeded = False
        self._deadline = time.monotonic() + limit_seconds
        self._over: _Over | None = None
        self._over_event = threading.Event()

    # -- what ends it -------------------------------------------------------

    @property
    def over(self) -> bool:
        """No further step may start."""
        return self._over is not None

    def _end_by(self, what: _Over) -> bool:
        with self.lock:
            if self._over is not None:
                return False
            self._over = what
            self._over_event.set()
            return True

    def request_stop(self) -> bool:
        """Ask for the stop. False if something else ended the run before."""
        return self._end_by(_Over.STOP)

    def work_done(self, succeeded: bool, problem: str | None = None) -> None:
        """Its last step was carried out, or it could not be carried out at all."""
        with self.lock:
            if self._end_by(_Over.WORK_DONE):
                self.succeeded = succeeded
                if problem:
                    self.note_problem(problem)

    def wait_over(self) -> None:
        """Wait for the last step, a stop or the limit, whichever comes first."""
        if not self._over_event.wait(max(0.0, self._deadline - time.monotonic())):
            self._end_by(_Over.LIMIT)

    def pause_between_steps(self, seconds: float) -> None:
        self._over_event.wait(seconds)

    # -- what it did ----------------------------------------------------------

    def end_step(self, carried_out: bool = True) -> int:
        """Count a step that ended. Returns its number, from 1, in the order of ending."""
        with self.lock:
            self.steps_ended += 1
            if carried_out:
                self.steps_carried_out += 1
            return self.steps_ended

    def note_failure(self, failure: StepFailure) -> None:
        """A step of the run's own workflow failed."""
        with self.lock:
            if self.first_failure is None:
                self.first_failure = failure

    def note_problem(self, text: str) -> None:
        """Why the run's workflow could not be carried out."""
        with self.lock:
            if self.problem is None:
                self.problem = text

    def outcome(self, grace_seconds: float) -> Outcome:
        """How the run ended. ``grace_seconds`` is what its last step was given to return."""
        with self.lock:
            unfinished = (
                ""
                if self.returned
                else f" The work in progress was not finished {duration(grace_seconds)} later."
            )
            if self._over is _Over.STOP:
                after = (
                    f"after step {self.steps_ended}"
                    if self.steps_ended
                    else "before its first step had ended"
                )
                return Outcome("cancelled", f"Stopped by the user {after}.{unfinished}")
            if self._over is _Over.LIMIT:
                limit = duration(self.limit_seconds)
                return Outcome(
                    "timeout",
                    f"Stopped at the limit of {limit} for one run (pauses count).{unfinished}",
                )
            failed = self._failed_because()
            return Outcome("failed", fit(failed)) if failed else Outcome("completed", None)

    def _failed_because(self) -> str | None:
        if self.problem:
            return self.problem
        if self.steps_carried_out == 0:
            why = self.first_failure.text if self.first_failure else "The workflow has no steps."
            return f"No step was carried out: {why}"
        if self.first_failure:
            went_on = self.steps_ended > (self.first_failure.number or 0)
            tail = " The run went on to its last step." if went_on else ""
            return fit(self.first_failure.sentence(), tail)
        return None if self.succeeded else "The run did not succeed and gave no reason."


def duration(seconds: float) -> str:
    """``600`` -> ``10 minutes``, ``1`` -> ``1 second``."""
    in_minutes = seconds >= 60 and seconds % 60 == 0
    amount, unit = (seconds / 60, "minute") if in_minutes else (seconds, "second")
    return f"{amount:g} {unit}{'' if amount == 1 else 's'}"


class _Nowhere(Enum):
    UNSET = "unset"


_work: ContextVar[Work | None | _Nowhere] = ContextVar("work", default=_Nowhere.UNSET)


def current_work(default: Work | None = None) -> Work | None:
    """What the running code is a part of; ``default`` where nothing says."""
    work = _work.get()
    return default if isinstance(work, _Nowhere) else work


def current_run(default: Run | None = None) -> Run | None:
    """The run the running code belongs to, if any; ``default`` where nothing says."""
    work = current_work(default)
    return work if isinstance(work, Run) else None


@contextmanager
def belonging_to(work: Work | None) -> Iterator[None]:
    """Everything done here is a part of ``work``."""
    token = _work.set(work)
    try:
        yield
    finally:
        _work.reset(token)


@contextmanager
def by_itself(work: Work) -> Iterator[None]:
    """For what the runner asks for on its own: no part of a run, nor of a step."""
    with belonging_to(work), no_step():
        yield


def note_problem(text: str) -> None:
    """A workflow could not be carried out: tell the step that called it, else the run."""
    step = current_step()
    if step is not None:
        step.note_error(text)
        return
    run = current_run()
    if run is not None:
        run.note_problem(text)
