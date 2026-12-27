use std::collections::HashSet;

use aster_forge_validation::name_key::{FoldedName, NameKey};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect};

use crate::db::repository::file_repo::common::{
    FileScope, active_scope_condition, apply_folder_condition,
};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::file::{self, Entity as File};

const UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE: usize = 32;

/// 按名称查文件（排除已删除）：按 Forge name key 匹配，并确认折叠后的名称一致。
pub async fn find_by_name_in_folder<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: Option<i64>,
    name: &str,
) -> Result<Option<file::Model>> {
    find_by_name_in_folder_in_scope(db, FileScope::Personal { user_id }, folder_id, name).await
}

/// 团队空间版本的 [`find_by_name_in_folder`]。
pub async fn find_by_name_in_team_folder<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: Option<i64>,
    name: &str,
) -> Result<Option<file::Model>> {
    find_by_name_in_folder_in_scope(db, FileScope::Team { team_id }, folder_id, name).await
}

/// 批量按名称查文件夹下的文件（排除已删除）：按 Forge name key 批量匹配并确认折叠名称。
pub async fn find_by_names_in_folder<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: Option<i64>,
    names: &[String],
) -> Result<Vec<file::Model>> {
    find_by_names_in_folder_in_scope(db, FileScope::Personal { user_id }, folder_id, names).await
}

/// 团队空间版本的 [`find_by_names_in_folder`]。
pub async fn find_by_names_in_team_folder<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: Option<i64>,
    names: &[String],
) -> Result<Vec<file::Model>> {
    find_by_names_in_folder_in_scope(db, FileScope::Team { team_id }, folder_id, names).await
}

/// 为 `folder_id` 下的新文件建议一个当前不冲突的名称：`name` 可用则原样返回，否则按
/// " (1)", " (2)" … 推进副本序号（按 case/Unicode 无关的 name key 比较）。只基于当前快照，
/// 不保证并发下 INSERT 时仍可用；唯一索引兜底由调用方处理。
pub async fn resolve_unique_filename<C: ConnectionTrait>(
    db: &C,
    user_id: i64,
    folder_id: Option<i64>,
    name: &str,
) -> Result<String> {
    resolve_unique_filename_in_scope(db, FileScope::Personal { user_id }, folder_id, name).await
}

/// 团队空间版本的 `resolve_unique_filename()`。
pub async fn resolve_unique_team_filename<C: ConnectionTrait>(
    db: &C,
    team_id: i64,
    folder_id: Option<i64>,
    name: &str,
) -> Result<String> {
    resolve_unique_filename_in_scope(db, FileScope::Team { team_id }, folder_id, name).await
}

pub(super) async fn find_by_name_in_folder_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    name: &str,
) -> Result<Option<file::Model>> {
    let wanted = FoldedName::new(name);
    let found = File::find()
        .filter(apply_folder_condition(
            active_scope_condition(scope),
            folder_id,
        ))
        .filter(file::Column::NameKey.eq(wanted.key()))
        .one(db)
        .await
        .map_err(AsterError::from)?;
    Ok(found.filter(|file| wanted.matches(&file.name)))
}

pub(super) async fn find_by_names_in_folder_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    names: &[String],
) -> Result<Vec<file::Model>> {
    let wanted: Vec<FoldedName> = names.iter().map(|name| FoldedName::new(name)).collect();
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let keys: Vec<NameKey> = wanted.iter().map(FoldedName::key).collect();
    let files = File::find()
        .filter(apply_folder_condition(
            active_scope_condition(scope),
            folder_id,
        ))
        .filter(file::Column::NameKey.is_in(keys))
        .all(db)
        .await
        .map_err(AsterError::from)?;
    Ok(files
        .into_iter()
        .filter(|file| wanted.iter().any(|name| name.matches(&file.name)))
        .collect())
}

