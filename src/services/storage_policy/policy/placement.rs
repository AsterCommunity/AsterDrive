//! In-memory storage placement profile resolution.
//!
//! Persisted profile/rule payloads are decoded and compiled during topology
//! reload. Upload hot paths consume only the compiled structures in this
//! module; they do not query placement tables.

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
use std::collections::HashSet;

use aster_forge_file_classification::{FileCategory, classify_file, normalize_extension_filter};
use rand::RngExt;
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Container format version of persisted placement JSON payloads.
pub const PLACEMENT_PAYLOAD_FORMAT_VERSION: u32 = 1;
/// Payload schema version accepted by the placement snapshot compiler.
pub const PLACEMENT_PAYLOAD_SCHEMA_VERSION: u32 = 1;
/// Byte budget for a serialized admission or matcher payload, enforced on write.
pub const MAX_PLACEMENT_PAYLOAD_BYTES: usize = 4_000;

/// Versioned JSON envelope persisted in placement columns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PlacementPayloadEnvelope<T> {
    /// Envelope container format version.
    pub format_version: u32,
    /// Wrapped payload schema version.
    pub schema_version: u32,
    /// Payload itself, such as a rule matcher or admission constraints.
    pub values: T,
}

impl<T> PlacementPayloadEnvelope<T> {
    /// Wraps `values` with the current format and schema versions.
    pub fn new(values: T) -> Self {
        Self {
            format_version: PLACEMENT_PAYLOAD_FORMAT_VERSION,
            schema_version: PLACEMENT_PAYLOAD_SCHEMA_VERSION,
            values,
        }
    }
}

/// Profile-level admission checks applied before rule matching.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StorageAdmissionConstraints {
    /// Extension allowlist, normalized (lowercase, no leading dot) and unique;
    /// empty allows all extensions.
    #[serde(default)]
    pub allowed_extensions: Vec<String>,
    /// Denied extensions checked first, including against the compound extension.
    #[serde(default)]
    pub denied_extensions: Vec<String>,
    /// Whether files without an extension pass admission.
    #[serde(default = "default_true")]
    pub accept_extensionless: bool,
    /// File category allowlist; empty allows all categories.
    #[serde(default)]
    pub allowed_categories: Vec<FileCategory>,
    /// Admission size limit in bytes; `0` means unlimited.
    #[serde(default)]
    pub max_file_size: i64,
}

impl Default for StorageAdmissionConstraints {
    fn default() -> Self {
        Self {
            allowed_extensions: Vec::new(),
            denied_extensions: Vec::new(),
            accept_extensionless: true,
            allowed_categories: Vec::new(),
            max_file_size: 0,
        }
    }
}

/// Rule-level file predicate deciding whether a rule applies to an upload.
///
/// An empty matcher is a catch-all. Extension filters accept either the
/// simple or the compound extension of the classified filename.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PlacementMatcher {
    /// Inclusive minimum file size in bytes; `0` means no minimum.
    #[serde(default)]
    pub min_file_size: i64,
    /// Exclusive maximum file size in bytes; `0` means unlimited.
    #[serde(default)]
    pub max_file_size: i64,
    /// Accepted extensions, normalized and unique; empty means no constraint.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Accepted compound extensions such as `tar.gz`; empty means no constraint.
    #[serde(default)]
    pub compound_extensions: Vec<String>,
    /// `Some(true)` restricts to extension-less files, `Some(false)` to files
    /// with an extension, `None` leaves it unconstrained.
    #[serde(default)]
    pub extensionless: Option<bool>,
    /// File category allowlist; empty allows all categories.
    #[serde(default)]
    pub categories: Vec<FileCategory>,
}

/// How a matched rule picks one of its eligible targets.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum PlacementSelectionMode {
    /// Select the eligible target with the lowest `stable_order`.
    #[default]
    FirstAvailable,
    /// Draw an eligible target proportionally to its `weight`.
    WeightedRandom,
}

impl PlacementSelectionMode {
    /// Snake_case identifier persisted in the `selection_mode` column.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstAvailable => "first_available",
            Self::WeightedRandom => "weighted_random",
        }
    }
}

/// Behavior when a matched rule has no eligible target left.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum PlacementUnavailableBehavior {
    /// Continue evaluating later rules.
    #[default]
    NextRule,
    /// Reject placement immediately with `NoEligibleTarget`.
    Reject,
}

/// How uploads routed through a profile are executed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum UploadExecutionPreference {
    /// Keep the transport resolved from the connector capabilities.
    #[default]
    Automatic,
    /// Force the upload to stream through the server, overriding client-direct strategies.
    ForceServerStream,
}

impl UploadExecutionPreference {
    /// Snake_case identifier persisted in the `upload_execution_preference` column.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::ForceServerStream => "force_server_stream",
        }
    }
}

/// Parses a persisted `upload_execution_preference` string; `None` when unknown.
pub(crate) fn parse_execution_preference(value: &str) -> Option<UploadExecutionPreference> {
    match value {
        "automatic" => Some(UploadExecutionPreference::Automatic),
        "force_server_stream" => Some(UploadExecutionPreference::ForceServerStream),
        _ => None,
    }
}

/// Why a placement target could not be selected.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum TargetExclusionReason {
    /// The target is draining and no longer accepts new writes.
    #[serde(rename = "target_draining")]
    Draining,
    /// The target's remote node is missing or disabled (compile-time exclusion).
    #[serde(rename = "target_unavailable")]
    Unavailable,
    /// The target cannot serve the upload, e.g. zero weight or an unresolved transport.
    #[serde(rename = "target_incompatible")]
    Incompatible,
    /// The file exceeds the target policy's max file size.
    #[serde(rename = "policy_max_file_size_exceeded")]
    PolicyFileSizeExceeded,
    /// The live capacity probe found fewer available bytes than the upload requires.
    #[serde(rename = "capacity_insufficient")]
    CapacityInsufficient,
    /// The capacity probe failed or returned no usable byte count.
    #[serde(rename = "capacity_unavailable")]
    CapacityUnavailable,
}

impl TargetExclusionReason {
    /// Stable snake_case code surfaced in routing diagnostics and API responses.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Draining => "target_draining",
            Self::Unavailable => "target_unavailable",
            Self::Incompatible => "target_incompatible",
            Self::PolicyFileSizeExceeded => "policy_max_file_size_exceeded",
            Self::CapacityInsufficient => "capacity_insufficient",
            Self::CapacityUnavailable => "capacity_unavailable",
        }
    }
}

