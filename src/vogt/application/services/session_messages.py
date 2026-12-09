"""The session reply channel (WI-5314): `session.reply`, `session.messages`
and `session.inputs_recent`.

The Rust core serves these. Python keeps the models and the registry entries
so the two registries list the same operations with the same schemas; a call
that reaches the Python core is refused.
"""

from __future__ import annotations

from vogt.application.context import AppContext
from vogt.application.models import (
    SessionInputsRecentParams,
    SessionInputsRecentResult,
    SessionMessagesParams,
    SessionMessagesResult,
    SessionReplyParams,
    SessionReplyResult,
)
from vogt.errors import InvalidRequest

_RUST_ONLY = "{op} is served by the Rust core (WI-5314), not by the Python core"


def reply(ctx: AppContext, params: SessionReplyParams) -> SessionReplyResult:
    """Refused: served by the Rust core."""
    raise InvalidRequest(_RUST_ONLY.format(op="session.reply"))


def messages(ctx: AppContext, params: SessionMessagesParams) -> SessionMessagesResult:
    """An empty page: the Python core records no inputs, so no replies."""
    since = (params.since or "").strip() or "m0"
    return SessionMessagesResult(messages=[], next_cursor=since, truncated=False)


def inputs_recent(
    ctx: AppContext, params: SessionInputsRecentParams
) -> SessionInputsRecentResult:
    """Refused: served by the Rust core."""
    raise InvalidRequest(_RUST_ONLY.format(op="session.inputs_recent"))
