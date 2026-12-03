"""Declared-store entities.

These are the shapes the application layer reads and writes, and — because
every surface is generated from one registry — they are also the shapes the
REST, CLI and MCP surfaces return. One definition, three transports.
"""

from __future__ import annotations

import re
from datetime import datetime
from typing import Annotated, Any, Literal

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    StringConstraints,
    field_validator,
    model_validator,
)

from vogt.core.principal import ActorKind

LifecycleState = Literal["incubating", "active", "maintenance", "archived"]
#: `not_applicable` is not stored on a project row: it is what a project that
#: never adopted the contract *reports*. The three stored values are
#: what a check found; the fourth is what a reader is told when no check was
#: ever asked for.
ComplianceStatus = Literal[
    "compliant", "non_compliant", "not_checked", "not_applicable"
]
TrustState = Literal["verified", "stale", "unverified", "disputed"]

#: Lookaround and backreferences compile in Python but not in the Rust regex
#: crate the engine matches with, so a pattern carrying one is refused.
_UNSUPPORTED_REGEX = re.compile(r"\(\?<=|\(\?<!|\(\?=|\(\?!|\(\?P=|\(\?\(|\\[1-9]")

#: Whether a project's work model is the forge's (decision 1). Set by
#: an explicit act — `project.import`'s clone+consolidate, `forge.link`, and
#: `forge.publish` — never inferred per call from what tokens
#: happen to resolve. On a `linked` project the work items *are* the upstream
#: issues joined to the local overlay, and the write verbs write through.
LinkState = Literal["unlinked", "linked"]

WorkKind = Literal["feature", "bug", "chore", "question"]
Priority = Literal["p0", "p1", "p2", "p3", "p4"]
Effort = Literal["xs", "s", "m", "l", "xl"]
Origin = Literal["created", "adopted", "observed"]
#: The typed edges out of a work item. The first four are declared by hand
#: (`work relate`). `implemented_by` is the exception: it is **observed only**
#: — the forge sync reads it from a PR's closing keywords and branch
#: name and it points at a PR subject, so `work relate` refuses it. Unlike
#: `depends_on` it never blocks completion; it informs, it does not enforce.
RelationKind = Literal[
    "depends_on", "relates_to", "duplicate_of", "parent_of", "implemented_by"
]

#: Relation kinds a person may declare by hand. `implemented_by` is absent:
#: it is a fact the forge reports, never one typed in.
DECLARABLE_RELATION_KINDS: frozenset[str] = frozenset(
    {"depends_on", "relates_to", "duplicate_of", "parent_of"}
)
InitiativeState = Literal["open", "closed"]

#: A reason is required on every audited write and may not be blank.
#: Whitespace-only reasons are a way of technically complying while
#: explaining nothing, so they are stripped and then rejected.
Reason = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1)]

#: A non-empty single-line name.
Name = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1)]


class Entity(BaseModel):
    """Base for entities that cross a transport boundary."""

    model_config = ConfigDict(extra="forbid", frozen=True)


class Actor(Entity):
    """A human or an agent. Both are first-class."""

    id: str
    kind: ActorKind
    display_name: str
    identity_ref: str
    disabled: bool = False
    created_at: datetime


#: `{n}` in a landing branch pattern stands for the work item's number.
_BRANCH_NUMBER = "{n}"


class GitSourceLocation(Entity):
    """A git source: a clone URL and the repository's stable identity."""

    kind: Literal["git"]
    url: str
    repo: str


class GraftSourceLocation(Entity):
    """A graft source: a provider endpoint and the repository name on it."""

    kind: Literal["graft"]
    endpoint: str
    repo: str


class ProjectSource(Entity):
    """Where a project's source lives and how work lands (WI-4213).

    Mirrors the engine's `SourceDescriptor`. It carries no credential: the
    engine mints a scoped one at session start, and only for a project that
    states a source.
    """

    location: Annotated[
        GitSourceLocation | GraftSourceLocation, Field(discriminator="kind")
    ]
    #: A branch for git, a line for graft.
    ref: str = Field(min_length=1)
    landing: Literal["push_branch", "open_pr", "line"] = "push_branch"


