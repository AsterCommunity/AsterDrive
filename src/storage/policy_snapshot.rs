//! 存储子模块：`policy_snapshot`。

use std::collections::{HashMap, HashSet};

use parking_lot::RwLock;
use sea_orm::{DatabaseConnection, EntityTrait, QueryOrder};

use crate::db::repository::{
    managed_follower_repo, policy_group_repo, policy_repo, team_repo, user_repo,
};
use crate::errors::{AsterError, Result};
use crate::services::storage_policy::policy::placement::{
    CompiledPlacementProfile, PLACEMENT_PAYLOAD_FORMAT_VERSION, PLACEMENT_PAYLOAD_SCHEMA_VERSION,
    PlacementMatcher, PlacementPayloadEnvelope, PlacementRule, PlacementSelectionMode,
    PlacementTarget, PlacementUnavailableBehavior, StorageAdmissionConstraints, compile_admission,
    compile_matcher, parse_execution_preference,
};
use aster_drive_model::entities::{
    storage_policy, storage_policy_group, storage_policy_group_rule,
    storage_policy_group_rule_target,
};

#[derive(Default)]
struct PolicySnapshotData {
    generation: u64,
    policies_by_id: HashMap<i64, storage_policy::Model>,
    policy_groups_by_id: HashMap<i64, storage_policy_group::Model>,
    placement_profiles_by_id: HashMap<i64, CompiledPlacementProfile>,
    user_policy_group_by_user_id: HashMap<i64, i64>,
    team_policy_group_by_team_id: HashMap<i64, i64>,
    enabled_remote_node_ids: HashSet<i64>,
    remote_node_id_by_policy_id: HashMap<i64, Option<i64>>,
    system_default_policy_group_id: Option<i64>,
    system_default_policy_id: Option<i64>,
}

/// Compiled routing facts with versioned publication of committed assignment updates.
pub struct PolicySnapshot {
    snapshot: RwLock<PolicySnapshotData>,
}

impl PolicySnapshot {
    /// Create an empty snapshot to populate from the writer database at startup.
    pub fn new() -> Self {
        Self {
            snapshot: RwLock::new(PolicySnapshotData::default()),
        }
    }

    /// Reload database-backed routing facts without overwriting a newer local update.
    ///
    /// Reads and compilation run outside the snapshot lock. A concurrent assignment
    /// update or successful reload invalidates that read; retry against the writer.
    /// Only the version check and replacement hold the existing write lock.
    pub(crate) async fn reload(
        &self,
        db: &DatabaseConnection,
        connectors: &crate::storage::connectors::StorageConnectorRegistry,
    ) -> Result<()> {
        loop {
            let generation = self.snapshot.read().generation;
            let next = PolicySnapshotData::load(db, connectors).await?;
            if self.replace_if_current(generation, next) {
                return Ok(());
            }
        }
    }

    /// Publish a completed read only while its source generation is still current.
    fn replace_if_current(&self, generation: u64, mut next: PolicySnapshotData) -> bool {
        let mut snapshot = self.snapshot.write();
        if snapshot.generation != generation {
            return false;
        }
        next.generation = generation.wrapping_add(1);
        *snapshot = next;
        true
    }
}

