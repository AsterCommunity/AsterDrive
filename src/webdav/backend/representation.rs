//! One version of a file as GET and HEAD serve it: the metadata its headers come from and the
//! bytes it opens are the same version (RFC 9110 §8.8.1, §15.3.7).

use std::time::SystemTime;

use aster_drive_model::entities::{file as file_entity, file_blob};
use aster_forge_utils::http_range::HttpByteRange;
use aster_forge_webdav::{
    DavBackendError, DavMetaData, DavOpenedDownload, DavPath, DavRepresentation, FsResult,
};

use super::{AsterDavFs, AsterDavMeta, AuthorizedDeltavRevision, exact_length_stream};

/// A selected version of a file, bound to the filesystem that opens its bytes.
pub(crate) struct AsterDavRepresentation<'a> {
    filesystem: &'a AsterDavFs,
    file: file_entity::Model,
    blob: file_blob::Model,
    meta: AsterDavMeta,
    content_type: String,
}

impl<'a> AsterDavRepresentation<'a> {
    fn new(
        filesystem: &'a AsterDavFs,
        file: file_entity::Model,
        blob: file_blob::Model,
        meta: AsterDavMeta,
    ) -> Self {
        // The stored type, or the one the name suggests: the response's `Content-Type` comes from
        // the representation alone.
        let content_type = meta
            .content_type()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                mime_guess::from_path(&file.name)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_owned()
            });
        Self {
            filesystem,
            file,
            blob,
            meta,
            content_type,
        }
    }
}

impl AsterDavFs {
    /// The current version of the file at `path`, or `None` for a collection.
    pub(crate) async fn representation(
        &self,
        path: &DavPath,
    ) -> Result<Option<AsterDavRepresentation<'_>>, DavBackendError> {
        Ok(self
            .resolve_download_target(path)
            .await
            .map_err(DavBackendError::from)?
            .map(|target| AsterDavRepresentation::new(self, target.file, target.blob, target.meta)))
    }

    /// One immutable revision of a file.
    pub(crate) fn revision_representation(
        &self,
        target: AuthorizedDeltavRevision,
    ) -> AsterDavRepresentation<'_> {
        let meta = AsterDavMeta::from_revision(&target.file, &target.revision);
        AsterDavRepresentation::new(self, target.file, target.blob, meta)
    }
}

impl DavMetaData for AsterDavRepresentation<'_> {
    fn len(&self) -> u64 {
        self.meta.len()
    }

    fn modified(&self) -> FsResult<SystemTime> {
        self.meta.modified()
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn etag(&self) -> Option<String> {
        self.meta.etag()
    }

    fn content_type(&self) -> Option<&str> {
        Some(&self.content_type)
    }

    fn created(&self) -> FsResult<SystemTime> {
        self.meta.created()
    }
}

impl DavRepresentation for AsterDavRepresentation<'_> {
    async fn open(
        &self,
        range: Option<HttpByteRange>,
    ) -> Result<DavOpenedDownload, DavBackendError> {
        crate::webdav::observation::add_backend_open();
        let expected_length = range.map_or_else(|| self.meta.len(), |range| range.length());
        let (offset, length) = range.map_or((None, None), |range| {
            (Some(range.start()), Some(range.length()))
        });
        let reader = self
            .filesystem
            .open_download_stream_for_file(&self.file, &self.blob, offset, length)
            .await?;
        Ok(DavOpenedDownload::new(
            exact_length_stream(reader, expected_length),
            expected_length,
        ))
    }
}