class LandingPolicy(Entity):
    """How a worker's branch is cut and landed on this project.

    Recorded so a brief can state the rule and, later, so the engine can
    enforce it. Nothing here is enforced yet: a later item reads it.
    """

    #: The branch workers cut from and land onto.
    base_branch: str
    #: `{n}` is the work item number. Validated by compiling it with `{n}`
    #: replaced by `\d+`, so a pattern that could never match is refused.
    branch_pattern: str = r"^wi-{n}-[a-z0-9-]+$"
    worker_lands_by: Literal["push_branch", "open_pr"]
    merge_by: Literal["oversight", "operator"]
    #: A merge commit is refused outright: landing is a fast-forward or a rebase.
    merge_mode: Literal["fast_forward", "rebase"]
    linear_history: bool = True
    deploy_by: str = "operator"
    #: An initiative whose items cut from and land onto another long-lived
    #: branch, keyed by initiative id or slug (WI-1841): the Rust port lands
    #: on `rust-core`, not on `base_branch`.
    initiative_bases: dict[str, str] = {}
    #: Other long-lived branches a task may name as its base. A task that
    #: names one is taken at its word rather than overridden (WI-1841).
    long_lived_branches: list[str] = []
    #: The project's source, when it states one. A session's pod gets a
    #: credential scoped to this source and nothing else (WI-4213).
    source: dict[str, Any] | None = None

    @field_validator("source")
    @classmethod
    def _source_is_well_formed(
        cls, source: dict[str, Any] | None
    ) -> dict[str, Any] | None:
        if source is not None:
            ProjectSource.model_validate(source)
        return source

    def known_bases(self) -> frozenset[str]:
        """Every branch a worker on this project may cut from and land onto."""
        return frozenset(
            {
                self.base_branch,
                *self.initiative_bases.values(),
                *self.long_lived_branches,
            }
        )

    @field_validator("branch_pattern")
    @classmethod
    def _pattern_compiles(cls, pattern: str) -> str:
        compiled_from = pattern.replace(_BRANCH_NUMBER, r"\d+")
        try:
            re.compile(compiled_from)
        except re.error as exc:
            raise ValueError(
                f"branch_pattern {pattern!r} does not compile once {{n}} is "
                f"replaced with a number: {exc}"
            ) from exc
        return pattern


class ReviewPolicy(Entity):
    """How a review of this project's work is run. Guidance until enforced."""

    template: str = "claude"
    model: str = "opus"
    effort: str = "low"
    #: A review that names one of these models is refused once enforcement lands.
    never_models: list[str] = []
    budget_turns: int = 40


class VerificationPolicy(Entity):
    """Whether closing an item needs a verification record, and where."""

    required_for_done: bool = False
    #: The deploy lanes a verification must have been exercised on.
    lanes: list[str] = []