async fn existing_name_keys_in_folder_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    keys: &[NameKey],
) -> Result<HashSet<NameKey>> {
    if keys.is_empty() {
        return Ok(HashSet::new());
    }
    File::find()
        .select_only()
        .column(file::Column::NameKey)
        .filter(apply_folder_condition(
            active_scope_condition(scope),
            folder_id,
        ))
        .filter(file::Column::NameKey.is_in(keys.iter().copied()))
        .into_tuple::<NameKey>()
        .all(db)
        .await
        .map_err(AsterError::from)
        .map(|existing| existing.into_iter().collect())
}

fn unique_filename_candidate_error(name: &str) -> AsterError {
    AsterError::validation_error(format!(
        "failed to resolve a unique file name candidate for '{name}'"
    ))
}

fn checked_candidate_copy_number(
    normalized_name: &str,
    start_copy_number: u32,
    offset: usize,
) -> Result<u32> {
    let offset =
        u32::try_from(offset).map_err(|_| unique_filename_candidate_error(normalized_name))?;
    start_copy_number
        .checked_add(offset)
        .ok_or_else(|| unique_filename_candidate_error(normalized_name))
}

fn build_copy_filename_candidate_batch(
    template: &aster_forge_validation::filename::CopyNameTemplate,
    normalized_name: &str,
    start_copy_number: u32,
    count: usize,
) -> Result<Vec<String>> {
    let mut candidates = Vec::with_capacity(count);
    for offset in 0..count {
        let copy_number =
            checked_candidate_copy_number(normalized_name, start_copy_number, offset)?;
        candidates.push(aster_forge_validation::filename::format_copy_name(
            template,
            copy_number,
        ));
    }
    Ok(candidates)
}

fn build_unique_filename_candidates(normalized_name: &str) -> Result<Vec<String>> {
    let template = aster_forge_validation::filename::copy_name_template(normalized_name);
    let mut candidates = Vec::with_capacity(UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE);
    candidates.push(normalized_name.to_string());
    candidates.extend(build_copy_filename_candidate_batch(
        &template,
        normalized_name,
        template.next_copy_number,
        UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE - 1,
    )?);

    Ok(candidates)
}

fn candidate_keys(candidates: &[String]) -> Vec<NameKey> {
    let mut keys = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let key = FoldedName::new(candidate).key();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

async fn first_available_candidate<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    candidates: Vec<String>,
) -> Result<Option<String>> {
    let keys = candidate_keys(&candidates);
    let existing = existing_name_keys_in_folder_in_scope(db, scope, folder_id, &keys).await?;
    Ok(candidates
        .into_iter()
        .find(|candidate| !existing.contains(&FoldedName::new(candidate).key())))
}

/// 基于当前目录快照建议一个不冲突的文件名：
/// 如果 `name` 已存在则递增 " (1)", " (2)" ...
///
/// 注意：这里故意只做“读当前快照并给出候选名”，不承诺并发写入下该名字
/// 在后续 `INSERT` 时仍然可用。真正创建文件时，调用方必须继续依赖数据库
/// live-name 唯一索引兜底，并在唯一约束冲突时自动推进到下一个副本名。
async fn resolve_unique_filename_in_scope<C: ConnectionTrait>(
    db: &C,
    scope: FileScope,
    folder_id: Option<i64>,
    name: &str,
) -> Result<String> {
    let normalized_name = aster_forge_validation::filename::normalize_validate_name(name)?;
    let candidates = build_unique_filename_candidates(&normalized_name)?;
    if let Some(candidate) =
        first_available_candidate(db, scope, folder_id, candidates).await?
    {
        return Ok(candidate);
    }

    let template = aster_forge_validation::filename::copy_name_template(&normalized_name);
    let mut next_copy_number = checked_candidate_copy_number(
        &normalized_name,
        template.next_copy_number,
        UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE - 1,
    )?;
    loop {
        let candidates = build_copy_filename_candidate_batch(
            &template,
            &normalized_name,
            next_copy_number,
            UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE,
        )?;
        if let Some(candidate) =
            first_available_candidate(db, scope, folder_id, candidates).await?
        {
            return Ok(candidate);
        }

        next_copy_number = checked_candidate_copy_number(
            &normalized_name,
            next_copy_number,
            UNIQUE_FILENAME_CANDIDATE_BATCH_SIZE,
        )?;
    }
}
