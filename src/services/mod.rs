//! 服务层模块导出。

pub mod auth;
pub(crate) mod commit_effects;
pub mod content;
pub mod events;
pub mod files;
// TODO(1.0): legacy MFA and storage credential envelope reseal; remove when every supported upgrade
// path starts from a release that seals with MasterKey
pub(crate) mod legacy_envelopes;
pub mod mail;
pub mod media;
pub mod ops;
pub mod preview;
pub mod remote;
pub mod share;
pub mod storage_policy;
pub mod system_setup;
pub mod task;
pub mod user;
pub mod webdav;
pub mod workspace;
