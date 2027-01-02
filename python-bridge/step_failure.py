"""Why a step failed, in words for the person who reads the report.

A text leaves this machine, and a value in a step's configuration can be a password. So a
text quotes no text or number from the configuration of the step or of the steps inside it,
apart from the names of settings, workflows, states and images. Of a command or a script it
does not quote the words either, only its programs and options; of code, not the literals.
This goes by what the text looks like, so it has limits: a value shorter than three
characters stays, a part cut out of a value in some other way, and what a command printed
on its own.
"""

import re
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from typing import Any

MAX_TEXT = 1000
_MAX_NAME = 100

NO_REASON = "The step did not succeed and gave no reason."

# What the library says when it has nothing to say.
_NOT_A_REASON = frozenset(
    {"All retry attempts exhausted", "Navigation failed to reach target states"}
)

_VALIDATION = re.compile(r"\d+ validation errors? for ")
_SETTING = re.compile(r"[\w.\-\[\]]+")

# Settings whose values are names or kinds, which a text may hold.
_NAMING_SETTINGS = frozenset(
    {
        "type",
        "workflowId",
        "stateId",
        "stateIds",
        "stateNames",
        "imageId",
        "imageIds",
        "imageName",
        "imageNames",
    }
)
# Shorter values are ordinary words' parts and numbers, not something to protect.
_MIN_PROTECTED = 3

# Settings a program may quote in part, and how to find the parts.
_COMMAND_SETTINGS = frozenset({"command", "script"})
_WORD = re.compile(r"[^\s=:,;|&()<>\"'`]+")
_OPTION = re.compile(r"-\w|--[\w\-]+")
_CODE_SETTINGS = frozenset({"code"})
_QUOTED = re.compile(r"""(["'])(.*?)\1""")
_NUMBER = re.compile(r"\d+")


@dataclass(frozen=True)
class StepFailure:
    """A step that failed. ``inner`` is the step inside it that failed first."""

    number: int | None
    name: str | None
    kind: str
    text: str
    inner: "StepFailure | None" = None

    def _title(self) -> str:
        title = "step" if self.number is None else f"step {self.number}"
        if self.name:
            return f"{title}, '{shorten(self.name, _MAX_NAME)}' ({self.kind}),"
        return f"{title} ({self.kind})"

    def sentence(self) -> str:
        """``Step 3, 'Save' (CLICK), failed: ...``"""
        title = self._title()
        return f"{title[0].upper()}{title[1:]} failed: {self.text}"

    def within(self) -> str:
        """The text of a step that failed because this one inside it did."""
        return f"In it, {self._title()} failed: {self.text}"


@dataclass
class Step:
    """A step in progress: what is said about it until it ends."""

    name: str | None
    kind: str
    config: Any = field(default_factory=dict)
    carried_out: bool = True
    _error: str | None = None
    _missing_image: str | None = None
    _inner: StepFailure | None = None

    def note_error(self, text: Any) -> None:
        """Keep the first error that is said about the step and gives a reason."""
        said = str(text or "").strip()
        if self._error is None and said and said not in _NOT_A_REASON:
            self._error = said

    def note_look(self, image: Any, found: bool) -> None:
        """The step has searched the screen for an image; its last look counts."""
        self._missing_image = None if found else str(image or "")

    def note_failure(self, failure: StepFailure) -> None:
        """A step inside this one failed."""
        if self._inner is None:
            self._inner = failure.inner or failure

    def failed(self, number: int | None, text: str) -> StepFailure:
        return StepFailure(number, self.name, self.kind, text, self._inner)

    def failure_text(self, otherwise: str | None = None) -> str:
        """Why the step failed. ``otherwise`` is said when nothing gave a reason."""
        if self._inner:
            return fit(self._inner.within())
        if self._error:
            return fit(plain(self._error, self.config))
        if otherwise:
            return fit(otherwise)
        if self._missing_image is not None:
            image = f" '{shorten(self._missing_image, _MAX_NAME)}'" if self._missing_image else ""
            return f"The image{image} was not found on the screen."
        return NO_REASON


