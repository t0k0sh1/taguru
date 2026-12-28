"""Reads through wrapper elements to the content a reader of the file sees,
in a part ``python-docx`` or ``python-pptx`` parsed. Nothing is moved: lxml
re-links a moved subtree at a cost that grows with the namespace
declarations around it. The TypeScript twin is ``xml-wrappers.ts``."""

from __future__ import annotations

from collections.abc import Callable, Iterable, Iterator
from typing import Any, Final

_MC: Final = "{http://schemas.openxmlformats.org/markup-compatibility/2006}"
MC_ALTERNATE_CONTENT: Final = f"{_MC}AlternateContent"
_MC_CHOICE: Final = f"{_MC}Choice"
_MC_FALLBACK: Final = f"{_MC}Fallback"
MC_ALTERNATIVE_TAGS: Final = frozenset({_MC_CHOICE, _MC_FALLBACK})


def shown_alternative(alternate_content: Any) -> Any | None:
    """The one alternative Office shows: the first choice, or the fallback
    when there is none (ADR 0064 §2.1)."""
    shown = alternate_content.find(_MC_CHOICE)
    return alternate_content.find(_MC_FALLBACK) if shown is None else shown


def shown_children(parent: Any, content_of: Callable[[Any], Iterable[Any] | None]) -> Iterator[Any]:
    """``parent``'s children in document order, with the elements
    ``content_of`` gives in the place of each child it gives any for,
    wrappers among that content included; ``None`` yields the child itself."""
    pending = [iter(parent)]
    while pending:
        for child in pending[-1]:
            content = content_of(child)
            if content is None:
                yield child
            else:
                pending.append(iter(content))
                break
        else:
            pending.pop()