impl PolicySnapshotData {
    /// Read and compile a replacement without holding the shared snapshot lock.
    async fn load(
        db: &DatabaseConnection,
        connectors: &crate::storage::connectors::StorageConnectorRegistry,
    ) -> Result<Self> {
        let policies = policy_repo::find_all(db).await?;
        let policy_groups = policy_group_repo::find_all_groups(db).await?;
        let placement_rules = storage_policy_group_rule::Entity::find()
            .order_by_asc(storage_policy_group_rule::Column::Priority)
            .order_by_asc(storage_policy_group_rule::Column::Id)
            .all(db)
            .await
            .map_err(AsterError::from)?;
        let placement_targets = storage_policy_group_rule_target::Entity::find()
            .order_by_asc(storage_policy_group_rule_target::Column::StableOrder)
            .order_by_asc(storage_policy_group_rule_target::Column::Id)
            .all(db)
            .await
            .map_err(AsterError::from)?;
        let managed_followers = managed_follower_repo::find_all(db).await?;
        let users = user_repo::find_all(db).await?;
        let teams = team_repo::find_all(db).await?;
        let enabled_remote_node_ids = managed_followers
            .iter()
            .filter(|node| node.is_enabled)
            .map(|node| node.id)
            .collect::<HashSet<_>>();

        let system_default_policy_id = policies
            .iter()
            .find(|policy| policy.is_default)
            .map(|policy| policy.id);
        let mut remote_node_id_by_policy_id = HashMap::new();
        for policy in &policies {
            if let Some(binding) =
                crate::storage::connectors::resolve_remote_policy_binding(connectors, policy)?
            {
                remote_node_id_by_policy_id.insert(policy.id, binding.remote_node_id);
            }
        }
        let policies_by_id = policies
            .into_iter()
            .map(|policy| (policy.id, policy))
            .collect::<HashMap<_, _>>();
        let system_default_policy_group_id = policy_groups
            .iter()
            .find(|group| group.is_default)
            .map(|group| group.id);
        let policy_groups_by_id = policy_groups
            .iter()
            .cloned()
            .map(|group| (group.id, group))
            .collect::<HashMap<_, _>>();

        let mut targets_by_rule_id: HashMap<i64, Vec<PlacementTarget>> = HashMap::new();
        for target in placement_targets {
            let Some(policy) = policies_by_id.get(&target.policy_id) else {
                tracing::warn!(
                    rule_id = target.rule_id,
                    policy_id = target.policy_id,
                    "placement target references a missing policy"
                );
                continue;
            };
            let capability_exclusion = crate::storage::connectors::resolve_policy_upload_transport(
                connectors,
                policy,
            )
            .err()
            .map(|_| {
                crate::services::storage_policy::policy::placement::TargetExclusionReason::Incompatible
            });
            let exclusion = capability_exclusion.or_else(|| match remote_node_id_by_policy_id.get(&policy.id) {
                None => None,
                Some(None) => Some(crate::services::storage_policy::policy::placement::TargetExclusionReason::Unavailable),
                Some(Some(node_id)) if !enabled_remote_node_ids.contains(node_id) => {
                    Some(crate::services::storage_policy::policy::placement::TargetExclusionReason::Unavailable)
                }
                Some(Some(_)) => None,
            });
            targets_by_rule_id
                .entry(target.rule_id)
                .or_default()
                .push(PlacementTarget {
                    id: target.id,
                    policy_id: target.policy_id,
                    weight: match u32::try_from(target.weight) {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::error!(target_id = target.id, policy_id = target.policy_id, error = %error, "excluding placement target with invalid weight");
                            continue;
                        }
                    },
                    stable_order: match u32::try_from(target.stable_order) {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::error!(target_id = target.id, policy_id = target.policy_id, error = %error, "excluding placement target with invalid stable order");
                            continue;
                        }
                    },
                    accepting_new_writes: target.accepting_new_writes,
                    policy_max_file_size: policy.max_file_size,
                    exclusion,
                });
        }

        let mut rules_by_group_id: HashMap<i64, Vec<PlacementRule>> = HashMap::new();
        for rule in placement_rules {
            let envelope: PlacementPayloadEnvelope<PlacementMatcher> = match serde_json::from_str(
                &rule.matcher,
            ) {
                Ok(value) => value,
                Err(error) => {
                    tracing::error!(rule_id = rule.id, error = %error, "skipping placement rule with invalid matcher payload");
                    continue;
                }
            };
            if envelope.format_version != PLACEMENT_PAYLOAD_FORMAT_VERSION
                || envelope.schema_version != PLACEMENT_PAYLOAD_SCHEMA_VERSION
            {
                tracing::error!(
                    rule_id = rule.id,
                    "skipping placement rule with unsupported matcher version"
                );
                continue;
            }
            let matcher = match compile_matcher(envelope.values) {
                Ok(value) => value,
                Err(error) => {
                    tracing::error!(rule_id = rule.id, error = %error, "skipping placement rule with invalid matcher");
                    continue;
                }
            };
            let Some(selection_mode) = parse_selection_mode(&rule.selection_mode) else {
                tracing::error!(
                    rule_id = rule.id,
                    "skipping placement rule with invalid selection mode"
                );
                continue;
            };
            let Some(unavailable_behavior) = parse_unavailable_behavior(&rule.unavailable_behavior)
            else {
                tracing::error!(
                    rule_id = rule.id,
                    "skipping placement rule with invalid unavailable behavior"
                );
                continue;
            };
            rules_by_group_id
                .entry(rule.group_id)
                .or_default()
                .push(PlacementRule {
                    id: rule.id,
                    name: rule.name,
                    description: rule.description,
                    priority: rule.priority,
                    is_enabled: rule.is_enabled,
                    matcher,
                    selection_mode,
                    unavailable_behavior,
                    targets: targets_by_rule_id.remove(&rule.id).unwrap_or_default(),
                });
        }

        let mut placement_profiles_by_id = HashMap::new();
        for group in &policy_groups {
            let admission_envelope: PlacementPayloadEnvelope<StorageAdmissionConstraints> =
                match serde_json::from_str(&group.admission_config) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::error!(profile_id = group.id, error = %error, "skipping placement profile with invalid admission payload");
                        continue;
                    }
                };
            if admission_envelope.format_version != PLACEMENT_PAYLOAD_FORMAT_VERSION
                || admission_envelope.schema_version != PLACEMENT_PAYLOAD_SCHEMA_VERSION
            {
                tracing::error!(
                    profile_id = group.id,
                    "skipping placement profile with unsupported admission version"
                );
                continue;
            }
            let admission = match compile_admission(admission_envelope.values) {
                Ok(value) => value,
                Err(error) => {
                    tracing::error!(profile_id = group.id, error = %error, "skipping placement profile with invalid admission");
                    continue;
                }
            };
            let Some(execution_preference) =
                parse_execution_preference(&group.upload_execution_preference)
            else {
                tracing::error!(
                    profile_id = group.id,
                    "skipping placement profile with invalid execution preference"
                );
                continue;
            };
            placement_profiles_by_id.insert(
                group.id,
                CompiledPlacementProfile {
                    id: group.id,
                    revision: group.routing_revision,
                    is_enabled: group.is_enabled,
                    admission,
                    execution_preference,
                    rules: rules_by_group_id.remove(&group.id).unwrap_or_default(),
                },
            );
        }

        let user_policy_group_by_user_id = users
            .into_iter()
            .filter_map(|user| user.policy_group_id.map(|group_id| (user.id, group_id)))
            .collect();
        let team_policy_group_by_team_id = teams
            .into_iter()
            .filter_map(|team| team.policy_group_id.map(|group_id| (team.id, group_id)))
            .collect();
        Ok(Self {
            generation: 0,
            policies_by_id,
            policy_groups_by_id,
            placement_profiles_by_id,
            user_policy_group_by_user_id,
            team_policy_group_by_team_id,
            enabled_remote_node_ids,
            remote_node_id_by_policy_id,
            system_default_policy_group_id,
            system_default_policy_id,
        })
    }
}