_step: ContextVar[Step | None] = ContextVar("step", default=None)


def current_step() -> Step | None:
    """The innermost step in progress around the running code."""
    return _step.get()


@contextmanager
def in_step(step: Step | None) -> Iterator[None]:
    token = _step.set(step)
    try:
        yield
    finally:
        _step.reset(token)


def no_step() -> Any:
    return in_step(None)


def error_text(error: BaseException) -> str:
    """The text of an exception; its kind if it has none."""
    return str(error).strip() or type(error).__name__


def plain(text: str, config: Any = None) -> str:
    """An error's text as one line that ends like a sentence and quotes no setting."""
    settings = _invalid_settings(text)
    if settings is not None:
        return settings
    for value in sorted(_protected(config), key=len, reverse=True):
        text = re.sub(rf"(?<!\w){re.escape(value)}(?!\w)", "…", text)
    line = " ".join(text.split())
    return line if line.endswith((".", "!", "?", "…")) else f"{line}."


def fit(text: str, tail: str = "") -> str:
    """``text`` and ``tail``, with ``text`` cut so that both fit into one reason."""
    return shorten(text, MAX_TEXT - len(tail)) + tail


def shorten(text: str, length: int) -> str:
    return text if len(text) <= length else f"{text[: length - 1]}…"


def _invalid_settings(text: str) -> str | None:
    """Name the settings a pydantic error is about. Its own text quotes their values.

    It lists each one as a line with the setting, then an indented line with the fault.
    """
    if not _VALIDATION.search(text):
        return None
    lines = text.splitlines()
    names = [
        line
        for line, following in zip(lines[1:], lines[2:], strict=False)
        if _SETTING.fullmatch(line) and following.startswith("  ")
    ]
    if not names:
        return "A setting is missing or not valid."
    if len(names) == 1:
        return f"The setting '{shorten(names[0], _MAX_NAME)}' is missing or not valid."
    listed = ", ".join(f"'{shorten(name, _MAX_NAME)}'" for name in dict.fromkeys(names))
    return f"These settings are missing or not valid: {listed}."


def _protected(config: Any) -> set[str]:
    """Every value in a configuration, in the forms an error may quote it."""
    found: set[str] = set()
    if isinstance(config, dict):
        for key, value in config.items():
            if key in _NAMING_SETTINGS:
                continue
            found |= _protected(value)
            if isinstance(value, str) and key in _COMMAND_SETTINGS:
                found |= _protected(_command_words(value) + _quoted(value))
            elif isinstance(value, str) and key in _CODE_SETTINGS:
                found |= _protected(_NUMBER.findall(value) + _quoted(value))
    elif isinstance(config, list | tuple):
        for value in config:
            found |= _protected(value)
    elif isinstance(config, int | float) and not isinstance(config, bool):
        found |= _protected(str(config))
    elif isinstance(config, str):
        for value in (config, *config.splitlines()):
            value = value.strip()
            # The library replaces what is not ASCII; a file name or command is quoted by repr.
            for form in (value, value.encode("ascii", "replace").decode(), repr(value)[1:-1]):
                if len(form) >= _MIN_PROTECTED:
                    found.add(form)
    return found


def _command_words(command: str) -> list[str]:
    """The words of a command but the program each line begins with and the options' names."""
    words = [
        word
        for line in command.splitlines()
        for word in _WORD.findall(line)[1:]
        if not _OPTION.fullmatch(word)
    ]
    # An option and its value in one word, as in -psecret.
    joined = [word[2:] for word in words if word[0] == "-" and word[1:2] != "-"]
    # The parts of user:password@host.
    around_at = [part for word in words if "@" in word for part in word.split("@")]
    return words + joined + around_at


def _quoted(source: str) -> list[str]:
    return [text for _, text in _QUOTED.findall(source)]