/// Per-upload facts consumed by admission checks and rule matchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoragePlacementContext {
    /// Policy group (placement profile) the upload belongs to.
    pub profile_id: i64,
    /// Filename as provided by the client.
    pub filename: String,
    /// File size in bytes.
    pub file_size: i64,
    /// Lowercase simple extension; empty when the filename has none.
    pub extension: String,
    /// Compound extension such as `tar.gz`, when detected.
    pub compound_extension: Option<String>,
    /// Classified file category.
    pub category: FileCategory,
}

/// Draft upload facts submitted to the admin placement simulation endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StoragePlacementSimulationInput {
    /// Filename to classify.
    pub filename: String,
    /// File size in bytes.
    pub file_size: i64,
    /// MIME hint used by classification; empty means unknown.
    #[serde(default)]
    pub mime_type: String,
    /// Folder override policy to simulate against, when set.
    #[serde(default)]
    pub folder_policy_id: Option<i64>,
}

/// Classification outcome shared between resolution and simulation output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StoragePlacementClassification {
    /// Filename that was classified.
    pub filename: String,
    /// File size in bytes.
    pub file_size: i64,
    /// Lowercase simple extension; empty when the filename has none.
    pub extension: String,
    /// Compound extension such as `tar.gz`, when detected.
    pub compound_extension: Option<String>,
    /// Classified file category.
    pub category: FileCategory,
}

/// Dry-run placement outcome with the full evaluation trace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StoragePlacementSimulationResult {
    /// Classification derived from the simulated upload facts.
    pub classification: StoragePlacementClassification,
    /// Whether the profile's admission constraints accept the file.
    pub admitted: bool,
    /// Routing decision when placement succeeded.
    pub decision: Option<StorageRoutingDecision>,
    /// Stable rejection code when placement failed.
    pub rejection_code: Option<String>,
    /// Per-rule match trace gathered during resolution.
    pub evaluated_rules: Vec<PlacementRuleEvaluation>,
    /// Targets skipped during evaluation, with their exclusion reasons.
    pub excluded_targets: Vec<(i64, TargetExclusionReason)>,
}

impl StoragePlacementContext {
    /// Classifies a filename (with a MIME hint) into a context for `profile_id`.
    pub fn from_filename(profile_id: i64, filename: &str, file_size: i64, mime_type: &str) -> Self {
        let classification = classify_file(filename, mime_type);
        Self {
            profile_id,
            filename: filename.to_string(),
            file_size,
            extension: classification.extension,
            compound_extension: classification.compound_extension,
            category: classification.category,
        }
    }
}

/// Compiled placement target as consumed by the resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementTarget {
    /// Placement target row id.
    pub id: i64,
    /// Storage policy this target routes to.
    pub policy_id: i64,
    /// Weighted-random weight; zero makes the target ineligible.
    pub weight: u32,
    /// Deterministic tiebreak order for first-available selection.
    pub stable_order: u32,
    /// When false the target is draining and skipped for new writes.
    pub accepting_new_writes: bool,
    /// Target policy upload limit in bytes; `0` means unlimited.
    pub policy_max_file_size: i64,
    /// Compile-time exclusion reason, when the target was compiled as unusable.
    pub exclusion: Option<TargetExclusionReason>,
}

impl PlacementTarget {
    /// Checks draining, compile-time exclusion and size invariants for a file.
    ///
    /// Returns the exclusion reason when the target must be skipped for a file
    /// of `file_size` bytes.
    pub fn eligible_for(&self, file_size: i64) -> Result<(), TargetExclusionReason> {
        if !self.accepting_new_writes {
            return Err(TargetExclusionReason::Draining);
        }
        if let Some(reason) = self.exclusion {
            return Err(reason);
        }
        if self.policy_max_file_size > 0 && file_size > self.policy_max_file_size {
            return Err(TargetExclusionReason::PolicyFileSizeExceeded);
        }
        if self.weight == 0 {
            return Err(TargetExclusionReason::Incompatible);
        }
        Ok(())
    }
}

/// Compiled placement rule with its candidate targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementRule {
    /// Placement rule row id.
    pub id: i64,
    /// Rule display name.
    pub name: String,
    /// Optional rule description.
    pub description: String,
    /// Unique positive evaluation priority within the profile.
    pub priority: i32,
    /// Disabled rules are skipped during resolution.
    pub is_enabled: bool,
    /// File predicate deciding whether the rule applies.
    pub matcher: PlacementMatcher,
    /// How one of the eligible targets is picked.
    pub selection_mode: PlacementSelectionMode,
    /// What happens when the rule has no eligible target.
    pub unavailable_behavior: PlacementUnavailableBehavior,
    /// Candidate targets of this rule.
    pub targets: Vec<PlacementTarget>,
}

/// Placement profile compiled from a policy group during topology reload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledPlacementProfile {
    /// Policy group id the profile was compiled from.
    pub id: i64,
    /// Group `routing_revision` at compile time.
    pub revision: i64,
    /// Disabled profiles reject every upload.
    pub is_enabled: bool,
    /// Admission constraints applied before rule matching.
    pub admission: StorageAdmissionConstraints,
    /// Upload execution preference for routed uploads.
    pub execution_preference: UploadExecutionPreference,
    /// Compiled rules; the resolver evaluates them in `priority` order.
    pub rules: Vec<PlacementRule>,
}

/// Folder-pinned policy that bypasses rule matching when present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPlacementOverride {
    /// Policy pinned on the folder.
    pub policy_id: i64,
    /// Folder policy upload limit in bytes; `0` means unlimited.
    pub policy_max_file_size: i64,
    /// False when the pinned policy cannot serve uploads.
    pub is_available: bool,
}

/// Routing outcome of a successful placement resolution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StorageRoutingDecision {
    /// Policy group (placement profile) that resolved the upload.
    pub profile_id: i64,
    /// Profile `routing_revision` the decision was made against.
    pub revision: i64,
    /// Matched placement rule; `None` for folder overrides.
    pub rule_id: Option<i64>,
    /// Storage policy the upload routes to.
    pub policy_id: i64,
    /// Selection mode of the matched rule.
    pub selection_mode: PlacementSelectionMode,
    /// Whether the decision came from a folder policy override.
    pub folder_override: bool,
    /// Upload execution preference carried from the profile.
    pub execution_preference: UploadExecutionPreference,
    /// Targets skipped during evaluation, with their exclusion reasons.
    pub excluded_targets: Vec<(i64, TargetExclusionReason)>,
    /// Per-rule match trace gathered during resolution.
    pub evaluated_rules: Vec<PlacementRuleEvaluation>,
}

/// One rule's outcome in the placement evaluation trace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct PlacementRuleEvaluation {
    /// Evaluated placement rule id.
    pub rule_id: i64,
    /// Whether the rule's matcher accepted the upload.
    pub matched: bool,
    /// Stable explanation code when the rule did not match, e.g. `matcher_mismatch`.
    pub reason_code: Option<String>,
}