class AgentPolicy(Entity):
    """A project's agent policy, stored as data and shown in every session brief.

    `forbidden_text` and `merge_deploys_prod` are the two facts the session
    hooks refuse on. `landing`, `review` and `verification` are recorded so
    the brief can state them; nothing enforces them yet. Everything else is
    guidance the brief carries and nothing enforces: compliance stays a fact
    to read, never a precondition.
    """

    #: Regexes matched against commit messages, authors, trailers, PR text and
    #: branch names. They must compile as a Python regex and stay inside the
    #: dialect the engine's regex crate also implements, so a rule that could
    #: never match — or would match differently where it is enforced — is
    #: refused at the write rather than silently doing nothing later.
    forbidden_text: list[str] = []
    #: This project's merges deploy production, so a hook refuses `gh pr merge`
    #: from an agent. A person is not refused.
    merge_deploys_prod: bool = False
    #: The branches a merge onto counts as deploying. Empty means `main`.
    main_branches: list[str] = []
    #: The branch a session's own worktree is cut from (WI-1298): the
    #: project's integration branch. Empty means `main`. Guidance for the
    #: worktree, not a fact a hook refuses on.
    base_branch: str = ""
    #: How a commit should be attributed, in the project's own words.
    commit_identity: str = ""
    #: The short named block that says how this project is tested.
    test_recipe: str = ""
    #: How the project actually runs where it is deployed — separate
    #: services, split topologies — in the project's own words. A reviewer is
    #: shown it, because a test that passes in-process says nothing about a
    #: deployment that runs the same code as a separate service.
    deployed_setup: str = ""
    #: Free-text rules. Guidance only; a hook never reads these.
    rules: list[str] = []
    #: Minutes of running a worker session may accumulate across all its turns
    #: before the engine hibernates it at a turn boundary (WI-1281). Added to
    #: the default budget a start gets; None, the default, is no such limit.
    session_wall_clock_minutes: int | None = None
    #: Absent means the project states no landing rule, and the brief says none.
    landing: LandingPolicy | None = None
    review: ReviewPolicy | None = None
    verification: VerificationPolicy | None = None

    def with_base(self, base: str) -> AgentPolicy:
        """This policy for work that cuts from and lands onto `base` (WI-1841).

        The landing rule's base and the worktree's base move together, so the
        brief, the worktree and the conflict check all name the same branch.
        """
        if self.landing is None or self.landing.base_branch == base:
            return self
        return self.model_copy(
            update={
                "base_branch": base,
                "landing": self.landing.model_copy(update={"base_branch": base}),
            }
        )

    @field_validator("session_wall_clock_minutes")
    @classmethod
    def _positive_minutes(cls, minutes: int | None) -> int | None:
        if minutes is not None and minutes <= 0:
            raise ValueError("session_wall_clock_minutes must be positive")
        return minutes

    @field_validator("forbidden_text")
    @classmethod
    def _patterns_compile(cls, patterns: list[str]) -> list[str]:
        for pattern in patterns:
            try:
                re.compile(pattern)
            except re.error as exc:
                raise ValueError(
                    f"forbidden_text pattern {pattern!r} does not compile: {exc}"
                ) from exc
        return patterns

    def check_engine_dialect(self) -> None:
        """Refuse a pattern the engine's regex crate cannot match.

        The engine matches with the Rust regex crate, which has no lookaround,
        no backreferences and no conditional or named-group definitions. A
        pattern Python accepts but the engine would skip is a rule that never
        fires, so a write refuses it.

        This is a write-time check and not a field validator on purpose: a
        project stored before the rule existed must still load, and the engine
        skips a pattern it cannot compile rather than refusing every command.
        """
        for pattern in self.forbidden_text:
            unsupported = _UNSUPPORTED_REGEX.search(pattern)
            if unsupported is not None:
                raise ValueError(
                    f"forbidden_text pattern {pattern!r} uses {unsupported.group(0)!r},"
                    " which the engine's regex dialect does not support"
                    " (no lookaround, no backreferences)"
                )


class Project(Entity):
    """One explicitly registered repository or folder."""

    id: str
    slug: str
    name: str
    root_path: str
    repo_url: str | None = None
    lifecycle_state: LifecycleState = "active"
    current_version: str | None = None
    contract_version: str | None = None
    compliance_status: ComplianceStatus = "not_checked"
    compliance_checked_at: datetime | None = None
    #: What an agent working here is told, and — for the two enforced facts —
    #: what its session hooks refuse. Empty means the project states none.
    agent_policy: AgentPolicy = AgentPolicy()
    #: When this project opted into the contract. Null is the
    #: ordinary case and carries no fault: the contract is something a
    #: project adopts, not something it is measured against by default.
    contract_adopted_at: datetime | None = None
    write_back: Literal["none", "comment_only", "full"] = "none"
    #: `linked` means this project's work items are its upstream issues
    #: Persisted, and set only by an explicit act — import's
    #: clone+consolidate or `forge.link` — so "is this linked" has one
    #: answer everywhere rather than one per credential lookup.
    link_state: LinkState = "unlinked"
    exclusions: list[str] = []
    trust_state: TrustState = "unverified"
    created_at: datetime
    updated_at: datetime


class Label(Entity):
    """A free-form tag, shared per instance and GitHub-label aligned."""

    id: str
    name: str
    color: str | None = None
    created_at: datetime


