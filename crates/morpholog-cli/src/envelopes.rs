//! The report shapes the binary owns, as opposed to kernel or adapter
//! structs it serializes as-is.
//!
//! Fields are declared in alphabetical order. Field order is wire order,
//! and the goldens go through `serde_json::Value`, which sorts keys.

use morpholog_core::Compared;
use morpholog_core::WitnessBinding;
use serde::Serialize;
use uuid::Uuid;

/// `check --json`: the uniform findings report, and the route this
/// binary plans for each invariant. `invariants` is absent only when
/// parsing or validation left no programme to plan.
#[derive(Serialize)]
pub struct CheckReport {
    pub diagnostics: Vec<CheckDiagnostic>,
    pub file: String,
    /// `closed` or `open`, for the `--database-url` deployment; absent
    /// without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invariants: Option<Vec<CheckedInvariant>>,
    /// The files of a programme in parts, in programme order; absent for
    /// one file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parts: Option<Vec<String>>,
}

/// One invariant in programme order: `compiled` (checked in SQL) or
/// `interpreted` (checked by the kernel), for an interpreted one the
/// refusal that kept it out of SQL, and the cases admission checks.
#[derive(Serialize)]
pub struct CheckedInvariant {
    pub cases: CheckedCases,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<CheckRefusal>,
    pub route: &'static str,
}

/// Whether the impact plan bounds every change to the cases it touches
/// (`bound`), or some change checks the rule whole (`whole`, with the
/// construct responsible). A property of the plan, not of the route: an
/// execution route may widen a bounded check on its own.
#[derive(Serialize)]
pub struct CheckedCases {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub because: Option<String>,
    pub kind: &'static str,
}

/// Why an invariant is interpreted: a kind from the report's own closed
/// list, and the message `check -v` prints.
#[derive(Serialize)]
pub struct CheckRefusal {
    pub kind: &'static str,
    pub message: String,
}

macro_rules! check_codes {
    ($($variant:ident => $code:literal,)+) => {
        /// What `check` finds itself, beside the kernel's errors and hints.
        #[derive(Debug, Clone, Copy)]
        pub enum CheckCode { $($variant,)+ }

        impl CheckCode {
            pub const CODES: &'static [&'static str] = &[$($code),+];

            /// The finding's public code, under the promise `morpholog_core` makes for its own.
            pub fn code(self) -> &'static str {
                match self { $(Self::$variant => $code,)+ }
            }
        }
    };
}

check_codes! {
    SyntaxError => "syntax_error",
    ReservedPredicateMisdeclared => "reserved_predicate_misdeclared",
    AgainstItself => "against_itself",
    AgainstUnreadable => "against_unreadable",
    AgainstDeclaresDifferently => "against_declares_differently",
    StoredFieldCount => "stored_field_count",
    StoredFieldKind => "stored_field_kind",
    StoredFieldMoved => "stored_field_moved",
    StoredFieldsUnknown => "stored_fields_unknown",
    ProgrammeRetired => "programme_retired",
    StoredPredicateUndeclared => "stored_predicate_undeclared",
}

/// `inspect checkpoints`: the head, the checkpoints as stored, and their
/// witnesses judged; `witnesses` is absent when no checkpoint has one.
#[derive(Serialize)]
pub struct CheckpointsRead {
    pub head: morpholog_postgres::AuditHead,
    pub checkpoints: Vec<morpholog_postgres::Checkpoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub witnesses: Option<morpholog_postgres::WitnessesReport>,
}

/// One finding in `check --json`. A finding about a declaration names it
/// as `subject`. A finding with a source anchor carries the file it points
/// into, and byte offsets and 1-based line/column within that file.
#[derive(Serialize)]
pub struct CheckDiagnostic {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub message: String,
    pub severity: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<CheckSubject>,
}

/// The declaration a finding concerns.
#[derive(Serialize)]
pub struct CheckSubject {
    pub kind: &'static str,
    pub name: String,
}

impl CheckDiagnostic {
    pub fn new(
        severity: &'static str,
        code: &'static str,
        subject: Option<CheckSubject>,
        message: String,
        span: Option<morpholog_surface::Span>,
        source: &morpholog_surface::SourceText,
    ) -> Self {
        let Some(span) = span else {
            return Self {
                code,
                column: None,
                end: None,
                file: None,
                line: None,
                message,
                severity,
                start: None,
                subject,
            };
        };
        let at = source.locate(span.start);
        let (file, local) = source.local_span(&span);
        Self {
            code,
            column: Some(at.column),
            end: Some(local.end),
            file: Some(file.to_string()),
            line: Some(at.line),
            message,
            severity,
            start: Some(local.start),
            subject,
        }
    }
}