impl PolicySnapshot {
    /// Return the policy model from the published snapshot, if present.
    pub fn get_policy(&self, policy_id: i64) -> Option<storage_policy::Model> {
        self.snapshot.read().policies_by_id.get(&policy_id).cloned()
    }

    /// Return every policy model currently published in the snapshot.
    pub fn all_policies(&self) -> Vec<storage_policy::Model> {
        self.snapshot
            .read()
            .policies_by_id
            .values()
            .cloned()
            .collect()
    }

    /// Return the policy model, or a storage-policy-not-found error.
    pub fn get_policy_or_err(&self, policy_id: i64) -> Result<storage_policy::Model> {
        self.get_policy(policy_id)
            .ok_or_else(|| AsterError::storage_policy_not_found(format!("policy #{policy_id}")))
    }

    /// Whether the policy may accept new outbound traffic: a remote policy is
    /// available only while its bound node is enabled.
    pub fn is_policy_available_for_outbound(&self, policy: &storage_policy::Model) -> bool {
        self.policy_available_for_outbound(policy)
    }

    /// Explain why the policy cannot accept outbound traffic; `None` means it
    /// is currently available.
    pub fn describe_policy_outbound_availability(
        &self,
        policy: &storage_policy::Model,
    ) -> Option<String> {
        let snapshot = self.snapshot.read();
        let remote_node_id = snapshot
            .remote_node_id_by_policy_id
            .get(&policy.id)
            .copied()?;
        let Some(remote_node_id) = remote_node_id else {
            return Some("remote policy has no bound remote node".to_string());
        };

        if snapshot.enabled_remote_node_ids.contains(&remote_node_id) {
            None
        } else {
            Some(format!(
                "remote node #{remote_node_id} is disabled or unavailable"
            ))
        }
    }

    /// Return the policy group model from the published snapshot, if present.
    pub fn get_policy_group(&self, group_id: i64) -> Option<storage_policy_group::Model> {
        self.snapshot
            .read()
            .policy_groups_by_id
            .get(&group_id)
            .cloned()
    }

    /// Return the policy group model, or a record-not-found error.
    pub fn get_policy_group_or_err(&self, group_id: i64) -> Result<storage_policy_group::Model> {
        self.get_policy_group(group_id).ok_or_else(|| {
            AsterError::record_not_found(format!("storage_policy_group #{group_id}"))
        })
    }