class Initiative(Entity):
    """A cross-project epic, carrying weight that feeds ranking."""

    id: str
    slug: str
    title: str
    body: str = ""
    state: InitiativeState = "open"
    weight: int = 0
    created_at: datetime
    updated_at: datetime


class Relation(Entity):
    """One typed edge out of a work item."""

    kind: RelationKind
    related_id: str
    related_ref: str
    related_title: str
    related_state: str


CommentKind = Literal["note", "handoff", "verdict", "verification"]


class HandoffFields(BaseModel):
    """The structured half of a hand-off comment (design C11).

    Every field is optional: a hand-off records what the writer knows, and a
    field left out means "not stated", not "empty on purpose". Free text stays
    on the comment body.
    """

    model_config = ConfigDict(extra="forbid")

    branch: str | None = None
    head_sha: str | None = None
    base: str | None = None
    done: list[str] = []
    remaining: list[str] = []
    touch_points: list[str] = []
    gates_run: list[str] = []
    blockers: list[str] = []
    session: str | None = None


class VerdictFields(BaseModel):
    """The structured half of a review verdict (WI-1319, design §2.2).

    `verdict="blockers"` names at least one blocker. `reviewer_session` and
    `reviewer_started_by` are filled by the core from the acting session's
    record; values a caller supplies are ignored.
    """

    model_config = ConfigDict(extra="forbid")

    head_sha: str
    base: str | None = None
    verdict: Literal["no_blockers", "blockers"]
    blockers: list[str] = []
    deployment_paths_covered: list[str] = []
    reviewer_session: str | None = None
    reviewer_started_by: Literal["person", "oversight"] | None = None

    @model_validator(mode="after")
    def _blockers_named(self) -> VerdictFields:
        if self.verdict == "blockers" and not self.blockers:
            msg = "a blockers verdict names at least one blocker"
            raise ValueError(msg)
        return self


class VerificationFields(BaseModel):
    """The structured half of a verification (WI-1319, design §2.2).

    `by` is filled by the core from the acting actor; a supplied value is
    ignored.
    """

    model_config = ConfigDict(extra="forbid")

    head_sha: str | None = None
    lane: str
    what: str
    evidence: str
    by: str | None = None


class Comment(Entity):
    """A remark on a work item, attributed to an actor.

    `kind` is `note` for an ordinary remark, `handoff` for the structured
    hand-off a fresh session starts from (design C11), `verdict` for a
    review verdict and `verification` for a check someone other than the
    worker ran. Each structured field set is present only on its own kind.
    """

    id: str
    work_item_id: str
    actor_id: str
    actor_display_name: str
    body: str
    created_at: datetime
    kind: CommentKind = "note"
    handoff: HandoffFields | None = None
    verdict: VerdictFields | None = None
    verification: VerificationFields | None = None


class WorkItem(Entity):
    """The unit of work.

    `ref` is the short human- and agent-facing handle (`WI-7`). Ids are
    ULID-shaped and stable; refs are what somebody actually types.
    """

    id: str
    ref: str
    kind: WorkKind
    title: str
    body: str = ""
    state: str
    priority: Priority = "p2"
    effort: Effort | None = None
    project_id: str | None = None
    project_slug: str | None = None
    initiative_id: str | None = None
    origin: Origin = "created"
    trust_state: TrustState = "unverified"
    assignee_actor_id: str | None = None
    assignee_identity_ref: str | None = None
    labels: list[str] = []
    relations: list[Relation] = []
    #: Set when the native item migrated upstream on link/publish: the
    #: subject key that is now the item. A superseded row is retired, not
    #: deleted — it anchors its comments, relations, ledger rows and audit
    #: trail, resolves by ref for anyone following an old trail, and is
    #: excluded from every work view so each issue is counted exactly once.
    superseded_by: str | None = None
    created_at: datetime
    updated_at: datetime