/// Stable failure taxonomy of the placement resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementRejection {
    /// The policy group is disabled.
    ProfileDisabled,
    /// The extension is denied or not in the admission allowlist.
    AdmissionExtensionDenied,
    /// The file category is not in the admission allowlist.
    AdmissionCategoryDenied,
    /// Extension-less files are not accepted by this profile.
    AdmissionExtensionlessDenied,
    /// The file exceeds the profile's admission max file size.
    AdmissionFileTooLarge,
    /// No enabled rule's matcher accepted the upload.
    NoMatchingRule,
    /// A rule matched but had no eligible target.
    NoEligibleTarget,
    /// The folder override policy cannot serve uploads.
    FolderPolicyUnavailable,
    /// The file exceeds the folder override policy's max file size.
    FolderPolicyFileTooLarge,
}

impl PlacementRejection {
    /// Stable snake_case code surfaced in API responses and diagnostics.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ProfileDisabled => "placement_profile_disabled",
            Self::AdmissionExtensionDenied => "placement_extension_denied",
            Self::AdmissionCategoryDenied => "placement_category_denied",
            Self::AdmissionExtensionlessDenied => "placement_extensionless_denied",
            Self::AdmissionFileTooLarge => "placement_file_too_large",
            Self::NoMatchingRule => "placement_no_matching_rule",
            Self::NoEligibleTarget => "placement_no_eligible_target",
            Self::FolderPolicyUnavailable => "folder_policy_unavailable",
            Self::FolderPolicyFileTooLarge => "folder_policy_file_too_large",
        }
    }

    const fn rejects_admission(&self) -> bool {
        matches!(
            self,
            Self::ProfileDisabled
                | Self::AdmissionExtensionDenied
                | Self::AdmissionCategoryDenied
                | Self::AdmissionExtensionlessDenied
                | Self::AdmissionFileTooLarge
        )
    }
}

/// Internal result carrying the evaluation trace for rejections too.
enum PlacementResolution {
    Selected(StorageRoutingDecision),
    Rejected {
        rejection: PlacementRejection,
        evaluated_rules: Vec<PlacementRuleEvaluation>,
        excluded_targets: Vec<(i64, TargetExclusionReason)>,
    },
}

/// Normalizes admission extension filters and validates categories and sizes.
///
/// Returns the compiled constraints or a human-readable validation error.
pub fn compile_admission(
    admission: StorageAdmissionConstraints,
) -> Result<StorageAdmissionConstraints, String> {
    let mut compiled = admission;
    compiled.allowed_extensions = normalize_unique_extensions(&compiled.allowed_extensions)?;
    compiled.denied_extensions = normalize_unique_extensions(&compiled.denied_extensions)?;
    validate_categories(&compiled.allowed_categories)?;
    if compiled.max_file_size < 0 {
        return Err("admission max_file_size must be non-negative".to_string());
    }
    Ok(compiled)
}

/// Normalizes matcher extension filters and validates categories and sizes.
///
/// Requires `max_file_size` to be strictly greater than `min_file_size` when
/// both are set; returns the compiled matcher or a validation error.
pub fn compile_matcher(matcher: PlacementMatcher) -> Result<PlacementMatcher, String> {
    let mut compiled = matcher;
    compiled.extensions = normalize_unique_extensions(&compiled.extensions)?;
    compiled.compound_extensions = normalize_unique_extensions(&compiled.compound_extensions)?;
    validate_categories(&compiled.categories)?;
    if compiled.min_file_size < 0 || compiled.max_file_size < 0 {
        return Err("matcher file sizes must be non-negative".to_string());
    }
    if compiled.max_file_size > 0 && compiled.max_file_size <= compiled.min_file_size {
        return Err("matcher max_file_size must be greater than min_file_size".to_string());
    }
    Ok(compiled)
}

/// Resolves placement for an upload without injected randomness.
///
/// Weighted-random rules draw from the runtime RNG; see
/// [`resolve_placement_with_random`] for deterministic selection.
pub fn resolve_placement(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
) -> Result<StorageRoutingDecision, PlacementRejection> {
    resolve_placement_with_random(profile, context, folder_override, None)
}

/// Validate upload admission without selecting a destination. Replacements retain
/// their current blob policy, but obey the current profile's upload constraints.
pub(crate) fn admit_upload(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
) -> Result<(), PlacementRejection> {
    if !profile.is_enabled {
        return Err(PlacementRejection::ProfileDisabled);
    }
    if profile.admission.max_file_size > 0 && context.file_size > profile.admission.max_file_size {
        return Err(PlacementRejection::AdmissionFileTooLarge);
    }
    apply_admission(&profile.admission, context)
}

/// Largest final size this topology can admit, without binding an unknown-size stream to a
/// target. All size predicates are constant between these inclusive interval endpoints. Reuse
/// the resolver so rule priority, reject/fallback, classification and target eligibility stay
/// identical to final placement. The fixed draw avoids consuming weighted-selection randomness.
pub(crate) fn maximum_admitted_file_size(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
) -> Result<i64, PlacementRejection> {
    let mut endpoints = vec![i64::MAX, 0];
    if profile.admission.max_file_size > 0 {
        endpoints.push(profile.admission.max_file_size);
    }
    if let Some(folder) = folder_override
        && folder.policy_max_file_size > 0
    {
        endpoints.push(folder.policy_max_file_size);
    }
    for rule in &profile.rules {
        if rule.matcher.min_file_size > 0 {
            endpoints.push(rule.matcher.min_file_size.saturating_sub(1));
        }
        if rule.matcher.max_file_size > 0 {
            endpoints.push(rule.matcher.max_file_size.saturating_sub(1));
        }
        for target in &rule.targets {
            if target.policy_max_file_size > 0 {
                endpoints.push(target.policy_max_file_size);
            }
        }
    }
    endpoints.sort_unstable();
    endpoints.dedup();
    let mut candidate = context.clone();
    let mut rejection = PlacementRejection::NoMatchingRule;
    for size in endpoints.into_iter().rev() {
        candidate.file_size = size;
        match resolve_placement_with_random(profile, &candidate, folder_override, Some(0)) {
            Ok(_) => return Ok(size),
            Err(error) => rejection = error,
        }
    }
    Err(rejection)
}

/// Resolves placement with an explicit weighted-random draw.
///
/// `random_draw` replaces the runtime RNG so weighted selection stays
/// deterministic; it is ignored by first-available rules.
pub fn resolve_placement_with_random(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
    random_draw: Option<u64>,
) -> Result<StorageRoutingDecision, PlacementRejection> {
    resolve_placement_with_exclusions(profile, context, folder_override, &[], random_draw)
}

