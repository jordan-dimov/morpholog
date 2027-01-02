//! Morpholog PostgreSQL persistence adapter.
//!
//! Runs the synchronous [`morpholog_core`] kernel against PostgreSQL:
//! one `SERIALIZABLE` transaction per proposal, invariants compiled to
//! SQL where they can be, and the audit log, outbox and evidence packs
//! around it.
//!
//! See `crates/morpholog-core/sql/schema.sql` for the canonical schema
//! and `docs/scope-and-ambition.md` for the runtime's positioning.

mod sql_views;
pub mod testing;

#[cfg(test)]
mod broken_cases_race;
#[cfg(test)]
mod completeness_race;
#[cfg(test)]
mod fit_race;
#[cfg(test)]
mod independent_cases;
#[cfg(test)]
mod move_race;
#[cfg(test)]
mod split_storage;
#[cfg(test)]
mod unique_key_race;

pub use sql_views::{
    ColumnDescription, LeftOut, LookupDescription, RenderedViews, VIEW_SURFACE_FORMAT,
    ViewDescription, ViewRefusal, ViewSurface, render_views,
};

pub use sqlx::PgPool;

mod activation;
mod actor_policy;
mod as_of;
mod attestation;
mod audit;
mod audit_pages;
#[cfg(test)]
mod cases_through_or;
mod checkpoints;
mod claim_key;
mod claims;
#[doc(hidden)]
pub mod clock;
mod compiled;
#[cfg(test)]
mod compiled_differential;
#[cfg(test)]
mod compiled_plan_shapes;
mod derived;
#[cfg(test)]
mod derived_differential;
mod error;
#[cfg(test)]
mod exact_oracle;
#[cfg(test)]
mod extremes_differential;
mod fit;
mod history;
#[cfg(test)]
mod history_differential;
#[cfg(test)]
mod history_reference;
mod indexes;
mod keys;
#[cfg(test)]
mod load_differential;
mod merkle;
mod migration_lock;
mod migrations;
mod outbox;
mod pack;
mod prefix_verify;
mod program;
mod propose;
mod provision;
mod receipt;
mod rehearse;
mod rejections;
mod replay;
mod respelt;
mod role_rebindings;
mod roles_move;
#[cfg(test)]
mod scope_differential;
mod score;
mod signing;
mod snapshots;
mod split;
mod sql_quote;
mod storage;
mod transact;
mod txn;
#[cfg(test)]
mod undecided_reference;
pub use txn::session_login;
mod verify;
#[cfg(test)]
mod whole_key_reads;
pub mod wire_time;
mod witnesses;