class Suppression(Entity):
    """An audited decision that an observed subject is not work.

    Lives in the declared store because it is a decision, not an
    observation — which is exactly why it survives re-observation of the same
    subject, and why a dismissal recorded in the evidence store could never
    have worked.
    """

    id: str
    match_kind: Literal["exact", "pattern"]
    subject_key_or_pattern: str
    scope_project_id: str | None = None
    scope_project_slug: str | None = None
    actor_id: str
    actor_identity_ref: str | None = None
    reason: str
    created_at: datetime
    revoked_at: datetime | None = None
    revoked_reason: str | None = None

    @property
    def active(self) -> bool:
        return self.revoked_at is None


class ContractExemption(Entity):
    """A declared statement that a criterion cannot apply to a project.

    A criterion a project *has not met* and one it *cannot meet by
    construction* are different facts, and a single word for both makes the
    word useless. A Cargo workspace has no root `src/`; saying so is a
    declaration with an author and a reason, not a silent exemption, which is
    why this is a declared-store row and an audited write rather than a
    heuristic about the ecosystem.
    """

    id: str
    project_id: str
    project_slug: str | None = None
    rule: str
    target: str
    reason: str
    declared_by: str
    declared_at: datetime


class WorkOverlay(Entity):
    """The vogt-local half of an upstream-truth work item (decision 2).

    Keyed by the upstream subject key, not a `wrk_*` id, because on a linked
    project there is no declared row: the observed mirror is the truth for
    title/body/labels/open-closed, and this carries only what must never
    cross the boundary — rank, a workflow state richer than open/closed, and
    priority/effort/assignee/initiative. Writing any of it produces zero
    provider calls, and that invariant is pinned by test.
    """

    subject_key: str
    project_id: str
    rank: float | None = None
    workflow_state: str | None = None
    priority: Priority | None = None
    effort: Effort | None = None
    assignee_actor_id: str | None = None
    initiative_id: str | None = None
    #: Branches a Vogt-started session declared it would work this item on
    #: The *declared* half of the branch binding — additive and
    #: forward-only: recording one never touches git, and it is kept
    #: separate from the `git.branch` observations a sweep collects so the two
    #: can disagree as drift rather than one silently overwriting the
    #: other.
    branches: list[str] = []
    created_at: datetime
    updated_at: datetime


class WorkLink(Entity):
    """The maintained link from adopted work back to what was observed."""

    work_item_id: str
    subject_key: str
    origin_kind: str
    source_url: str | None = None
    relation: Literal["completion", "reference"] = "completion"
    created_at: datetime


class CodingSession(Entity):
    """A terminal the engine runs, and what Vogt started it for.

    The *declared* half of a session: Vogt asked for it, with a reason, and
    the write is audited like any other. The engine keeps the live half —
    activity state, scrollback, exit code — and is asked for it, because a
    cached copy of somebody else's running state is wrong the moment it is
    written.

    `work_item_id` is `None` for a session opened on a project, which is the
    other half of the registry-owned `cwd` rule: every session has a project
    and a `cwd` the registry recorded, and only some have an item.
    """

    id: str
    engine_session_id: str
    project_id: str
    work_item_id: str | None = None
    actor_id: str
    cwd: str
    template: str | None = None
    #: What was *asked for*, not what the agent is using now. A
    #: session whose operator typed `/model` at the prompt has moved on and
    #: this field will not know — the same line drawn around activity: live
    #: state is the engine's, never a cached copy here.
    model: str | None = None
    effort: str | None = None
    reason: str
    started_at: datetime
    stopped_at: datetime | None = None
    #: Start provenance (WI-1323, design §2.4 and §3), facts about the start
    #: that are never updated. `purpose` is the dispatch purpose the start
    #: named. `started_by_session` is the engine id of the session that
    #: started this one, and `started_by_kind` is `person` for a person's
    #: start, otherwise the starting session's engine role at that moment
    #: (`oversight` or `worker`). Both are read from the caller's verified
    #: identity, never from its parameters. All three are None on a session
    #: from before migration 0024.
    purpose: str | None = None
    started_by_session: str | None = None
    started_by_kind: Literal["person", "oversight", "worker"] | None = None
    #: Never compact this session on a cold wake (WI-2037): a wake always
    #: resumes its full transcript, whatever the deployment's setting. False
    #: on a session from before migration 0028.
    cold_wake_opt_out: bool = False


