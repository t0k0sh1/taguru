"""Reads through wrapper elements to the content a reader of the file sees,
in a part ``python-docx`` or ``python-pptx`` parsed. Nothing is moved, and
children are selected by tag inside lxml: moving a subtree costs time that
grows with the namespace declarations around it, and reading the tag of an
element in a namespace the file chose costs the length of that namespace.
The TypeScript twin is ``xml-wrappers.ts``."""

from __future__ import annotations

from collections.abc import Callable, Iterable, Iterator
from itertools import chain
from typing import Any, Final

_MC: Final = "{http://schemas.openxmlformats.org/markup-compatibility/2006}"
MC_ALTERNATE_CONTENT: Final = f"{_MC}AlternateContent"
_MC_CHOICE: Final = f"{_MC}Choice"
_MC_FALLBACK: Final = f"{_MC}Fallback"
MC_ALTERNATIVE_TAGS: Final = (_MC_CHOICE, _MC_FALLBACK)


def shown_alternative(alternate_content: Any) -> Any | None:
    """The one alternative Office shows: the first choice, or the fallback
    when there is none (ADR 0064 §2.1)."""
    shown = alternate_content.find(_MC_CHOICE)
    return alternate_content.find(_MC_FALLBACK) if shown is None else shown


def shown_children(
    parent: Any,
    wanted_tags: Iterable[str],
    wrapper_tags: Iterable[str],
    holders_of_content: Callable[[Any], Iterable[Any]],
) -> Iterator[Any]:
    """``parent``'s children tagged as one of ``wanted_tags``, in document
    order, with, in the place of each child tagged as one of
    ``wrapper_tags``, the wanted children of the elements
    ``holders_of_content`` gives for it, wrappers among those read through
    in turn. No other child is looked at."""
    wrappers = frozenset(wrapper_tags)
    tags = (*wanted_tags, *wrappers)
    pending = [parent.iterchildren(*tags)]
    while pending:
        for child in pending[-1]:
            if child.tag not in wrappers:
                yield child
            else:
                pending.append(
                    chain.from_iterable(
                        holder.iterchildren(*tags) for holder in holders_of_content(child)
                    )
                )
                break
        else:
            pending.pop()
