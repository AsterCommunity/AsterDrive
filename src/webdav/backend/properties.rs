//! Dead properties for PROPFIND, read by the identities a listing already holds.

use std::collections::HashMap;

use aster_drive_model::types::EntityType;
use aster_forge_webdav::{DavPath, DavProp, FsError};

use super::{AsterDavFs, entity_prop_to_dav_prop, resolve_entity_for_read};
use crate::db::repository::property_repo;

impl AsterDavFs {
    /// The identity of the resource at `path` for a read; `None` for the root and for a path
    /// that names no file or folder.
    pub(crate) async fn read_identity(&self, path: &DavPath) -> Option<(EntityType, i64)> {
        resolve_entity_for_read(&self.state, self.scope, path, self.root_folder_id).await
    }

    /// The visible dead properties of `entities`, in one query.
    pub(crate) async fn dead_properties_of(
        &self,
        entities: &[(EntityType, i64)],
        include_content: bool,
    ) -> Result<HashMap<(EntityType, i64), Vec<DavProp>>, FsError> {
        let mut result: HashMap<(EntityType, i64), Vec<DavProp>> = HashMap::new();
        if entities.is_empty() {
            return Ok(result);
        }
        let properties = property_repo::find_by_entities(self.state.writer_db(), entities)
            .await
            .map_err(|_| FsError::GeneralFailure)?;
        for property in properties {
            if property_repo::is_protected_namespace(&property.namespace) {
                continue;
            }
            result
                .entry((property.entity_type, property.entity_id))
                .or_default()
                .push(entity_prop_to_dav_prop(property, include_content));
        }
        Ok(result)
    }
}