/// Resolve placement while excluding targets discovered to be unsuitable by an outer
/// admission phase (for example, a live capacity probe). The placement engine remains
/// deterministic and free of driver I/O; callers may repeat this function after adding
/// exclusions to obtain rule/target fallback behavior.
/// Resolves placement while excluding targets discovered to be unsuitable by an outer
/// admission phase (for example, a live capacity probe). The placement engine remains
/// deterministic and free of driver I/O; callers may repeat this function after adding
/// exclusions to obtain rule/target fallback behavior.
pub fn resolve_placement_with_exclusions(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
    dynamic_exclusions: &[(i64, TargetExclusionReason)],
    random_draw: Option<u64>,
) -> Result<StorageRoutingDecision, PlacementRejection> {
    match resolve_placement_internal(
        profile,
        context,
        folder_override,
        dynamic_exclusions,
        random_draw,
    ) {
        PlacementResolution::Selected(decision) => Ok(decision),
        PlacementResolution::Rejected { rejection, .. } => Err(rejection),
    }
}

/// Dry-runs placement and returns the outcome with its evaluation trace.
///
/// Admission-only failures mark the result as not admitted; rule/target
/// failures keep `admitted` true and surface the stable rejection code.
pub fn simulate_placement(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
) -> StoragePlacementSimulationResult {
    let classification = StoragePlacementClassification {
        filename: context.filename.clone(),
        file_size: context.file_size,
        extension: context.extension.clone(),
        compound_extension: context.compound_extension.clone(),
        category: context.category,
    };
    match resolve_placement_internal(profile, context, folder_override, &[], None) {
        PlacementResolution::Selected(decision) => StoragePlacementSimulationResult {
            classification,
            admitted: true,
            evaluated_rules: decision.evaluated_rules.clone(),
            excluded_targets: decision.excluded_targets.clone(),
            decision: Some(decision),
            rejection_code: None,
        },
        PlacementResolution::Rejected {
            rejection,
            evaluated_rules,
            excluded_targets,
        } => StoragePlacementSimulationResult {
            classification,
            admitted: !rejection.rejects_admission(),
            decision: None,
            rejection_code: Some(rejection.code().to_string()),
            evaluated_rules,
            excluded_targets,
        },
    }
}

/// Shared resolution core behind the public resolver entry points.
fn resolve_placement_internal(
    profile: &CompiledPlacementProfile,
    context: &StoragePlacementContext,
    folder_override: Option<&FolderPlacementOverride>,
    dynamic_exclusions: &[(i64, TargetExclusionReason)],
    random_draw: Option<u64>,
) -> PlacementResolution {
    let rejected = |rejection| PlacementResolution::Rejected {
        rejection,
        evaluated_rules: Vec::new(),
        excluded_targets: Vec::new(),
    };
    if let Err(rejection) = admit_upload(profile, context) {
        return rejected(rejection);
    }

    if let Some(folder) = folder_override {
        if !folder.is_available {
            return rejected(PlacementRejection::FolderPolicyUnavailable);
        }
        if folder.policy_max_file_size > 0 && context.file_size > folder.policy_max_file_size {
            return rejected(PlacementRejection::FolderPolicyFileTooLarge);
        }
        if let Some((_, reason)) = dynamic_exclusions
            .iter()
            .find(|(policy_id, _)| *policy_id == folder.policy_id)
        {
            return PlacementResolution::Rejected {
                rejection: PlacementRejection::NoEligibleTarget,
                evaluated_rules: Vec::new(),
                excluded_targets: vec![(folder.policy_id, *reason)],
            };
        }
        return PlacementResolution::Selected(StorageRoutingDecision {
            profile_id: profile.id,
            revision: profile.revision,
            rule_id: None,
            policy_id: folder.policy_id,
            selection_mode: PlacementSelectionMode::FirstAvailable,
            folder_override: true,
            execution_preference: profile.execution_preference,
            excluded_targets: Vec::new(),
            evaluated_rules: Vec::new(),
        });
    }

    let mut excluded_targets = Vec::new();
    let mut evaluated_rules = Vec::new();
    for rule in profile.rules.iter().filter(|rule| rule.is_enabled) {
        if !matches_matcher(&rule.matcher, context) {
            evaluated_rules.push(PlacementRuleEvaluation {
                rule_id: rule.id,
                matched: false,
                reason_code: Some("matcher_mismatch".to_string()),
            });
            continue;
        }
        evaluated_rules.push(PlacementRuleEvaluation {
            rule_id: rule.id,
            matched: true,
            reason_code: None,
        });
        let mut eligible = Vec::new();
        for target in &rule.targets {
            let dynamic_exclusion = dynamic_exclusions
                .iter()
                .find(|(policy_id, _)| *policy_id == target.policy_id)
                .map(|(_, reason)| *reason);
            match dynamic_exclusion.map_or_else(|| target.eligible_for(context.file_size), Err) {
                Ok(()) => eligible.push(target),
                Err(reason) => excluded_targets.push((target.policy_id, reason)),
            }
        }
        if eligible.is_empty() {
            if rule.unavailable_behavior == PlacementUnavailableBehavior::Reject {
                return PlacementResolution::Rejected {
                    rejection: PlacementRejection::NoEligibleTarget,
                    evaluated_rules,
                    excluded_targets,
                };
            }
            continue;
        }
        let selected = match rule.selection_mode {
            PlacementSelectionMode::FirstAvailable => {
                let Some(selected) = eligible.iter().min_by_key(|target| target.stable_order)
                else {
                    return rejected(PlacementRejection::NoEligibleTarget);
                };
                selected
            }
            PlacementSelectionMode::WeightedRandom => {
                let total_weight: u64 = eligible.iter().map(|target| target.weight as u64).sum();
                if total_weight == 0 {
                    return rejected(PlacementRejection::NoEligibleTarget);
                }
                let draw = random_draw.unwrap_or_else(|| rand::rng().random_range(0..total_weight));
                let mut cursor = draw.checked_rem(total_weight).unwrap_or(0);
                let Some(mut selected) = eligible.last().copied() else {
                    return rejected(PlacementRejection::NoEligibleTarget);
                };
                for target in eligible {
                    let weight = target.weight as u64;
                    if cursor < weight {
                        selected = target;
                        break;
                    }
                    cursor = cursor.saturating_sub(weight);
                }
                selected
            }
        };
        return PlacementResolution::Selected(StorageRoutingDecision {
            profile_id: profile.id,
            revision: profile.revision,
            rule_id: Some(rule.id),
            policy_id: selected.policy_id,
            selection_mode: rule.selection_mode,
            folder_override: false,
            execution_preference: profile.execution_preference,
            excluded_targets,
            evaluated_rules,
        });
    }

    let rejection = if excluded_targets.is_empty() {
        PlacementRejection::NoMatchingRule
    } else {
        PlacementRejection::NoEligibleTarget
    };
    PlacementResolution::Rejected {
        rejection,
        evaluated_rules,
        excluded_targets,
    }
}