    /// Return the compiled placement profile for a policy group, if present.
    pub fn get_placement_profile(&self, profile_id: i64) -> Option<CompiledPlacementProfile> {
        self.snapshot
            .read()
            .placement_profiles_by_id
            .get(&profile_id)
            .cloned()
    }

    /// Resolve a routing decision through the group's compiled placement
    /// profile; fails when the profile is missing or no rule matches.
    pub fn resolve_placement(
        &self,
        profile_id: i64,
        context: &crate::services::storage_policy::policy::placement::StoragePlacementContext,
        folder_override: Option<
            &crate::services::storage_policy::policy::placement::FolderPlacementOverride,
        >,
    ) -> Result<crate::services::storage_policy::policy::placement::StorageRoutingDecision> {
        let profile = self.get_placement_profile(profile_id).ok_or_else(|| {
            AsterError::storage_policy_not_found(format!("placement profile #{profile_id}"))
        })?;
        crate::services::storage_policy::policy::placement::resolve_placement(
            &profile,
            context,
            folder_override,
        )
        .map_err(|rejection| {
            AsterError::validation_error(format!("{}: {}", rejection.code(), profile_id))
        })
    }

    /// Resolve a routing decision while excluding targets listed in
    /// `dynamic_exclusions` with the paired reason, on top of the static
    /// exclusions compiled into the profile.
    pub fn resolve_placement_with_exclusions(
        &self,
        profile_id: i64,
        context: &crate::services::storage_policy::policy::placement::StoragePlacementContext,
        folder_override: Option<
            &crate::services::storage_policy::policy::placement::FolderPlacementOverride,
        >,
        dynamic_exclusions: &[(
            i64,
            crate::services::storage_policy::policy::placement::TargetExclusionReason,
        )],
    ) -> Result<crate::services::storage_policy::policy::placement::StorageRoutingDecision> {
        let profile = self.get_placement_profile(profile_id).ok_or_else(|| {
            AsterError::storage_policy_not_found(format!("placement profile #{profile_id}"))
        })?;
        crate::services::storage_policy::policy::placement::resolve_placement_with_exclusions(
            &profile,
            context,
            folder_override,
            dynamic_exclusions,
            None,
        )
        .map_err(|rejection| {
            AsterError::validation_error(format!("{}: {}", rejection.code(), profile_id))
        })
    }

    /// Return the policy group assigned to a team, if any.
    pub fn resolve_team_policy_group_id(&self, team_id: i64) -> Option<i64> {
        self.snapshot
            .read()
            .team_policy_group_by_team_id
            .get(&team_id)
            .copied()
    }

    /// Return the policy group assigned to a user, if any.
    pub fn resolve_default_policy_group_id(&self, user_id: i64) -> Option<i64> {
        self.snapshot
            .read()
            .user_policy_group_by_user_id
            .get(&user_id)
            .copied()
    }

    /// Return the policy group model assigned to a user; `None` when the user
    /// has no assignment or the group left the snapshot.
    pub fn resolve_default_policy_group(
        &self,
        user_id: i64,
    ) -> Option<storage_policy_group::Model> {
        let group_id = self.resolve_default_policy_group_id(user_id)?;
        self.get_policy_group(group_id)
    }

    /// Return the user's assigned policy group id, or a
    /// storage-policy-not-found error when the user has none.
    pub fn require_user_policy_group_id(&self, user_id: i64) -> Result<i64> {
        self.resolve_default_policy_group_id(user_id)
            .ok_or_else(|| {
                AsterError::storage_policy_not_found(format!(
                    "no storage policy group assigned to user #{user_id}"
                ))
            })
    }

    /// Return the system default policy (the one marked `is_default`), if present.
    pub fn system_default_policy(&self) -> Option<storage_policy::Model> {
        let policy_id = self.snapshot.read().system_default_policy_id?;
        self.get_policy(policy_id)
    }

    /// Return the system default policy group (the one marked `is_default`),
    /// if present.
    pub fn system_default_policy_group(&self) -> Option<storage_policy_group::Model> {
        let group_id = self.snapshot.read().system_default_policy_group_id?;
        self.get_policy_group(group_id)
    }

    /// Publish a committed user assignment and invalidate older database reads.
    pub fn set_user_policy_group(&self, user_id: i64, group_id: i64) {
        let mut snapshot = self.snapshot.write();
        snapshot
            .user_policy_group_by_user_id
            .insert(user_id, group_id);
        snapshot.generation = snapshot.generation.wrapping_add(1);
    }