class Token(Entity):
    """A scoped credential bound to an actor.

    Never carries the secret: only the hash is stored, and the secret is
    shown once at issue time. A model that could round-trip the credential
    is a model that leaks it into logs and API responses.
    """

    id: str
    actor_id: str
    actor_identity_ref: str | None = None
    name: str
    scopes: list[str]
    #: `api` for a minted or adopted token, `session` for one a password
    #: login produced (expiring, revoked by `auth.logout`), `agent` for a
    #: coding session's own token. Checked identically at authentication.
    kind: Literal["api", "session", "agent"] = "api"
    created_at: datetime
    expires_at: datetime | None = None
    last_used_at: datetime | None = None
    revoked_at: datetime | None = None
    revoked_reason: str | None = None

    @property
    def active(self) -> bool:
        return self.revoked_at is None


class PasswordCredential(Entity):
    """A human's login: a username, the scopes a login grants, and nothing else.

    The hash is deliberately not on the model. It is written and read by the
    storage layer alone, so no listing, result or audit payload can carry it.
    """

    actor_id: str
    actor_identity_ref: str | None = None
    username: str
    scopes: list[str]
    created_at: datetime
    updated_at: datetime


class AuthDecision(Entity):
    """One allow or deny, recorded."""

    id: str
    at: datetime
    decision: Literal["allow", "deny"]
    reason_code: str
    operation: str
    scope: str | None = None
    actor_id: str | None = None
    token_id: str | None = None
    identity_ref: str | None = None
    transport: str
    detail: str | None = None


class WriteBackRecord(Entity):
    """One thing Vogt said to a forge, and what came back.

    Recorded even when it was skipped, because "we did not speak" is the
    answer for almost every project and should be visible as a decision
    rather than as an absence.
    """

    id: str
    at: datetime
    project_id: str | None = None
    work_item_id: str | None = None
    actor_id: str
    action: Literal["create", "comment", "label", "close", "reopen"]
    subject_key: str | None = None
    policy: str
    outcome: Literal["attempted", "succeeded", "failed", "skipped"]
    reason: str
    detail: str | None = None
    source_url: str | None = None


class ForgeAccount(Entity):
    """An actor's own forge identity, linked so writes are attributed to them.

    Deliberately carries no token field. The encrypted PAT lives only in the
    `forge_accounts.encrypted_token` column and is read through a dedicated
    secret accessor, so this entity — which crosses every transport boundary —
    can never carry a credential back out. `login` and `scopes` are the
    cleartext columns a status read needs without touching the key.
    """

    actor_id: str
    host: str
    login: str
    scopes: str
    created_at: datetime
    updated_at: datetime


class DriftProposal(Entity):
    """A machine-raised question, resolved by a human or an agent."""

    id: str
    kind: str
    subject_kind: str
    subject_id: str
    project_id: str | None = None
    project_slug: str | None = None
    summary: str
    evidence_observation_id: str | None = None
    evidence_snapshot: dict[str, object] = {}
    proposed_change: dict[str, object] = {}
    status: Literal["open", "accepted", "rejected", "contested"] = "open"
    opened_at: datetime
    superseded_at: datetime | None = None
    """When a later sweep stopped reproducing the condition that raised this.

    Set on an *open* proposal, and cleared again if the condition comes back.
    It resolves nothing: the proposal is still open, still human-gated
   , and still carries the snapshot it was raised with. It says only
    that fresher evidence exists and no longer says what the old evidence
    said — the reconciliation somebody did by hand across thirty-six
    proposals after WI-2's fix landed (#48).
    """
    superseded_detail: str | None = None
    resolved_by_actor_id: str | None = None
    resolved_by_identity_ref: str | None = None
    resolved_at: datetime | None = None
    resolution_reason: str | None = None


SweepOutcome = Literal["running", "ok", "partial", "failed"]
RefKind = Literal["path", "git", "declared", "inherited"]