/// `hash`: the canonical rules-identity hash of a programme, from the
/// binary that reports it. A generated client pins both against the
/// stamps it was built with before its first call.
#[derive(Serialize)]
pub struct HashReport {
    pub hash: String,
    pub morpholog_version: &'static str,
    pub program: String,
}

/// `session`: the ready line, the only line a session emits unprompted.
/// `model_hash` is the rules hash the session pinned, for staleness checks.
/// `protocol` versions the wire, separately from the binary. `identity` is
/// `closed` when every actor needs a grant, `open` when an actor nobody
/// restricted may be asserted by any login.
#[derive(Serialize)]
pub struct SessionReady {
    pub identity: &'static str,
    pub model_hash: String,
    pub morpholog_version: &'static str,
    pub program: String,
    pub protocol: u32,
    pub status: &'static str,
}

impl SessionReady {
    pub fn new(model_hash: String, program: String, closed: bool) -> Self {
        Self {
            identity: if closed { "closed" } else { "open" },
            model_hash,
            morpholog_version: env!("CARGO_PKG_VERSION"),
            program,
            protocol: 1,
            status: "ready",
        }
    }
}

/// The per-row error receipt of `propose --batch` and `session`. The
/// stable `code` lets a caller decide on a retry without parsing prose.
/// `row` is the 1-based input line or request number, as on propose
/// receipts.
#[derive(Serialize)]
pub struct ErrorReceipt {
    pub code: ErrorCode,
    pub error: String,
    /// Which kernel error it was, on a `kernel_error` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// The one request key an `invalid_arguments` can point at, when
    /// there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter: Option<String>,
    pub row: u64,
    pub status: &'static str,
}

impl ErrorReceipt {
    pub fn new(code: ErrorCode, error: String, kind: Option<&'static str>, row: u64) -> Self {
        Self {
            code,
            error,
            kind,
            parameter: None,
            row,
            status: "error",
        }
    }

    /// Name the parameter an `invalid_arguments` refused.
    #[must_use]
    pub fn naming(mut self, parameter: Option<String>) -> Self {
        self.parameter = parameter;
        self
    }
}

/// The error object of a one-shot `propose` or `transact`, and of a batch
/// refused before its first row: the request as a whole failed. Same
/// stable `code` as a receipt, but no `row`. A caller may treat the
/// request as not committed only on one of these, never on silence.
#[derive(Serialize)]
pub struct RequestError {
    pub code: ErrorCode,
    pub error: String,
    /// Which kernel error it was, on a `kernel_error` only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// The one request key an `invalid_arguments` can point at, when
    /// there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter: Option<String>,
    pub status: &'static str,
}

impl RequestError {
    pub fn new(code: ErrorCode, error: String, kind: Option<&'static str>) -> Self {
        Self {
            code,
            error,
            kind,
            parameter: None,
            status: "error",
        }
    }

    /// Name the parameter an `invalid_arguments` refused.
    #[must_use]
    pub fn naming(mut self, parameter: Option<String>) -> Self {
        self.parameter = parameter;
        self
    }
}

/// The refusal of `audit checkpoint --covering`: the transition is
/// committed but outside the stable prefix this run could checkpoint, so
/// nothing was recorded. The one checkpoint failure with a code, because a
/// deliverer retries this one and investigates every other.
#[derive(Serialize)]
pub struct CheckpointRefusal {
    pub code: &'static str,
    pub error: String,
    pub status: &'static str,
    pub transition_id: Uuid,
    pub tree_size: i64,
}

impl CheckpointRefusal {
    pub fn not_covered(transition_id: Uuid, tree_size: i64) -> Self {
        Self {
            code: "transition_not_covered",
            error: format!(
                "transition {transition_id} is committed but outside this \
                 checkpoint's stable prefix (tree_size {tree_size}); nothing was \
                 recorded, retry after the prefix advances"
            ),
            status: "error",
            transition_id,
            tree_size,
        }
    }
}