/// Applies extension, compound-extension, extension-less and category checks.
fn apply_admission(
    admission: &StorageAdmissionConstraints,
    context: &StoragePlacementContext,
) -> Result<(), PlacementRejection> {
    if context.extension.is_empty() {
        if !admission.allowed_extensions.is_empty() || !admission.accept_extensionless {
            return Err(PlacementRejection::AdmissionExtensionlessDenied);
        }
    } else {
        if admission
            .denied_extensions
            .iter()
            .any(|value| value == &context.extension)
            || context
                .compound_extension
                .as_ref()
                .is_some_and(|value| admission.denied_extensions.iter().any(|item| item == value))
        {
            return Err(PlacementRejection::AdmissionExtensionDenied);
        }
        if !admission.allowed_extensions.is_empty()
            && !admission.allowed_extensions.iter().any(|value| {
                value == &context.extension
                    || context
                        .compound_extension
                        .as_ref()
                        .is_some_and(|compound| value == compound)
            })
        {
            return Err(PlacementRejection::AdmissionExtensionDenied);
        }
    }
    if !admission.allowed_categories.is_empty()
        && !admission.allowed_categories.contains(&context.category)
    {
        return Err(PlacementRejection::AdmissionCategoryDenied);
    }
    Ok(())
}

/// Evaluates a rule matcher against the classified upload context.
fn matches_matcher(matcher: &PlacementMatcher, context: &StoragePlacementContext) -> bool {
    if context.file_size < matcher.min_file_size
        || (matcher.max_file_size > 0 && context.file_size >= matcher.max_file_size)
    {
        return false;
    }
    if let Some(extensionless) = matcher.extensionless
        && extensionless != context.extension.is_empty()
    {
        return false;
    }
    if !matcher.extensions.is_empty()
        && !matcher.extensions.iter().any(|value| {
            value == &context.extension
                || context
                    .compound_extension
                    .as_ref()
                    .is_some_and(|compound| value == compound)
        })
    {
        return false;
    }
    if !matcher.compound_extensions.is_empty()
        && !context.compound_extension.as_ref().is_some_and(|compound| {
            matcher
                .compound_extensions
                .iter()
                .any(|item| item == compound)
        })
    {
        return false;
    }
    matcher.categories.is_empty() || matcher.categories.contains(&context.category)
}

/// Normalizes an extension filter list, preserving the first occurrence of duplicates.
fn normalize_unique_extensions(values: &[String]) -> Result<Vec<String>, String> {
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        let normalized = normalize_extension_filter(value).map_err(|error| error.to_string())?;
        if !result.contains(&normalized) {
            result.push(normalized);
        }
    }
    Ok(result)
}