class Sweep(Entity):
    """A coverage record: which collector looked at what, when, and how it went.

    The thing that makes "absent" different from "not collected".
    Absence may only be asserted inside a scope a completed sweep
    provably covered.
    """

    id: str
    collector: str
    scope: list[str]
    started_at: datetime
    finished_at: datetime | None = None
    outcome: SweepOutcome = "running"
    stats: dict[str, int] = {}
    detail: str | None = None


class Observation(Entity):
    """One immutable thing a collector found."""

    id: str
    sweep_id: str
    collector: str
    kind: str
    project_id: str | None = None
    subject_key: str
    payload: dict[str, object] = {}
    content_digest: str
    source_url: str | None = None
    promoted: bool = False
    observed_at: datetime


class InboxTriage(Entity):
    """The shared, audited decision attached to one Inbox occurrence."""

    entry_key: str
    state: Literal["active", "archived", "snoozed"] = "active"
    snooze_until: datetime | None = None
    actor_id: str
    actor_identity_ref: str | None = None
    decided_at: datetime
    occurrence_snapshot: dict[str, object] = {}


class ActorPreference(Entity):
    """One per-actor setting: a versioned JSON object under a namespaced key.

    Generic on purpose — the Inbox's saved filter is the first key, and the
    Board's and Backlog's saved filters can move onto the same row shape
    without another table."""

    actor_id: str
    key: str
    value: dict[str, object] = {}
    version: int
    updated_at: datetime


CharterScope = Literal["workspace", "project", "initiative"]


class Charter(Entity):
    """One version of a scope's standing instructions (WI-2038).

    Append-only: setting a charter writes the next version, so the history is
    the rows. An empty `body` is a cleared charter. The workspace charter has
    `scope_id` "", a project's is its id, an initiative's is its id.
    """

    scope_kind: CharterScope
    scope_id: str
    version: int
    body: str
    author_actor_id: str
    created_at: datetime
    reason: str


GrantKind = Literal["credential", "capability"]
GrantUses = Literal["once", "ttl"]
GrantMode = Literal["read", "write"]
GrantState = Literal["pending", "approved", "denied", "revoked"]


class SessionGrant(Entity):
    """One scoped item a person approved (or has yet to) for one session.

    WI-973 (`docs/design/oversight-grants.md`). A session asks — usually an
    overseer, for the worker it drives — and a person decides. The engine
    applies an approved credential grant to the live session and is the only
    thing that ever sees its value; this row holds names, never a value.
    `expired` is not a state: it is an approved grant past `expires_at`.
    """

    id: str
    target_engine_session_id: str
    kind: GrantKind
    var: str | None = None
    project_id: str | None = None
    secret_name: str | None = None
    capability: str | None = None
    uses: GrantUses = "once"
    ttl_seconds: int
    reason: str
    requested_by: str
    requested_at: datetime
    state: GrantState = "pending"
    decided_by: str | None = None
    decided_at: datetime | None = None
    decision_reason: str | None = None
    expires_at: datetime | None = None
    revoked_by: str | None = None
    revoked_at: datetime | None = None
    # WI-5134: `read` lets the session fetch the secret; `write` lets it store
    # one value there instead. Neither ever stands in for the other.
    mode: GrantMode = "read"

    def effective_state(
        self, now: datetime
    ) -> Literal["pending", "approved", "denied", "revoked", "expired"]:
        """`expired` for an approved grant past its expiry, else the state."""
        if (
            self.state == "approved"
            and self.expires_at is not None
            and self.expires_at <= now
        ):
            return "expired"
        return self.state


DecisionState = Literal["pending", "answered", "withdrawn"]


class DecisionOption(Entity):
    """One answer a decision offers; exactly one per decision is recommended."""

    label: str
    description: str = ""
    recommended: bool = False


class DecisionAnswer(Entity):
    """The option a person chose, and what they added."""

    label: str
    note: str = ""