/// Why `check --database-url`, `migrate` or `provision indexes` could not
/// produce its report: what it met before its first query of the
/// deployment. Nothing durable happened. `ALL` lets a test hold the
/// published `preflight_code` list to what the binary can emit.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum PreflightCode {
    ConnectFailed,
    NotInitialised,
    SchemaBelowBaseline,
    SchemaAhead,
    SchemaBehind,
    SchemaRecordAltered,
}

impl PreflightCode {
    pub const ALL: &'static [PreflightCode] = &[
        PreflightCode::ConnectFailed,
        PreflightCode::NotInitialised,
        PreflightCode::SchemaBelowBaseline,
        PreflightCode::SchemaAhead,
        PreflightCode::SchemaBehind,
        PreflightCode::SchemaRecordAltered,
    ];
}

/// The object those commands print on stdout, under JSON, in place of the
/// report they could not produce. The prose goes to stderr as well.
#[derive(Serialize)]
pub struct PreflightError {
    pub code: PreflightCode,
    pub error: String,
    pub status: &'static str,
}

impl PreflightError {
    pub fn new(code: PreflightCode, error: String) -> Self {
        Self {
            code,
            error,
            status: "error",
        }
    }
}

/// The closed set of per-row failure codes a batch or session can return.
/// `serialization_failure` and `deadlock_detected` are safe to re-submit;
/// the rest describe the row itself. Operational failures abort the run instead.
///
/// One list builds both the enum and the `ALL` slice a contract test
/// walks, so the published set cannot miss a code.
macro_rules! error_codes {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
        #[serde(rename_all = "snake_case")]
        pub enum ErrorCode {
            $($variant),+
        }

        impl ErrorCode {
            /// Every code, so a test can hold `result.json` to what
            /// the binary can actually emit.
            pub const ALL: &'static [ErrorCode] =
                &[$(ErrorCode::$variant),+];
        }
    };
}

/// The codes a proposal row can fail with, in a batch or a session: every
/// code except the session-only `unknown_operation`. A type, so a proposal
/// row cannot get a code outside the published `propose_error_code` set; a
/// test holds the schema to `ALL`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ProposeCode {
    ActorAssertionUnauthorised,
    /// The database connection failed while COMMIT was in flight, so
    /// the runtime cannot prove whether the proposal took effect. Read
    /// the record before re-submitting.
    CommitOutcomeUnknown,
    /// PostgreSQL aborted the transaction to break a lock cycle. Nothing
    /// was recorded; re-submit as is, as after a serialization failure.
    DeadlockDetected,
    DuplicateIntent,
    InvalidArguments,
    InvalidRequest,
    KernelError,
    /// No proposal commit became durable: the binary knows nothing
    /// changed. It says nothing about whether a decision was reached (a
    /// rejection whose record failed is this code too). Re-submit once
    /// the cause is fixed.
    NotCommitted,
    SerializationFailure,
    UnknownTransformation,
}

impl ProposeCode {
    pub const ALL: &'static [ProposeCode] = &[
        ProposeCode::ActorAssertionUnauthorised,
        ProposeCode::CommitOutcomeUnknown,
        ProposeCode::DeadlockDetected,
        ProposeCode::DuplicateIntent,
        ProposeCode::InvalidArguments,
        ProposeCode::InvalidRequest,
        ProposeCode::KernelError,
        ProposeCode::NotCommitted,
        ProposeCode::SerializationFailure,
        ProposeCode::UnknownTransformation,
    ];
}

impl From<ProposeCode> for ErrorCode {
    fn from(code: ProposeCode) -> Self {
        match code {
            ProposeCode::ActorAssertionUnauthorised => ErrorCode::ActorAssertionUnauthorised,
            ProposeCode::CommitOutcomeUnknown => ErrorCode::CommitOutcomeUnknown,
            ProposeCode::DeadlockDetected => ErrorCode::DeadlockDetected,
            ProposeCode::DuplicateIntent => ErrorCode::DuplicateIntent,
            ProposeCode::InvalidArguments => ErrorCode::InvalidArguments,
            ProposeCode::InvalidRequest => ErrorCode::InvalidRequest,
            ProposeCode::KernelError => ErrorCode::KernelError,
            ProposeCode::NotCommitted => ErrorCode::NotCommitted,
            ProposeCode::SerializationFailure => ErrorCode::SerializationFailure,
            ProposeCode::UnknownTransformation => ErrorCode::UnknownTransformation,
        }
    }
}

error_codes!(
    ActorAssertionUnauthorised,
    CommitOutcomeUnknown,
    DeadlockDetected,
    DuplicateIntent,
    InvalidArguments,
    InvalidRequest,
    KernelError,
    NotCommitted,
    SerializationFailure,
    UnknownOperation,
    UnknownTransformation,
);