/// Rejects duplicate entries in a category allowlist.
fn validate_categories(categories: &[FileCategory]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for category in categories {
        if !seen.insert(category.as_str()) {
            return Err(format!("duplicate category {}", category.as_str()));
        }
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> CompiledPlacementProfile {
        CompiledPlacementProfile {
            id: 7,
            revision: 3,
            is_enabled: true,
            admission: StorageAdmissionConstraints::default(),
            execution_preference: UploadExecutionPreference::Automatic,
            rules: vec![PlacementRule {
                id: 11,
                name: "Rule 1".to_string(),
                description: String::new(),
                priority: 1,
                is_enabled: true,
                matcher: PlacementMatcher::default(),
                selection_mode: PlacementSelectionMode::FirstAvailable,
                unavailable_behavior: PlacementUnavailableBehavior::NextRule,
                targets: vec![PlacementTarget {
                    id: 1,
                    policy_id: 101,
                    weight: 100,
                    stable_order: 1,
                    accepting_new_writes: true,
                    policy_max_file_size: 0,
                    exclusion: None,
                }],
            }],
        }
    }

    fn context(filename: &str, size: i64) -> StoragePlacementContext {
        StoragePlacementContext::from_filename(7, filename, size, "application/octet-stream")
    }

    #[test]
    fn stream_ceiling_includes_later_large_file_rules_and_exclusive_maximum() {
        let mut profile = profile();
        profile.rules[0].matcher.max_file_size = 8;
        profile.rules[0].targets[0].policy_max_file_size = 7;
        let mut large = profile.rules[0].clone();
        large.id = 12;
        large.matcher.min_file_size = 16;
        large.matcher.max_file_size = 33;
        large.targets[0].policy_max_file_size = 40;
        profile.rules.push(large);
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(32)
        );
        profile.admission.max_file_size = 24;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(24)
        );
        profile.admission.max_file_size = 12;
        // The admission limit lies in a routing gap: only the small-file rule remains possible.
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(7)
        );
    }

    #[test]
    fn stream_ceiling_preserves_reject_fallback_and_classification() {
        let mut profile = profile();
        profile.rules[0].targets[0].policy_max_file_size = 8;
        let mut fallback = profile.rules[0].clone();
        fallback.targets[0].policy_max_file_size = 32;
        profile.rules.push(fallback);
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(32)
        );
        profile.rules[0].unavailable_behavior = PlacementUnavailableBehavior::Reject;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(8)
        );
        profile.rules[0].matcher.extensions = vec!["txt".into()];
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Ok(32)
        );
        profile.admission.denied_extensions = vec!["bin".into()];
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x.bin", 0), None),
            Err(PlacementRejection::AdmissionExtensionDenied)
        );
    }

    #[test]
    fn stream_ceiling_handles_empty_only_unlimited_and_i64_boundary() {
        let mut profile = profile();
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), None),
            Ok(i64::MAX)
        );
        profile.rules[0].matcher.min_file_size = i64::MAX;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), None),
            Ok(i64::MAX)
        );
        profile.rules[0].matcher.min_file_size = 0;
        profile.rules[0].matcher.max_file_size = 1;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), None),
            Ok(0)
        );
        profile.rules[0].targets[0].accepting_new_writes = false;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), None),
            Err(PlacementRejection::NoEligibleTarget)
        );
    }

    #[test]
    fn stream_ceiling_preserves_folder_override_admission_and_weighted_targets() {
        let mut profile = profile();
        profile.rules[0].selection_mode = PlacementSelectionMode::WeightedRandom;
        profile.rules[0].targets[0].policy_max_file_size = 8;
        let mut target = profile.rules[0].targets[0].clone();
        target.policy_id = 102;
        target.policy_max_file_size = 32;
        profile.rules[0].targets.push(target);
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), None),
            Ok(32)
        );
        let folder = FolderPlacementOverride {
            policy_id: 200,
            policy_max_file_size: 16,
            is_available: true,
        };
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), Some(&folder)),
            Ok(16)
        );
        profile.admission.max_file_size = 12;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), Some(&folder)),
            Ok(12)
        );
        profile.is_enabled = false;
        assert_eq!(
            maximum_admitted_file_size(&profile, &context("x", 0), Some(&folder)),
            Err(PlacementRejection::ProfileDisabled)
        );
    }

    #[test]
    fn stream_ceiling_matches_exhaustive_resolver_results() {
        for reject in [false, true] {
            for min in [0, 7, 15] {
                for max in [0, 16, 30] {
                    let mut profile = profile();
                    profile.admission.max_file_size = 40;
                    profile.rules[0].matcher.min_file_size = min;
                    profile.rules[0].matcher.max_file_size = max;
                    profile.rules[0].targets[0].policy_max_file_size = 12;
                    profile.rules[0].unavailable_behavior = if reject {
                        PlacementUnavailableBehavior::Reject
                    } else {
                        PlacementUnavailableBehavior::NextRule
                    };
                    let mut fallback = profile.rules[0].clone();
                    fallback.matcher = PlacementMatcher::default();
                    fallback.targets[0].policy_max_file_size = 25;
                    profile.rules.push(fallback);
                    let expected = (0..=40).rev().find(|size| {
                        resolve_placement(&profile, &context("x", *size), None).is_ok()
                    });
                    assert_eq!(
                        maximum_admitted_file_size(&profile, &context("x", 0), None).ok(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn empty_matcher_is_catch_all() {
        let context = context("file.bin", 10);
        let decision = resolve_placement(&profile(), &context, None).unwrap();
        assert_eq!(decision.policy_id, 101);
        assert_eq!(decision.rule_id, Some(11));
    }

    #[test]
    fn empty_filename_matches_default_admission_and_catch_all() {
        let context = StoragePlacementContext::from_filename(7, "", 10, "application/octet-stream");
        let decision = resolve_placement(&profile(), &context, None).unwrap();
        assert_eq!(decision.policy_id, 101);
    }

    #[test]
    fn disabled_profile_is_rejected() {
        let mut profile = profile();
        profile.is_enabled = false;
        assert_eq!(
            resolve_placement(&profile, &context("file.bin", 10), None).unwrap_err(),
            PlacementRejection::ProfileDisabled
        );
    }

    #[test]
    fn admission_deny_takes_precedence_over_allow() {
        let mut profile = profile();
        profile.admission.allowed_extensions = vec!["jpg".to_string()];
        profile.admission.denied_extensions = vec!["jpg".to_string()];
        assert_eq!(
            resolve_placement(&profile, &context("file.jpg", 10), None).unwrap_err(),
            PlacementRejection::AdmissionExtensionDenied
        );
    }

    #[test]
    fn extensionless_can_be_explicitly_rejected() {
        let mut profile = profile();
        profile.admission.accept_extensionless = false;
        assert_eq!(
            resolve_placement(&profile, &context("README", 10), None).unwrap_err(),
            PlacementRejection::AdmissionExtensionlessDenied
        );
    }

    #[test]
    fn extension_whitelist_rejects_extensionless_files() {
        let mut profile = profile();
        profile.admission.allowed_extensions = vec!["jpg".to_string()];
        assert_eq!(
            resolve_placement(&profile, &context("README", 10), None).unwrap_err(),
            PlacementRejection::AdmissionExtensionlessDenied
        );
    }

    #[test]
    fn matcher_uses_compound_extension() {
        let mut profile = profile();
        profile.rules[0].matcher.compound_extensions = vec!["tar.gz".to_string()];
        assert!(resolve_placement(&profile, &context("archive.tar.gz", 10), None).is_ok());
        assert_eq!(
            resolve_placement(&profile, &context("archive.zip", 10), None).unwrap_err(),
            PlacementRejection::NoMatchingRule
        );
    }

    #[test]
    fn folder_override_runs_after_admission() {
        let mut profile = profile();
        profile.admission.allowed_extensions = vec!["jpg".to_string()];
        let folder = FolderPlacementOverride {
            policy_id: 202,
            policy_max_file_size: 0,
            is_available: true,
        };
        let decision =
            resolve_placement(&profile, &context("photo.jpg", 10), Some(&folder)).unwrap();
        assert_eq!(decision.policy_id, 202);
        assert!(decision.folder_override);
    }

    #[test]
    fn unavailable_next_rule_falls_through() {
        let mut profile = profile();
        profile.rules[0].targets[0].accepting_new_writes = false;
        profile.rules.push(PlacementRule {
            id: 12,
            name: "Rule 2".to_string(),
            description: String::new(),
            priority: 2,
            is_enabled: true,
            matcher: PlacementMatcher::default(),
            selection_mode: PlacementSelectionMode::FirstAvailable,
            unavailable_behavior: PlacementUnavailableBehavior::NextRule,
            targets: vec![PlacementTarget {
                id: 2,
                policy_id: 102,
                weight: 100,
                stable_order: 1,
                accepting_new_writes: true,
                policy_max_file_size: 0,
                exclusion: None,
            }],
        });
        let decision = resolve_placement(&profile, &context("file.bin", 10), None).unwrap();
        assert_eq!(decision.policy_id, 102);
        assert_eq!(decision.rule_id, Some(12));
    }

    #[test]
    fn reject_behavior_reports_no_target() {
        let mut profile = profile();
        profile.rules[0].targets[0].accepting_new_writes = false;
        profile.rules[0].unavailable_behavior = PlacementUnavailableBehavior::Reject;
        assert_eq!(
            resolve_placement(&profile, &context("file.bin", 10), None).unwrap_err(),
            PlacementRejection::NoEligibleTarget
        );
    }

    #[test]
    fn exhausted_next_rules_report_exclusions_and_rule_trace() {
        let mut exhausted_profile = profile();
        exhausted_profile.rules[0].targets[0].accepting_new_writes = false;
        let error =
            resolve_placement(&exhausted_profile, &context("file.bin", 10), None).unwrap_err();
        assert_eq!(error, PlacementRejection::NoEligibleTarget);

        let mut mismatch_profile = profile();
        mismatch_profile.rules[0].matcher.extensions = vec!["jpg".to_string()];
        let error =
            resolve_placement(&mismatch_profile, &context("file.bin", 10), None).unwrap_err();
        assert_eq!(error, PlacementRejection::NoMatchingRule);
    }

    #[test]
    fn weighted_random_uses_positive_weights() {
        let mut profile = profile();
        profile.rules[0].selection_mode = PlacementSelectionMode::WeightedRandom;
        profile.rules[0].targets.push(PlacementTarget {
            id: 3,
            policy_id: 102,
            weight: 30,
            stable_order: 2,
            accepting_new_writes: true,
            policy_max_file_size: 0,
            exclusion: None,
        });
        assert_eq!(
            resolve_placement_with_random(&profile, &context("file.bin", 10), None, Some(0))
                .unwrap()
                .policy_id,
            101
        );
        assert_eq!(
            resolve_placement_with_random(&profile, &context("file.bin", 10), None, Some(100))
                .unwrap()
                .policy_id,
            102
        );
    }

    #[test]
    fn dynamic_capacity_exclusion_uses_next_target_in_stable_order() {
        let mut profile = profile();
        profile.rules[0].targets.push(PlacementTarget {
            id: 2,
            policy_id: 102,
            weight: 100,
            stable_order: 2,
            accepting_new_writes: true,
            policy_max_file_size: 0,
            exclusion: None,
        });

        let decision = resolve_placement_with_exclusions(
            &profile,
            &context("file.bin", 10),
            None,
            &[(101, TargetExclusionReason::CapacityInsufficient)],
            None,
        )
        .expect("second target should be selected");

        assert_eq!(decision.policy_id, 102);
        assert_eq!(
            decision.excluded_targets,
            vec![(101, TargetExclusionReason::CapacityInsufficient)]
        );
    }

    #[test]
    fn dynamic_capacity_exclusion_respects_reject_and_next_rule() {
        let mut profile = profile();
        profile.rules.push(PlacementRule {
            id: 12,
            name: "Rule 2".to_string(),
            description: String::new(),
            priority: 2,
            is_enabled: true,
            matcher: PlacementMatcher::default(),
            selection_mode: PlacementSelectionMode::FirstAvailable,
            unavailable_behavior: PlacementUnavailableBehavior::NextRule,
            targets: vec![PlacementTarget {
                id: 2,
                policy_id: 102,
                weight: 100,
                stable_order: 1,
                accepting_new_writes: true,
                policy_max_file_size: 0,
                exclusion: None,
            }],
        });
        let exclusions = [(101, TargetExclusionReason::CapacityUnavailable)];

        let decision = resolve_placement_with_exclusions(
            &profile,
            &context("file.bin", 10),
            None,
            &exclusions,
            None,
        )
        .expect("next-rule behavior should fall through");
        assert_eq!(decision.policy_id, 102);

        profile.rules[0].unavailable_behavior = PlacementUnavailableBehavior::Reject;
        assert_eq!(
            resolve_placement_with_exclusions(
                &profile,
                &context("file.bin", 10),
                None,
                &exclusions,
                None,
            )
            .unwrap_err(),
            PlacementRejection::NoEligibleTarget
        );
    }

    #[test]
    fn weighted_random_reweights_after_dynamic_capacity_exclusion() {
        let mut profile = profile();
        profile.rules[0].selection_mode = PlacementSelectionMode::WeightedRandom;
        profile.rules[0].targets.push(PlacementTarget {
            id: 2,
            policy_id: 102,
            weight: 1,
            stable_order: 2,
            accepting_new_writes: true,
            policy_max_file_size: 0,
            exclusion: None,
        });

        for draw in [0, 1, u64::MAX] {
            let decision = resolve_placement_with_exclusions(
                &profile,
                &context("file.bin", 10),
                None,
                &[(101, TargetExclusionReason::CapacityInsufficient)],
                Some(draw),
            )
            .expect("remaining weighted target should be selected");
            assert_eq!(decision.policy_id, 102);
        }
    }

    #[test]
    fn folder_override_reports_dynamic_capacity_exclusion() {
        let folder = FolderPlacementOverride {
            policy_id: 202,
            policy_max_file_size: 0,
            is_available: true,
        };
        assert_eq!(
            resolve_placement_with_exclusions(
                &profile(),
                &context("file.bin", 10),
                Some(&folder),
                &[(202, TargetExclusionReason::CapacityInsufficient)],
                None,
            )
            .unwrap_err(),
            PlacementRejection::NoEligibleTarget
        );
    }

    #[test]
    fn compile_rejects_invalid_range_and_duplicate_extensions() {
        assert!(
            compile_matcher(PlacementMatcher {
                min_file_size: 10,
                max_file_size: 10,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            compile_admission(StorageAdmissionConstraints {
                allowed_extensions: vec!["jpg".to_string(), ".jpg".to_string()],
                ..Default::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn typed_payload_and_reason_codes_are_stable() {
        let payload = PlacementPayloadEnvelope::new(StorageAdmissionConstraints::default());
        assert_eq!(payload.format_version, PLACEMENT_PAYLOAD_FORMAT_VERSION);
        assert_eq!(payload.schema_version, PLACEMENT_PAYLOAD_SCHEMA_VERSION);
        let serialized = serde_json::to_value(&payload).unwrap();
        assert_eq!(
            serialized["values"]["allowed_categories"],
            serde_json::json!([])
        );
        assert!(serialized["values"].get("denied_categories").is_none());
        assert_eq!(UploadExecutionPreference::Automatic.as_str(), "automatic");
        assert_eq!(
            PlacementSelectionMode::FirstAvailable.as_str(),
            "first_available"
        );
        assert_eq!(
            PlacementSelectionMode::WeightedRandom.as_str(),
            "weighted_random"
        );
        assert_eq!(
            UploadExecutionPreference::ForceServerStream.as_str(),
            "force_server_stream"
        );
        assert_eq!(TargetExclusionReason::Draining.code(), "target_draining");
        assert_eq!(
            TargetExclusionReason::Unavailable.code(),
            "target_unavailable"
        );
        assert_eq!(
            TargetExclusionReason::Incompatible.code(),
            "target_incompatible"
        );
        assert_eq!(
            TargetExclusionReason::PolicyFileSizeExceeded.code(),
            "policy_max_file_size_exceeded"
        );
        assert_eq!(
            TargetExclusionReason::CapacityInsufficient.code(),
            "capacity_insufficient"
        );
        assert_eq!(
            TargetExclusionReason::CapacityUnavailable.code(),
            "capacity_unavailable"
        );
        assert_eq!(
            PlacementRejection::NoMatchingRule.code(),
            "placement_no_matching_rule"
        );
        assert_eq!(
            PlacementRejection::NoEligibleTarget.code(),
            "placement_no_eligible_target"
        );
    }

    #[test]
    fn target_eligibility_covers_each_exclusion() {
        let mut target = PlacementTarget {
            id: 1,
            policy_id: 1,
            weight: 1,
            stable_order: 1,
            accepting_new_writes: true,
            policy_max_file_size: 0,
            exclusion: None,
        };
        target.accepting_new_writes = false;
        assert_eq!(target.eligible_for(1), Err(TargetExclusionReason::Draining));
        target.accepting_new_writes = true;
        target.exclusion = Some(TargetExclusionReason::Unavailable);
        assert_eq!(
            target.eligible_for(1),
            Err(TargetExclusionReason::Unavailable)
        );
        target.exclusion = None;
        target.policy_max_file_size = 1;
        assert_eq!(
            target.eligible_for(2),
            Err(TargetExclusionReason::PolicyFileSizeExceeded)
        );
        target.policy_max_file_size = 0;
        target.weight = 0;
        assert_eq!(
            target.eligible_for(1),
            Err(TargetExclusionReason::Incompatible)
        );
    }

    #[test]
    fn empty_category_allowlist_accepts_every_classified_type() {
        for filename in [
            "photo.jpg",
            "movie.mp4",
            "track.mp3",
            "report.pdf",
            "data.xlsx",
            "slides.pptx",
            "bundle.zip",
            "main.rs",
            "file.bin",
        ] {
            assert!(
                resolve_placement(&profile(), &context(filename, 1), None).is_ok(),
                "default admission should accept {filename}"
            );
        }
    }

    #[test]
    fn category_allowlist_and_size_admission_boundaries_are_enforced() {
        let mut profile = profile();
        profile.admission.allowed_categories = vec![FileCategory::Image];
        profile.admission.max_file_size = 10;
        let image = context("photo.jpg", 10);
        assert!(resolve_placement(&profile, &image, None).is_ok());
        let too_large = context("photo.jpg", 11);
        assert_eq!(
            resolve_placement(&profile, &too_large, None).unwrap_err(),
            PlacementRejection::AdmissionFileTooLarge
        );
        let code = context("main.rs", 1);
        assert_eq!(
            resolve_placement(&profile, &code, None).unwrap_err(),
            PlacementRejection::AdmissionCategoryDenied
        );
    }

    #[test]
    fn folder_override_unavailable_and_too_large_are_rejected() {
        let unavailable = FolderPlacementOverride {
            policy_id: 3,
            policy_max_file_size: 0,
            is_available: false,
        };
        assert_eq!(
            resolve_placement(&profile(), &context("file.bin", 1), Some(&unavailable)).unwrap_err(),
            PlacementRejection::FolderPolicyUnavailable
        );
        let too_large = FolderPlacementOverride {
            policy_id: 3,
            policy_max_file_size: 1,
            is_available: true,
        };
        assert_eq!(
            resolve_placement(&profile(), &context("file.bin", 2), Some(&too_large)).unwrap_err(),
            PlacementRejection::FolderPolicyFileTooLarge
        );
    }

    #[test]
    fn compile_and_matcher_reject_invalid_categories_and_sizes() {
        assert!(
            compile_admission(StorageAdmissionConstraints {
                max_file_size: -1,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            compile_admission(StorageAdmissionConstraints {
                allowed_categories: vec![FileCategory::Image, FileCategory::Image],
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            compile_matcher(PlacementMatcher {
                min_file_size: -1,
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            compile_matcher(PlacementMatcher {
                categories: vec![FileCategory::Code, FileCategory::Code],
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn matcher_extensionless_and_category_conditions_are_distinct() {
        let mut profile = profile();
        profile.rules[0].matcher.extensionless = Some(true);
        let extensionless = StoragePlacementContext {
            profile_id: 7,
            filename: "README".to_string(),
            file_size: 1,
            extension: String::new(),
            compound_extension: None,
            category: FileCategory::Other,
        };
        assert!(matches_matcher(&profile.rules[0].matcher, &extensionless));
        assert_eq!(
            resolve_placement(&profile, &context("README.txt", 1), None).unwrap_err(),
            PlacementRejection::NoMatchingRule
        );
        profile.rules[0].matcher.extensionless = None;
        profile.rules[0].matcher.categories = vec![FileCategory::Image];
        assert!(resolve_placement(&profile, &context("a.jpg", 1), None).is_ok());
        assert_eq!(
            resolve_placement(&profile, &context("main.rs", 1), None).unwrap_err(),
            PlacementRejection::NoMatchingRule
        );
    }

    #[test]
    fn simulation_preserves_rejected_routing_trace_and_classification() {
        let mut profile = profile();
        profile.rules[0].targets[0].accepting_new_writes = false;

        let result = simulate_placement(&profile, &context("archive.tar.gz", 42), None);

        assert!(result.admitted);
        assert!(result.decision.is_none());
        assert_eq!(
            result.rejection_code.as_deref(),
            Some("placement_no_eligible_target")
        );
        assert_eq!(result.classification.filename, "archive.tar.gz");
        assert_eq!(result.classification.extension, "gz");
        assert_eq!(
            result.classification.compound_extension.as_deref(),
            Some("tar.gz")
        );
        assert_eq!(
            result.evaluated_rules,
            vec![PlacementRuleEvaluation {
                rule_id: 11,
                matched: true,
                reason_code: None,
            }]
        );
        assert_eq!(
            result.excluded_targets,
            vec![(101, TargetExclusionReason::Draining)]
        );
    }

    #[test]
    fn simulation_distinguishes_admission_rejection_from_routing_rejection() {
        let mut profile = profile();
        profile.admission.denied_extensions = vec!["exe".to_string()];

        let result = simulate_placement(&profile, &context("setup.exe", 42), None);

        assert!(!result.admitted);
        assert_eq!(
            result.rejection_code.as_deref(),
            Some("placement_extension_denied")
        );
        assert!(result.evaluated_rules.is_empty());
        assert!(result.excluded_targets.is_empty());
    }

    #[test]
    fn target_exclusion_reasons_serialize_as_stable_codes() {
        assert_eq!(
            serde_json::to_string(&TargetExclusionReason::PolicyFileSizeExceeded).unwrap(),
            "\"policy_max_file_size_exceeded\""
        );
        assert_eq!(
            serde_json::to_string(&TargetExclusionReason::CapacityInsufficient).unwrap(),
            "\"capacity_insufficient\""
        );
        assert_eq!(
            serde_json::to_string(&TargetExclusionReason::CapacityUnavailable).unwrap(),
            "\"capacity_unavailable\""
        );
    }

    #[test]
    fn rejection_codes_cover_all_public_outcomes() {
        for rejection in [
            PlacementRejection::ProfileDisabled,
            PlacementRejection::AdmissionExtensionDenied,
            PlacementRejection::AdmissionCategoryDenied,
            PlacementRejection::AdmissionExtensionlessDenied,
            PlacementRejection::AdmissionFileTooLarge,
            PlacementRejection::NoMatchingRule,
            PlacementRejection::NoEligibleTarget,
            PlacementRejection::FolderPolicyUnavailable,
            PlacementRejection::FolderPolicyFileTooLarge,
        ] {
            assert!(!rejection.code().is_empty());
        }
    }
}