class Decision(Entity):
    """A question an agent put to a person, with options (WI-1321).

    Shaped like `SessionGrant` so the Inbox and the person-only rule are
    reused (`docs/design/agent-harness-services.md` §2.3). Nothing is applied
    when it is answered: the asker reads the answer and acts through the op
    that checks the action. `expired` is not a state: it is a pending
    decision past `expires_at`, computed on read, and it implies no answer.
    """

    id: str
    asker_actor_id: str
    asker_session: str | None = None
    work_item_id: str | None = None
    question: str
    options: list[DecisionOption]
    context: str = ""
    state: DecisionState = "pending"
    answer: DecisionAnswer | None = None
    answered_by_actor_id: str | None = None
    created_at: datetime
    answered_at: datetime | None = None
    expires_at: datetime
    reason: str

    def effective_state(
        self, now: datetime
    ) -> Literal["pending", "answered", "withdrawn", "expired"]:
        """`expired` for a pending decision past its expiry, else the state."""
        if self.state == "pending" and self.expires_at <= now:
            return "expired"
        return self.state


WatchState = Literal["active", "fired", "failed", "cancelled", "expired"]


class Watch(Entity):
    """A session waiting on an event instead of polling for it (WI-2036).

    `trigger` is the validated trigger as JSON (`core.watches`); `kind` is
    its kind. The core's watch loop evaluates every active watch each pass
    and, when one fires, types a one-line notice into `target_session` —
    waking it first if it is hibernated. `expired` is stored once the loop
    sees an active watch past `expires_at`; `effective_state` also computes
    it on read so a listing never shows a lapsed watch as active.
    """

    id: str
    owner_actor_id: str
    target_session: str
    kind: str
    trigger: dict[str, Any]
    note: str = ""
    state: WatchState = "active"
    created_at: datetime
    expires_at: datetime
    fired_at: datetime | None = None
    outcome: dict[str, Any] | None = None
    attempts: int = 0
    last_error: str | None = None
    reason: str

    def effective_state(self, now: datetime) -> WatchState:
        if self.state == "active" and self.expires_at <= now:
            return "expired"
        return self.state


SessionReportKind = Literal["progress", "result", "question", "blocker"]


class SessionReportFields(BaseModel):
    """The structured half of a session report (WI-2039).

    Every field is optional, as on a hand-off: a field left out means "not
    stated". The text is the reporting agent's: untrusted data.
    """

    model_config = ConfigDict(extra="forbid")

    branch: str | None = None
    sha: str | None = None
    pr: str | None = None
    checks: list[str] = []
    blockers: list[str] = []
    next_step: str | None = None


class SessionReport(Entity):
    """A session's own short, typed report of where it is (WI-2039).

    `progress` while working, `result` when a deliverable is done, `question`
    or `blocker` when it needs someone. Keyed by the reporting engine session
    so the sweep and the digest can show the latest one per row; the work item
    is the one it was bound to (or named) when it reported.
    """

    id: str
    actor_id: str
    engine_session_id: str | None = None
    work_item_id: str | None = None
    kind: SessionReportKind
    summary: str
    fields: SessionReportFields = SessionReportFields()
    created_at: datetime


class DepRef(Entity):
    """One reference from a project to another project.

    Records *which projects reference which*, by filesystem path or
    repository URL, and stops there: no lockfile is parsed and no package
    version is resolved (r2 decision, ARCHITECTURE.md).
    """

    subject_key: str
    from_project_id: str
    from_project_slug: str | None = None
    ref_kind: RefKind
    raw_target: str
    manifest: str | None = None
    to_project_id: str | None = None
    to_project_slug: str | None = None
    observed_at: datetime


class AuditRecord(Entity):
    """One declared write, explained."""

    id: str
    txn_id: str
    revision: int
    actor_id: str
    actor_identity_ref: str
    operation: str
    entity_kind: str
    entity_id: str
    reason: str
    payload_digest: str
    at: datetime


class Event(Entity):
    """One row of the ordered notification feed.

    `seq` is the `/events` cursor — a single monotonic sequence over a single
    table, so no client ever merges orderings across the two stores.
    """

    seq: int
    kind: str
    entity_kind: str
    entity_id: str
    actor_id: str | None = None
    audit_id: str | None = None
    summary: dict[str, object] = {}
    at: datetime