/// `init`: day-zero provisioning outcome.
#[derive(Serialize)]
pub struct InitReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub least_privilege: Option<LeastPrivilegeReport>,
    pub schema: &'static str,
    pub status: &'static str,
}

/// The `--least-privilege` floor, as applied: the two group roles, and
/// the membership grants only the operator can decide (which login
/// roles the runtime and its read-only consumers actually use).
#[derive(Serialize)]
pub struct LeastPrivilegeReport {
    pub executor_role: String,
    pub next_steps: Vec<String>,
    pub reader_role: String,
    pub writer_role: String,
}

impl LeastPrivilegeReport {
    pub fn applied(roles: &morpholog_postgres::DeploymentRoles) -> Self {
        let writer = roles.writer();
        let reader = roles.reader();
        // Provisioning always leaves an executor; a record without one is
        // given one before this report is made.
        let executor = roles.executor().unwrap_or_default();
        Self {
            executor_role: executor.to_string(),
            next_steps: vec![
                format!("GRANT {writer} TO <the runtime's login role>;"),
                format!("GRANT {reader} TO <each reporting or projection login role>;"),
                format!("GRANT {executor} TO <the outbox worker's login role>;"),
            ],
            reader_role: reader.to_string(),
            writer_role: writer.to_string(),
        }
    }
}

/// `provision indexes --json`: what one call planned and did. Every list
/// has one order whatever order the programmes were named in.
///
/// A run that applied under `prune` dropped every `stale` index and
/// statistics object it lists.
#[derive(Serialize)]
pub struct ProvisionReport<'a> {
    pub applied: bool,
    pub dry_run: bool,
    pub indexes: Vec<ProvisionedIndex<'a>>,
    /// Programmes outside the call with a recorded requirement whose
    /// position is not known. While any, no statistics object is stale.
    pub positions_unknown_for: &'a [String],
    pub programs: Vec<ProvisionedProgram<'a>>,
    pub prune: bool,
    pub required_elsewhere: Vec<RequiredElsewhere<'a>>,
    pub statistics: Vec<ProvisionedStatistics<'a>>,
    /// With `--history`: the audit log's index for history reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<ProvisionedHistoryIndex<'a>>,
}

#[derive(Serialize)]
pub struct ProvisionedHistoryIndex<'a> {
    pub action: morpholog_postgres::IndexAction,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub detail: &'a str,
    pub name: &'a str,
}

#[derive(Serialize)]
pub struct ProvisionedIndex<'a> {
    pub action: morpholog_postgres::IndexAction,
    /// For an operator to read; nothing to decide on.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub detail: &'a str,
    pub name: &'a str,
    /// What in the programmes named in the call needs the index. Empty
    /// when only a programme outside the call needs it, or nothing does.
    pub needed_by: Vec<IndexNeed<'a>>,
    /// The argument positions the index covers, in order.
    pub positions: &'a [usize],
    pub predicate: &'a str,
    pub required_by: &'a [String],
}

#[derive(Serialize)]
pub struct IndexNeed<'a> {
    pub kind: morpholog_postgres::NeedKind,
    pub name: &'a str,
    pub program: &'a str,
}

#[derive(Serialize)]
pub struct ProvisionedProgram<'a> {
    pub hash: &'a str,
    pub program: &'a str,
}

#[derive(Serialize)]
pub struct RequiredElsewhere<'a> {
    pub name: &'a str,
    pub required_by: &'a [String],
}

#[derive(Serialize)]
pub struct ProvisionedStatistics<'a> {
    pub action: morpholog_postgres::StatisticsAction,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub detail: &'a str,
    pub name: &'a str,
    pub position: usize,
    pub required_by: &'a [String],
}

impl<'a> ProvisionReport<'a> {
    pub fn new(
        r: &'a morpholog_postgres::ProvisionReport,
        history: Option<&'a morpholog_postgres::HistoryIndexEntry>,
    ) -> Self {
        Self {
            history: history.map(|h| ProvisionedHistoryIndex {
                action: h.action,
                detail: &h.detail,
                name: &h.index_name,
            }),
            ..Self::from(r)
        }
    }
}