    /// Publish a committed team assignment and invalidate older database reads.
    pub fn set_team_policy_group(&self, team_id: i64, group_id: i64) {
        let mut snapshot = self.snapshot.write();
        snapshot
            .team_policy_group_by_team_id
            .insert(team_id, group_id);
        snapshot.generation = snapshot.generation.wrapping_add(1);
    }

    /// Remove a committed user assignment without allowing an older read to restore it.
    pub fn remove_user_policy_group(&self, user_id: i64) {
        let mut snapshot = self.snapshot.write();
        snapshot.user_policy_group_by_user_id.remove(&user_id);
        snapshot.generation = snapshot.generation.wrapping_add(1);
    }

    /// Re-read one user's assignment from the writer `db` and publish it; a deleted user or a
    /// cleared assignment removes the entry.
    ///
    /// Publication is versioned like [`Self::reload`]: every publication (an assignment update,
    /// another refresh, a reload) advances the snapshot generation, and this refresh publishes
    /// only while the generation it read under is still current. A refresh whose read was
    /// overtaken re-reads instead, so an older read never replaces a newer assignment.
    pub(crate) async fn refresh_user_policy_group(
        &self,
        db: &DatabaseConnection,
        user_id: i64,
    ) -> Result<()> {
        loop {
            let generation = self.snapshot.read().generation;
            let assignment = match user_repo::find_by_id(db, user_id).await {
                Ok(user) => user.policy_group_id,
                Err(AsterError::RecordNotFound(_)) => None,
                Err(error) => return Err(error),
            };
            aster_forge_db::pause_point!("policy_snapshot.user_policy_group.after_read");
            if self.publish_user_policy_group_if_current(generation, user_id, assignment) {
                return Ok(());
            }
        }
    }

    /// Publish a user assignment read under `generation` only while that generation is current.
    fn publish_user_policy_group_if_current(
        &self,
        generation: u64,
        user_id: i64,
        assignment: Option<i64>,
    ) -> bool {
        let mut snapshot = self.snapshot.write();
        if snapshot.generation != generation {
            return false;
        }
        match assignment {
            Some(group_id) => snapshot
                .user_policy_group_by_user_id
                .insert(user_id, group_id),
            None => snapshot.user_policy_group_by_user_id.remove(&user_id),
        };
        snapshot.generation = generation.wrapping_add(1);
        true
    }

    fn policy_available_for_outbound(&self, policy: &storage_policy::Model) -> bool {
        let snapshot = self.snapshot.read();
        let Some(remote_node_id) = snapshot
            .remote_node_id_by_policy_id
            .get(&policy.id)
            .copied()
        else {
            return true;
        };
        let Some(remote_node_id) = remote_node_id else {
            return false;
        };

        snapshot.enabled_remote_node_ids.contains(&remote_node_id)
    }
}

fn parse_selection_mode(value: &str) -> Option<PlacementSelectionMode> {
    match value {
        "first_available" => Some(PlacementSelectionMode::FirstAvailable),
        "weighted_random" => Some(PlacementSelectionMode::WeightedRandom),
        _ => None,
    }
}

fn parse_unavailable_behavior(value: &str) -> Option<PlacementUnavailableBehavior> {
    match value {
        "next_rule" => Some(PlacementUnavailableBehavior::NextRule),
        "reject" => Some(PlacementUnavailableBehavior::Reject),
        _ => None,
    }
}

impl Default for PolicySnapshot {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl PolicySnapshot {
    fn resolve_compiled_profile_for_test(
        &self,
        group_id: i64,
        file_size: i64,
    ) -> Result<storage_policy::Model> {
        let profile = self.get_placement_profile(group_id).ok_or_else(|| {
            AsterError::storage_policy_not_found(format!("placement profile #{group_id}"))
        })?;
        let context = crate::services::storage_policy::policy::placement::StoragePlacementContext {
            profile_id: group_id,
            filename: "file.bin".to_string(),
            file_size,
            extension: "bin".to_string(),
            compound_extension: None,
            category: aster_forge_file_classification::FileCategory::Other,
        };
        let decision = crate::services::storage_policy::policy::placement::resolve_placement(
            &profile, &context, None,
        )
        .map_err(|error| AsterError::validation_error(error.code()))?;
        self.get_policy_or_err(decision.policy_id)
    }

    fn resolve_default_policy_for_size_for_test(
        &self,
        user_id: i64,
        file_size: i64,
    ) -> Option<storage_policy::Model> {
        let group_id = self.resolve_default_policy_group_id(user_id)?;
        self.resolve_compiled_profile_for_test(group_id, file_size)
            .ok()
    }
}

#[cfg(test)]
mod tests;