// The whole public surface, flat at the crate root.
pub use actor_policy::{
    AUTHORITY_PREDICATE, DeploymentIdentity, PolicyDeclarationError, RESTRICTED_PREDICATE,
    actors_without_grant, close_deployment, deployment_identity, validate_declarations,
};
pub use as_of::{
    list_claims_at, list_claims_at_for_predicates, read_claims_at, read_claims_at_for_predicates,
    reconstruct_state_at, resolve_settled_instant,
};
pub use attestation::{ActorAttestation, AuditAttestation, Proposal};
pub use audit::{
    AuditPosition, AuditRow, AuditTail, Operation, OperationKind, audit_cursor_for,
    audit_resume_watermark, begin_audit_tail, list_audit_rows, list_audit_rows_page,
    list_audit_rows_page_mentioning,
};
pub use checkpoints::{
    AnchorEvidence, AuditHead, Checkpoint, CheckpointOutcome, CheckpointSigner, JudgedSignature,
    SignaturePolicy, SignaturePolicyViolation, TreeHeadSignature, TreeVerification, Witness,
    WitnessScheme, attach_witness, create_checkpoint, load_checkpoint, read_checkpoints,
    transition_is_covered, verify_audit_tree, verify_audit_tree_under,
    verify_audit_tree_with_chain, with_anchor_signatures,
};
#[doc(hidden)]
pub use claim_key::{arguments_hash, claim_key_v1};
pub use claims::{
    ClaimFilter, ClaimRead, StoredShape, list_claims, list_claims_for_predicates,
    list_claims_where, read_claims, read_claims_for_predicates, read_claims_where,
    stored_claim_shapes,
};
#[doc(hidden)]
pub use compiled::fetch_diagnostic;
pub use compiled::{CompileReason, CompileRefusal};
pub use derived::{list_derived, list_derived_at};
pub use error::PgError;
pub use fit::{
    Misfit, MisfitKind, declare_fields, declared_fields, program_misfits, require_program_fits,
    shape_misfits,
};
pub use history::{ReplayConflict, RespeltClaim};
pub use indexes::{
    HISTORY_INDEX, HistoryIndexEntry, IndexAction, IndexNeed, IndexPlanEntry, NeedKind,
    ProvisionReport, ProvisionedProgram, RequiredElsewhere, StatisticsAction, StatisticsPlanEntry,
    check_named_programs, plan_history_index, plan_indexes, provision_history_index,
    provision_indexes,
};
pub use merkle::{Digest, DigestError};
pub use migration_lock::{LockPolicy, MIGRATION_LOCK_KEY};
pub use migrations::{
    BASELINE_VERSION, BelowBaseline, MigrationRef, MigrationReport, apply_migrations,
    apply_migrations_paused, apply_migrations_with, head_version, migration_status,
    require_current_schema, views_to_drop_first,
};
pub use outbox::{
    CompensationSpec, Deliverer, DeliveryOutcome, OutboxRow, OutboxStatus, OutboxUpdate,
    ProcessOutcome, begin_compensation, claim_pending_outbox_row, complete_compensation,
    earliest_pending_retry, list_outbox_rows, list_pending_outbox, mark_compensation_failed,
    mark_outbox_delivered, mark_outbox_failed, mark_outbox_transient_attempt,
    process_one_outbox_row, record_compensation, release_outbox_claim,
};
pub use pack::{
    EvidencePack, LEGACY_PACK_FORMAT, PACK_FORMAT, PackError, PackHead, PackKind, PackManifest,
    PrefixExport, PrefixPackManifest, PrefixStreamReport, RowInclusionProof, SelectiveEvidencePack,
    SelectivePackManifest, SelectiveVerification, WindowEvidencePack, WindowPackManifest,
    WindowStart, WindowVerification, begin_prefix_export, document_pack_head, export_pack,
    export_selective, export_window, pack_role_rebindings, read_prefix_stream, streamed_pack_head,
    verify_pack, verify_prefix_stream, verify_selective, verify_window,
};
pub use program::{InvariantPlan, PgProgram};
pub use propose::{
    AuditedInvariantCheck, PgProposalOutcome, PgTracedOutcome, ProposalPhases, RefusedBy,
    TimedProposalOutcome, compute_idempotency_key, propose_against_pg,
    propose_against_pg_explaining, propose_against_pg_timed, propose_against_pg_with_trace,
    runtime_subjects,
};
pub(crate) use provision::reapply_least_privilege;
pub use provision::{
    DEFAULT_ROLE_PREFIX, DeploymentRoles, DroppedSchema, InitOutcome, RecordedRoles, RoleMember,
    RoleMembers, SessionCount, databases_also_reached, deployment_roles, direct_members,
    drop_schema, initialise_closed_schema, initialise_schema, listed_roles, other_sessions,
    provision_least_privilege, rebind_least_privilege, redact_database_url,
    require_can_provision_least_privilege, require_deployment_roles, single_connection_pool,
    with_connection_defaults, with_connection_defaults_as,
};
pub use receipt::{
    CheckpointMatch, Completeness, Evaluation, EvaluationReceipt, ParsedReceipt, ProgramMatch,
    ReceiptCheckpoint, ReceiptForm, ReceiptQuery, ReceiptVerificationReport, VerdictKind,
    issue_receipt, parse_receipt, reproduce,
};
pub use rehearse::{
    RehearsalProgress, advance_recorded, rehearse_candidate, rehearse_candidate_against_pack,
    rehearse_recorded,
};
pub use rejections::{RejectionRow, list_rejection_rows};
pub use respelt::claims_held_twice;
pub use role_rebindings::{RebindingScope, RoleRebinding, RoleRebindings};
pub use roles_move::{MovedLogin, RolePair, RolesMoveReport, move_deployment_roles};
pub use score::{
    SplitBoundary, score_candidate, score_candidate_against_pack, score_candidate_against_packs,
    score_candidate_against_packs_lazily,
};
pub use signing::{
    SigningError, TreeHead, generate_signing_key, parse_public_key, parse_signature,
    render_public_key, render_signature, sign_tree_head, signing_key_from_pem, signing_key_to_pem,
    tree_head_signing_bytes, tree_head_witness_bytes, verify_tree_head,
};
pub use snapshots::{SnapshotRefresh, refresh_state_snapshots};
pub use storage::{MovePlan, StoredPredicate, move_predicate, plan_move, stored_predicates};
pub use transact::{
    AtomicAct, PgAtomicOutcome, explain_acts_against_pg, explain_against_pg,
    propose_all_against_pg, propose_all_against_pg_explaining,
};
pub use verify::{
    ListDifference, ListsVerification, VerifyOutcome, VerifyPass, VerifyProgress, VerifyReport,
    ViewsVerification, coverage_replay, verify_lists, verify_replay, verify_views,
};
pub use witnesses::{
    CheckpointWitnesses, PackVerdict, PackVerificationReport, WitnessAnchors, WitnessStanding,
    WitnessVerdict, WitnessesReport, witnesses_report,
};