impl<'a> From<&'a morpholog_postgres::ProvisionReport> for ProvisionReport<'a> {
    fn from(r: &'a morpholog_postgres::ProvisionReport) -> Self {
        Self {
            history: None,
            applied: r.applied,
            dry_run: r.dry_run,
            indexes: r
                .entries
                .iter()
                .map(|e| ProvisionedIndex {
                    action: e.action,
                    detail: &e.detail,
                    name: &e.index_name,
                    needed_by: e
                        .needed_by
                        .iter()
                        .map(|n| IndexNeed {
                            kind: n.kind,
                            name: &n.name,
                            program: &n.program,
                        })
                        .collect(),
                    positions: &e.positions,
                    predicate: &e.predicate,
                    required_by: &e.required_by,
                })
                .collect(),
            positions_unknown_for: &r.positions_unknown_for,
            programs: r
                .programs
                .iter()
                .map(|p| ProvisionedProgram {
                    hash: &p.hash,
                    program: &p.identity,
                })
                .collect(),
            prune: r.prune,
            required_elsewhere: r
                .required_elsewhere
                .iter()
                .map(|e| RequiredElsewhere {
                    name: &e.index_name,
                    required_by: &e.required_by,
                })
                .collect(),
            statistics: r
                .statistics
                .iter()
                .map(|s| ProvisionedStatistics {
                    action: s.action,
                    detail: &s.detail,
                    name: &s.statistics_name,
                    position: s.position,
                    required_by: &s.required_by,
                })
                .collect(),
        }
    }
}

/// `refresh derived`: the published read-model generation.
///
/// The snapshot pair is the latest audit transition the refresh saw. It is
/// a rough freshness marker, not a resume cursor: a writer still in flight
/// is missed until the next refresh (`inspect audit` resumes losslessly).
/// Both are absent on an empty ledger. Timings go to stderr, not here.
#[derive(Serialize)]
pub struct RefreshDerivedReport {
    pub derived_claim_count: usize,
    pub derived_predicate_count: usize,
    pub model_hash: String,
    pub refresh_id: uuid::Uuid,
    pub source_claim_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(with = "morpholog_postgres::wire_time::option")]
    pub source_snapshot_committed_at: Option<jiff::Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_snapshot_transition_id: Option<uuid::Uuid>,
}

/// `refresh snapshots`: what the refresh kept. `latest` is absent when no
/// snapshot is kept, as on a log shorter than the interval.
#[derive(Serialize)]
pub struct RefreshSnapshotsReport {
    pub built: u64,
    pub every: u64,
    pub kept: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<uuid::Uuid>,
    pub removed: u64,
}

impl From<&morpholog_postgres::SnapshotRefresh> for RefreshSnapshotsReport {
    fn from(r: &morpholog_postgres::SnapshotRefresh) -> Self {
        Self {
            built: r.built,
            every: r.every,
            kept: r.kept,
            latest: r.latest,
            removed: r.removed,
        }
    }
}

impl From<&morpholog_postgres::RefreshSummary> for RefreshDerivedReport {
    fn from(s: &morpholog_postgres::RefreshSummary) -> Self {
        // Both come from one audit row. A one-sided pair is an upstream
        // bug, not an empty ledger.
        let snapshot = match (
            s.source_snapshot_transition_id,
            s.source_snapshot_committed_at,
        ) {
            (Some(tid), Some(at)) => Some((tid, at)),
            (None, None) => None,
            _ => unreachable!("refresh snapshot coordinates must be paired"),
        };
        Self {
            derived_claim_count: s.derived_claim_count,
            derived_predicate_count: s.derived_predicate_count,
            model_hash: s.model_hash.clone(),
            refresh_id: s.refresh_id,
            source_claim_count: s.source_claim_count,
            source_snapshot_committed_at: snapshot.map(|(_, at)| at),
            source_snapshot_transition_id: snapshot.map(|(tid, _)| tid),
        }
    }
}

/// The `propose --trace` envelope: `{result, trace}`. Generic so the
/// adapter's outcome and trace serialize by reference.
#[derive(Serialize)]
pub struct Traced<R, T> {
    pub result: R,
    pub trace: T,
}

/// The errored `result` inside a traced envelope: the transformation raised
/// a kernel error, so nothing was committed. The constructor sets `status`
/// and `code`, so neither can be misspelled.
#[derive(Serialize)]
pub struct TracedError {
    code: ErrorCode,
    error: String,
    kind: &'static str,
    status: &'static str,
}

