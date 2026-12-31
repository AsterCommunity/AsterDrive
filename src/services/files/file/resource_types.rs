//! Resolved file-resource access types owned by the file service.

use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

/// Intended use of a file resource; drives disposition and delivery policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourcePurpose {
    /// In-app preview; served inline with sandboxing for active content.
    Preview,
    /// User-initiated download; served as an attachment.
    Download,
    /// Handoff to an external viewer app or URL-template preview app.
    ExternalViewer,
}

/// How the frontend consumes the resolved resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourceDeliveryMode {
    /// Fetched by the frontend through a same-origin blob URL.
    BlobUrl,
    /// Fetched as text and injected into the page.
    Text,
    /// Cross-origin URL handed directly to the browser.
    DirectUrl,
    /// Media stream URL for audio/video playback.
    MediaStream,
    /// Session URL rendered inside an iframe.
    IframeSession,
    /// Manifest URL for formats that resolve secondary resources themselves.
    Manifest,
}

/// Which rendition of the blob to resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourceRepresentation {
    /// Server chooses: converts images the browser cannot render when the
    /// request is a blob-URL preview, otherwise serves the original.
    Auto,
    /// Original file content.
    Original,
    /// Converted medium image preview for non-browser-renderable images.
    ImagePreview,
    /// Small thumbnail.
    Thumbnail,
}

/// Whether the browser sends credentials when fetching the resource URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourceCredentials {
    /// Send same-origin cookies/credentials with the request.
    Include,
    /// Request the URL without credentials (e.g. presigned CDN URLs).
    Omit,
}

/// Whether conditional request headers (`If-None-Match` etc.) may be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourceConditionalHeaders {
    /// The URL accepts `If-None-Match`/`If-Modified-Since` revalidation.
    Allowed,
    /// The URL must not receive conditional headers (e.g. presigned URLs,
    /// where such headers would break the provider signature).
    Forbidden,
}

/// Whether the resource URL may redirect across origins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub enum FileResourceRedirectPolicy {
    /// The browser must not follow redirects to another origin.
    SameOriginOnly,
    /// Redirects to other origins (e.g. storage providers) are acceptable.
    MayCrossOrigin,
}

/// Desired purpose, delivery mode, and representation for a file resource.
#[derive(Deserialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceHandleRequest {
    /// What the content will be used for.
    pub purpose: FileResourcePurpose,
    /// How the frontend will consume the resolved URL.
    pub delivery_mode: FileResourceDeliveryMode,
    /// Which rendition to resolve; defaults to auto selection.
    #[serde(default = "default_file_resource_representation")]
    pub representation: FileResourceRepresentation,
}

fn default_file_resource_representation() -> FileResourceRepresentation {
    FileResourceRepresentation::Auto
}

/// Identity metadata used to cache the resolved resource.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceIdentity {
    /// Cache key identifying the resource path this handle resolves.
    pub cache_key: String,
    /// Quoted ETag of the resolved content.
    pub etag: Option<String>,
    /// Workspace scope label (`personal` or `team`) the handle was resolved in.
    pub scope: Option<String>,
}

/// Fetch instructions for the resolved resource.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceRequestInfo {
    /// URL the frontend should fetch the content from.
    pub url: String,
    /// Credential requirements when fetching `url`.
    pub credentials: FileResourceCredentials,
    /// Whether conditional request headers may be sent to `url`.
    pub conditional_headers: FileResourceConditionalHeaders,
    /// Whether redirects from `url` may cross origins.
    pub redirect_policy: FileResourceRedirectPolicy,
}

/// Delivery metadata for the resolved resource.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceDeliveryInfo {
    /// Delivery mode the handle was resolved for.
    pub mode: FileResourceDeliveryMode,
    /// MIME type of the served content.
    pub mime_type: Option<String>,
}

/// Lifespan metadata for resources backed by expiring URLs.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceLifecycleInfo {
    /// Time when the resolved URL stops being valid (e.g. presigned expiry).
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Resolved access instructions for a file resource.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct FileResourceHandle {
    /// Cache/identity metadata of the resolved resource.
    pub identity: FileResourceIdentity,
    /// Fetch instructions for the frontend.
    pub request: FileResourceRequestInfo,
    /// Delivery metadata for the resolved content.
    pub delivery: FileResourceDeliveryInfo,
    /// Present when the resolved URL expires (e.g. presigned downloads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<FileResourceLifecycleInfo>,
}
