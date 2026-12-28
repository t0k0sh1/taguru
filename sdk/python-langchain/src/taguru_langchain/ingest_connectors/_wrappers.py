"""Replaces wrapper elements by the content a reader of the file sees, in a
part ``python-docx`` or ``python-pptx`` parsed, so their own walks read it.
The TypeScript twin is ``xml-wrappers.ts``."""

from __future__ import annotations

from collections.abc import Callable, Collection
from typing import Any, Final

_MC: Final = "{http://schemas.openxmlformats.org/markup-compatibility/2006}"
MC_ALTERNATE_CONTENT: Final = f"{_MC}AlternateContent"
_MC_CHOICE: Final = f"{_MC}Choice"
_MC_FALLBACK: Final = f"{_MC}Fallback"


def shown_alternative(alternate_content: Any) -> list[Any]:
    """The children of the one alternative Office shows: the first choice,
    or the fallback when there is none (ADR 0064 §2.1)."""
    shown = alternate_content.find(_MC_CHOICE)
    if shown is None:
        shown = alternate_content.find(_MC_FALLBACK)
    return [] if shown is None else list(shown)


def replace_wrappers_by_content(
    root: Any,
    wrapper_tags: Collection[str],
    content_of: Callable[[Any, Any], list[Any] | None],
) -> None:
    """Puts, everywhere below ``root``, the elements ``content_of(wrapper,
    parent)`` gives in the place of each element tagged as one of
    ``wrapper_tags``, wrappers among that content included; ``None`` leaves
    the element where it is."""
    replaced: set[Any] = set()
    for wrapper in list(root.iter(*wrapper_tags)):
        parent = wrapper.getparent()
        if wrapper in replaced or parent is None:
            continue
        content = content_of(wrapper, parent)
        if content is None:
            continue
        pending = content[::-1]
        while pending:
            element = pending.pop()
            inner = content_of(element, parent) if element.tag in wrapper_tags else None
            if inner is None:
                wrapper.addprevious(element)
            else:
                replaced.add(element)
                pending.extend(reversed(inner))
        parent.remove(wrapper)