impl TracedError {
    pub fn new(error: &morpholog_core::EvalError) -> Self {
        Self {
            code: ErrorCode::KernelError,
            error: error.to_string(),
            kind: error.kind(),
            status: "errored",
        }
    }
}

/// A rejection carrying the same-snapshot explanation
/// (`propose --explain-on-reject`), single and batch paths alike. The
/// constructor owns the `status` discriminator.
#[derive(Serialize)]
pub struct RejectedWithExplanation<'a, E> {
    explanation: E,
    reason: &'a str,
    /// The refused rule's stable name. Absent when a gate has no name;
    /// never the rendered expression, which a rewording would change.
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<&'a str>,
    status: &'static str,
    /// The refused rule's offending values. An operator diagnosing a
    /// refusal needs them most on this path.
    #[serde(skip_serializing_if = "<[WitnessBinding]>::is_empty")]
    witness: &'a [WitnessBinding],
    /// The comparison the refusal blamed, with its two values.
    #[serde(skip_serializing_if = "Option::is_none")]
    compared: Option<&'a Compared>,
    /// For a refused `or` of comparisons, each branch's two values.
    #[serde(skip_serializing_if = "<[Compared]>::is_empty")]
    compared_branches: &'a [Compared],
}

impl<'a, E> RejectedWithExplanation<'a, E> {
    pub fn new(
        reason: &'a str,
        rule: Option<&'a str>,
        witness: &'a [WitnessBinding],
        (compared, compared_branches): (Option<&'a Compared>, &'a [Compared]),
        explanation: E,
    ) -> Self {
        Self {
            explanation,
            reason,
            rule,
            status: "rejected",
            witness,
            compared,
            compared_branches,
        }
    }
}

/// One claim decoded to the named form: field-keyed bare values under
/// the declared predicate vocabulary (the read-side mirror of
/// `--args-named`).
#[derive(Serialize)]
pub struct NamedClaim {
    pub args: serde_json::Map<String, serde_json::Value>,
    pub predicate: morpholog_core::PredicateName,
}

/// One claim of `inspect claims --named`: the named claim and the
/// transition whose commit made it present.
#[derive(Serialize)]
pub struct NamedClaimRead {
    pub args: serde_json::Map<String, serde_json::Value>,
    pub asserted_in: uuid::Uuid,
    pub predicate: morpholog_core::PredicateName,
}

/// The `--named` audit row: the tagged row with its two claim arrays
/// replaced by named claims; everything else is unchanged. Shared with the
/// contract test so there is one definition.
pub fn audit_row_named(
    row: &morpholog_postgres::AuditRow,
    asserted: Vec<NamedClaim>,
    retracted: Vec<NamedClaim>,
) -> serde_json::Result<serde_json::Value> {
    let serde_json::Value::Object(mut obj) = serde_json::to_value(row)? else {
        return Err(serde::ser::Error::custom(
            "an AuditRow serialises as an object",
        ));
    };
    obj.insert(
        "asserted_claims".to_string(),
        serde_json::to_value(asserted)?,
    );
    obj.insert(
        "retracted_claims".to_string(),
        serde_json::to_value(retracted)?,
    );
    Ok(serde_json::Value::Object(obj))
}

/// Add `related_parameters` to a refusal by a named gate: the act's
/// parameters that gate reads, as `morpholog_core::related_parameters`
/// finds them. One rule for every route that prints a refusal. `gate` is
/// the outcome's own `refused_gate()`: the envelope's `rule` may name an
/// invariant that shares a gate's name, so it is not read here. `acts`
/// are the transformations of the proposal's acts in order; an atomic
/// refusal's `act` says which one refused. Anything else passes through.
pub fn with_related_parameters(
    mut envelope: serde_json::Value,
    prepared: &morpholog_core::PreparedProgram,
    acts: &[&morpholog_core::TransformationName],
    gate: Option<&str>,
) -> serde_json::Value {
    let Some(rule) = gate else {
        return envelope;
    };
    let Some(object) = envelope.as_object_mut() else {
        return envelope;
    };
    let act = object
        .get("act")
        .and_then(serde_json::Value::as_u64)
        .and_then(|a| usize::try_from(a).ok())
        .map_or(0, |a| a.saturating_sub(1));
    let related = acts
        .get(act)
        .and_then(|name| prepared.transformation(name))
        .and_then(|t| morpholog_core::related_parameters(t, rule));
    if let Some(names) = related {
        object.insert("related_parameters".to_string(), serde_json::json!(names));
    }
    envelope
}
